import { EventEmitter } from 'events'

import {
  JsPeerConnection as NativePeerConnection,
  type JsRtcConfiguration,
  type JsRtcIceCandidate,
  type JsRtcSessionDescription,
} from '@node-webrtc-rust/bindings'

import { debugEvent, debugFn, setDebugEnabled } from './debug'
import { ensureLocalDescriptionHasIceCredentials } from './local-description-ice'
import {
  createConnectionError,
  dispatchConnectionError,
  type WebRtcErrorSource,
} from './connection-errors'
import { MediaStream } from './MediaStream'
import { MediaStreamTrack } from './MediaStreamTrack'
import type { LocalAudioTrack } from './LocalAudioTrack'
import { RemoteAudioTrack } from './RemoteAudioTrack'
import { RTCDataChannel } from './RTCDataChannel'
import { RTCIceCandidate } from './RTCIceCandidate'
import { RTCRtpReceiver } from './RTCRtpReceiver'
import { RTCRtpSender } from './RTCRtpSender'
import { RTCRtpTransceiver } from './RTCRtpTransceiver'
import { RTCSessionDescription } from './RTCSessionDescription'
import type {
  RTCConfiguration,
  RTCDataChannelEvent,
  RTCDataChannelInit,
  RTCIceConnectionState,
  RTCIceCandidateInit,
  RTCIceGatheringState,
  RTCPeerConnectionIceEvent,
  RTCPeerConnectionState,
  RTCSignalingState,
  RTCAnswerOptions,
  RTCOfferOptions,
  RTCRtpTransceiverInit,
  RTCStatsReport,
  RTCTrackEvent,
  TrackKind,
} from './types'

/** Thrown when {@link RTCConfiguration.dtlsRole} is not `auto`, `client` or `server`. */
export class InvalidDtlsRoleError extends TypeError {
  readonly code = 'ERR_INVALID_DTLS_ROLE' as const

  constructor(readonly value: unknown) {
    super(`dtlsRole must be "auto", "client" or "server" (got ${JSON.stringify(value)})`)
    this.name = 'InvalidDtlsRoleError'
  }
}

/**
 * Thrown by {@link RTCPeerConnection.setConfiguration} when `dtlsRole` differs from the role the
 * peer was created with. The answering DTLS role is fixed at creation.
 */
export class DtlsRoleChangeError extends TypeError {
  readonly code = 'ERR_DTLS_ROLE_CHANGE' as const

  constructor(
    readonly current: 'auto' | 'client' | 'server',
    readonly requested: unknown,
  ) {
    super(
      `dtlsRole is fixed at creation (${current}); setConfiguration asked for ${JSON.stringify(requested)}`,
    )
    this.name = 'DtlsRoleChangeError'
  }
}

const DTLS_ROLES: ReadonlySet<unknown> = new Set(['auto', 'client', 'server'])

function toNativeConfig(config?: RTCConfiguration): JsRtcConfiguration {
  if (config?.dtlsRole !== undefined && !DTLS_ROLES.has(config.dtlsRole)) {
    throw new InvalidDtlsRoleError(config.dtlsRole)
  }
  if (config?.debug !== undefined) {
    setDebugEnabled(config.debug)
  }
  return {
    iceServers: config?.iceServers?.map((server) => ({
      urls: Array.isArray(server.urls) ? server.urls : [server.urls],
      username: server.username,
      credential: server.credential,
      credentialType: server.credentialType,
    })),
    iceTransportPolicy: config?.iceTransportPolicy,
    debug: config?.debug,
    dtlsRole: config?.dtlsRole,
  }
}

/**
 * Upper bound on how long {@link RTCPeerConnection.createOffer} waits for data channels whose
 * native create is still in flight. A native create normally lands within a few milliseconds;
 * the bound only fires when the native side is stuck, so a hung create fails the offer instead
 * of blocking it forever.
 */
const NATIVE_DATA_CHANNEL_READY_TIMEOUT_MS = 5_000

function toNativeDescription(desc: RTCSessionDescription): JsRtcSessionDescription {
  return { type: desc.type, sdp: desc.sdp }
}

function fromNativeDescription(desc: JsRtcSessionDescription): RTCSessionDescription {
  return new RTCSessionDescription({
    type: desc.type as RTCSessionDescription['type'],
    sdp: desc.sdp,
  })
}

/**
 * Browser-compatible WebRTC peer connection for Node.js.
 *
 * Wraps the native Rust engine and exposes the familiar W3C `RTCPeerConnection`
 * event-handler API. Use with a signaling layer (see `@node-webrtc-rust/signaling`)
 * to exchange SDP and ICE candidates between peers.
 */
export class RTCPeerConnection extends EventEmitter {
  private readonly native: NativePeerConnection
  /** Answering DTLS role fixed at creation. */
  private readonly dtlsRole: 'auto' | 'client' | 'server'
  /** Data channels of this connection (created and received); closed by {@link closeAsync}. */
  private readonly dataChannels = new Set<RTCDataChannel>()
  /** Shared in-flight native close; makes close()/closeAsync() idempotent and single-flight. */
  private closePromise: Promise<void> | null = null
  private _localDescription: RTCSessionDescription | null = null
  private _remoteDescription: RTCSessionDescription | null = null
  private _configuration: RTCConfiguration
  /** `nativeReady` of every data channel whose native create has not settled yet. */
  private readonly pendingDataChannels = new Set<Promise<void>>()

  /** Fired when a local ICE candidate is gathered; `candidate` is null when gathering completes. */
  onicecandidate: ((event: RTCPeerConnectionIceEvent) => void) | null = null
  /**
   * Fired when a remote media track is received.
   *
   * For audio, this handler runs only after the remote peer sends at least one
   * PCM frame via {@link LocalAudioTrack.writeSample} — adding a track with
   * {@link addTrack} and completing ICE/SDP negotiation alone is not enough.
   */
  ontrack: ((event: RTCTrackEvent) => void) | null = null
  /** Fired when the remote peer opens a data channel. */
  ondatachannel: ((event: RTCDataChannelEvent) => void) | null = null
  /** Fired when {@link connectionState} changes. */
  onconnectionstatechange: ((event: Event) => void) | null = null
  /** Fired when {@link iceConnectionState} changes. */
  oniceconnectionstatechange: ((event: Event) => void) | null = null
  /** Fired when {@link iceGatheringState} changes. */
  onicegatheringstatechange: ((event: Event) => void) | null = null
  /** Fired when {@link signalingState} changes. */
  onsignalingstatechange: ((event: Event) => void) | null = null
  /** Fired when negotiation is required (e.g. after {@link addTrack}). */
  onnegotiationneeded: ((event: Event) => void) | null = null

  /**
   * Creates a peer connection.
   * @param config - Optional ICE servers and transport policy (STUN/TURN).
   */
  constructor(config?: RTCConfiguration) {
    super()
    this._configuration = cloneConfiguration(config)
    debugFn(
      'sdk::RTCPeerConnection',
      'constructor',
      config?.debug !== undefined ? `debug=${config.debug}` : '',
    )
    this.native = new NativePeerConnection(toNativeConfig(config))
    this.dtlsRole = config?.dtlsRole ?? 'auto'

    this.native.setOnIceCandidate((_err, candidate) => {
      debugEvent('sdk::RTCPeerConnection', 'icecandidate', candidate ? 'present' : 'null')
      const event: RTCPeerConnectionIceEvent = {
        candidate: candidate
          ? new RTCIceCandidate({
              candidate: candidate.candidate,
              sdpMid: candidate.sdpMid ?? null,
              sdpMLineIndex: candidate.sdpMLineIndex ?? null,
              usernameFragment: candidate.usernameFragment ?? null,
            })
          : null,
      }
      this.onicecandidate?.(event)
      this.emit('icecandidate', event)
    })

    this.native.setOnTrack((_err, track) => {
      if (!track) return
      debugEvent('sdk::RTCPeerConnection', 'track', `id=${track.id}`)
      const wrappedTrack =
        track.kind === 'audio' ? new RemoteAudioTrack(track) : new MediaStreamTrack(track)
      const stream = MediaStream.fromNativeTrack(track)
      const event: RTCTrackEvent = { track: wrappedTrack, streams: [stream] }
      this.ontrack?.(event)
      this.emit('track', event)
    })

    this.native.setOnDataChannel((_err, channel) => {
      if (!channel) return
      debugEvent('sdk::RTCPeerConnection', 'datachannel', `label=${channel.label}`)
      const wrapped = new RTCDataChannel(channel)
      this.dataChannels.add(wrapped)
      const event: RTCDataChannelEvent = { channel: wrapped }
      this.ondatachannel?.(event)
      this.emit('datachannel', event)
    })

    this.native.setOnConnectionStateChange((_err, state) => {
      debugEvent('sdk::RTCPeerConnection', 'connectionstatechange', String(state))
      if (_err) {
        this.reportWebRtcError('native connection state callback error', 'peer-connection', _err)
      }
      if (state === 'failed') {
        this.reportWebRtcError('peer connection failed', 'peer-connection', _err)
      }
      const event = new Event('connectionstatechange')
      this.onconnectionstatechange?.(event)
      this.emit('connectionstatechange', event)
    })

    this.native.setOnIceConnectionStateChange((_err, state) => {
      debugEvent('sdk::RTCPeerConnection', 'iceconnectionstatechange', String(state))
      if (_err) {
        this.reportWebRtcError('native ICE state callback error', 'ice', _err)
      }
      if (state === 'failed') {
        this.reportWebRtcError('ICE connection failed', 'ice', _err)
      }
      const event = new Event('iceconnectionstatechange')
      this.oniceconnectionstatechange?.(event)
      this.emit('iceconnectionstatechange', event)
    })

    this.native.setOnIceGatheringStateChange((_err, state) => {
      debugEvent('sdk::RTCPeerConnection', 'icegatheringstatechange', String(state))
      const event = new Event('icegatheringstatechange')
      this.onicegatheringstatechange?.(event)
      this.emit('icegatheringstatechange', event)
    })

    this.native.setOnSignalingStateChange((_err, state) => {
      debugEvent('sdk::RTCPeerConnection', 'signalingstatechange', String(state))
      const event = new Event('signalingstatechange')
      this.onsignalingstatechange?.(event)
      this.emit('signalingstatechange', event)
    })

    this.native.setOnNegotiationNeeded((_err) => {
      debugEvent('sdk::RTCPeerConnection', 'negotiationneeded')
      const event = new Event('negotiationneeded')
      this.onnegotiationneeded?.(event)
      this.emit('negotiationneeded', event)
    })
  }

  /**
   * Creates an SDP offer describing the local media and data channel setup.
   *
   * The offer includes every data channel created before this call, even when its native create
   * completes later (W3C `createDataChannel` is synchronous). The wait is bounded at 5 s; a
   * native create that does not settle by then fails the call.
   * @param _options - Reserved for future W3C offer options.
   */
  async createOffer(options?: RTCOfferOptions): Promise<RTCSessionDescription> {
    debugFn('sdk::RTCPeerConnection', 'createOffer')
    await this.awaitPendingDataChannels()
    return fromNativeDescription(await this.native.createOffer(toNativeOfferOptions(options)))
  }

  /** Creates an SDP answer after a remote offer has been applied via {@link setRemoteDescription}. */
  async createAnswer(options?: RTCAnswerOptions): Promise<RTCSessionDescription> {
    debugFn('sdk::RTCPeerConnection', 'createAnswer')
    return fromNativeDescription(await this.native.createAnswer(toNativeAnswerOptions(options)))
  }

  /**
   * Applies the local session description (offer or answer).
   * Triggers ICE gathering for offers and answers.
   */
  async setLocalDescription(desc: RTCSessionDescription): Promise<void> {
    debugFn('sdk::RTCPeerConnection', 'setLocalDescription', `type=${desc.type}`)
    await this.native.setLocalDescription(toNativeDescription(desc))
    // Native may rewrite SDP (ICE ufrag/pwd, mids). Always mirror native localDescription.
    await this.refreshLocalDescription()
  }

  private async refreshLocalDescription(): Promise<void> {
    const local = await this.native.localDescription()
    if (local) {
      this._localDescription = fromNativeDescription(local)
    }
  }

  /** Applies the remote session description received from the peer via signaling. */
  async setRemoteDescription(desc: RTCSessionDescription): Promise<void> {
    debugFn('sdk::RTCPeerConnection', 'setRemoteDescription', `type=${desc.type}`)
    await this.native.setRemoteDescription(toNativeDescription(desc))
    this._remoteDescription = desc
  }

  /**
   * Adds a trickle ICE candidate from the remote peer.
   * @param candidate - Candidate string and metadata from signaling.
   */
  async addIceCandidate(candidate: RTCIceCandidate | RTCIceCandidateInit): Promise<void> {
    debugFn('sdk::RTCPeerConnection', 'addIceCandidate')
    const init = candidate instanceof RTCIceCandidate ? candidate.toJSON() : candidate
    const nativeCandidate: JsRtcIceCandidate = {
      candidate: init.candidate ?? '',
      sdpMid: init.sdpMid ?? undefined,
      sdpMLineIndex: init.sdpMLineIndex ?? undefined,
      usernameFragment: init.usernameFragment ?? undefined,
    }
    await this.native.addIceCandidate(nativeCandidate)
  }

  /**
   * Creates an outgoing data channel on this connection.
   *
   * The native create may still be in flight when this returns; it is safe to call
   * {@link createOffer} immediately afterwards, because the offer waits for it.
   * @param label - Application-defined channel name.
   * @param options - Ordering, reliability, and negotiated channel id.
   */
  createDataChannel(label: string, options?: RTCDataChannelInit): RTCDataChannel {
    debugFn('sdk::RTCPeerConnection', 'createDataChannel', `label=${label}`)
    const channel = RTCDataChannel.fromNativePromise(
      this.native.createDataChannel(label, options),
      label,
      options,
    )
    this.dataChannels.add(channel)
    const ready = channel.nativeReady
    this.pendingDataChannels.add(ready)
    const done = (): void => {
      this.pendingDataChannels.delete(ready)
    }
    ready.then(done, done)
    return channel
  }

  /**
   * Waits for data channels whose native create is still in flight, bounded by
   * {@link NATIVE_DATA_CHANNEL_READY_TIMEOUT_MS}. A rejected native create is ignored here: the
   * channel already emits its error and the offer proceeds without it.
   */
  private async awaitPendingDataChannels(): Promise<void> {
    if (this.pendingDataChannels.size === 0) {
      return
    }
    const snapshot = [...this.pendingDataChannels]
    debugFn(
      'sdk::RTCPeerConnection',
      'createOffer',
      `waiting for ${snapshot.length} data channel(s)`,
    )
    let timer: ReturnType<typeof setTimeout> | undefined
    const timeout = new Promise<never>((_resolve, reject) => {
      timer = setTimeout(() => {
        reject(
          new Error(
            `createOffer: native createDataChannel did not complete within ${NATIVE_DATA_CHANNEL_READY_TIMEOUT_MS} ms`,
          ),
        )
      }, NATIVE_DATA_CHANNEL_READY_TIMEOUT_MS)
    })
    try {
      await Promise.race([Promise.allSettled(snapshot), timeout])
    } finally {
      clearTimeout(timer)
    }
  }

  /**
   * Adds a local audio track for sending to the remote peer.
   *
   * The remote peer's {@link ontrack} handler fires only after the first
   * {@link LocalAudioTrack.writeSample} call delivers RTP — call it once the
   * connection is established (and keep calling it to stream audio).
   *
   * @returns An {@link RTCRtpSender} handle for the added track.
   */
  async addTrack(track: LocalAudioTrack): Promise<RTCRtpSender> {
    debugFn('sdk::RTCPeerConnection', 'addTrack', `id=${track.id}`)
    const sender = await this.native.addTrack(track.native)
    return RTCRtpSender.fromNative(sender, track)
  }

  /**
   * Creates a Unified Plan transceiver from a media kind or local audio track.
   *
   * @param trackOrKind - `'audio'`, `'video'`, or a {@link LocalAudioTrack}.
   * @param init - Optional direction (defaults to `sendrecv` for tracks, `sendrecv` for kinds).
   */
  async addTransceiver(
    trackOrKind: LocalAudioTrack | TrackKind,
    init?: RTCRtpTransceiverInit,
  ): Promise<RTCRtpTransceiver> {
    const initArg = init ? { direction: init.direction } : undefined
    if (typeof trackOrKind === 'string') {
      debugFn('sdk::RTCPeerConnection', 'addTransceiver', `kind=${trackOrKind}`)
      const native = await this.native.addTransceiver(trackOrKind, undefined, initArg)
      return new RTCRtpTransceiver(native)
    }
    debugFn('sdk::RTCPeerConnection', 'addTransceiver', `track=${trackOrKind.id}`)
    const native = await this.native.addTransceiver(undefined, trackOrKind.native, initArg)
    return new RTCRtpTransceiver(native, trackOrKind)
  }

  /** Returns all transceivers on this connection. */
  async getTransceivers(): Promise<RTCRtpTransceiver[]> {
    debugFn('sdk::RTCPeerConnection', 'getTransceivers')
    const native = await this.native.getTransceivers()
    return native.map((t) => new RTCRtpTransceiver(t))
  }

  /** Returns all RTP senders (including those without an attached track). */
  async getSenders(): Promise<RTCRtpSender[]> {
    debugFn('sdk::RTCPeerConnection', 'getSenders')
    const native = await this.native.getSenders()
    return native.map((s) => RTCRtpSender.fromNative(s))
  }

  /** Returns all RTP receivers. */
  async getReceivers(): Promise<RTCRtpReceiver[]> {
    debugFn('sdk::RTCPeerConnection', 'getReceivers')
    const native = await this.native.getReceivers()
    return native.map((r) => new RTCRtpReceiver(r))
  }

  /**
   * Stops sending on the given sender and detaches its track.
   */
  async removeTrack(sender: RTCRtpSender): Promise<void> {
    debugFn('sdk::RTCPeerConnection', 'removeTrack', `sender=${sender.id}`)
    await this.native.removeTrack(sender.native)
  }

  /**
   * Blocks until ICE gathering completes and refreshes {@link localDescription}
   * with gathered candidates. Call after {@link setLocalDescription} before sending SDP.
   *
   * Validates `a=ice-ufrag` / `a=ice-pwd` on the local offer or answer and retries
   * with ICE restart when credentials are missing after gather.
   */
  async gatheringComplete(): Promise<void> {
    debugFn('sdk::RTCPeerConnection', 'gatheringComplete')
    await this.gatherAndRefreshLocalDescription()
    await ensureLocalDescriptionHasIceCredentials(this.localDescriptionIceDeps(), {
      onRetry: (attempt, meta) => {
        debugFn(
          'sdk::RTCPeerConnection',
          'gatheringComplete',
          `local SDP missing ICE credentials (sdp_len=${meta.sdpLen}), retry ${attempt} with iceRestart`,
        )
      },
    })
  }

  /** Native gather + refresh localDescription without ICE credential validation. */
  async gatherAndRefreshLocalDescription(): Promise<void> {
    await this.native.gatheringComplete()
    await this.refreshLocalDescription()
  }

  private localDescriptionIceDeps() {
    return {
      createOffer: (options?: RTCOfferOptions) => this.createOffer(options),
      createAnswer: () => this.createAnswer(),
      setLocalDescription: (desc: RTCSessionDescription) => this.setLocalDescription(desc),
      gatherAndRefreshLocalDescription: () => this.gatherAndRefreshLocalDescription(),
      restartIce: () => this.restartIce(),
      getLocalDescription: () => this._localDescription,
    }
  }

  /**
   * Updates ICE servers and transport policy without renegotiation where allowed.
   * Use for mid-session TURN credential rotation.
   */
  async setConfiguration(config: RTCConfiguration): Promise<void> {
    debugFn('sdk::RTCPeerConnection', 'setConfiguration')
    const nativeConfig = toNativeConfig(config)
    if (config.dtlsRole !== undefined && config.dtlsRole !== this.dtlsRole) {
      throw new DtlsRoleChangeError(this.dtlsRole, config.dtlsRole)
    }
    await this.native.setConfiguration(nativeConfig)
    this._configuration = cloneConfiguration(config)
  }

  /** Returns a copy of the active configuration. */
  getConfiguration(): RTCConfiguration {
    return cloneConfiguration(this._configuration)
  }

  /** Triggers ICE restart; typically followed by a new offer with `iceRestart: true`. */
  async restartIce(): Promise<void> {
    debugFn('sdk::RTCPeerConnection', 'restartIce')
    await this.native.restartIce()
  }

  /**
   * Collects connection statistics (candidate pairs, inbound/outbound RTP, etc.).
   * Returns a `Map` keyed by stat id, matching browser `RTCStatsReport`.
   */
  async getStats(): Promise<RTCStatsReport> {
    debugFn('sdk::RTCPeerConnection', 'getStats')
    const json = await this.native.getStats()
    const parsed = JSON.parse(json) as Record<string, Record<string, unknown>>
    return new Map(Object.entries(parsed))
  }

  /**
   * Closes the connection and releases native resources.
   *
   * Signature-compatible with W3C `close(): void` (fire-and-forget). Native cleanup is
   * asynchronous — this does **not** synchronously force `connectionState === "closed"`.
   * Prefer {@link closeAsync} when session capacity must wait for native teardown.
   */
  close(): void {
    debugFn('sdk::RTCPeerConnection', 'close')
    void this.closeAsync().catch(() => {
      // Errors are already reported inside closeAsync.
    })
  }

  /**
   * Awaitable peer cleanup. Idempotent and single-flight with {@link close}: concurrent
   * close/closeAsync callers share one native.close() and the same completion promise.
   *
   * The in-flight promise is registered **before** native work so synchronous reentrancy
   * from error handlers cannot start a second native close. Rejects if native close fails
   * (after reporting via the connection-error path).
   */
  closeAsync(): Promise<void> {
    if (this.closePromise) {
      return this.closePromise
    }
    debugFn('sdk::RTCPeerConnection', 'closeAsync')
    // W3C close(): every data channel is closed at once, without a close event. The native side
    // stops delivering channel events once the connection is closed.
    for (const channel of this.dataChannels) {
      channel.markClosedByPeerConnection()
    }
    this.dataChannels.clear()
    let resolveFlight!: () => void
    let rejectFlight!: (error: unknown) => void
    this.closePromise = new Promise<void>((resolve, reject) => {
      resolveFlight = resolve
      rejectFlight = reject
    })
    void (async () => {
      try {
        await this.native.close()
        resolveFlight()
      } catch (error: unknown) {
        try {
          this.reportWebRtcError('peer connection close failed', 'disconnect', error)
        } catch {
          // Reporting / root listeners must not prevent settle.
        }
        rejectFlight(error)
      }
    })()
    return this.closePromise
  }

  private reportWebRtcError(
    message: string,
    kind: WebRtcErrorSource['kind'],
    cause?: unknown,
  ): void {
    const tagged = createConnectionError(
      message,
      {
        subsystem: 'webrtc',
        kind,
      },
      cause,
    )
    dispatchConnectionError(tagged, { emitter: this })
  }

  /** Last local description set or refreshed after gathering. */
  get localDescription(): RTCSessionDescription | null {
    return this._localDescription
  }

  /** Last remote description applied via {@link setRemoteDescription}. */
  get remoteDescription(): RTCSessionDescription | null {
    return this._remoteDescription
  }

  /** Current overall connection state. */
  get connectionState(): RTCPeerConnectionState {
    return this.native.connectionState as RTCPeerConnectionState
  }

  /** Current ICE transport state. */
  get iceConnectionState(): RTCIceConnectionState {
    return this.native.iceConnectionState as RTCIceConnectionState
  }

  /** Current ICE candidate gathering state. */
  get iceGatheringState(): RTCIceGatheringState {
    return this.native.iceGatheringState as RTCIceGatheringState
  }

  /** Current SDP negotiation state. */
  get signalingState(): RTCSignalingState {
    return this.native.signalingState as RTCSignalingState
  }
}

function toNativeOfferOptions(options?: RTCOfferOptions) {
  if (!options) return undefined
  return {
    iceRestart: options.iceRestart,
    voiceActivityDetection: options.voiceActivityDetection,
    offerToReceiveAudio: options.offerToReceiveAudio,
    offerToReceiveVideo: options.offerToReceiveVideo,
  }
}

function toNativeAnswerOptions(options?: RTCAnswerOptions) {
  if (!options) return undefined
  return {
    voiceActivityDetection: options.voiceActivityDetection,
  }
}

function cloneConfiguration(config?: RTCConfiguration): RTCConfiguration {
  if (!config) return {}
  return {
    ...config,
    iceServers: config.iceServers?.map((server) => ({
      ...server,
      urls: Array.isArray(server.urls) ? [...server.urls] : server.urls,
    })),
  }
}

export type { RTCAnswerOptions, RTCConfiguration, RTCOfferOptions, RTCStatsReport } from './types'
