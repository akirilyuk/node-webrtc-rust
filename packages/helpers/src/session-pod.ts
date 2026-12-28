/**
 * Multi-session voice pod — one Node process, many concurrent calls.
 *
 * - Single {@link SignalingServer} entry point on the pod
 * - Each sessionId = one signaling room + {@link VoiceAgentSessionHost}
 * - One VoiceAgent per WebRTC connection (no routing inside the agent)
 * - Idle session teardown when the last client disconnects
 */

import { randomBytes } from 'node:crypto'

import type { SignalingServer } from '@node-webrtc-rust/signaling'
import { SignalingClient } from '@node-webrtc-rust/signaling'
import { AudioMixGraph } from '@node-webrtc-rust/sdk/mix'
import type {
  RealtimeEvent,
  RealtimeVoiceAgent,
  VoiceAgentConfig,
} from '@node-webrtc-rust/sdk/voice'

import type {
  ClientAudioMixer,
  ClientMixGraph,
  ClientMixStatus,
  ClientMixerWarn,
  TtsSourceOptions,
} from './client-audio-mixer.js'
import { PCM_FULL_FRAME_BYTES } from './pcm.js'

import {
  getProcessVoiceSessionBudget,
  type VoiceSessionBudget,
  type VoiceSessionBudgetSnapshot,
} from './voice-session-budget.js'
import {
  VOICE_AGENT_SERVER_PEER_ID,
  AcceptOfferError,
  VoiceAgentSessionHost,
  type AcceptOfferOptions,
  type ExternalOfferOptions,
  type TtsSourceLostFields,
  type VoiceAgentSessionHostOptions,
  REALTIME_AND_VOICE_CONFIG_EXCLUSIVE,
  REALTIME_TTS_BROADCAST_UNSUPPORTED,
  VOICE_OR_REALTIME_CONFIG_REQUIRED,
} from './voice-agent-session-host.js'
import type { VoiceSessionContext, VoiceSessionHandler } from './voice-session-handler.js'
import {
  SessionPodCapacityFullError,
  SessionPodIceServersResolverError,
  SessionPodRecycleRequiredError,
} from './session-pod-errors.js'

interface IceServerConfig {
  urls: string | string[]
  username?: string
  credential?: string
}

/**
 * ICE servers for a session: a fixed list, or a function called once per session
 * (with the session id) when its slot is prepared. Use the function form for
 * per-session credentials such as short-lived TURN usernames.
 */
export type IceServersOption =
  | IceServerConfig[]
  | ((sessionId: string) => IceServerConfig[] | Promise<IceServerConfig[]>)

/** The host `defaultMixGroupId` a pod uses for one session (`<prefix>:<sessionId>`). */
export function sessionMixGroupId(prefix: string, sessionId: string): string {
  return `${prefix}:${sessionId}`
}

export interface SessionPodOptions {
  /** WebSocket URL the pod uses to join rooms as the server-side peer. */
  signalingUrl: string
  /** Extra headers on every session's signaling upgrade, including its reconnects. */
  signalingHeaders?: Record<string, string>
  /**
   * ICE servers for every session, or a resolver called once per session when its slot is
   * prepared. A resolver that throws or rejects fails only that session's preparation with
   * {@link SessionPodIceServersResolverError} (`ice_servers_resolver_failed`).
   */
  iceServers: IceServersOption
  /**
   * Pipeline config. Required unless `realtimeConfig` or `realtimeConfigForPeer` selects
   * speech-to-speech mode; setting both is a constructor error. See
   * {@link VoiceAgentSessionHostOptions.voiceConfig}.
   */
  voiceConfig?: VoiceAgentConfig
  /** Speech-to-speech config for every peer; see {@link VoiceAgentSessionHostOptions.realtimeConfig}. */
  realtimeConfig?: VoiceAgentSessionHostOptions['realtimeConfig']
  /** Per-peer speech-to-speech config; see {@link VoiceAgentSessionHostOptions.realtimeConfigForPeer}. */
  realtimeConfigForPeer?: VoiceAgentSessionHostOptions['realtimeConfigForPeer']
  /**
   * Receives realtime events of every session. Same as the host's `realtimeHandler`, plus the
   * session id as a 4th argument.
   */
  realtimeHandler?: {
    onRealtimeEvent?(
      peerId: string,
      event: RealtimeEvent,
      agent: RealtimeVoiceAgent,
      sessionId: string,
    ): void
    /** Same as the host's `onRealtimeStartFailed` (not called when no mic track arrived); `ctx.roomId` is the session id. */
    onRealtimeStartFailed?(ctx: VoiceSessionContext, failure: { message: string }): void
    onRealtimeResumed?(peerId: string, agent: RealtimeVoiceAgent, sessionId: string): void
  }
  /** Per-peer voice config; see {@link VoiceAgentSessionHostOptions.voiceConfigForPeer}. */
  voiceConfigForPeer?: VoiceAgentSessionHostOptions['voiceConfigForPeer']
  /** When true (default), tear down the session slot once the last client disconnects. */
  teardownIdleSessions?: boolean
  /**
   * Called after a session slot is created or destroyed (metrics, orchestrator hooks).
   * May return a Promise — teardown awaits `destroyed` so child `session_end` can
   * finish before capacity/slot release. Sync callbacks remain supported.
   */
  onSessionChange?: (event: SessionPodChangeEvent) => void | Promise<void>
  /**
   * Hold the runner slot after the last client leaves so same-session reconnect can succeed. A
   * speech-to-speech session is kept as long (host option `realtimeParkMs`), and the slot stays
   * open while one is kept. {@link SessionPod.extendIdleGrace} lengthens it for one loss.
   */
  rejoinGraceMs?: number
  /**
   * Longer idle grace when a peer leaves before transport was ready (signaling-only join).
   * Gives half-open / slow DTLS reconnect time to find voice-agent-server.
   */
  neverConnectedRejoinGraceMs?: number
  /**
   * Idle grace for a prepared session that no client has joined yet (armed when the slot is created).
   * Defaults to {@link neverConnectedRejoinGraceMs}. Hosts that start their own join window
   * (e.g. from a "client was told the session is ready" signal) set this to their hard cap.
   */
  preparedSessionJoinGraceMs?: number
  /** Server-side signaling peer id (default {@link VOICE_AGENT_SERVER_PEER_ID}). */
  serverPeerId?: string
  /** Shared across all rooms in this pod (default: process env budget). */
  sessionBudget?: VoiceSessionBudget
  /**
   * Max prepared session slots (orchestrator `POST /api/sessions`).
   * `0` means unlimited. Should match `VOICE_MAX_CONCURRENT_SESSIONS` on runners.
   */
  maxPreparedSessions?: number
  /** Per-tab STT/TTS logic (same handler instance for every room in this pod). */
  voiceHandler?: VoiceSessionHandler
  /** Optional binary sync data channel per WebRTC connection. */
  syncChannel?: VoiceAgentSessionHostOptions['syncChannel']
  /**
   * Sub-protocol of the control data channel each room's host creates. The client sees it as
   * `RTCDataChannel.protocol` as soon as the channel arrives, before any message, so it can be
   * used to announce a capability. Default: none (the client sees an empty string).
   */
  controlChannelProtocol?: VoiceAgentSessionHostOptions['controlChannelProtocol']
  /** Passed to each room's {@link VoiceAgentSessionHost}. */
  sessionMode?: 'voice' | 'data-only' | 'voice+data'
  /**
   * Shared {@link AudioMixGraph} for every session slot in this pod.
   * When omitted and {@link sessionMode} is `voice+data`, the pod creates one graph
   * and passes it to each {@link VoiceAgentSessionHost} so cross-session mix is coherent.
   */
  clientMixGraph?: ClientMixGraph
  /** Structured sink for mixer queue-pressure warnings; passed to each slot's host. */
  clientMixerWarn?: ClientMixerWarn
  /**
   * Passed to each room's {@link VoiceAgentSessionHost}: one speaker peer's agent TTS is heard by
   * every peer of that session. Pick the speaker with {@link SessionPod.setTtsSource}.
   */
  ttsBroadcast?: boolean
  /**
   * `ttsBroadcast` only: the speaker peer of `sessionId` left (its queued reply is already
   * discarded). Pick a remaining peer with {@link SessionPod.setTtsSource}.
   */
  onTtsSourceLost?: (sessionId: string, fields: TtsSourceLostFields) => void
  /**
   * Session mix group prefix. Each room's host gets `defaultMixGroupId: "<prefix>:<sessionId>"`, so
   * the peers of one session hear each other (never themselves) plus the agent. Scoped per session
   * because a voice+data pod shares one mix graph across sessions: a bare id would join peers of
   * different sessions into one group. Default: none (peers never placed in a group are in the
   * graph's open mix).
   */
  defaultMixGroupId?: string
  /** Passed to each room's {@link VoiceAgentSessionHost} (or `WEBRTC_ICE_TRANSPORT_POLICY`). */
  iceTransportPolicy?: VoiceAgentSessionHostOptions['iceTransportPolicy']
  /** Passed to each room's {@link VoiceAgentSessionHost}. */
  wrapAudioTracks?: VoiceAgentSessionHostOptions['wrapAudioTracks']
  /** Passed to each room's {@link VoiceAgentSessionHost}. */
  resolveVoiceAgentSessionContext?: VoiceAgentSessionHostOptions['resolveVoiceAgentSessionContext']
  /** Passed to each room's {@link VoiceAgentSessionHost}. */
  transportDisconnectGraceMs?: VoiceAgentSessionHostOptions['transportDisconnectGraceMs']
  /** Passed to each room's {@link VoiceAgentSessionHost}: re-offer a replacement peer after transport loss. */
  transportReofferAfterMs?: VoiceAgentSessionHostOptions['transportReofferAfterMs']
  /** Passed to each room's {@link VoiceAgentSessionHost}: ICE connected but no `connected` in time closes the peer. */
  connectStallTimeoutMs?: VoiceAgentSessionHostOptions['connectStallTimeoutMs']
  /** Passed to each room's {@link VoiceAgentSessionHost}; called when the connect-stall watchdog fires. */
  onConnectStall?: VoiceAgentSessionHostOptions['onConnectStall']
  /** Passed to each room's {@link VoiceAgentSessionHost}: offer → answer bound (`answer-timeout`). */
  answerTimeoutMs?: VoiceAgentSessionHostOptions['answerTimeoutMs']
  /** Passed to each room's {@link VoiceAgentSessionHost}: answer → connected bound (`connect-timeout`). */
  connectTimeoutMs?: VoiceAgentSessionHostOptions['connectTimeoutMs']
  log?: (message: string) => void
}

export interface SessionPodChangeEvent {
  sessionId: string
  action: 'created' | 'destroyed'
  activeSessions: number
  /** Set when action is `destroyed` and the teardown was reason-coded. */
  endReason?: string
}

export interface SessionPodSessionInfo {
  sessionId: string
  connections: number
}

/**
 * Default grace before tearing down an empty slot — same-session reconnect window.
 * Total network-outage budget is about 15 s: the host transport grace (10 s, see
 * `DEFAULT_PEER_TRANSPORT_DISCONNECT_GRACE_MS`) plus this rejoin grace (5 s). Intentional closes
 * (client_hangup, remote close of the control data channel, connection `closed`) release the
 * slot at once.
 */
export const DEFAULT_SESSION_REJOIN_GRACE_MS = 5_000

/** Grace when the last peer left before WebRTC transport was ready (pre-DTLS reconnect). */
export const DEFAULT_NEVER_CONNECTED_REJOIN_GRACE_MS = 60_000

/** Upper bound of {@link SessionPod.extendIdleGrace}: an empty slot takes capacity from other sessions. */
const MAX_IDLE_GRACE_EXTENSION_MS = 5 * 60_000

interface SessionSlot {
  sessionId: string
  signaling: SignalingClient
  host: VoiceAgentSessionHost
  pendingEndReason?: string
  /** When false, a signaling `disconnected` event does not auto-rejoin (teardown). */
  reconnectEnabled: boolean
  reconnectInFlight: boolean
  /** Pending delayed reconnect after a policy close (1008); cleared on teardown. */
  reconnectTimer?: ReturnType<typeof setTimeout>
  /** Next delay after a policy close; doubles up to the cap, resets after a stable connection. */
  policyBackoffMs: number
  /** When the agent socket last opened; undefined while closed. */
  signalingOpenedAt?: number
}

const POLICY_CLOSE_CODE = 1008
const POLICY_BACKOFF_START_MS = 1_000
const POLICY_BACKOFF_MAX_MS = 30_000
const POLICY_BACKOFF_STABLE_MS = 10_000

/**
 * Manages many independent voice sessions inside one Node process.
 */
export type SessionPodCloseOutcome = {
  recycleRequired: boolean
  quarantined: number
  failures: unknown[]
}

export class SessionPod {
  private readonly slots = new Map<string, SessionSlot>()
  /** Sessions mid-prepare (after capacity check, before slot is committed). */
  private readonly preparingSessions = new Set<string>()
  private readonly teardownTimers = new Map<string, ReturnType<typeof setTimeout>>()
  /**
   * Idle slots whose grace is over but whose host still keeps a speech-to-speech agent. Their
   * entry in `teardownTimers` ends with the agent's deadline.
   */
  private readonly parkWaits = new Set<string>()
  /**
   * Empty slots whose reconnect window ended before the idle grace of the last peer was armed:
   * that grace is skipped. Cleared when a client joins.
   */
  private readonly windowsOver = new Set<string>()
  /** Since when a slot is empty and the grace its teardown timer was armed with. */
  private readonly idleSlots = new Map<string, { since: number; graceMs: number }>()
  /** {@link extendIdleGrace} of the current loss. Cleared when a client joins or another one leaves. */
  private readonly idleExtensions = new Map<string, number>()
  /** Single-flight teardown per session (idle / forced / drain share one destroy). */
  private readonly teardownFlights = new Map<string, Promise<void>>()
  /**
   * Hosts retired from `slots` that still hold quarantined leases.
   * Keeps recycle/quarantine visible after teardownSession deletes the slot.
   */
  private readonly retiredHosts = new Map<string, VoiceAgentSessionHost>()
  private readonly teardownIdle: boolean
  private readonly rejoinGraceMs: number
  private readonly neverConnectedRejoinGraceMs: number
  private readonly preparedSessionJoinGraceMs: number
  private readonly log: (message: string) => void
  private readonly sessionBudget: VoiceSessionBudget
  /** One signaling peer key per pod, so a re-prepared slot can rejoin a room under `protectPeerIds`. Never logged. */
  private readonly signalingPeerKey = randomBytes(32).toString('hex')
  /** Lazily created when {@link SessionPodOptions.clientMixGraph} is omitted. */
  private podClientMixGraph?: ClientMixGraph

  constructor(
    private readonly signalingServer: SignalingServer,
    private readonly options: SessionPodOptions,
  ) {
    const realtimeMode =
      options.realtimeConfig !== undefined || options.realtimeConfigForPeer !== undefined
    if (realtimeMode && options.voiceConfig !== undefined) {
      throw new Error(REALTIME_AND_VOICE_CONFIG_EXCLUSIVE)
    }
    if (!realtimeMode && options.voiceConfig === undefined) {
      throw new Error(VOICE_OR_REALTIME_CONFIG_REQUIRED)
    }
    if (realtimeMode && options.ttsBroadcast) {
      throw new Error(REALTIME_TTS_BROADCAST_UNSUPPORTED)
    }
    this.teardownIdle = options.teardownIdleSessions ?? true
    this.rejoinGraceMs = options.rejoinGraceMs ?? DEFAULT_SESSION_REJOIN_GRACE_MS
    this.neverConnectedRejoinGraceMs =
      options.neverConnectedRejoinGraceMs ?? DEFAULT_NEVER_CONNECTED_REJOIN_GRACE_MS
    this.preparedSessionJoinGraceMs =
      options.preparedSessionJoinGraceMs ?? this.neverConnectedRejoinGraceMs
    this.log = options.log ?? ((message) => console.log(message))
    this.sessionBudget = options.sessionBudget ?? getProcessVoiceSessionBudget()
  }

  private pruneRetiredHosts(): void {
    for (const [sessionId, host] of this.retiredHosts) {
      if (!host.isRecycleRequired && host.quarantinedCount === 0) {
        this.retiredHosts.delete(sessionId)
      }
    }
  }

  private cancelTeardownTimer(sessionId: string): void {
    const timer = this.teardownTimers.get(sessionId)
    if (timer) {
      clearTimeout(timer)
      this.teardownTimers.delete(sessionId)
    }
    this.parkWaits.delete(sessionId)
    this.windowsOver.delete(sessionId)
    this.idleSlots.delete(sessionId)
    this.idleExtensions.delete(sessionId)
    const slot = this.slots.get(sessionId)
    if (slot?.pendingEndReason === 'never_connected') {
      slot.pendingEndReason = undefined
    }
  }

  private scheduleIdleTeardown(
    sessionId: string,
    endReason?: string,
    baseGraceMs: number = this.rejoinGraceMs,
  ): void {
    if (!this.teardownIdle) return
    const slot = this.slots.get(sessionId)
    if (slot && endReason) {
      slot.pendingEndReason = endReason
    }
    // WebRTC close and signaling peer-left both notify SessionPod — arm grace once.
    if (this.teardownTimers.has(sessionId)) {
      // The grace is over already and only the kept agent held the slot: it may be gone now.
      if (this.parkWaits.has(sessionId)) this.endIdleWait(sessionId)
      return
    }
    const graceMs = Math.max(baseGraceMs, this.idleExtensions.get(sessionId) ?? 0)
    this.idleSlots.set(sessionId, { since: Date.now(), graceMs })
    if (graceMs <= 0) {
      if (this.waitForRealtimePark(sessionId)) return
      void this.teardownSession(sessionId, endReason).catch((error: unknown) => {
        console.error(`Failed to teardown idle session ${sessionId}:`, error)
      })
      return
    }
    this.armIdleTimer(sessionId, graceMs)
    this.log(`[pod] session ${sessionId} idle — teardown in ${graceMs}ms unless client rejoins`)
  }

  private armIdleTimer(sessionId: string, delayMs: number): void {
    const timer = setTimeout(() => {
      this.teardownTimers.delete(sessionId)
      this.finishIdleTeardown(sessionId)
    }, delayMs)
    this.teardownTimers.set(sessionId, timer)
  }

  /**
   * Keeps the empty slot of one session open for `graceMs` after its last client left, instead of
   * {@link SessionPodOptions.rejoinGraceMs}. For a caller that knows somebody will still come, for
   * example a reloaded page that was turned away while its old connection was up.
   *
   * Call it from `voiceHandler.onPeerDisconnected` (or `onPeerSignalingLost`), or later while the
   * slot is empty. It only lengthens the grace, and only for this loss: when a client joins, or
   * another one leaves, it is over and has to be asked for again. A speech-to-speech session that
   * waits for its caller still ends at its own time; only the slot stays.
   *
   * @param graceMs Above 0, at most 5 minutes, counted from the moment the slot is empty.
   * @returns `false` when the pod has no such session or is already closing it.
   * @throws {RangeError} when `graceMs` is out of range.
   */
  extendIdleGrace(sessionId: string, graceMs: number): boolean {
    if (!(graceMs > 0 && graceMs <= MAX_IDLE_GRACE_EXTENSION_MS)) {
      throw new RangeError(
        `extendIdleGrace: graceMs must be above 0 and at most ${MAX_IDLE_GRACE_EXTENSION_MS}, got ${graceMs}`,
      )
    }
    if (!this.slots.has(sessionId) || this.teardownFlights.has(sessionId)) return false
    if (graceMs <= (this.idleExtensions.get(sessionId) ?? 0)) return true
    this.idleExtensions.set(sessionId, graceMs)
    this.log(`[pod] session ${sessionId} idle grace extended to ${graceMs}ms`)
    // Not empty yet: the extension is read when the grace starts.
    const timer = this.teardownTimers.get(sessionId)
    const idle = this.idleSlots.get(sessionId)
    if (!timer || !idle || graceMs <= idle.graceMs) return true
    clearTimeout(timer)
    idle.graceMs = graceMs
    this.armIdleTimer(sessionId, Math.max(0, idle.since + graceMs - Date.now()))
    return true
  }

  /** Rest of an {@link extendIdleGrace} of an empty slot; 0 or less when there is none. */
  private idleExtensionRemainingMs(sessionId: string): number {
    const idle = this.idleSlots.get(sessionId)
    const extensionMs = this.idleExtensions.get(sessionId)
    if (!idle || extensionMs === undefined) return 0
    return idle.since + extensionMs - Date.now()
  }

  /** The idle grace is over: closes the slot unless a client is back or an agent is still kept. */
  private finishIdleTeardown(sessionId: string): void {
    const current = this.slots.get(sessionId)
    if (!current || current.host.activeClientCount > 0) return
    if (this.waitForRealtimePark(sessionId)) return
    void this.teardownSession(sessionId, current.pendingEndReason).catch((error: unknown) => {
      console.error(`Failed to teardown idle session ${sessionId}:`, error)
    })
  }

  /**
   * A speech-to-speech agent that waits for its caller keeps the slot open until its own deadline,
   * which nothing here extends. Returns `false` when none is kept.
   */
  private waitForRealtimePark(sessionId: string): boolean {
    const remainingMs = this.slots.get(sessionId)?.host.realtimeParkRemainingMs() ?? 0
    if (remainingMs <= 0) return false
    this.teardownTimers.set(
      sessionId,
      setTimeout(() => this.endIdleWait(sessionId), remainingMs),
    )
    this.parkWaits.add(sessionId)
    return true
  }

  /**
   * Ends the wait of an idle slot now instead of when its timer fires. Only an
   * {@link extendIdleGrace} that still runs keeps it.
   */
  private endIdleWait(sessionId: string): void {
    const timer = this.teardownTimers.get(sessionId)
    if (!timer) return
    clearTimeout(timer)
    this.teardownTimers.delete(sessionId)
    this.parkWaits.delete(sessionId)
    const extensionLeftMs = this.idleExtensionRemainingMs(sessionId)
    if (extensionLeftMs > 0) {
      this.armIdleTimer(sessionId, extensionLeftMs)
      return
    }
    this.finishIdleTeardown(sessionId)
  }

  get sessionBudgetSnapshot(): VoiceSessionBudgetSnapshot {
    this.pruneRetiredHosts()
    const snap = this.sessionBudget.snapshot()
    return {
      ...snap,
      quarantined: this.quarantinedPeerCount,
      recycleRequired: this.isRecycleRequired,
    }
  }

  get activeSessionCount(): number {
    return this.slots.size
  }

  get activeConnectionCount(): number {
    let total = 0
    for (const slot of this.slots.values()) {
      total += slot.host.activeClientCount
    }
    return total
  }

  /** Live + retired host quarantines (capacity occupied, not placeable). */
  get quarantinedPeerCount(): number {
    this.pruneRetiredHosts()
    let total = 0
    for (const slot of this.slots.values()) {
      total += slot.host.quarantinedCount
    }
    for (const host of this.retiredHosts.values()) {
      total += host.quarantinedCount
    }
    return total
  }

  /** True when any live or retired host requires recycle / is non-assignable. */
  get isRecycleRequired(): boolean {
    this.pruneRetiredHosts()
    for (const slot of this.slots.values()) {
      if (slot.host.isRecycleRequired) return true
    }
    for (const host of this.retiredHosts.values()) {
      if (host.isRecycleRequired) return true
    }
    return false
  }

  listSessions(): SessionPodSessionInfo[] {
    return [...this.slots.values()].map((slot) => ({
      sessionId: slot.sessionId,
      connections: slot.host.activeClientCount,
    }))
  }

  async ensureSession(sessionId: string): Promise<void> {
    if (this.slots.has(sessionId)) return
    if (this.preparingSessions.has(sessionId)) return

    if (this.isRecycleRequired) {
      const quarantined = this.quarantinedPeerCount
      this.log(
        `[pod] session prepare rejected — recycle required (quarantined=${quarantined}) sessionId=${sessionId}; orchestrator should not assign here`,
      )
      throw new SessionPodRecycleRequiredError(quarantined)
    }

    const maxPrepared = this.options.maxPreparedSessions ?? 0
    this.preparingSessions.add(sessionId)
    try {
      if (maxPrepared > 0 && this.occupiedPrepareSlots() > maxPrepared) {
        this.log(
          `[pod] session prepare rejected — slot capacity full (${this.slots.size}/${maxPrepared}) sessionId=${sessionId}; orchestrator should not assign here`,
        )
        throw new SessionPodCapacityFullError(this.slots.size, maxPrepared)
      }

      await this.prepareSessionSlot(sessionId)
    } finally {
      this.preparingSessions.delete(sessionId)
    }
  }

  private occupiedPrepareSlots(): number {
    return this.slots.size + this.preparingSessions.size
  }

  private resolveClientMixGraph(): ClientMixGraph | undefined {
    if (this.options.clientMixGraph) return this.options.clientMixGraph
    if (this.options.sessionMode !== 'voice+data') return undefined
    if (!this.podClientMixGraph) {
      this.podClientMixGraph = new AudioMixGraph()
    }
    return this.podClientMixGraph
  }

  /** Map orchestrator session ids to WebRTC peer ids across all slots in this pod. */
  resolveParticipantId(clientId: string): string {
    if (clientId.startsWith('client-')) {
      return clientId
    }
    for (const slot of this.slots.values()) {
      if (slot.sessionId !== clientId) continue
      for (const peerId of slot.host.listActiveVoicePeerIds()) {
        return peerId
      }
    }
    return clientId
  }

  private async resolveIceServers(sessionId: string): Promise<IceServerConfig[]> {
    const option = this.options.iceServers
    if (typeof option !== 'function') return option
    try {
      return await option(sessionId)
    } catch (err) {
      throw new SessionPodIceServersResolverError(sessionId, err)
    }
  }

  private async prepareSessionSlot(sessionId: string): Promise<void> {
    const serverPeerId = this.options.serverPeerId ?? VOICE_AGENT_SERVER_PEER_ID
    const signaling = new SignalingClient({
      url: this.options.signalingUrl,
      room: sessionId,
      peerId: serverPeerId,
      peerKey: this.signalingPeerKey,
      ...(this.options.signalingHeaders ? { headers: this.options.signalingHeaders } : {}),
    })
    // Resolve before any await another session could interleave with; keep the result local.
    const iceServers = await this.resolveIceServers(sessionId)
    await signaling.connect()

    const voiceHandler = this.wrapVoiceHandler(sessionId, this.options.voiceHandler)
    const clientMixGraph = this.resolveClientMixGraph()
    const host = new VoiceAgentSessionHost(signaling, iceServers, {
      voiceConfig: this.options.voiceConfig,
      voiceConfigForPeer: this.options.voiceConfigForPeer,
      realtimeConfig: this.options.realtimeConfig,
      realtimeConfigForPeer: this.options.realtimeConfigForPeer,
      realtimeHandler:
        this.options.realtimeHandler?.onRealtimeEvent ||
        this.options.realtimeHandler?.onRealtimeStartFailed ||
        this.options.realtimeHandler?.onRealtimeResumed
          ? {
              ...(this.options.realtimeHandler.onRealtimeEvent
                ? {
                    onRealtimeEvent: (peerId, event, agent) =>
                      this.options.realtimeHandler?.onRealtimeEvent?.(
                        peerId,
                        event,
                        agent,
                        sessionId,
                      ),
                  }
                : {}),
              ...(this.options.realtimeHandler.onRealtimeStartFailed
                ? {
                    onRealtimeStartFailed: (ctx, failure) =>
                      this.options.realtimeHandler?.onRealtimeStartFailed?.(ctx, failure),
                  }
                : {}),
              ...(this.options.realtimeHandler.onRealtimeResumed
                ? {
                    onRealtimeResumed: (peerId, agent) =>
                      this.options.realtimeHandler?.onRealtimeResumed?.(peerId, agent, sessionId),
                  }
                : {}),
            }
          : undefined,
      realtimeParkMs: this.rejoinGraceMs,
      sessionMode: this.options.sessionMode,
      sessionBudget: this.sessionBudget,
      voiceHandler,
      syncChannel: this.options.syncChannel,
      controlChannelProtocol: this.options.controlChannelProtocol,
      clientMixGraph,
      clientMixerWarn: this.options.clientMixerWarn,
      ttsBroadcast: this.options.ttsBroadcast,
      onTtsSourceLost: this.options.onTtsSourceLost
        ? (fields) => this.options.onTtsSourceLost?.(sessionId, fields)
        : undefined,
      defaultMixGroupId: this.options.defaultMixGroupId
        ? sessionMixGroupId(this.options.defaultMixGroupId, sessionId)
        : undefined,
      iceTransportPolicy: this.options.iceTransportPolicy,
      wrapAudioTracks: this.options.wrapAudioTracks,
      resolveVoiceAgentSessionContext: this.options.resolveVoiceAgentSessionContext,
      transportDisconnectGraceMs: this.options.transportDisconnectGraceMs,
      transportReofferAfterMs: this.options.transportReofferAfterMs,
      connectStallTimeoutMs: this.options.connectStallTimeoutMs,
      onConnectStall: this.options.onConnectStall,
      answerTimeoutMs: this.options.answerTimeoutMs,
      connectTimeoutMs: this.options.connectTimeoutMs,
      resolveParticipantId: (clientId) => this.resolveParticipantId(clientId),
      log: this.options.log,
    })

    host.onRealtimeParkEnded = (expired) => {
      // Expired: the whole reconnect window is over, also for a longer idle grace that still runs.
      // Closed by the provider: the caller may still rejoin within the grace, with a new agent.
      if (expired && !this.teardownTimers.has(sessionId) && host.activeClientCount === 0) {
        // The last peer closed a moment ago and its idle grace is not armed yet.
        this.windowsOver.add(sessionId)
        return
      }
      if (expired || this.parkWaits.has(sessionId)) this.endIdleWait(sessionId)
    }

    const slot: SessionSlot = {
      sessionId,
      signaling,
      host,
      reconnectEnabled: true,
      reconnectInFlight: false,
      policyBackoffMs: POLICY_BACKOFF_START_MS,
    }

    if (this.teardownIdle) {
      signaling.on('peer-joined', (peerId) => {
        if (!peerId.startsWith('client-')) return
        this.cancelTeardownTimer(sessionId)
      })
    }

    this.bindAgentSignalingReconnect(slot)
    this.slots.set(sessionId, slot)
    if (this.teardownIdle) {
      this.scheduleIdleTeardown(sessionId, 'never_connected', this.preparedSessionJoinGraceMs)
    }
    await Promise.resolve(
      this.options.onSessionChange?.({
        sessionId,
        action: 'created',
        activeSessions: this.activeSessionCount,
      }),
    )
    this.log(
      `[pod] session ready: ${sessionId} (sessions=${this.activeSessionCount}, connections=${this.activeConnectionCount})`,
    )
  }

  async teardownSession(sessionId: string, endReason?: string): Promise<void> {
    const inFlight = this.teardownFlights.get(sessionId)
    if (inFlight) {
      if (endReason) {
        const slot = this.slots.get(sessionId)
        if (slot && !slot.pendingEndReason) {
          slot.pendingEndReason = endReason
        }
      }
      return inFlight
    }
    // Already torn down (including sticky retired quarantine) — no second destroy event.
    if (!this.slots.has(sessionId)) {
      return
    }

    const flight = this.teardownSessionOnce(sessionId, endReason).finally(() => {
      this.teardownFlights.delete(sessionId)
    })
    this.teardownFlights.set(sessionId, flight)
    return flight
  }

  private async teardownSessionOnce(sessionId: string, endReason?: string): Promise<void> {
    const slot = this.slots.get(sessionId)
    if (!slot) return

    const resolvedReason = endReason ?? slot.pendingEndReason
    slot.pendingEndReason = undefined
    slot.reconnectEnabled = false
    if (slot.reconnectTimer) {
      clearTimeout(slot.reconnectTimer)
      slot.reconnectTimer = undefined
    }
    this.cancelTeardownTimer(sessionId)
    await slot.host.close()
    slot.signaling.disconnect()
    // Keep slot in `slots` while awaiting destroyed so concurrent heartbeat/getters
    // cannot observe capacity freed mid-hook. Pass prospective count (size - 1).
    // Do NOT move host into retiredHosts before the hook — rejection must retain
    // the host solely as a live slot (no double-count with retiredHosts).
    const prospectiveActiveSessions = Math.max(0, this.slots.size - 1)
    try {
      await Promise.resolve(
        this.options.onSessionChange?.({
          sessionId,
          action: 'destroyed',
          activeSessions: prospectiveActiveSessions,
          endReason: resolvedReason,
        }),
      )
    } catch (error: unknown) {
      // Fail-closed: retain slot/capacity so a retry can still find the session.
      this.log(
        `[pod] session destroyed hook failed — retaining slot ${sessionId}: ${
          error instanceof Error ? error.message : String(error)
        }`,
      )
      throw error
    }
    // Persist quarantine only after destroyed succeeds, with slot deletion.
    if (slot.host.isRecycleRequired || slot.host.quarantinedCount > 0) {
      this.retiredHosts.set(sessionId, slot.host)
      this.log(
        `[pod] session ${sessionId} retired with quarantine (quarantined=${slot.host.quarantinedCount}) — recycle required until convergence or process recycle`,
      )
    }
    this.slots.delete(sessionId)
    this.log(
      `[pod] session torn down: ${sessionId} (sessions=${this.activeSessionCount}, connections=${this.activeConnectionCount}, recycleRequired=${this.isRecycleRequired})`,
    )
  }

  /**
   * Schedule idle teardown only after the host has no live, connecting, or closing peers.
   * `onPeerDisconnected` runs mid-close while the peer is still counted as active.
   */
  private maybeScheduleIdleTeardownAfterLastPeer(
    sessionId: string,
    graceMs: number = this.rejoinGraceMs,
  ): void {
    if (!this.teardownIdle) return
    const deadline = Date.now() + 15_000
    const poll = (): void => {
      const slot = this.slots.get(sessionId)
      if (!slot) return
      if (slot.host.activeClientCount > 0) {
        if (Date.now() < deadline) {
          setTimeout(poll, 25)
        }
        return
      }
      const windowOver = this.windowsOver.delete(sessionId)
      this.scheduleIdleTeardown(sessionId, undefined, windowOver ? 0 : graceMs)
    }
    setTimeout(poll, 0)
  }

  private bindAgentSignalingReconnect(slot: SessionSlot): void {
    slot.signaling.on('connected', () => {
      slot.signalingOpenedAt = Date.now()
    })
    slot.signaling.on('disconnected', (code?: number, reason?: string) => {
      const openedAt = slot.signalingOpenedAt
      slot.signalingOpenedAt = undefined
      if (!slot.reconnectEnabled) return
      if (code !== POLICY_CLOSE_CODE) {
        void this.reconnectAgentSignaling(slot)
        return
      }
      if (openedAt !== undefined && Date.now() - openedAt >= POLICY_BACKOFF_STABLE_MS) {
        slot.policyBackoffMs = POLICY_BACKOFF_START_MS
      }
      if (slot.reconnectTimer) return
      const delayMs = slot.policyBackoffMs
      slot.policyBackoffMs = Math.min(delayMs * 2, POLICY_BACKOFF_MAX_MS)
      this.log(
        `[pod] agent signaling closed code=${code} reason=${JSON.stringify(reason ?? '')} — reconnecting session ${slot.sessionId} in ${delayMs}ms`,
      )
      slot.reconnectTimer = setTimeout(() => {
        slot.reconnectTimer = undefined
        void this.reconnectAgentSignaling(slot)
      }, delayMs)
    })
  }

  private async reconnectAgentSignaling(slot: SessionSlot): Promise<void> {
    if (!slot.reconnectEnabled || !this.slots.has(slot.sessionId)) return
    if (slot.reconnectInFlight) return

    slot.reconnectInFlight = true
    try {
      this.log(`[pod] agent signaling disconnected — reconnecting session ${slot.sessionId}`)
      await slot.signaling.connect()
      this.log(`[pod] agent signaling rejoined session ${slot.sessionId}`)
    } catch (error: unknown) {
      console.error(`Failed to reconnect agent signaling for ${slot.sessionId}:`, error)
      if (slot.reconnectEnabled && this.slots.has(slot.sessionId)) {
        setTimeout(() => {
          void this.reconnectAgentSignaling(slot)
        }, 1_000)
      }
    } finally {
      slot.reconnectInFlight = false
    }
  }

  private wrapVoiceHandler(
    sessionId: string,
    handler?: VoiceSessionHandler,
  ): VoiceSessionHandler | undefined {
    if (!handler && !this.teardownIdle) return handler
    return {
      ...handler,
      onPeerTransportReady: (ctx) => {
        if (this.teardownIdle) {
          this.cancelTeardownTimer(sessionId)
        }
        return handler?.onPeerTransportReady?.(ctx)
      },
      onPeerConnected: (ctx) => {
        if (this.teardownIdle) {
          this.cancelTeardownTimer(sessionId)
        }
        return handler?.onPeerConnected?.(ctx)
      },
      onPeerDisconnected: (ctx, reason) => {
        this.idleExtensions.delete(sessionId)
        // A client hangup frees the slot at once (no rejoin grace).
        this.maybeScheduleIdleTeardownAfterLastPeer(sessionId, reason === 'hangup' ? 0 : undefined)
        return handler?.onPeerDisconnected?.(ctx, reason)
      },
      onPeerSignalingLost: (ctx, reason) => {
        this.idleExtensions.delete(sessionId)
        this.maybeScheduleIdleTeardownAfterLastPeer(sessionId, this.neverConnectedRejoinGraceMs)
        return handler?.onPeerSignalingLost?.(ctx, reason)
      },
    }
  }

  /**
   * Answer mode on a prepared session slot: answers a remote SDP offer for `peerId` with no
   * signaling and no data channels (see {@link VoiceAgentSessionHost.acceptOffer}). Prepare the
   * slot first with {@link ensureSession}.
   *
   * @throws {AcceptOfferError} `rejected` when the slot does not exist, plus the host's codes.
   */
  async acceptOffer(
    sessionId: string,
    peerId: string,
    offerSdp: string,
    opts?: AcceptOfferOptions,
  ): Promise<string> {
    const slot = this.slots.get(sessionId)
    if (!slot) throw new AcceptOfferError('rejected', `no session slot ${sessionId}`)
    return slot.host.acceptOffer(peerId, offerSdp, opts)
  }

  /**
   * External offer on a prepared session slot: offers to a remote peer that answers out of band
   * (see {@link VoiceAgentSessionHost.createOfferForExternal}). Prepare the slot first with
   * {@link ensureSession}.
   *
   * @throws {AcceptOfferError} `rejected` when the slot does not exist, plus the host's codes.
   */
  async createOfferForExternal(
    sessionId: string,
    peerId: string,
    opts?: ExternalOfferOptions,
  ): Promise<string> {
    const slot = this.slots.get(sessionId)
    if (!slot) throw new AcceptOfferError('rejected', `no session slot ${sessionId}`)
    return slot.host.createOfferForExternal(peerId, opts)
  }

  /**
   * Applies the remote answer to an external offer; see {@link VoiceAgentSessionHost.applyExternalAnswer}.
   *
   * @throws {AcceptOfferError} `no_session` when the slot does not exist, plus the host's codes.
   */
  async applyExternalAnswer(sessionId: string, peerId: string, answerSdp: string): Promise<void> {
    const slot = this.slots.get(sessionId)
    if (!slot) throw new AcceptOfferError('no_session', `no session slot ${sessionId}`)
    return slot.host.applyExternalAnswer(peerId, answerSdp)
  }

  /** Opens (or keeps closed) an answer-mode peer's outbound media gate; see {@link VoiceAgentSessionHost.setOutboundEnabled}. */
  setOutboundEnabled(sessionId: string, peerId: string, enabled: boolean): boolean {
    const slot = this.slots.get(sessionId)
    if (!slot) return false
    return slot.host.setOutboundEnabled(peerId, enabled)
  }

  /**
   * Ends a peer because the remote side hung up (reason `hangup`). Tears down the room when
   * this was the last peer, like {@link disconnectPeer}.
   */
  async hangup(sessionId: string, peerId: string, endReason?: string): Promise<void> {
    const slot = this.slots.get(sessionId)
    if (!slot) return

    await slot.host.hangup(peerId)
    if (slot.host.activeClientCount === 0) {
      this.scheduleIdleTeardown(sessionId, endReason)
    }
  }

  /**
   * Disconnect one browser peer. Tears down the room when this was the last peer.
   * Awaits host peer cleanup (native close) before checking idle teardown.
   */
  async disconnectPeer(sessionId: string, peerId: string, endReason?: string): Promise<void> {
    const slot = this.slots.get(sessionId)
    if (!slot) return

    await slot.host.disconnectPeer(peerId)
    if (slot.host.activeClientCount === 0) {
      this.scheduleIdleTeardown(sessionId, endReason)
    }
  }

  /**
   * Globally mute a client in the pod mix graph. STT is routed to the owning session host.
   */
  async setGlobalMute(
    clientId: string,
    muted: boolean,
    options?: { sttEnabled?: boolean },
  ): Promise<void> {
    const graph = this.resolveClientMixGraph()
    if (!graph?.setGlobalMute) {
      throw new Error('No voice+data session with mix graph is prepared')
    }
    const peerId = this.resolveParticipantId(clientId)
    const owning = this.findOwningHostForClient(peerId) ?? this.findMixCapableHost()
    if (!owning) {
      throw new Error('No voice+data session with mix graph is prepared')
    }

    if (muted) {
      const mixers = [...this.slots.values()]
        .map((slot) => slot.host.getClientMixer())
        .filter((mixer): mixer is ClientAudioMixer => mixer != null)
      await Promise.all(mixers.map((mixer) => mixer.pauseAllMixPumps()))
      graph.setGlobalMute(peerId, muted)
      graph.pushFrame(peerId, Buffer.alloc(PCM_FULL_FRAME_BYTES))
      try {
        await Promise.all(mixers.map((mixer) => mixer.flushAllListenerOutbounds(peerId)))
      } finally {
        for (const mixer of mixers) {
          mixer.resumeAllMixPumps()
        }
      }
    } else {
      graph.setGlobalMute(peerId, muted)
    }

    await owning.applyGlobalMuteStt(peerId, muted, options)
  }

  /**
   * `ttsBroadcast` only: the peer of `sessionId` whose agent TTS every peer of that session hears
   * (`null` = nobody). Throws for an unknown session, or `TTS_BROADCAST_REQUIRES_OPTION` without
   * `ttsBroadcast`.
   */
  setTtsSource(sessionId: string, clientId: string | null, options?: TtsSourceOptions): number {
    const slot = this.slots.get(sessionId)
    if (!slot) throw new Error(`SessionPod.setTtsSource: unknown session ${sessionId}`)
    return slot.host.setTtsSource(clientId, options)
  }

  /**
   * Realtime (speech-to-speech) mode: the agent of `peerId` in `sessionId`, for
   * `submitToolResult`. `undefined` for an unknown session or peer, or in pipeline mode.
   */
  getRealtimeAgent(sessionId: string, peerId: string): RealtimeVoiceAgent | undefined {
    return this.slots.get(sessionId)?.host.getRealtimeAgent(peerId)
  }

  /**
   * Whether `peerId` of session `roomId` is registered, `connected` and not in the
   * transport-disconnect grace. `false` for an unknown session or peer.
   */
  isPeerTransportUp(roomId: string, peerId: string): boolean {
    return this.slots.get(roomId)?.host.isPeerTransportUp(peerId) ?? false
  }

  /**
   * Whether `peerId` of session `roomId` is registered and its signaling is still joined. `false`
   * for an unknown session or peer. Combine with {@link isPeerTransportUp}: the transport can stay
   * up for some seconds after the page was reloaded.
   */
  isPeerSignalingJoined(roomId: string, peerId: string): boolean {
    return this.slots.get(roomId)?.host.isPeerSignalingJoined(peerId) ?? false
  }

  /** Per-listener mute via the shared pod mix graph. */
  async setListenerMute(listenerId: string, targetId: string, muted: boolean): Promise<void> {
    const mixHost = this.findMixCapableHost()
    if (!mixHost) {
      throw new Error('No voice+data session with mix graph is prepared')
    }
    const listenerPeer = this.resolveParticipantId(listenerId)
    const targetPeer = this.resolveParticipantId(targetId)
    const listenerMixer = this.findOwningHostForClient(listenerPeer)?.getClientMixer()
    if (muted && listenerMixer) {
      await listenerMixer.pauseMixPump(listenerPeer)
    }
    await mixHost.getClientMixer()!.setListenerMute(listenerPeer, targetPeer, muted)
    if (muted && listenerMixer) {
      try {
        await listenerMixer.burstOutboundMix(listenerPeer)
      } finally {
        listenerMixer.resumeMixPump(listenerPeer)
      }
    }
  }

  getClientMixStatus(clientId: string): ClientMixStatus {
    const mixHost = this.findMixCapableHost()
    if (!mixHost) {
      throw new Error('No voice+data session with mix graph is prepared')
    }
    const peerId = this.resolveParticipantId(clientId)
    const snapshot = mixHost.getClientMixStatus(peerId)
    const owning = this.findOwningHostForClient(peerId)
    if (owning) {
      return { ...snapshot, sttEnabled: owning.getClientMixStatus(clientId).sttEnabled }
    }
    return snapshot
  }

  listClientMixStatuses(): ClientMixStatus[] {
    const mixHost = this.findMixCapableHost()
    if (!mixHost) {
      throw new Error('No voice+data session with mix graph is prepared')
    }
    return mixHost.listClientMixStatuses().map((status) => {
      const owning = this.findOwningHostForClient(this.resolveParticipantId(status.clientId))
      if (owning) {
        return { ...status, sttEnabled: owning.getClientMixStatus(status.clientId).sttEnabled }
      }
      return status
    })
  }

  /** Sum of `mix_listener_mono_decoder` warnings; each host owns its own mixer, so nothing is counted twice. */
  getMonoDecoderListenerWarnings(): number {
    let total = 0
    for (const slot of this.slots.values()) total += slot.host.getMonoDecoderListenerWarnings()
    return total
  }

  private findMixCapableHost(): VoiceAgentSessionHost | undefined {
    for (const slot of this.slots.values()) {
      if (this.options.sessionMode === 'voice+data') {
        return slot.host
      }
    }
    return undefined
  }

  private findOwningHostForClient(clientId: string): VoiceAgentSessionHost | undefined {
    for (const slot of this.slots.values()) {
      if (slot.host.isVoiceClientActive(clientId)) {
        return slot.host
      }
    }
    return undefined
  }

  async close(): Promise<SessionPodCloseOutcome> {
    const failures: unknown[] = []
    const sessionIds = [...this.slots.keys()]
    await Promise.all(
      sessionIds.map(async (sessionId) => {
        try {
          await this.teardownSession(sessionId)
        } catch (error: unknown) {
          failures.push(error)
          console.error(`Failed to teardown session ${sessionId} during pod close:`, error)
        }
      }),
    )
    try {
      await this.signalingServer.close()
    } catch (error: unknown) {
      failures.push(error)
    }
    const outcome: SessionPodCloseOutcome = {
      recycleRequired: this.isRecycleRequired,
      quarantined: this.quarantinedPeerCount,
      failures,
    }
    if (outcome.recycleRequired) {
      this.log(
        `[pod] close complete with recycle required (quarantined=${outcome.quarantined}, failures=${failures.length})`,
      )
    }
    return outcome
  }
}
