/**
 * Node-side VoiceAgent host for browser clients in one signaling room.
 *
 * Per client we negotiate:
 * - **Outbound** agent TTS track → browser `<audio>`
 * - **Inbound** browser mic → VAD + STT
 * - **`voice-control` DataChannel** → speech events down, `{ type: 'speak' }` up
 *
 * Each joining `client-*` peer gets its own `RTCPeerConnection` and `VoiceAgent`.
 * Disconnect or PC failure stops the agent and closes the connection.
 */

import {
  LocalAudioTrack,
  RTCIceCandidate,
  RTCPeerConnection,
  RTCSessionDescription,
  RemoteAudioTrack,
  opusStereoPreference,
  type RTCDataChannel,
  type RTCIceCandidateInit,
  type RTCSessionDescriptionInit,
} from '@node-webrtc-rust/sdk'
import {
  VoiceAgent,
  RealtimeVoiceAgent,
  VOICE_CONTROL_CHANNEL_LABEL,
  VOICE_SYNC_CHANNEL_LABEL,
  agentSpeakToControlMessage,
  SPEECH_EVENT_TYPE,
  speechEventToControlMessage,
  wireVoiceAgentToDataChannel,
  type RealtimeEvent,
  type RealtimeVoiceAgentConfig,
  type SpeechEvent,
  type VoiceAgentConfig,
  type VoiceSessionContext as VoiceAgentStartContext,
} from '@node-webrtc-rust/sdk/voice'
import type { ParticipantKind, PeerJoinedInfo, SignalingClient } from '@node-webrtc-rust/signaling'

import { createOfferGatherWithIceCredentials } from './offer-ice-gather.js'
import { resolveIceTransportPolicy, type IceTransportPolicy } from './ice-transport-policy.js'
import { createKickFrame, PCM_KICK_DURATION_MS } from './pcm.js'
import {
  ClientAudioMixer,
  normalizeTtsAudience,
  type ClientMixerWarn,
  type ClientMixGraph,
  type ClientMixStatus,
  type MixPumpOutboundTrack,
  type TtsAudience,
  type TtsSourceOptions,
} from './client-audio-mixer.js'
import { AudioClipController, type PlayAudioRequest } from './audio-clip-controller.js'
import type { ClipPlayerStatus } from '@node-webrtc-rust/sdk/player'
import type { AudioMixGraph, ClientPose, MixPlacement } from '@node-webrtc-rust/sdk/mix'
import { assertAudioPositionExclusive, type AudioPosition } from './audio-position.js'
import {
  getProcessVoiceSessionBudget,
  type VoiceSessionBudget,
  type VoiceSessionBudgetSnapshot,
  type VoiceSessionLease,
} from './voice-session-budget.js'
import { flushVoiceControlChannel } from './control-channel-flush.js'
import { readInboundAudioStats, type InboundAudioStats } from './inbound-audio-stats.js'
import {
  ICE_PAIR_STATS_TIMEOUT_MS,
  formatIcePairLine,
  readSelectedIcePair,
} from './ice-pair-stats.js'

import type {
  VoiceSessionContext,
  VoiceSessionHandler,
  DataChannelKind,
  PeerDisconnectReason,
} from './voice-session-handler.js'
import { describeError, guard, guardCall, GUARD_PEER_ID_MAX, truncate } from './guard-call.js'
import { redactSecrets } from './redact-secrets.js'

/**
 * How long a peer whose ICE transport is disconnected/failed is kept (agent, data channels,
 * reconnect token) before it is closed. A client ICE restart or same-session rejoin inside this
 * window resumes the conversation. 2026-10-07: 5 s ended every session on a short media blackout.
 * Total network-outage budget is about 15 s: this grace (10 s) plus the pod rejoin grace (5 s).
 * Intentional closes (`client_hangup`, remote close of the control data channel, connection
 * `closed`) release the slot at once.
 */
export const DEFAULT_PEER_TRANSPORT_DISCONNECT_GRACE_MS = 10_000

/**
 * Default for {@link VoiceAgentSessionHostOptions.transportReofferAfterMs}: after this long with
 * the transport down while the client is still joined on signaling, the host replaces the peer by
 * sending a new offer. `0` disables. A one-way network loss can leave the client's own ICE
 * unaware for ~30 s, far longer than the transport grace plus the pod rejoin grace.
 */
export const DEFAULT_TRANSPORT_REOFFER_AFTER_MS = 3_000

/**
 * Default for {@link VoiceAgentSessionHostOptions.connectStallTimeoutMs}: how long a peer whose ICE
 * transport connected may stay below connectionState `connected` (DTLS handshake still running).
 * The vendored DTLS has no handshake timeout, so without this bound the peer never goes `failed`.
 */
export const CONNECT_STALL_TIMEOUT_MS = 10_000

/**
 * Default for {@link VoiceAgentSessionHostOptions.answerTimeoutMs}: how long a peer may take to
 * answer an offer (first offer, re-offer and replacement offer alike) before the host closes it.
 * The bundled clients acquire the microphone before they join signaling, so no permission prompt
 * sits between offer and answer; the slow part is a client that gathers every ICE candidate
 * (TURN, cold DNS) before it answers.
 */
export const DEFAULT_ANSWER_TIMEOUT_MS = 30_000

/**
 * Default for {@link VoiceAgentSessionHostOptions.connectTimeoutMs}: how long a peer may take from
 * its answer being applied until connectionState `connected` (ICE checks over TURN and the DTLS
 * handshake) before the host closes it.
 */
export const DEFAULT_CONNECT_TIMEOUT_MS = 30_000

/** Phase a {@link VoiceAgentSessionHostOptions.answerTimeoutMs} / `connectTimeoutMs` bound expired in. */
export type ConnectPhaseTimeout = 'answer-timeout' | 'connect-timeout'

/** Fields passed to {@link VoiceAgentSessionHostOptions.onTtsSourceLost}. */
export interface TtsSourceLostFields {
  /** The speaker peer that left. */
  peerId: string
  /** Frames of its in-flight reply discarded from every listener queue. */
  discardedFrames: number
}

/**
 * Default for {@link VoiceAgentSessionHostOptions.realtimeParkMs}: how long a speech-to-speech
 * session outlives its lost peer connection. Same length as the pod's default rejoin grace.
 */
export const DEFAULT_REALTIME_PARK_MS = 5_000

/**
 * How long after the end of its kept speech-to-speech session's window a server re-offer may still
 * be answered; see {@link VoiceAgentSessionHostOptions.realtimeParkMs}. Two parts of 4 s each:
 * - `@voicethere/client` gives up 15 s after it noticed the loss, but lets an attempt that is in
 *   flight then run 4 s longer (its `RECONNECT_INFLIGHT_GRACE_MS`).
 * - The client can notice the loss a few seconds later than the host (ICE detection differs).
 *
 * A client that notices the loss much later (for example a device that slept) is ended by this
 * limit, although its answer would otherwise be accepted until `answerTimeoutMs`.
 */
export const REOFFER_LATE_ANSWER_MS = 8_000

/** Fields passed to {@link VoiceAgentSessionHostOptions.onConnectStall}. */
export interface ConnectStallFields {
  peerId: string
  iceState: string
  connectionState: string
  afterMs: number
}

/** Control data-channel message type (`{ "type": "client_hangup" }`) a client sends to end its session at once. */
export const CLIENT_HANGUP_MESSAGE_TYPE = 'client_hangup'
/** Bound native peer cleanup so session budget release cannot hang forever. */
export const PEER_NATIVE_CLOSE_TIMEOUT_MS = 5_000
/**
 * How long a teardown waits for an in-flight `VoiceAgent.start` to settle before it stops the
 * agent. A stop that arrives while start is still running fails with "voice agent not running",
 * which used to quarantine the lease. Its own bound, separate from
 * {@link PEER_NATIVE_CLOSE_TIMEOUT_MS} (the stop itself), because a start loads the STT/TTS
 * models and a stop does not.
 *
 * Measured 2026-12-08, Apple M4 Pro (14 cores, 48 GB), `VoiceAgent.start` with local Sherpa
 * STT + Piper TTS (`start:roundtrip-barge-in`, listener agent): 1169 ms idle, 872 ms with host
 * load1 about 60 at the start (other sessions' jobs). Worst observed 1169 ms. The bound is
 * max(30 s, 3 x worst) = 30 s, rounded up to 5 s. The runner logs no start duration.
 */
export const AGENT_START_SETTLE_TIMEOUT_MS = 30_000
/** Bound on the native data channel create finishing before the offer is built. */
const DATA_CHANNEL_CREATE_TIMEOUT_MS = 5_000

type AwaitablePeerConnection = RTCPeerConnection & {
  closeAsync?: () => Promise<void>
}

/** Per-component teardown status for capacity-safe close. */
export type TeardownComponentStatus = 'ok' | 'timed_out' | 'failed' | 'absent'

/**
 * Combined outcome of peer close + agent stop (capacity-safe teardown).
 * - `closed` — capacity released (clean teardown, or soft-release with `incomplete: true`)
 * - `timed_out` / `failed` — hard quarantine (lease held, recycle required)
 * - `absent` — no session
 */
export type PeerCloseOutcome =
  | { status: 'closed'; pc: 'ok' | 'absent'; agent: 'ok' | 'absent' }
  | {
      status: 'closed'
      /** Capacity released without quarantine; PC/agent teardown did not fully confirm. */
      incomplete: true
      pc: TeardownComponentStatus
      agent: TeardownComponentStatus
      error?: unknown
    }
  | {
      status: 'timed_out'
      pc: TeardownComponentStatus
      agent: TeardownComponentStatus
    }
  | {
      status: 'failed'
      pc: TeardownComponentStatus
      agent: TeardownComponentStatus
      error?: unknown
    }
  | { status: 'absent' }

type NativeCloseRaceResult = {
  status: 'ok' | 'timed_out' | 'failed'
  error?: unknown
  /**
   * When status is `timed_out`, settles later with the eventual native result so
   * quarantine can clear exactly once if both PC and agent are confirmed safe.
   */
  pending?: Promise<'ok' | 'failed'>
}

/** Max time teardown waits for the pre-close inbound audio stats snapshot. */
const PRE_CLOSE_INBOUND_STATS_TIMEOUT_MS = 500

type AgentStopRaceResult = {
  status: 'ok' | 'timed_out' | 'failed' | 'absent'
  error?: unknown
  pending?: Promise<'ok' | 'failed'>
}

async function awaitPeerConnectionClosed(
  pc: AwaitablePeerConnection,
  timeoutMs: number,
): Promise<NativeCloseRaceResult> {
  if (typeof pc.closeAsync === 'function') {
    let timedOut = false
    let timer: ReturnType<typeof setTimeout> | undefined
    let settlePending!: (value: 'ok' | 'failed') => void
    const pending = new Promise<'ok' | 'failed'>((resolve) => {
      settlePending = resolve
    })
    let error: unknown
    const closeWork = (async () => {
      try {
        await pc.closeAsync!()
        settlePending('ok')
      } catch (err: unknown) {
        error = err
        settlePending('failed')
      }
    })()
    try {
      await Promise.race([
        closeWork,
        new Promise<void>((resolve) => {
          timer = setTimeout(() => {
            timedOut = true
            resolve()
          }, timeoutMs)
        }),
      ])
    } finally {
      if (timer) clearTimeout(timer)
    }
    if (timedOut) return { status: 'timed_out', pending }
    if (error !== undefined) return { status: 'failed', error }
    return { status: 'ok' }
  }
  try {
    pc.close()
  } catch (error: unknown) {
    return { status: 'failed', error }
  }
  return { status: 'ok' }
}

async function awaitAgentStopped(
  agent: { stop: () => Promise<void> } | undefined,
  timeoutMs: number,
  /** Settles when an in-flight `VoiceAgent.start` ends; never rejects. */
  startSettled?: Promise<'ok' | 'failed'>,
  startTimeoutMs: number = AGENT_START_SETTLE_TIMEOUT_MS,
): Promise<AgentStopRaceResult> {
  if (!agent) {
    return { status: 'absent' }
  }
  if (startSettled) {
    // `stop` on an agent whose start is still running fails with NotRunning, so wait for start.
    let startTimer: ReturnType<typeof setTimeout> | undefined
    const outcome = await Promise.race([
      startSettled,
      new Promise<'timed_out'>((resolve) => {
        startTimer = setTimeout(() => resolve('timed_out'), startTimeoutMs)
      }),
    ])
    if (startTimer) clearTimeout(startTimer)
    if (outcome === 'timed_out') {
      // Start hangs: report it as a timed-out stop (quarantine). If start ever settles, the late
      // observer stops the agent and can release the lease.
      const pending = startSettled.then(async (late): Promise<'ok' | 'failed'> => {
        if (late === 'failed') return 'ok'
        try {
          await agent.stop()
          return 'ok'
        } catch {
          return 'failed'
        }
      })
      return { status: 'timed_out', pending }
    }
    // Start failed: the agent never ran, so there is nothing to stop and the release is clean.
    if (outcome === 'failed') return { status: 'ok' }
  }
  let timedOut = false
  let timer: ReturnType<typeof setTimeout> | undefined
  let settlePending!: (value: 'ok' | 'failed') => void
  const pending = new Promise<'ok' | 'failed'>((resolve) => {
    settlePending = resolve
  })
  let error: unknown
  const stopWork = (async () => {
    try {
      await agent.stop()
      settlePending('ok')
    } catch (err: unknown) {
      error = err
      settlePending('failed')
    }
  })()
  try {
    await Promise.race([
      stopWork,
      new Promise<void>((resolve) => {
        timer = setTimeout(() => {
          timedOut = true
          resolve()
        }, timeoutMs)
      }),
    ])
  } finally {
    if (timer) clearTimeout(timer)
  }
  if (timedOut) return { status: 'timed_out', pending }
  if (error !== undefined) return { status: 'failed', error }
  return { status: 'ok' }
}

/**
 * Waits for outgoing data channels to exist natively. `createDataChannel` is fire-and-forget;
 * an offer built before the native create ran has no `m=application` section and the control
 * channel never opens. Rejects on a native error or after `timeoutMs`.
 */
export async function awaitDataChannelsReady(
  channels: Array<{ nativeReady: Promise<void> } | undefined>,
  timeoutMs: number,
): Promise<void> {
  let timer: ReturnType<typeof setTimeout> | undefined
  try {
    await Promise.race([
      Promise.all(channels.map((channel) => channel?.nativeReady)),
      new Promise<never>((_, reject) => {
        timer = setTimeout(
          () => reject(new Error(`data channel create timed out after ${timeoutMs}ms`)),
          timeoutMs,
        )
      }),
    ])
  } finally {
    if (timer) clearTimeout(timer)
  }
}

function isClientHangupMessage(data: unknown): boolean {
  if (typeof data !== 'string' || !data.includes(CLIENT_HANGUP_MESSAGE_TYPE)) return false
  try {
    const parsed = JSON.parse(data) as { type?: unknown }
    return parsed.type === CLIENT_HANGUP_MESSAGE_TYPE
  } catch {
    return false
  }
}

function componentOk(status: TeardownComponentStatus): boolean {
  return status === 'ok' || status === 'absent'
}

export const MIX_REQUIRES_VOICE_PLUS_DATA =
  "Mix APIs require sessionMode 'voice+data' (voice tracks and a sync data channel)"

export const MIX_GROUPS_REQUIRE_VOICE = 'Mix groups require voice or voice+data (not data-only)'

export const REALTIME_AND_VOICE_CONFIG_EXCLUSIVE =
  'Set either voiceConfig (pipeline) or realtimeConfig / realtimeConfigForPeer (speech-to-speech), not both: voiceConfig cannot be combined with realtimeConfig or realtimeConfigForPeer'
export const VOICE_OR_REALTIME_CONFIG_REQUIRED =
  'voiceConfig (pipeline) or realtimeConfig/realtimeConfigForPeer (speech-to-speech) is required'
export const REALTIME_TTS_BROADCAST_UNSUPPORTED =
  'ttsBroadcast is not supported with realtimeConfig (speech-to-speech)'

export const TTS_BROADCAST_REQUIRES_OPTION = 'setTtsSource requires the ttsBroadcast host option'

export const TTS_POSE_REQUIRES_VOICE = 'TTS pose APIs require voice or voice+data (not data-only)'

export const AUDIO_PLAY_REQUIRES_VOICE = 'playAudio requires voice or voice+data (not data-only)'

export type { AudioPlaySource } from './clip-playback.js'
export type { PlayAudioRequest } from './audio-clip-controller.js'
export type { AudioPosition } from './audio-position.js'
export type { ClipPlayerStatus } from '@node-webrtc-rust/sdk/player'

export type { ClientMixStatus } from './client-audio-mixer.js'

export interface CreateMixGroupOptions {
  id: string
  clientIds: string[]
}

export interface SetSttEnabledOptions {
  enabled: boolean
  clientId?: string
}

export const VOICE_AGENT_SERVER_PEER_ID = 'voice-agent-server'

/** @deprecated Use {@link VOICE_AGENT_SERVER_PEER_ID}. */
export const SERVER_PEER_ID = VOICE_AGENT_SERVER_PEER_ID

interface IceServerConfig {
  urls: string | string[]
  username?: string
  credential?: string
}

/**
 * A running realtime agent without a peer connection. It belongs either to one
 * {@link ClientSession} or to the host's park, never to both.
 */
interface ParkedRealtimeAgent {
  agent: RealtimeVoiceAgent
  /** The session's `realtimeSecrets`; they go wherever the agent goes. */
  secrets: string[]
  /** Unset until the old peer's teardown has finished; the park time starts there. */
  deadline?: number
  /** Loss of the transport + disconnect grace + park time: a server re-offer never ends it earlier. */
  windowEnd?: number
  timer?: ReturnType<typeof setTimeout>
  onClosed: () => void
}

interface ClientSession {
  pc: RTCPeerConnection
  /** Absent in answer mode ({@link VoiceAgentSessionHost.acceptOffer}): no data channels. */
  controlChannel?: RTCDataChannel
  /** Answer mode: the remote offered; no signaling, no data channels, never re-offered. */
  answerMode?: boolean
  /**
   * Answer mode only: outbound media gate, closed until {@link VoiceAgentSessionHost.setOutboundEnabled}.
   * While closed the single outbound writer (agent / mix pump) is not started, so no RTP is sent
   * and nothing is produced or queued; the agent's turn start (greeting) waits for the gate.
   */
  outboundGateClosed?: boolean
  /**
   * Answer-mode shape, but we offered ({@link VoiceAgentSessionHost.createOfferForExternal}): the
   * transport-ready notification also waits for the outbound gate.
   */
  externalOffer?: boolean
  /** Overrides the host's `answerTimeoutMs` for this session's offer (external offer only). */
  answerTimeoutMsOverride?: number
  /** Answer mode: `speak` calls dropped while the outbound gate was closed. */
  ttsDroppedBeforeGate?: number
  /**
   * Answer mode: reads caller audio while the outbound gate is closed and discards it, so the
   * agent's STT never gets a burst of pre-gate audio when it attaches. Stopped at gate open.
   */
  inboundDiscard?: { stop: () => Promise<number> }
  syncChannel?: RTCDataChannel
  agent?: VoiceAgent
  /**
   * Realtime (speech-to-speech) mode only: this peer's agent. Set instead of `agent`, so every
   * pipeline-only feature that checks `agent` is a no-op for this peer.
   */
  realtimeAgent?: RealtimeVoiceAgent
  /** Realtime only: secrets to remove from error text. Never logged. */
  realtimeSecrets?: string[]
  /**
   * Set while {@link realtimeAgent} was adopted from the park and is not resumed yet: the wall-clock
   * ms at which its park ends. A connect that fails before the resume parks the agent again only
   * until then.
   */
  adoptedParkDeadline?: number
  /** False when `vad.bargeIn.flushTts` is false: barge_in does not stop the agent reply. */
  bargeFlushesTts: boolean
  /**
   * `ttsBroadcast` source only: flushes the host started because a listener barged in. A
   * `barge_in` this agent emits for such a flush is not forwarded (the listener's is the one
   * interrupt event). Reset when this agent starts speaking again (a real barge needs speech).
   */
  hostFlushesPending?: number
  /**
   * `ttsBroadcast` source only: a listener already barged in on the current reply. Further
   * listener barges on the same reply are neither forwarded nor flushed again. Reset at the
   * speaker's next `agent_speaking_start`.
   */
  sharedBargeTaken?: boolean
  /** Shared-reply flag calls to this agent, chained so they apply in issue order. */
  sharedReplyChain?: Promise<void>
  agentOut?: LocalAudioTrack
  /** Voice+Data: TTS sidecar — not on PC; VoiceAgent attaches here. */
  agentTtsOut?: LocalAudioTrack
  inboundTrack?: RemoteAudioTrack
  /** Opaque budget lease for this session (not peerId-keyed). */
  budgetLease: VoiceSessionLease
  /** True only after `VoiceAgent.attach()` + `VoiceAgent.start()` completed successfully. */
  agentStarted: boolean
  /** Guards concurrent `startAgentSession` attempts; cleared on failure so a retry can proceed. */
  agentStartInProgress: boolean
  /** Settles (never rejects) when the in-flight `VoiceAgent.start` ends; teardown waits on it. */
  agentStartSettled?: Promise<'ok' | 'failed'>
  peerTransportReadyNotified: boolean
  peerConnectedNotified: boolean
  peerSignalingJoined: boolean
  unwireControl?: () => void
  unwireSync?: () => void
  unwireSpeechForward?: () => void
  remoteDescriptionSet: boolean
  offerSent: boolean
  pendingAnswer: RTCSessionDescriptionInit | null
  pendingIce: RTCIceCandidateInit[]
  /** Remote ICE candidates this peer connection refused (see `onRemoteIceRejected`). */
  iceRejectCount?: number
  /** Set once an application handler error was logged for this peer. */
  handlerErrorLogged?: boolean
  /** Cleared in {@link VoiceAgentSessionHost.closeClient}. */
  micTrackTimer?: ReturnType<typeof setTimeout>
  transportDisconnectTimer?: ReturnType<typeof setTimeout>
  /** Set on peer-left; the host does not re-offer to a client that left signaling. */
  signalingLeft?: boolean
  /**
   * The peer's signaling `participantKind` from its latest `peer-joined` (absent from older
   * servers). A `phone` peer is never re-offered after a transport loss.
   */
  participantKind?: ParticipantKind
  /** Armed with the disconnect timer; see `transportReofferAfterMs`. */
  transportReofferTimer?: ReturnType<typeof setTimeout>
  /** Wall-clock ms when the transport last went down; cleared on restore or close. */
  transportDownSince?: number
  /** Armed when ICE connects while connectionState is not `connected`; see `connectStallTimeoutMs`. */
  connectStallTimer?: ReturnType<typeof setTimeout>
  /** Set when the client sent {@link CLIENT_HANGUP_MESSAGE_TYPE} on the control channel. */
  clientHangup?: boolean
  /** True while an ICE candidate-pair stats read is in flight; further reads are dropped. */
  icePairReadPending?: boolean
  /** Set at the start of {@link VoiceAgentSessionHost.closeClientTeardown}; marks a host-initiated close. */
  closingLocally?: boolean
  /** Set when the transport grace expired and the host closed the peer. */
  transportExpired?: boolean
  /** True for a replacement session offered after transport loss (widens the connect bounds). */
  reoffer?: boolean
  /** Armed when the offer is sent; cleared when the answer is applied. See `answerTimeoutMs`. */
  answerTimer?: ReturnType<typeof setTimeout>
  /** Set as soon as the peer's answer arrives, before it is applied. */
  answerReceived?: boolean
  /** Re-offer with an adopted agent only: ends it when no answer arrives. See {@link REOFFER_LATE_ANSWER_MS}. */
  reofferAnswerTimer?: ReturnType<typeof setTimeout>
  /** Armed when the answer is applied; cleared on connectionState `connected`. See `connectTimeoutMs`. */
  connectTimer?: ReturnType<typeof setTimeout>
  /** Set when the answer or connect bound expired and the host closed the peer. */
  connectPhaseExpired?: ConnectPhaseTimeout
  resolveMicTrack?: (track: RemoteAudioTrack) => void
  rejectMicTrack?: (error: Error) => void
  /** Held until PC connected + control DC open; consumed by {@link maybeStartAgentWhenTransportReady}. */
  inboundPromise?: Promise<RemoteAudioTrack>
}

/** Bound on waiting for the pre-gate inbound discard reader's in-flight read at gate open. */
const INBOUND_DISCARD_STOP_WAIT_MS = 200

/** Default bound on full ICE gathering for {@link VoiceAgentSessionHost.acceptOffer}. */
export const ACCEPT_OFFER_GATHER_TIMEOUT_MS = 5_000

/** Options for {@link VoiceAgentSessionHost.acceptOffer}. */
export interface AcceptOfferOptions {
  /**
   * DTLS role of the answer (`a=setup`): `auto` (default; `passive` to an ICE-lite offer, else
   * `active`), `client` (`active`) or `server` (`passive`).
   */
  dtlsRole?: 'auto' | 'client' | 'server'
  /** Bound on full ICE gathering before the answer is returned. Default {@link ACCEPT_OFFER_GATHER_TIMEOUT_MS}. */
  gatherTimeoutMs?: number
}

/** Default bound on waiting for the answer to an external offer. */
export const EXTERNAL_OFFER_ANSWER_TIMEOUT_MS = 90_000

/** Options for {@link VoiceAgentSessionHost.createOfferForExternal}. */
export interface ExternalOfferOptions {
  /** Bound on full ICE gathering before the offer is returned. Default {@link ACCEPT_OFFER_GATHER_TIMEOUT_MS}. */
  gatherTimeoutMs?: number
  /** Bound on waiting for the answer. Default {@link EXTERNAL_OFFER_ANSWER_TIMEOUT_MS}. */
  answerTimeoutMs?: number
}

interface ExternalOfferInput {
  gatherTimeoutMs?: number
  answerTimeoutMs: number
}

interface AnswerModeInput {
  offerSdp: string
  dtlsRole?: AcceptOfferOptions['dtlsRole']
  gatherTimeoutMs?: number
}

/** Why {@link VoiceAgentSessionHost.acceptOffer} did not produce an answer. */
export type AcceptOfferErrorCode =
  | 'host_closing'
  | 'peer_exists'
  | 'data_only'
  | 'rejected'
  | 'gather_timeout'
  | 'no_session'
  | 'not_offering'
  | 'already_applied'

/** Thrown by {@link VoiceAgentSessionHost.acceptOffer}; nothing is left open when it throws. */
export class AcceptOfferError extends Error {
  constructor(
    readonly code: AcceptOfferErrorCode,
    message: string,
  ) {
    super(message)
    this.name = 'AcceptOfferError'
  }
}

/** Input to {@link VoiceAgentSessionHostOptions.voiceConfigForPeer}. */
export interface VoiceConfigForPeerContext {
  sessionId: string
  peerId: string
}

/** Input to {@link VoiceAgentSessionHostOptions.realtimeConfigForPeer}. */
export type RealtimeConfigForPeerContext = VoiceConfigForPeerContext

/** Receives realtime (speech-to-speech) events; see {@link VoiceAgentSessionHostOptions.realtimeHandler}. */
export interface RealtimeSessionHandler {
  /**
   * Called for every event of a peer's {@link RealtimeVoiceAgent}, in order. `agent` is the
   * peer's agent: answer a `tool_call` that has no configured `handler` with
   * `agent.submitToolResult(callId, output)`. A throw is caught and logged; it never stops the
   * event stream.
   */
  onRealtimeEvent?(peerId: string, event: RealtimeEvent, agent: RealtimeVoiceAgent): void
  /**
   * Called at most once per connect when the speech-to-speech agent could not be started
   * (usually because the vendor session could not be created or opened), or when a kept agent
   * could not continue on the peer's new connection (the host stops that agent). Not called when no mic
   * track arrived: the vendor start was never tried and the host closes that peer itself.
   * `ctx` can still reach the client (`ctx.sendToClient`, `ctx.flushToClient`); `ctx.roomId` is
   * the session id. `message` is the error text with the API key and key-like values removed
   * and cut to 500 characters. The host does not close the peer: the handler decides. Not called
   * when the peer left or was replaced while the start ran. A throw or a rejected promise is
   * caught and logged.
   */
  onRealtimeStartFailed?(ctx: VoiceSessionContext, failure: { message: string }): void
  /**
   * The peer reconnected and its running session continues on the new peer connection: same
   * `agent`, same conversation, and no second `session_started` event. Not called for a new
   * session. A throw is caught and logged.
   */
  onRealtimeResumed?(peerId: string, agent: RealtimeVoiceAgent): void
}

export interface VoiceAgentSessionHostOptions {
  /**
   * Pipeline (STT, LLM, TTS) config. Required unless {@link realtimeConfig} or
   * {@link realtimeConfigForPeer} selects realtime mode; setting both is a constructor error.
   */
  voiceConfig?: VoiceAgentConfig
  /**
   * Realtime (speech-to-speech) mode: every peer gets a {@link RealtimeVoiceAgent} instead of a
   * `VoiceAgent`. Audio runs natively in both directions (the same outbound track, native
   * inbound reader and mix graph the pipeline uses); events go to {@link realtimeHandler}.
   * A tool with a `handler` is run by the SDK; for other tools the host app calls
   * `submitToolResult` on the agent (see {@link VoiceAgentSessionHost.getRealtimeAgent}).
   *
   * Pipeline-only features are a no-op in realtime mode, because no peer has a `VoiceAgent`:
   * `voiceHandler.onSpeechEvent` and `ctx.agent`/`ctx.speak`, `setSttEnabled`,
   * TTS calls, `playAudio` and TTS pose. `ttsBroadcast` together with realtime mode is a
   * constructor error. Not supported with `sessionMode: 'data-only'` (there is no audio).
   */
  realtimeConfig?: RealtimeVoiceAgentConfig
  /**
   * Per-peer {@link RealtimeVoiceAgentConfig}; may be async. Called once per agent, right before
   * it is constructed. Not called when a reconnecting peer continues its running session (see
   * {@link realtimeParkMs}). Return `undefined` to use
   * {@link realtimeConfig}. If it throws, the host logs a metadata-only warning and uses
   * {@link realtimeConfig}; when that is not set the peer's connect fails with the error.
   */
  realtimeConfigForPeer?: (
    ctx: RealtimeConfigForPeerContext,
  ) => RealtimeVoiceAgentConfig | undefined | Promise<RealtimeVoiceAgentConfig | undefined>
  /** Receives realtime events. Only used in realtime mode. */
  realtimeHandler?: RealtimeSessionHandler
  /**
   * Realtime mode: how long a running speech-to-speech session is kept after its peer connection
   * was lost and closed, so the same peer continues the conversation when it reconnects. A new
   * join continues it only with `peerKeyVerified` (a `SignalingServer` with `protectPeerIds` and a
   * client that sends its `peerKey` again); any other join gets a new session. The time
   * starts when the old peer is torn down. After a server re-offer the session is kept until at
   * least {@link transportDisconnectGraceMs} + `realtimeParkMs` after the loss, and ends
   * 8 s after that when nobody answered. A hangup,
   * {@link VoiceAgentSessionHost.disconnectPeer} and host close stop the session at once. Default {@link DEFAULT_REALTIME_PARK_MS}; `0`
   * disables. {@link SessionPod} sets it to its `rejoinGraceMs`.
   */
  realtimeParkMs?: number
  /**
   * Per-peer {@link VoiceAgentConfig}. Called synchronously, once per agent, right before the
   * agent is constructed (also for a same-peer reconnect), so the peer's pipeline (for example
   * its STT/TTS language) is fixed before the agent starts and its STT stream opens. Return
   * `undefined` to use {@link VoiceAgentSessionHostOptions.voiceConfig}. If it throws, the host
   * logs a metadata-only warning (no error text) and uses the project config; the peer still
   * connects. Keep it synchronous and cheap: look the config up in a store filled before the
   * peer connects, never await a network call here.
   */
  voiceConfigForPeer?: (ctx: VoiceConfigForPeerContext) => VoiceAgentConfig | undefined
  /** `data-only` skips audio tracks and VoiceAgent (DataChannels only). */
  sessionMode?: 'voice' | 'voice+data' | 'data-only'
  /**
   * Sub-protocol of the control data channel the host creates for each client. The client sees
   * it as `RTCDataChannel.protocol` as soon as the channel arrives, before any message, so it
   * can be used to announce a capability. Default: none (the client sees an empty string).
   * Answer mode creates no control channel, so it has no effect there.
   */
  controlChannelProtocol?: string
  /** Peer id prefix for clients that receive an agent (default `client-`). */
  clientPeerIdPrefix?: string
  /** Log connection lifecycle when provided. */
  log?: (message: string) => void
  /**
   * Your app logic: react to STT/VAD events and send TTS replies.
   * See `examples/voice-agent-local-sherpa-multi-client/src/voice-handler.ts`.
   */
  voiceHandler?: VoiceSessionHandler
  /**
   * Decides which speech events are forwarded to the client's voice-control data channel.
   * Return `false` to keep an event off the wire (for example a host that sends its own
   * enriched copy of `stt_hold_started`). Default: forward every event.
   * Only the wire is filtered; {@link VoiceSessionHandler.onSpeechEvent} still sees every event.
   */
  speechEventFilter?: (event: SpeechEvent) => boolean
  /**
   * Optional second outbound data channel for high-frequency binary sync.
   * Defaults to disabled for `voice` / `data-only`; auto-enabled for `voice+data`.
   * Label {@link VOICE_SYNC_CHANNEL_LABEL} when enabled.
   */
  syncChannel?: {
    enabled?: boolean
    label?: string
    ordered?: boolean
  }
  /**
   * Process-wide connection cap (`VOICE_MAX_CONCURRENT_SESSIONS` when omitted).
   * Shared across rooms when using {@link SessionPod}.
   */
  sessionBudget?: VoiceSessionBudget
  /**
   * ICE candidate filter for this host's peer connections.
   * When omitted, `WEBRTC_ICE_TRANSPORT_POLICY` (`all` | `relay`) then `all`.
   */
  iceTransportPolicy?: IceTransportPolicy
  /**
   * Tap or replace inbound/outbound audio tracks after mic attach and before
   * {@link VoiceAgent.attach} (e.g. session recording wrappers).
   */
  wrapAudioTracks?: (ctx: {
    sessionId: string
    peerId: string
    inbound: RemoteAudioTrack | undefined
    outbound: LocalAudioTrack
  }) =>
    | { inbound?: RemoteAudioTrack; outbound: LocalAudioTrack }
    | Promise<{ inbound?: RemoteAudioTrack; outbound: LocalAudioTrack }>
  /**
   * Resolve SDK OTel / trace context passed to {@link VoiceAgent.start}.
   * Distinct from helpers {@link VoiceSessionContext} in voice-session-handler.ts.
   */
  resolveVoiceAgentSessionContext?: (input: {
    sessionId: string
    peerId: string
  }) => VoiceAgentStartContext | undefined
  /**
   * Inject a mock mix graph in unit tests (Voice+Data only).
   * @internal
   */
  clientMixGraph?: ClientMixGraph
  /**
   * Structured sink for mixer queue-pressure warnings (e.g. the host's logger).
   * Default: one line to `console.warn`.
   */
  clientMixerWarn?: ClientMixerWarn
  /**
   * Shared agent voice for a multi-party session (voice or voice+data; default `false`). The TTS
   * of the peer chosen with {@link VoiceAgentSessionHost.setTtsSource} is mixed into every peer's
   * outbound; every other peer's agent TTS is dropped. Each peer's mix pump stays the only writer
   * of its track. Until a source is set, no agent TTS is heard.
   */
  ttsBroadcast?: boolean
  /**
   * `ttsBroadcast` only: called synchronously when the speaker peer leaves. Its in-flight reply is
   * already cancelled in every listener queue and no source is set: nobody hears agent TTS until
   * the embedder picks a remaining peer with {@link VoiceAgentSessionHost.setTtsSource} and
   * routes the agent's replies to that peer's VoiceAgent. The host never picks one itself.
   */
  onTtsSourceLost?: (fields: TtsSourceLostFields) => void
  /**
   * Mix group every voice peer joins when it registers (voice or voice+data): the explicit way to
   * give a session one group whose peers hear each other (never themselves) plus the agent.
   * Default: no group. A peer never placed in a group is in the open mix: it hears every other
   * peer on the graph except itself. Once a peer is placed in a group (or removed from one) it
   * hears only its group's members (removed: nobody).
   */
  defaultMixGroupId?: string
  /**
   * Map orchestrator session ids (or other client aliases) to WebRTC mix peer ids.
   * {@link SessionPod} supplies cross-slot lookup; defaults to identity / `client-` passthrough.
   */
  resolveParticipantId?: (clientId: string) => string
  /**
   * How long a peer whose ICE transport is disconnected/failed is kept (agent, data channels,
   * reconnect token) before it is closed. A client ICE restart or same-session rejoin inside this
   * window resumes the conversation. Default {@link DEFAULT_PEER_TRANSPORT_DISCONNECT_GRACE_MS}.
   * 2026-10-07: 5 s ended every session on a short media blackout.
   */
  transportDisconnectGraceMs?: number
  /**
   * After the transport has been down this long while the client is still joined on signaling,
   * the host closes the stale peer and sends a replacement offer over the open signaling socket
   * (the client replaces its peer connection, as on first connect). Default
   * {@link DEFAULT_TRANSPORT_REOFFER_AFTER_MS}; `0` disables. Has no effect unless it is smaller
   * than `transportDisconnectGraceMs`.
   */
  transportReofferAfterMs?: number
  /**
   * After ICE connects, the peer must reach connectionState `connected` within this time;
   * otherwise the host treats the connection as failed, logs it and closes the peer so the
   * client can reconnect. Default {@link CONNECT_STALL_TIMEOUT_MS}; `0` disables.
   */
  connectStallTimeoutMs?: number
  /**
   * Called (metadata only) when the connect-stall watchdog fires, before the peer is closed.
   * Lets the runner emit its own structured log or metric.
   */
  onConnectStall?: (fields: ConnectStallFields) => void
  /**
   * From the moment an offer is sent to a peer (first offer, re-offer and replacement offer) until
   * its answer is applied. A peer that stays on signaling without answering is closed when this
   * expires, with reason `answer-timeout` (see {@link PeerDisconnectReason}). Without it such a
   * peer holds its session and its session-budget slot for as long as its signaling socket stays
   * open. Default {@link DEFAULT_ANSWER_TIMEOUT_MS}; `0` disables.
   */
  answerTimeoutMs?: number
  /**
   * From the moment the peer's answer is applied until connectionState `connected` (ICE connected
   * and DTLS done). A peer that answered but never connects is closed when this expires, with
   * reason `connect-timeout`. It covers the whole connect phase; {@link connectStallTimeoutMs} is
   * the tighter bound on its last part (ICE connected, DTLS still running), and whichever expires
   * first closes the peer once. A replacement offered after transport loss gets
   * `connectTimeoutMs + transportDisconnectGraceMs`, as the connect-stall bound does.
   * Default {@link DEFAULT_CONNECT_TIMEOUT_MS}; `0` disables.
   */
  connectTimeoutMs?: number
}

/**
 * Impolite server: creates offer + outbound data channel for each joining browser client.
 */
export class VoiceAgentSessionHost {
  private readonly sessions = new Map<string, ClientSession>()
  private readonly clientPeerIdPrefix: string
  private readonly log: (message: string) => void
  private readonly sessionBudget: VoiceSessionBudget
  private readonly sessionMode: 'voice' | 'voice+data' | 'data-only'
  private readonly transportDisconnectGraceMs: number
  private readonly transportReofferAfterMs: number
  private readonly connectStallTimeoutMs: number
  private readonly answerTimeoutMs: number
  private readonly connectTimeoutMs: number
  private readonly realtimeParkMs: number
  /** Running realtime agents that wait for their peer to reconnect, by peer id. */
  private readonly parkedRealtime = new Map<string, ParkedRealtimeAgent>()
  /**
   * Set by {@link SessionPod}: a kept agent ended without a reconnect. `expired` is true when its
   * time was over (also in a re-offer that nobody answered), false when the provider closed before that.
   * @internal
   */
  onRealtimeParkEnded?: (expired: boolean) => void
  /** Bounded stops of agents that left the park; host close waits for them. */
  private readonly parkedRealtimeStops = new Set<Promise<void>>()
  private clientMixer: ClientAudioMixer | undefined
  /** Last explicit {@link setSttEnabled} per client (default true when agent is started). */
  private readonly explicitSttEnabled = new Map<string, boolean>()
  /** Last applied STT state (includes global-mute side effects) for status APIs. */
  private readonly appliedSttEnabled = new Map<string, boolean>()
  /** Per-peer WebRTC reconnect attempts after `connectionState=failed`. */
  private readonly reconnectAttempts = new Map<string, number>()
  /** In-flight peer teardowns (counted for host close / idle teardown). */
  private readonly closingPeers = new Map<string, Promise<PeerCloseOutcome>>()
  /** In-flight connects (counted for host close / idle teardown). */
  private readonly connectingPeers = new Map<string, Promise<void>>()
  /** `participantKind` from the latest `peer-joined`, consumed when that join's session is built. */
  private readonly joinedPeerKinds = new Map<string, ParticipantKind>()
  private readonly audioClips = new AudioClipController()
  /**
   * Per-peer FIFO queue of connect/close work. Public signaling events enqueue;
   * queued ops call private `*Inner` methods directly (no nested enqueue / depth bypass).
   */
  private readonly peerOpTail = new Map<string, Promise<unknown>>()
  /** Host is shutting down — reject new connects. */
  private hostClosing = false
  /**
   * Leases held after PC close and/or agent stop timed out / failed.
   * Keeps budget occupied until both sides converge safely or process recycle.
   */
  private readonly quarantinedLeases = new Set<VoiceSessionLease>()
  /** True while any quarantine remains — host must not admit replacement work. */
  private recycleRequired = false
  /** Late PC/agent convergence waiters keyed by lease (cleared on release). */
  private readonly quarantineWaits = new Map<
    VoiceSessionLease,
    {
      peerId: string
      pc?: 'ok' | 'failed' | 'pending'
      agent?: 'ok' | 'failed' | 'pending'
    }
  >()

  constructor(
    private readonly signaling: SignalingClient,
    private readonly iceServers: IceServerConfig[],
    private readonly options: VoiceAgentSessionHostOptions,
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
    this.clientPeerIdPrefix = options.clientPeerIdPrefix ?? 'client-'
    this.log = options.log ?? ((message) => console.log(message))
    this.sessionBudget = options.sessionBudget ?? getProcessVoiceSessionBudget()
    this.sessionMode = options.sessionMode ?? 'voice'
    this.transportDisconnectGraceMs =
      options.transportDisconnectGraceMs ?? DEFAULT_PEER_TRANSPORT_DISCONNECT_GRACE_MS
    this.transportReofferAfterMs =
      options.transportReofferAfterMs ?? DEFAULT_TRANSPORT_REOFFER_AFTER_MS
    this.connectStallTimeoutMs = options.connectStallTimeoutMs ?? CONNECT_STALL_TIMEOUT_MS
    this.answerTimeoutMs = options.answerTimeoutMs ?? DEFAULT_ANSWER_TIMEOUT_MS
    this.connectTimeoutMs = options.connectTimeoutMs ?? DEFAULT_CONNECT_TIMEOUT_MS
    this.realtimeParkMs = options.realtimeParkMs ?? DEFAULT_REALTIME_PARK_MS
    this.clientMixer =
      this.sessionMode === 'data-only'
        ? undefined
        : options.clientMixGraph
          ? new ClientAudioMixer({
              graph: options.clientMixGraph,
              warn: options.clientMixerWarn,
              ttsBroadcast: options.ttsBroadcast,
            })
          : undefined
    this.audioClips.bindMixer(() => this.clientMixer)

    this.signaling.on('peer-joined', (peerId: string, info?: PeerJoinedInfo) => {
      if (peerId === VOICE_AGENT_SERVER_PEER_ID) return
      if (!peerId.startsWith(this.clientPeerIdPrefix)) return
      this.log(
        `[voice ${peerId}] peer-joined — connectClient starting (activeClients=${this.activeClientCount}, mode=${this.sessionMode})`,
      )
      if (info?.participantKind) this.joinedPeerKinds.set(peerId, info.participantKind)
      else this.joinedPeerKinds.delete(peerId)
      // Queued: close-during-connect runs after connect; reconnect-during-close waits then acquires a new lease.
      void this.enqueuePeerOp(peerId, async () => {
        if (this.hostClosing) {
          this.log(`[voice ${peerId}] peer-joined ignored — host is closing`)
          return
        }
        const stale = this.sessions.get(peerId)
        if (stale && this.reattachSignalingOnResume(peerId, stale, info)) return
        if (stale) {
          this.noteTransportRestored(peerId, stale, 'rejoin')
          this.log(`[voice ${peerId}] peer re-joined — replacing stale session`)
          await this.closeClientInner(peerId, { park: true })
        }
        if (!this.mayJoinClaimParkedAgent(info)) await this.stopParkedRealtimeAgent(peerId)
        await this.connectOrClose(peerId)
      }).catch((error: unknown) => {
        console.error(`Failed to handle peer-joined for ${peerId}:`, error)
      })
    })

    this.signaling.on('answer', ({ peerId, sdp }) => {
      guard(this.onAnswerReceived(peerId, sdp), (error) => {
        console.error(
          `[voice ${truncate(peerId, GUARD_PEER_ID_MAX)}] answer handling failed: ${describeError(error)}`,
        )
      })
    })

    this.signaling.on('ice-candidate', ({ peerId, candidate }) => {
      guard(this.addRemoteIce(peerId, candidate), (error) => {
        console.error(
          `[voice ${truncate(peerId, GUARD_PEER_ID_MAX)}] remote ICE handling failed: ${describeError(error)}`,
        )
      })
    })

    this.signaling.on('peer-left', (peerId) => {
      const closeNow = (): void => {
        // `park`: only signaling is gone, unless the client hung up (then the agent is stopped).
        void this.enqueuePeerOp(peerId, () => this.closeClientInner(peerId, { park: true })).catch(
          (error: unknown) => {
            console.error(`Failed to close client ${peerId} after peer-left:`, error)
          },
        )
      }
      const session = this.sessions.get(peerId)
      if (session) session.signalingLeft = true
      if (session?.clientHangup) {
        closeNow()
        return
      }
      if (session && session.pc.connectionState === 'connected') {
        this.log(`[voice ${peerId}] signaling left but transport is up — keeping peer`)
        return
      }
      if (session) {
        this.log(
          `[voice ${peerId}] signaling left with transport ${session.pc.connectionState} — keeping session for ${this.transportDisconnectGraceMs}ms`,
        )
        this.scheduleTransportDisconnect(peerId, session)
        return
      }
      // Not in sessions (connecting/closing): close as before.
      closeNow()
    })
  }

  /**
   * Active + connecting + closing browser peers (for idle teardown / capacity).
   * Closing peers stay counted so SessionPod does not tear down early.
   */
  get activeClientCount(): number {
    const ids = new Set<string>([
      ...this.sessions.keys(),
      ...this.closingPeers.keys(),
      ...this.connectingPeers.keys(),
    ])
    return ids.size
  }

  /**
   * Disconnect one browser peer. Releases the session budget slot only after
   * native peer cleanup confirms closed. Timed-out / failed native close
   * quarantines the lease (capacity stays occupied; host becomes non-assignable).
   */
  async disconnectPeer(peerId: string): Promise<PeerCloseOutcome> {
    return this.enqueuePeerOp(peerId, () => this.endClientInner(peerId))
  }

  /** Final close: also ends a speech-to-speech session that waits for this peer to reconnect. */
  private async endClientInner(peerId: string): Promise<PeerCloseOutcome> {
    const [outcome] = await Promise.all([
      this.closeClientInner(peerId),
      this.stopParkedRealtimeAgent(peerId),
    ])
    return outcome
  }

  /**
   * Answer mode: answer a remote SDP offer for `peerId` (for example a telephony gateway's
   * offer) without signaling or data channels. Gathers ICE fully (bounded by
   * `gatherTimeoutMs`) and resolves with the non-trickle answer SDP.
   *
   * The agent starts when the peer is `connected` **and** {@link setOutboundEnabled} opened the
   * outbound gate; until then no RTP is sent and the agent produces nothing. The peer is never
   * re-offered: a transport loss past the disconnect grace closes it. End it with {@link hangup}.
   *
   * @throws {AcceptOfferError} `host_closing`, `peer_exists`, `data_only`, `rejected` (recycle or
   *   session budget full) or `gather_timeout`; SDP errors from the peer connection are rethrown.
   *   Anything half-built is closed before it throws.
   */
  async acceptOffer(peerId: string, offerSdp: string, opts?: AcceptOfferOptions): Promise<string> {
    if (this.sessionMode === 'data-only') {
      throw new AcceptOfferError('data_only', 'acceptOffer needs a voice session mode')
    }
    return this.enqueuePeerOp(peerId, async () => {
      if (this.hostClosing) throw new AcceptOfferError('host_closing', 'host is closing')
      if (this.sessions.has(peerId)) {
        throw new AcceptOfferError('peer_exists', `peer ${peerId} already has a session`)
      }
      let answer: string | undefined
      try {
        answer = await this.connectClientInner(peerId, {
          answer: {
            offerSdp,
            dtlsRole: opts?.dtlsRole,
            gatherTimeoutMs: opts?.gatherTimeoutMs,
          },
        })
      } catch (error: unknown) {
        this.log(
          `[voice ${peerId}] acceptOffer failed: ${error instanceof Error ? error.name : 'Error'}`,
        )
        await this.closeClientInner(peerId)
        throw error
      }
      if (answer === undefined) {
        throw new AcceptOfferError(
          'rejected',
          'peer not admitted (host closing, recycle required or session budget full)',
        )
      }
      return answer
    })
  }

  /**
   * External offer: we offer to a remote peer that answers out of band (for example a business
   * call over a telephony provider). Same session shape as {@link acceptOffer} (audio only, no
   * data channels, outbound gate closed), but the transport-ready notification also waits for
   * {@link setOutboundEnabled}. Gathers ICE fully (bounded) and resolves with the non-trickle
   * offer SDP. Apply the answer with {@link applyExternalAnswer}; the answer is bounded by
   * `answerTimeoutMs` (default {@link EXTERNAL_OFFER_ANSWER_TIMEOUT_MS}).
   *
   * @throws {AcceptOfferError} `host_closing`, `peer_exists`, `data_only`, `rejected` or
   *   `gather_timeout`. Anything half-built is closed before it throws.
   */
  async createOfferForExternal(peerId: string, opts?: ExternalOfferOptions): Promise<string> {
    if (this.sessionMode === 'data-only') {
      throw new AcceptOfferError('data_only', 'createOfferForExternal needs a voice session mode')
    }
    return this.enqueuePeerOp(peerId, async () => {
      if (this.hostClosing) throw new AcceptOfferError('host_closing', 'host is closing')
      if (this.sessions.has(peerId)) {
        throw new AcceptOfferError('peer_exists', `peer ${peerId} already has a session`)
      }
      let offer: string | undefined
      try {
        offer = await this.connectClientInner(peerId, {
          externalOffer: {
            gatherTimeoutMs: opts?.gatherTimeoutMs,
            answerTimeoutMs: opts?.answerTimeoutMs ?? EXTERNAL_OFFER_ANSWER_TIMEOUT_MS,
          },
        })
      } catch (error: unknown) {
        this.log(
          `[voice ${peerId}] createOfferForExternal failed: ${error instanceof Error ? error.name : 'Error'}`,
        )
        await this.closeClientInner(peerId)
        throw error
      }
      if (offer === undefined) {
        throw new AcceptOfferError(
          'rejected',
          'peer not admitted (host closing, recycle required or session budget full)',
        )
      }
      return offer
    })
  }

  /**
   * Applies the remote answer to an offer made by {@link createOfferForExternal}.
   *
   * @throws {AcceptOfferError} `no_session` (unknown peer, or it already closed, for example on
   *   the answer timeout), `not_offering` (the peer was not created by an external offer) or
   *   `already_applied`. An SDP error from the peer connection closes the peer and is rethrown.
   */
  async applyExternalAnswer(peerId: string, answerSdp: string): Promise<void> {
    return this.enqueuePeerOp(peerId, async () => {
      const session = this.sessions.get(peerId)
      if (!session) throw new AcceptOfferError('no_session', `no session for peer ${peerId}`)
      if (!session.externalOffer || !session.offerSent) {
        throw new AcceptOfferError('not_offering', `peer ${peerId} has no external offer pending`)
      }
      if (session.remoteDescriptionSet) {
        throw new AcceptOfferError('already_applied', `peer ${peerId} already has its answer`)
      }
      try {
        await session.pc.setRemoteDescription(
          new RTCSessionDescription({ type: 'answer', sdp: answerSdp }),
        )
      } catch (error: unknown) {
        this.log(
          `[voice ${peerId}] applyExternalAnswer failed: ${error instanceof Error ? error.name : 'Error'}`,
        )
        await this.closeClientInner(peerId)
        throw error
      }
      session.remoteDescriptionSet = true
      this.clientMixer?.setListenerReceivesStereo(peerId, opusStereoPreference(answerSdp))
      this.log(
        `[voice ${peerId}] external answer applied, connectionState=${session.pc.connectionState}`,
      )
      this.noteAnswerApplied(peerId, session)
    })
  }

  /**
   * Opens the outbound media gate of an answer-mode peer (for example after the gateway's
   * `accept` returned 200). The agent then starts once the peer is connected, and its first
   * output is paced from the start. `false` keeps a not-yet-opened gate closed; closing an open
   * gate is not supported. Offer-mode peers are always open, so this is a no-op for them.
   *
   * @returns `false` when there is no session for `peerId`.
   * @throws {Error} when asked to close a gate that is already open.
   */
  setOutboundEnabled(peerId: string, enabled: boolean): boolean {
    const session = this.sessions.get(peerId)
    if (!session) return false
    if (!session.answerMode) return true
    if (!enabled) {
      if (!session.outboundGateClosed) {
        throw new Error(`outbound gate for ${peerId} is already open and cannot close again`)
      }
      return true
    }
    if (!session.outboundGateClosed) return true
    session.outboundGateClosed = false
    void this.openOutboundGate(peerId, session)
    return true
  }

  /** Gate open: stop and drain the pre-gate inbound reader, log the counters, start the agent. */
  private async openOutboundGate(peerId: string, session: ClientSession): Promise<void> {
    const discard = session.inboundDiscard
    session.inboundDiscard = undefined
    const droppedInbound = discard ? await discard.stop() : 0
    this.log(
      `[voice ${peerId}] outbound gate open droppedTtsBeforeGate=${session.ttsDroppedBeforeGate ?? 0} droppedInboundBeforeGate=${droppedInbound}`,
    )
    if (this.sessions.get(peerId) !== session) return
    // An external-offer peer held its transport-ready notification for the gate.
    if (session.externalOffer) this.maybeNotifyPeerLifecycle(peerId, session)
    this.maybeStartAgentWhenTransportReady(peerId, session)
  }

  /**
   * Answer mode, gate closed: reads and discards caller audio so it does not queue up for STT.
   * One reader at a time: `stop` waits (bounded) for the in-flight read before the agent attaches.
   */
  private startInboundDiscard(session: ClientSession, track: RemoteAudioTrack): void {
    let stopped = false
    let dropped = 0
    let inflight: Promise<void> | undefined
    const loop = async () => {
      while (!stopped) {
        inflight = track.readSample().then(
          () => {
            dropped += 1
          },
          () => {
            stopped = true
          },
        )
        await inflight
      }
    }
    void loop()
    session.inboundDiscard = {
      stop: async () => {
        stopped = true
        if (inflight) {
          let timer: ReturnType<typeof setTimeout> | undefined
          await Promise.race([
            inflight,
            new Promise<void>((resolve) => {
              timer = setTimeout(resolve, INBOUND_DISCARD_STOP_WAIT_MS)
            }),
          ])
          if (timer) clearTimeout(timer)
        }
        return dropped
      },
    }
  }

  /**
   * Ends a peer because the remote side hung up (for example a provider `terminate`). The
   * disconnect reason reported to the voice handler is `hangup`. Same teardown as
   * {@link disconnectPeer}.
   */
  async hangup(peerId: string): Promise<PeerCloseOutcome> {
    const session = this.sessions.get(peerId)
    if (session) session.clientHangup = true
    // Set again inside the queued op: a session registered by an acceptOffer still queued ahead
    // of this hangup did not exist when the line above ran.
    return this.enqueuePeerOp(peerId, () => {
      const queued = this.sessions.get(peerId)
      if (queued) queued.clientHangup = true
      return this.endClientInner(peerId)
    })
  }

  /** Current process session budget plus host quarantine / recycle signal. */
  get sessionBudgetSnapshot(): VoiceSessionBudgetSnapshot {
    const snap = this.sessionBudget.snapshot()
    return {
      ...snap,
      quarantined: this.quarantinedLeases.size,
      recycleRequired: this.recycleRequired,
    }
  }

  /** Native-close quarantines that still occupy capacity. */
  get quarantinedCount(): number {
    return this.quarantinedLeases.size
  }

  /**
   * True when this host must not accept new peers — orchestrator / SessionPod
   * should treat the runner as non-assignable until recycle.
   */
  get isRecycleRequired(): boolean {
    return this.recycleRequired
  }

  /**
   * Synthesize `text` on every connected client that has a running VoiceAgent.
   * Invokes {@link VoiceSessionHandler.onBroadcastSpeak} when set; otherwise TTS each agent.
   */
  async broadcastSpeak(text: string): Promise<string[]> {
    const trimmed = text.trim()
    if (!trimmed) return []

    const contexts: VoiceSessionContext[] = []
    for (const [peerId, session] of this.sessions) {
      if (this.sessionMode === 'voice' && !session.agentStarted) continue
      if (!session.agent) continue
      contexts.push(
        this.createSessionContext(
          peerId,
          session.agent,
          session.controlChannel,
          session.syncChannel,
          session.pc,
        ),
      )
    }

    const onBroadcastSpeak = this.options.voiceHandler?.onBroadcastSpeak
    if (onBroadcastSpeak) {
      const spoken = await onBroadcastSpeak(trimmed, contexts)
      this.log(
        `[voice-server] broadcast via handler: "${trimmed.slice(0, 80)}" → ${spoken.join(', ')}`,
      )
      return spoken
    }

    const spoken: string[] = []
    await Promise.all(
      contexts.map(async (ctx) => {
        try {
          await ctx.speak(trimmed, { nonBlocking: true })
          spoken.push(ctx.peerId)
          this.log(`[voice ${ctx.peerId}] broadcast speak: "${trimmed.slice(0, 80)}"`)
        } catch (error: unknown) {
          console.error(`[voice ${ctx.peerId}] broadcast speak failed:`, error)
        }
      }),
    )
    return spoken
  }

  async close(): Promise<void> {
    this.hostClosing = true
    // Nothing is parked once `hostClosing` is set, so this empties the park for good.
    for (const peerId of [...this.parkedRealtime.keys()]) void this.stopParkedRealtimeAgent(peerId)
    const connecting = [...this.connectingPeers.values()]
    if (connecting.length > 0) {
      await Promise.allSettled(connecting)
    }
    const peerIds = new Set<string>([
      ...this.sessions.keys(),
      ...this.closingPeers.keys(),
      ...this.connectingPeers.keys(),
    ])
    await Promise.all(
      [...peerIds].map((peerId) =>
        this.enqueuePeerOp(peerId, () => this.closeClientInner(peerId)).catch((error: unknown) => {
          console.error(`[voice ${peerId}] host close peer teardown failed:`, error)
        }),
      ),
    )
    const stillClosing = [...this.closingPeers.values()]
    if (stillClosing.length > 0) {
      await Promise.allSettled(stillClosing)
    }
    if (this.parkedRealtimeStops.size > 0) await Promise.all(this.parkedRealtimeStops)
    this.audioClips.close()
  }

  /**
   * FIFO per-peer serializer. Unrelated signaling events wait their turn.
   * Callers must invoke private `*Inner` methods from `op` — never re-enter
   * {@link enqueuePeerOp} for the same peer (avoids self-deadlock without depth bypass).
   */
  private enqueuePeerOp<T>(peerId: string, op: () => Promise<T>): Promise<T> {
    const prev = this.peerOpTail.get(peerId) ?? Promise.resolve()
    const run = prev.catch(() => undefined).then(op)
    const tail = run.then(
      () => undefined,
      () => undefined,
    )
    this.peerOpTail.set(peerId, tail)
    void tail.finally(() => {
      if (this.peerOpTail.get(peerId) === tail) {
        this.peerOpTail.delete(peerId)
      }
    })
    return run
  }

  private hasQuarantineForPeer(peerId: string): boolean {
    for (const lease of this.quarantinedLeases) {
      if (this.quarantineWaits.get(lease)?.peerId === peerId) return true
    }
    return false
  }

  /** Connects `peerId`; a failed connect closes whatever was half-built. */
  private async connectOrClose(peerId: string, opts?: { reoffer?: boolean }): Promise<void> {
    try {
      await (opts ? this.connectClientInner(peerId, opts) : this.connectClientInner(peerId))
    } catch (error: unknown) {
      console.error(
        `Failed to connect client session=${this.signaling.room} peer=${peerId}: ${this.redactedErrorText(error, [])}`,
      )
      await this.closeClientInner(peerId, { park: true })
    }
  }

  private async connectClientInner(
    peerId: string,
    opts?: {
      reoffer?: boolean
      answer?: AnswerModeInput
      externalOffer?: ExternalOfferInput
    },
  ): Promise<string | undefined> {
    if (this.hostClosing) {
      this.log(`[voice ${peerId}] connect skipped — host is closing`)
      return
    }
    if (this.recycleRequired) {
      // Recycle stops new sessions on this host. A peer whose own stale close is the
      // quarantine is recovering a session that already lives here; admit it (the
      // session budget below still enforces capacity, the quarantined lease stays held).
      if (!this.hasQuarantineForPeer(peerId)) {
        this.log(
          `[voice ${peerId}] connect skipped — host recycle required (quarantined=${this.quarantinedLeases.size})`,
        )
        return
      }
      this.log(
        `[voice ${peerId}] connect allowed during recycle — rejoin of the peer whose close is quarantined (quarantined=${this.quarantinedLeases.size})`,
      )
    }

    const budgetLease = this.sessionBudget.tryAcquire(peerId)
    if (budgetLease == null) {
      const snap = this.sessionBudget.snapshot()
      console.error(
        '[voice-agent-session-host] session budget reject — peer was routed to this runner but process cap is full; check orchestrator assignment',
        { peerId, budget: snap },
      )
      this.log(
        `[voice ${peerId}] rejected — session budget full (${snap.active}/${snap.max}, rejectedTotal=${snap.rejectedTotal})`,
      )
      return
    }

    let resolveConnecting!: () => void
    const connectingFlight = new Promise<void>((resolve) => {
      resolveConnecting = resolve
    })
    this.connectingPeers.set(peerId, connectingFlight)

    const partial: {
      budgetLease: VoiceSessionLease
      pc?: RTCPeerConnection
      agent?: VoiceAgent | RealtimeVoiceAgent
      registered: boolean
    } = { budgetLease, registered: false }
    try {
      return await this.connectClientBuildSession(peerId, budgetLease, {
        reoffer: opts?.reoffer,
        answer: opts?.answer,
        externalOffer: opts?.externalOffer,
        onPeerCreated: (pc) => {
          partial.pc = pc
        },
        onAgentCreated: (agent) => {
          partial.agent = agent
        },
        onRegistered: (built) => {
          partial.pc = built.pc
          partial.agent = built.agent
          partial.registered = true
        },
      })
    } catch (error: unknown) {
      await this.teardownPartialConnect(peerId, partial)
      throw error
    } finally {
      resolveConnecting()
      this.connectingPeers.delete(peerId)
    }
  }

  private async teardownPartialConnect(
    peerId: string,
    partial: {
      budgetLease: VoiceSessionLease
      pc?: RTCPeerConnection
      agent?: VoiceAgent | RealtimeVoiceAgent
      registered: boolean
    },
  ): Promise<void> {
    if (partial.registered) {
      // Registered sessions own the lease until closeClientInner releases it.
      await this.closeClientInner(peerId, { park: true })
      return
    }
    this.reconnectAttempts.delete(peerId)
    const [closeResult, agentResult] = await Promise.all([
      partial.pc
        ? awaitPeerConnectionClosed(partial.pc, PEER_NATIVE_CLOSE_TIMEOUT_MS)
        : Promise.resolve({ status: 'ok' as const } satisfies NativeCloseRaceResult),
      awaitAgentStopped(partial.agent, PEER_NATIVE_CLOSE_TIMEOUT_MS),
    ])
    // Setup never reached transport-ready — soft-release on incomplete teardown.
    const outcome = this.finalizeTeardownCapacity(
      peerId,
      partial.budgetLease,
      closeResult,
      agentResult,
      'partial-connect',
      false,
    )
    if (outcome.status === 'failed' || outcome.status === 'timed_out') {
      this.log(
        `[voice ${peerId}] partial connect teardown quarantined (pc=${outcome.pc}, agent=${outcome.agent})`,
      )
    } else if (outcome.status === 'closed' && 'incomplete' in outcome && outcome.incomplete) {
      this.log(
        `[voice ${peerId}] partial connect teardown soft-released (pc=${outcome.pc}, agent=${outcome.agent})`,
      )
    }
  }

  private async connectClientBuildSession(
    peerId: string,
    budgetLease: VoiceSessionLease,
    hooks: {
      /** True for a replacement offered after transport loss; widens the connect-stall bound. */
      reoffer?: boolean
      /** Answer mode: answer this remote offer instead of offering. */
      answer?: AnswerModeInput
      /** External offer: offer to a remote peer that answers out of band. */
      externalOffer?: ExternalOfferInput
      onPeerCreated: (pc: RTCPeerConnection) => void
      onAgentCreated: (agent: VoiceAgent | RealtimeVoiceAgent) => void
      onRegistered: (built: {
        pc: RTCPeerConnection
        agent?: VoiceAgent | RealtimeVoiceAgent
      }) => void
    },
  ): Promise<string | undefined> {
    const answerInput = hooks.answer
    const externalInput = hooks.externalOffer
    // Both shapes: no signaling, no data channels, outbound gate closed.
    const answerMode = answerInput ?? externalInput
    const pc = new RTCPeerConnection({
      iceServers: this.iceServers,
      iceTransportPolicy: resolveIceTransportPolicy(this.options.iceTransportPolicy),
      ...(answerInput?.dtlsRole ? { dtlsRole: answerInput.dtlsRole } : {}),
    })
    hooks.onPeerCreated(pc)
    const dataOnly = this.sessionMode === 'data-only'

    // Answer mode negotiates audio only: the remote offer decides the m-lines.
    const controlChannel = answerMode
      ? undefined
      : pc.createDataChannel(VOICE_CONTROL_CHANNEL_LABEL, {
          ordered: true,
          ...(this.options.controlChannelProtocol
            ? { protocol: this.options.controlChannelProtocol }
            : {}),
        })
    const syncEnabled =
      !answerMode &&
      (this.sessionMode === 'voice+data' || (this.options.syncChannel?.enabled ?? false))
    const syncChannel = syncEnabled
      ? pc.createDataChannel(this.options.syncChannel?.label ?? VOICE_SYNC_CHANNEL_LABEL, {
          ordered: this.options.syncChannel?.ordered ?? false,
        })
      : undefined

    let agent: VoiceAgent | undefined
    let realtimeAgent: RealtimeVoiceAgent | undefined
    let realtimeSecrets: string[] | undefined
    let adoptedParkDeadline: number | undefined
    let agentConfig: VoiceAgentConfig | undefined = this.options.voiceConfig
    let agentOut: LocalAudioTrack | undefined
    let inboundPromise: Promise<RemoteAudioTrack> | undefined

    if (dataOnly) {
      this.log(`[data ${peerId}] negotiating DataChannels only (no audio)`)
    } else {
      agentOut = new LocalAudioTrack(`agent-out-${peerId}`, 'voice-agent')
      if (this.isRealtimeMode()) {
        await pc.addTrack(agentOut)
        // No await between the adoption and `sessions.set`: the agent always has one owner.
        const adopted = answerMode ? undefined : this.adoptParkedRealtimeAgent(peerId)
        if (adopted) {
          realtimeAgent = adopted.agent
          adoptedParkDeadline = adopted.deadline
          realtimeSecrets = adopted.secrets
        } else {
          const realtimeConfig = await this.resolveRealtimeConfigForPeer(peerId)
          const secrets = realtimeConfig.apiKey ? [realtimeConfig.apiKey] : []
          realtimeSecrets = secrets
          try {
            realtimeAgent = new RealtimeVoiceAgent(realtimeConfig)
          } catch (error: unknown) {
            throw new Error(this.redactedErrorText(error, secrets))
          }
          hooks.onAgentCreated(realtimeAgent)
        }
      } else {
        agentConfig = this.resolveVoiceConfigForPeer(peerId)
        agent = new VoiceAgent(agentConfig)
        this.wrapAgentFlushTts(peerId, agent)
        hooks.onAgentCreated(agent)
        await pc.addTrack(agentOut)
      }
    }

    const session: ClientSession = {
      pc,
      agentOut,
      controlChannel,
      syncChannel,
      agent,
      realtimeAgent,
      ...(realtimeSecrets ? { realtimeSecrets: realtimeSecrets } : {}),
      adoptedParkDeadline,
      bargeFlushesTts: (agentConfig?.vad?.bargeIn?.flushTts ?? true) !== false,
      budgetLease,
      agentStarted: false,
      agentStartInProgress: false,
      peerTransportReadyNotified: false,
      peerConnectedNotified: false,
      peerSignalingJoined: !answerMode,
      participantKind: answerMode ? undefined : this.takeJoinedPeerKind(peerId),
      ...(answerMode ? { answerMode: true, outboundGateClosed: true } : {}),
      ...(externalInput
        ? { externalOffer: true, answerTimeoutMsOverride: externalInput.answerTimeoutMs }
        : {}),
      remoteDescriptionSet: false,
      offerSent: false,
      pendingAnswer: null,
      pendingIce: [],
      reoffer: hooks.reoffer === true,
    }
    this.sessions.set(peerId, session)
    hooks.onRegistered({ pc, agent: agent ?? realtimeAgent })

    if (!dataOnly && (agent || realtimeAgent)) {
      inboundPromise = new Promise<RemoteAudioTrack>((resolve, reject) => {
        session.resolveMicTrack = resolve
        session.rejectMicTrack = reject
      })
      void inboundPromise.catch((error: unknown) => {
        const message = error instanceof Error ? error.message : String(error)
        this.log(`[voice ${peerId}] ${message}`)
        this.voidCloseClient(peerId, session, { park: true })
      })

      pc.ontrack = (event) => {
        if (event.track.kind !== 'audio') return
        this.clearMicTrackTimer(session)
        if (session.answerMode && session.outboundGateClosed && !session.inboundDiscard) {
          this.startInboundDiscard(session, event.track as RemoteAudioTrack)
        }
        session.resolveMicTrack?.(event.track as RemoteAudioTrack)
        session.resolveMicTrack = undefined
        session.rejectMicTrack = undefined
      }
    }

    pc.onicecandidate = (event) => {
      // Answer mode is non-trickle: candidates go in the answer SDP after full gathering.
      if (answerMode) return
      if (event.candidate) {
        this.signaling.sendIceCandidate(peerId, event.candidate.toJSON())
      }
    }

    pc.oniceconnectionstatechange = () => {
      const tag = dataOnly ? 'data' : 'voice'
      const iceState = pc.iceConnectionState
      this.log(`[${tag} ${peerId}] iceConnectionState=${iceState}`)
      if (iceState !== 'closed' && !this.hostClosing && !session.icePairReadPending) {
        session.icePairReadPending = true
        void readSelectedIcePair(pc, { timeoutMs: ICE_PAIR_STATS_TIMEOUT_MS })
          .then((pair) => {
            if (pair) this.log(`[${tag} ${peerId}] ice=${iceState} ${formatIcePairLine(pair)}`)
          })
          .catch(() => {})
          .finally(() => {
            session.icePairReadPending = false
          })
      }
      if (iceState === 'connected' || iceState === 'completed') {
        this.noteTransportRestored(peerId, session, 'ice-restart')
        this.armConnectStallTimer(peerId, session, { reoffer: hooks.reoffer })
      } else if (iceState === 'disconnected') {
        this.scheduleTransportDisconnect(peerId, session)
      } else if (iceState === 'failed') {
        this.log(
          `[${tag} ${peerId}] ice failed — keeping session for ${this.transportDisconnectGraceMs}ms`,
        )
        this.scheduleTransportDisconnect(peerId, session)
      } else if (iceState === 'closed') {
        this.clearTransportDisconnectTimer(session)
        this.voidCloseClient(peerId, session)
      }
    }

    pc.onconnectionstatechange = () => {
      const tag = dataOnly ? 'data' : 'voice'
      this.log(`[${tag} ${peerId}] connectionState=${pc.connectionState}`)
      if (
        pc.connectionState === 'connected' ||
        pc.connectionState === 'failed' ||
        pc.connectionState === 'closed'
      ) {
        this.clearConnectStallTimer(session)
      }
      if (pc.connectionState === 'connected' || pc.connectionState === 'closed') {
        this.clearConnectPhaseTimers(session)
      }
      if (pc.connectionState === 'connected') {
        this.noteTransportRestored(peerId, session, 'ice-restart')
        this.reconnectAttempts.delete(peerId)
        this.maybeNotifyPeerLifecycle(peerId, session)
        if (!dataOnly) {
          this.startMicTrackTimer(peerId, session)
          if (inboundPromise) {
            session.inboundPromise = inboundPromise
            this.maybeStartAgentWhenTransportReady(peerId, session)
          }
        }
      } else if (pc.connectionState === 'disconnected') {
        this.scheduleTransportDisconnect(peerId, session)
      } else if (pc.connectionState === 'failed') {
        this.log(
          `[${tag} ${peerId}] connection failed — keeping session for ${this.transportDisconnectGraceMs}ms`,
        )
        this.scheduleTransportDisconnect(peerId, session)
      } else if (pc.connectionState === 'closed') {
        this.clearTransportDisconnectTimer(session)
        this.log(`[${tag} ${peerId}] connection ${pc.connectionState} — closing peer`)
        this.voidCloseClient(peerId, session)
      }
    }

    if (externalInput) {
      return this.completeExternalOffer(peerId, session, externalInput)
    }
    if (answerInput) {
      return this.completeAnswer(peerId, session, answerInput)
    }
    if (!controlChannel) throw new Error('control channel missing in offer mode')

    const previousControlOnClose = controlChannel.onclose
    controlChannel.onclose = (event) => {
      previousControlOnClose?.call(controlChannel, event)
      // Ignore stale channels (replaced peer), host shutdown and closes we started ourselves.
      if (this.hostClosing || this.sessions.get(peerId) !== session || session.closingLocally) {
        return
      }
      const tag = dataOnly ? 'data' : 'voice'
      session.clientHangup = true
      this.log(`[${tag} ${peerId}] control channel closed by client — closing peer`)
      this.voidCloseClient(peerId, session)
    }

    controlChannel.onopen = () => {
      const tag = dataOnly ? 'data' : 'voice'
      this.log(`[${tag} ${peerId}] control channel open`)
      session.unwireControl?.()
      const ctx = this.createSessionContext(
        peerId,
        session.agent,
        controlChannel,
        syncChannel,
        session.pc,
      )
      const voiceHandler = this.options.voiceHandler
      // Realtime peers have no VoiceAgent to wire `speak` messages to, so they take the
      // data-only control path: text goes to onDataChannelMessage, binary to onDataChannelBinary
      // (this is where the app's join/hello/identity messages arrive).
      if (dataOnly || session.realtimeAgent) {
        const onDataChannelMessage = voiceHandler?.onDataChannelMessage
        const onDataChannelBinary = voiceHandler?.onDataChannelBinary
        const previousOnMessage = controlChannel.onmessage
        controlChannel.onmessage = (event) => {
          previousOnMessage?.(event)
          if (typeof event.data !== 'string') {
            if (!onDataChannelBinary) return
            const binary =
              event.data instanceof ArrayBuffer
                ? Buffer.from(event.data)
                : Buffer.isBuffer(event.data)
                  ? event.data
                  : Buffer.from(event.data as Uint8Array)
            this.callAppHandler(peerId, session, 'onDataChannelBinary', () =>
              onDataChannelBinary(ctx, binary, 'control'),
            )
            return
          }
          if (onDataChannelMessage) {
            const text = event.data
            this.callAppHandler(peerId, session, 'onDataChannelMessage', () =>
              onDataChannelMessage(ctx, text),
            )
          }
        }
        session.unwireControl = () => {
          controlChannel.onmessage = previousOnMessage
        }
        this.installClientHangupInterceptor(peerId, session, controlChannel)
        this.maybeNotifyPeerLifecycle(peerId, session)
        // No-op for data-only; starts the realtime agent once the control channel is open.
        this.maybeStartAgentWhenTransportReady(peerId, session)
        return
      }

      if (!agent) return
      const onSpeakRequest = voiceHandler?.onSpeakRequest
      const onDataChannelMessage = voiceHandler?.onDataChannelMessage
      const onDataChannelBinary = voiceHandler?.onDataChannelBinary
      session.unwireControl = wireVoiceAgentToDataChannel(agent, controlChannel, {
        onSpeak: onSpeakRequest
          ? (text) => {
              this.callAppHandler(peerId, session, 'onSpeakRequest', () =>
                onSpeakRequest(ctx, text),
              )
            }
          : undefined,
        onDataChannelMessage: onDataChannelMessage
          ? (payload) => {
              this.callAppHandler(peerId, session, 'onDataChannelMessage', () =>
                onDataChannelMessage(ctx, payload),
              )
            }
          : undefined,
        onDataChannelBinary: onDataChannelBinary
          ? (data) => {
              this.callAppHandler(peerId, session, 'onDataChannelBinary', () =>
                onDataChannelBinary(ctx, data, 'control'),
              )
            }
          : undefined,
      })
      this.installClientHangupInterceptor(peerId, session, controlChannel)
      // Transport or agent start may complete before the control DC opens; retry here.
      this.maybeNotifyPeerLifecycle(peerId, session)
      this.maybeStartAgentWhenTransportReady(peerId, session)
    }

    if (syncChannel) {
      syncChannel.binaryType = 'arraybuffer'
      syncChannel.onopen = () => {
        const tag = dataOnly ? 'data' : 'voice'
        this.log(`[${tag} ${peerId}] sync channel open (${syncChannel.label})`)
      }
      session.unwireSync = this.wireSyncChannel(peerId, session, syncChannel)
    }

    const tag = dataOnly ? 'data' : 'voice'
    try {
      await awaitDataChannelsReady([controlChannel, syncChannel], DATA_CHANNEL_CREATE_TIMEOUT_MS)
    } catch (error: unknown) {
      this.log(
        `[${tag} ${peerId}] data channel create failed before offer: ${error instanceof Error ? error.message : String(error)}`,
      )
      throw error
    }
    await createOfferGatherWithIceCredentials(pc, {
      onRetry: (attempt, sdpLen) => {
        this.log(
          `[${tag} ${peerId}] offer SDP missing ICE credentials (sdp_len=${sdpLen}), retry ${attempt}/2 with iceRestart`,
        )
      },
    })
    const localInit = pc.localDescription!.toJSON()
    this.signaling.sendOffer(peerId, localInit)
    session.offerSent = true
    this.armAnswerTimer(peerId, session)
    this.armReofferAnswerTimer(peerId, session)
    const sdpLen = typeof localInit.sdp === 'string' ? localInit.sdp.length : 0
    this.log(
      `[${tag} ${peerId}] offer sent sdp_len=${sdpLen} (${dataOnly ? '' : 'audio + '}${VOICE_CONTROL_CHANNEL_LABEL} DC${syncChannel ? ` + ${syncChannel.label}` : ''})`,
    )

    if (session.pendingAnswer) {
      const sdp = session.pendingAnswer
      session.pendingAnswer = null
      await this.applyAnswer(peerId, sdp)
    }
    return undefined
  }

  /**
   * Answer mode: apply the remote offer, answer, gather fully (bounded) and return the answer
   * SDP. The agent starts on `connected` once the outbound gate is open.
   */
  private async completeAnswer(
    peerId: string,
    session: ClientSession,
    answer: AnswerModeInput,
  ): Promise<string> {
    const { pc } = session
    await pc.setRemoteDescription(
      new RTCSessionDescription({ type: 'offer', sdp: answer.offerSdp }),
    )
    session.remoteDescriptionSet = true
    // Same as offer mode's applyAnswer: the remote description says whether it decodes stereo.
    this.clientMixer?.setListenerReceivesStereo(peerId, opusStereoPreference(answer.offerSdp))
    const local = await pc.createAnswer()
    await pc.setLocalDescription(local)
    const timeoutMs = answer.gatherTimeoutMs ?? ACCEPT_OFFER_GATHER_TIMEOUT_MS
    let timer: ReturnType<typeof setTimeout> | undefined
    const startedAt = Date.now()
    try {
      await Promise.race([
        pc.gatheringComplete(),
        new Promise<never>((_, reject) => {
          timer = setTimeout(
            () =>
              reject(
                new AcceptOfferError(
                  'gather_timeout',
                  `ICE gathering did not complete within ${timeoutMs}ms`,
                ),
              ),
            timeoutMs,
          )
        }),
      ])
    } finally {
      if (timer) clearTimeout(timer)
    }
    const sdp = pc.localDescription?.sdp ?? ''
    this.log(
      `[voice ${peerId}] answer ready sdp_len=${sdp.length} gatherMs=${Date.now() - startedAt} (answer mode, audio only, outbound gate closed)`,
    )
    // The connect bound starts now, as after an applied answer in offer mode.
    this.noteAnswerApplied(peerId, session)
    return sdp
  }

  /**
   * External offer: create the offer, gather fully (bounded) and return the offer SDP. The answer
   * timer starts now; the answer arrives through {@link applyExternalAnswer}.
   */
  private async completeExternalOffer(
    peerId: string,
    session: ClientSession,
    input: ExternalOfferInput,
  ): Promise<string> {
    const { pc } = session
    await pc.setLocalDescription(await pc.createOffer())
    const timeoutMs = input.gatherTimeoutMs ?? ACCEPT_OFFER_GATHER_TIMEOUT_MS
    let timer: ReturnType<typeof setTimeout> | undefined
    const startedAt = Date.now()
    try {
      await Promise.race([
        pc.gatheringComplete(),
        new Promise<never>((_, reject) => {
          timer = setTimeout(
            () =>
              reject(
                new AcceptOfferError(
                  'gather_timeout',
                  `ICE gathering did not complete within ${timeoutMs}ms`,
                ),
              ),
            timeoutMs,
          )
        }),
      ])
    } finally {
      if (timer) clearTimeout(timer)
    }
    const sdp = pc.localDescription?.sdp ?? ''
    session.offerSent = true
    this.armAnswerTimer(peerId, session)
    this.log(
      `[voice ${peerId}] external offer ready sdp_len=${sdp.length} gatherMs=${Date.now() - startedAt} (audio only, outbound gate closed)`,
    )
    return sdp
  }

  /**
   * Idempotent readiness transitions: transport-ready (PC + control open), then
   * connected (voice: `agentStarted`; data-only: transport-ready alone).
   * Safe to call from PC state changes, control `onopen`, and agent start completion.
   */
  private maybeNotifyPeerLifecycle(peerId: string, session: ClientSession): void {
    if (session.pc.connectionState !== 'connected') return
    // Answer mode has no control channel: the transport is ready on `connected`.
    if (session.controlChannel && session.controlChannel.readyState !== 'open') return
    // External offer: the call is not live until the embedder opens the outbound gate.
    if (session.externalOffer && session.outboundGateClosed) return

    const ctx = this.createSessionContext(
      peerId,
      session.agent,
      session.controlChannel,
      session.syncChannel,
      session.pc,
    )
    const voiceHandler = this.options.voiceHandler

    if (!session.peerTransportReadyNotified) {
      session.peerTransportReadyNotified = true
      try {
        void Promise.resolve(voiceHandler?.onPeerTransportReady?.(ctx)).catch((error: unknown) => {
          console.error(`[session ${peerId}] voiceHandler.onPeerTransportReady failed:`, error)
        })
      } catch (error: unknown) {
        console.error(`[session ${peerId}] voiceHandler.onPeerTransportReady failed:`, error)
      }
    }

    const agentReady = this.sessionMode === 'data-only' || session.agentStarted
    if (session.peerConnectedNotified || !agentReady) return

    session.peerConnectedNotified = true
    try {
      void Promise.resolve(voiceHandler?.onPeerConnected?.(ctx)).catch((error: unknown) => {
        console.error(`[session ${peerId}] voiceHandler.onPeerConnected failed:`, error)
      })
    } catch (error: unknown) {
      console.error(`[session ${peerId}] voiceHandler.onPeerConnected failed:`, error)
    }
  }

  /**
   * Starts VoiceAgent only when SCTP transport and control DataChannel are both ready.
   * Defers native agent work until the control DC is open so SCTP is not starved under load.
   */
  private maybeStartAgentWhenTransportReady(peerId: string, session: ClientSession): void {
    if (this.sessionMode === 'data-only') return
    if (
      session.agentStarted ||
      session.agentStartInProgress ||
      (!session.agent && !session.realtimeAgent) ||
      !session.inboundPromise
    ) {
      return
    }
    if (session.pc.connectionState !== 'connected') return
    if (session.answerMode) {
      // The agent's first output (greeting) waits for the outbound gate.
      if (session.outboundGateClosed) return
    } else if (session.controlChannel?.readyState !== 'open') {
      return
    }

    const inboundPromise = session.inboundPromise
    delete session.inboundPromise
    void this.startAgentSession(peerId, inboundPromise).catch((error: unknown) => {
      const secrets = session.realtimeSecrets ?? []
      const message = this.redactedErrorText(error, secrets)
      console.error(
        `Failed to start VoiceAgent session=${this.signaling.room} peer=${peerId}: ${message}`,
      )
      this.notifyRealtimeStartFailed(peerId, session, message)
    })
  }

  /** Error text with the given secrets and key-like values removed, cut to 500 characters. */
  private redactedErrorText(error: unknown, secrets: Array<string | undefined>): string {
    const text = error instanceof Error ? error.message : String(error)
    return redactSecrets(text, secrets)
  }

  /**
   * Realtime only: tells the handler a start failed, with this peer's own context. Skipped when
   * the peer left or was replaced meanwhile. A throw or rejection of the hook is logged only.
   */
  private notifyRealtimeStartFailed(peerId: string, session: ClientSession, message: string): void {
    if (!session.realtimeAgent) return
    if (this.sessions.get(peerId) !== session) return
    // No mic track arrived: the vendor start was never tried and the host closes this peer itself.
    if (!session.inboundTrack) return
    const handler = this.options.realtimeHandler
    if (!handler?.onRealtimeStartFailed) return
    const ctx = this.createSessionContext(
      peerId,
      undefined,
      session.controlChannel,
      session.syncChannel,
      session.pc,
    )
    const report = (error: unknown) => {
      console.error(
        `[voice ${peerId}] realtimeHandler.onRealtimeStartFailed failed: ${this.redactedErrorText(error, session.realtimeSecrets ?? [])}`,
      )
    }
    try {
      void Promise.resolve(handler.onRealtimeStartFailed(ctx, { message })).catch(report)
    } catch (error: unknown) {
      report(error)
    }
  }

  private async startAgentSession(
    peerId: string,
    inboundPromise: Promise<RemoteAudioTrack>,
  ): Promise<void> {
    const session = this.sessions.get(peerId)
    if (
      !session ||
      session.agentStarted ||
      session.agentStartInProgress ||
      (!session.agent && !session.realtimeAgent) ||
      !session.agentOut
    ) {
      return
    }
    session.agentStartInProgress = true
    const realtimeAgent = session.realtimeAgent
    const adopted = session.adoptedParkDeadline !== undefined

    let agentRunning = false
    try {
      session.inboundTrack = await inboundPromise
      const live = this.sessions.get(peerId)
      if (!live || live !== session || (!session.agent && !realtimeAgent) || !session.agentOut) {
        return
      }

      let inboundTrack = session.inboundTrack
      let pcOutbound = session.agentOut
      let agentOutbound = session.agentOut

      const mixer = this.ensureClientMixer()
      if (mixer) this.registerMixPeer(mixer, peerId)

      if (this.options.wrapAudioTracks && pcOutbound) {
        const wrapped = await this.options.wrapAudioTracks({
          sessionId: this.signaling.room,
          peerId,
          inbound: inboundTrack,
          outbound: pcOutbound,
        })
        if (wrapped.inbound !== undefined) {
          inboundTrack = wrapped.inbound
          session.inboundTrack = inboundTrack
        }
        pcOutbound = wrapped.outbound
        session.agentOut = pcOutbound
        agentOutbound = pcOutbound
      }

      // Native inbound loop: Rust reads, mixes and feeds the agent. Only when nothing in JS
      // wraps `readSample` (a wrapper needs every frame and keeps the JS loop).
      let nativeInbound: false | { mixGraph?: AudioMixGraph; participantId: string } = false
      if (
        inboundTrack instanceof RemoteAudioTrack &&
        inboundTrack.readSample === RemoteAudioTrack.prototype.readSample &&
        process.env.NWR_NATIVE_INBOUND !== '0'
      ) {
        const graph = mixer?.getGraph()
        if (!mixer) {
          nativeInbound = { participantId: peerId }
        } else if (
          typeof (graph as Partial<AudioMixGraph> | undefined)?.getNativeGraph === 'function'
        ) {
          nativeInbound = { mixGraph: graph as AudioMixGraph, participantId: peerId }
        }
      }
      if (mixer && !nativeInbound) {
        if (
          inboundTrack &&
          typeof (inboundTrack as { readSample?: unknown }).readSample === 'function'
        ) {
          inboundTrack = mixer.wrapInboundTrack(
            peerId,
            inboundTrack as Parameters<ClientAudioMixer['wrapInboundTrack']>[1],
          )
          session.inboundTrack = inboundTrack
        }
      }

      if (mixer && pcOutbound) {
        session.agentTtsOut = mixer.createTtsSidecar(peerId)
        agentOutbound = session.agentTtsOut
        mixer.startMixPump(peerId, pcOutbound)
      } else if (pcOutbound) {
        this.audioClips.registerDirectOutbound(peerId, pcOutbound)
        this.audioClips.wireDirectOutboundTee(peerId, pcOutbound)
      }

      if (realtimeAgent) {
        // One writer per track: the kick frame is written (and awaited) strictly before the
        // native agent attaches to the outbound track, so the two writes cannot overlap. With a
        // mixer the mix pump already writes the PC track and keeps RTP primed, so it is skipped.
        if (!mixer) await session.agentOut.writeSample(createKickFrame(), PCM_KICK_DURATION_MS)
        if (adopted) {
          await this.resumeRealtimeAgent(peerId, session, realtimeAgent, {
            inboundTrack: inboundTrack as RemoteAudioTrack,
            outboundTrack: agentOutbound!,
            nativeInbound,
          })
          return
        }
        await this.attachAndStartRealtimeAgent(peerId, session, realtimeAgent, {
          inboundTrack: inboundTrack as RemoteAudioTrack,
          outboundTrack: agentOutbound!,
          nativeInbound,
        })
        agentRunning = true
        if (this.sessions.get(peerId) !== session) return
        session.agentStarted = true
        this.log(`[voice ${peerId}] RealtimeVoiceAgent started — speech-to-speech`)
        this.maybeNotifyPeerLifecycle(peerId, session)
        return
      }
      const pipelineAgent = session.agent!

      await pipelineAgent.attach({
        inboundTrack,
        outboundTrack: agentOutbound!,
        // Omitted when the host wrapped `readSample`: the agent then sees an overridden
        // `readSample` and keeps the JS loop.
        ...(nativeInbound ? { nativeInbound } : {}),
      })

      const startCtx = this.options.resolveVoiceAgentSessionContext?.({
        sessionId: this.signaling.room,
        peerId,
      })
      // Teardown may have run while attach awaited. Starting now would leak a running agent that
      // teardown already treated as never started. No await between this check and the call.
      if (this.sessions.get(peerId) !== session) return
      const startCall =
        startCtx !== undefined ? pipelineAgent.start(startCtx) : pipelineAgent.start()
      session.agentStartSettled = startCall.then(
        () => 'ok' as const,
        () => 'failed' as const,
      )
      await startCall
      agentRunning = true

      // Teardown removed the session while start ran. It waits for start (agentStartSettled)
      // and stops the agent itself; a second stop here would race it into NotRunning.
      if (this.sessions.get(peerId) !== session) return

      session.unwireSpeechForward?.()
      session.unwireSpeechForward = this.wireSpeechEvents(peerId, session)

      await session.agentOut.writeSample(createKickFrame(), PCM_KICK_DURATION_MS)
      session.agentStarted = true
      this.appliedSttEnabled.set(peerId, this.explicitSttEnabled.get(peerId) ?? true)
      this.log(`[voice ${peerId}] VoiceAgent started — mic → STT, TTS → browser`)
      this.maybeNotifyPeerLifecycle(peerId, session)
    } catch (error) {
      if (realtimeAgent && adopted) {
        // Teardown took the agent back (park or stop) while the resume ran: it is not ours.
        if (session.realtimeAgent !== realtimeAgent) return
        await this.failRealtimeResume(peerId, session, realtimeAgent, error)
        return
      }
      if (agentRunning && !session.agentStarted) {
        session.unwireSpeechForward?.()
        session.unwireSpeechForward = undefined
        await (session.agent ?? realtimeAgent)?.stop().catch(() => undefined)
      }
      throw error
    } finally {
      session.agentStartInProgress = false
    }
  }

  /**
   * Realtime mode, adopted agent: continues the running session on the new tracks. Its event loop
   * still runs from the first start, so none is started here.
   */
  private async resumeRealtimeAgent(
    peerId: string,
    session: ClientSession,
    agent: RealtimeVoiceAgent,
    tracks: {
      inboundTrack: RemoteAudioTrack
      outboundTrack: LocalAudioTrack
      nativeInbound: false | { mixGraph?: AudioMixGraph; participantId: string }
    },
  ): Promise<void> {
    // Teardown may have run while earlier steps awaited; it owns the agent then.
    if (this.sessions.get(peerId) !== session) return
    const native = tracks.nativeInbound
    await agent.resume({
      outboundTrack: tracks.outboundTrack,
      inboundTrack: tracks.inboundTrack,
      inboundMode: native ? 'native' : 'js',
      ...(native && native.mixGraph
        ? { mixGraph: native.mixGraph, participantId: native.participantId }
        : {}),
    })
    if (this.sessions.get(peerId) !== session) return
    session.adoptedParkDeadline = undefined
    session.agentStarted = true
    this.log(`[voice ${peerId}] RealtimeVoiceAgent resumed — conversation kept`)
    this.maybeNotifyPeerLifecycle(peerId, session)
    try {
      this.options.realtimeHandler?.onRealtimeResumed?.(peerId, agent)
    } catch (error: unknown) {
      console.error(`[voice ${peerId}] realtimeHandler.onRealtimeResumed failed:`, error)
    }
  }

  /** The adopted agent could not continue on the new connection: stop it, keep the peer. */
  private async failRealtimeResume(
    peerId: string,
    session: ClientSession,
    agent: RealtimeVoiceAgent,
    error: unknown,
  ): Promise<void> {
    // Reported while the session still holds the agent (the hook needs it). A close that the
    // handler asks for is queued, so it runs after the agent has left the session here.
    this.reportRealtimeResumeFailed(peerId, session, error)
    session.realtimeAgent = undefined
    session.adoptedParkDeadline = undefined
    await this.stopDetachedRealtimeAgent(peerId, agent, session.realtimeSecrets ?? [])
  }

  private reportRealtimeResumeFailed(peerId: string, session: ClientSession, error: unknown): void {
    const message = this.redactedErrorText(error, session.realtimeSecrets ?? [])
    console.error(
      `[voice ${peerId}] speech-to-speech resume failed (session=${this.signaling.room}): ${message}`,
    )
    this.notifyRealtimeStartFailed(peerId, session, message)
  }

  /**
   * Whether a signaling join may continue its peer id's parked conversation: only when the server
   * matched the peer key of an earlier join. Peer ids are known to everyone in the room, so any
   * other join could be somebody else and gets a new session. A re-offer to the socket that is
   * still joined needs no proof.
   */
  private mayJoinClaimParkedAgent(info: PeerJoinedInfo | undefined): boolean {
    return info?.peerKeyVerified === true
  }

  /**
   * Takes a running realtime agent out of `session` and keeps it for the peer's reconnect. Returns
   * `false` (session unchanged) when the agent has to be stopped instead. Synchronous, and called
   * before the peer connection closes: no audio reaches the old track afterwards.
   */
  private parkRealtimeAgent(peerId: string, session: ClientSession): boolean {
    const agent = session.realtimeAgent
    const adoptedDeadline = session.adoptedParkDeadline
    if (
      !agent ||
      !(this.realtimeParkMs > 0) ||
      this.hostClosing ||
      session.answerMode ||
      session.clientHangup ||
      (!session.agentStarted && adoptedDeadline === undefined) ||
      (adoptedDeadline !== undefined && adoptedDeadline <= Date.now()) ||
      !agent.isRunning()
    ) {
      return false
    }
    try {
      agent.detachMedia()
    } catch (error: unknown) {
      console.error(
        `[voice ${peerId}] detachMedia failed — stopping the agent: ${this.redactedErrorText(error, session.realtimeSecrets ?? [])}`,
      )
      return false
    }
    void this.stopParkedRealtimeAgent(peerId)
    const parked: ParkedRealtimeAgent = {
      agent,
      secrets: session.realtimeSecrets ?? [],
      deadline: adoptedDeadline,
      windowEnd:
        session.transportDownSince === undefined
          ? undefined
          : session.transportDownSince + this.transportDisconnectGraceMs + this.realtimeParkMs,
      onClosed: () => {
        if (this.parkedRealtime.get(peerId) !== parked) return
        this.log(`[voice ${peerId}] parked speech-to-speech session ended`)
        void this.stopParkedRealtimeAgent(peerId)
        this.onRealtimeParkEnded?.(false)
      },
    }
    session.realtimeAgent = undefined
    session.adoptedParkDeadline = undefined
    this.parkedRealtime.set(peerId, parked)
    agent.on('closed', parked.onClosed)
    return true
  }

  /** Starts the park time once the old peer is gone (its teardown is bounded). */
  private armRealtimeParkTimer(peerId: string): void {
    const parked = this.parkedRealtime.get(peerId)
    if (!parked || parked.timer) return
    parked.deadline ??= Math.max(Date.now() + this.realtimeParkMs, parked.windowEnd ?? 0)
    const remainingMs = Math.max(0, parked.deadline - Date.now())
    this.log(`[voice ${peerId}] speech-to-speech session kept for a reconnect for ${remainingMs}ms`)
    parked.timer = setTimeout(() => {
      if (this.parkedRealtime.get(peerId) !== parked) return
      this.log(`[voice ${peerId}] no reconnect — stopping the kept speech-to-speech session`)
      void this.stopParkedRealtimeAgent(peerId)
      this.onRealtimeParkEnded?.(true)
    }, remainingMs)
  }

  /**
   * Longest time in ms that an agent is still kept for a reconnect; 0 when none is. For
   * {@link SessionPod}, which keeps the slot open that long.
   * @internal
   */
  realtimeParkRemainingMs(): number {
    const now = Date.now()
    let remaining = 0
    for (const parked of this.parkedRealtime.values()) {
      remaining = Math.max(remaining, (parked.deadline ?? now + this.realtimeParkMs) - now)
    }
    return remaining
  }

  private unparkRealtimeAgent(peerId: string): ParkedRealtimeAgent | undefined {
    const parked = this.parkedRealtime.get(peerId)
    if (!parked) return undefined
    this.parkedRealtime.delete(peerId)
    if (parked.timer) clearTimeout(parked.timer)
    parked.agent.off('closed', parked.onClosed)
    return parked
  }

  /** Hands the parked agent to the caller, which owns it from here on. */
  private adoptParkedRealtimeAgent(
    peerId: string,
  ): { agent: RealtimeVoiceAgent; deadline: number; secrets: string[] } | undefined {
    const parked = this.parkedRealtime.get(peerId)
    if (!parked) return undefined
    if (!parked.agent.isRunning()) {
      void this.stopParkedRealtimeAgent(peerId)
      return undefined
    }
    this.unparkRealtimeAgent(peerId)
    this.log(`[voice ${peerId}] reconnect continues the kept speech-to-speech session`)
    return {
      agent: parked.agent,
      deadline: parked.deadline ?? Date.now() + this.realtimeParkMs,
      secrets: parked.secrets,
    }
  }

  private async stopParkedRealtimeAgent(peerId: string): Promise<void> {
    const parked = this.unparkRealtimeAgent(peerId)
    if (parked) await this.stopDetachedRealtimeAgent(peerId, parked.agent, parked.secrets)
  }

  /** Bounded stop of an agent that no session owns; never rejects. */
  private stopDetachedRealtimeAgent(
    peerId: string,
    agent: RealtimeVoiceAgent,
    secrets: string[],
  ): Promise<void> {
    const stop = awaitAgentStopped(agent, PEER_NATIVE_CLOSE_TIMEOUT_MS)
      .then((result) => {
        if (result.status === 'ok') return
        console.error(
          `[voice ${peerId}] stop of a detached speech-to-speech session ${result.status} (session=${this.signaling.room})${result.error === undefined ? '' : `: ${this.redactedErrorText(result.error, secrets)}`}`,
        )
      })
      .finally(() => {
        this.parkedRealtimeStops.delete(stop)
      })
    this.parkedRealtimeStops.add(stop)
    return stop
  }

  /**
   * Realtime mode: wires event forwarding (before start, so `session_started` is seen), attaches
   * the outbound track and starts the agent with the native inbound reader (and the mix graph
   * when the host has a native one).
   */
  private async attachAndStartRealtimeAgent(
    peerId: string,
    session: ClientSession,
    agent: RealtimeVoiceAgent,
    tracks: {
      inboundTrack: RemoteAudioTrack
      outboundTrack: LocalAudioTrack
      /** Same decision as the pipeline: native reader, or the SDK's JS read loop. */
      nativeInbound: false | { mixGraph?: AudioMixGraph; participantId: string }
    },
  ): Promise<void> {
    const handler = this.options.realtimeHandler?.onRealtimeEvent
    if (handler) {
      const events = agent.events()
      void (async () => {
        for (;;) {
          const next = await events.next().catch(() => ({ done: true as const, value: undefined }))
          if (next.done) return
          try {
            handler.call(this.options.realtimeHandler, peerId, next.value, agent)
          } catch (error: unknown) {
            console.error(`[voice ${peerId}] realtimeHandler.onRealtimeEvent failed:`, error)
          }
        }
      })()
    }
    agent.attach({ outboundTrack: tracks.outboundTrack })
    // Teardown may have run while earlier steps awaited; starting now would leak a running agent.
    if (this.sessions.get(peerId) !== session) return
    const native = tracks.nativeInbound
    const startCall = agent.start({
      inboundTrack: tracks.inboundTrack,
      inboundMode: native ? 'native' : 'js',
      ...(native && native.mixGraph
        ? { mixGraph: native.mixGraph, participantId: native.participantId }
        : {}),
    })
    session.agentStartSettled = startCall.then(
      () => 'ok' as const,
      () => 'failed' as const,
    )
    await startCall
  }

  private createSessionContext(
    peerId: string,
    agent: VoiceAgent | undefined,
    controlChannel: RTCDataChannel | undefined,
    syncChannel: RTCDataChannel | undefined,
    pc: RTCPeerConnection,
  ): VoiceSessionContext {
    const sendBinary = (data: Buffer | Uint8Array, channel: DataChannelKind = 'sync') => {
      const target =
        channel === 'sync' && syncChannel?.readyState === 'open'
          ? syncChannel
          : controlChannel?.readyState === 'open'
            ? controlChannel
            : null
      if (!target) return
      target.send(data)
    }
    return {
      peerId,
      roomId: this.signaling.room,
      agent,
      speak: (text: string, options?) => {
        if (!agent) return Promise.resolve()
        const live = this.sessions.get(peerId)
        if (live?.answerMode && live.outboundGateClosed) {
          live.ttsDroppedBeforeGate = (live.ttsDroppedBeforeGate ?? 0) + 1
          this.log(`[voice ${peerId}] tts dropped before outbound gate`)
          return Promise.resolve()
        }
        const trimmed = text.trim()
        if (trimmed.length > 0 && controlChannel?.readyState === 'open') {
          controlChannel.send(
            JSON.stringify(agentSpeakToControlMessage(trimmed, { ts: new Date().toISOString() })),
          )
        }
        return agent.sendTextToTTS(text, options)
      },
      sendToClient: (payload: unknown) => {
        if (controlChannel?.readyState !== 'open') return
        controlChannel.send(JSON.stringify(payload))
      },
      flushToClient: () =>
        controlChannel ? flushVoiceControlChannel(controlChannel) : Promise.resolve(true),
      sendBinaryToClient: (data, channel) => sendBinary(data, channel),
      // Captures this session's pc (not a peerId lookup) so a replacement session never leaks in
      // and the context still works from the disconnect hook after the session leaves the map.
      getInboundAudioStats: (options) => readInboundAudioStats(pc, options),
    }
  }

  private wireSyncChannel(
    peerId: string,
    session: ClientSession,
    syncChannel: RTCDataChannel,
  ): () => void {
    const onDataChannelBinary = this.options.voiceHandler?.onDataChannelBinary
    if (!onDataChannelBinary) {
      return () => undefined
    }
    const ctx = this.createSessionContext(
      peerId,
      session.agent,
      session.controlChannel,
      syncChannel,
      session.pc,
    )
    const previousOnMessage = syncChannel.onmessage
    syncChannel.onmessage = (event) => {
      previousOnMessage?.(event)
      if (typeof event.data === 'string') return
      const binary =
        event.data instanceof ArrayBuffer
          ? Buffer.from(event.data)
          : Buffer.isBuffer(event.data)
            ? event.data
            : Buffer.from(event.data as Uint8Array)
      this.callAppHandler(peerId, session, 'onDataChannelBinary', () =>
        onDataChannelBinary(ctx, binary, 'sync'),
      )
    }
    return () => {
      syncChannel.onmessage = previousOnMessage
    }
  }

  /**
   * Forwards speech events to the browser and invokes {@link VoiceAgentSessionHostOptions.voiceHandler}.
   */
  private wireSpeechEvents(peerId: string, session: ClientSession): () => void {
    const voiceHandler = this.options.voiceHandler
    if (!session.agent) {
      return () => undefined
    }
    const agent = session.agent

    const ctx = voiceHandler?.onSpeechEvent
      ? this.createSessionContext(
          peerId,
          agent,
          session.controlChannel,
          session.syncChannel,
          session.pc,
        )
      : undefined
    let active = true

    const forward = async (): Promise<void> => {
      for await (const event of agent.speechEvents()) {
        if (!active) break
        if (this.options.ttsBroadcast && !this.onBroadcastSpeechEvent(peerId, session, event)) {
          continue
        }
        if (event.type === SPEECH_EVENT_TYPE.bargeIn && session.bargeFlushesTts) {
          this.discardMixerTts(peerId)
        }
        this.sendSpeechEventToControlChannel(session.controlChannel, event)
        if (ctx && voiceHandler?.onSpeechEvent) {
          void Promise.resolve(voiceHandler.onSpeechEvent(ctx, event)).catch((error: unknown) => {
            console.error(`[voice ${peerId}] voiceHandler.onSpeechEvent failed:`, error)
          })
        }
      }
    }
    guard(forward(), (error) => {
      console.error(
        `[voice ${truncate(peerId, GUARD_PEER_ID_MAX)}] speech event forward failed: ${describeError(error)}`,
      )
    })

    return () => {
      active = false
    }
  }

  /** Current `ttsBroadcast` speaker peer, or `null`. */
  private ttsSourcePeer(): string | null {
    return this.clientMixer?.ttsBroadcastStats().source ?? null
  }

  /** Current `ttsBroadcast` audience (`'all'` when there is no source). */
  private ttsAudience(): TtsAudience {
    return this.clientMixer?.ttsBroadcastStats().audience ?? 'all'
  }

  /**
   * `ttsBroadcast` (N4): keeps listeners' shared-reply flags in step with the speaker's playback,
   * and turns a listener's `barge_in` into a flush of the speaker's reply for everyone. Returns
   * `false` when the event must not be forwarded (a `barge_in` of the speaker caused by that
   * host flush), so each interrupt is reported once, by the listener that barged in.
   */
  private onBroadcastSpeechEvent(
    peerId: string,
    session: ClientSession,
    event: SpeechEvent,
  ): boolean {
    const source = this.ttsSourcePeer()
    if (source == null) return true
    // 'self' audience: the reply is private to the source. No listener carries the shared-reply
    // flag and no listener's barge flushes it; only the source's own native barge-in can.
    const sharedWithListeners = this.ttsAudience() === 'all'
    if (peerId === source) {
      if (event.type === SPEECH_EVENT_TYPE.agentSpeakingStart) {
        session.hostFlushesPending = 0
        session.sharedBargeTaken = false
        if (sharedWithListeners) this.setListenersSharedReply(source, true)
      } else if (event.type === SPEECH_EVENT_TYPE.agentSpeakingEnd) {
        this.setListenersSharedReply(source, false)
      } else if (
        event.type === SPEECH_EVENT_TYPE.bargeIn &&
        (session.hostFlushesPending ?? 0) > 0
      ) {
        session.hostFlushesPending = (session.hostFlushesPending ?? 0) - 1
        return false
      }
      return true
    }
    if (
      sharedWithListeners &&
      event.type === SPEECH_EVENT_TYPE.bargeIn &&
      session.bargeFlushesTts
    ) {
      const speaker = this.sessions.get(source)
      // One interrupt per shared reply: a second listener's barge on it is dropped.
      if (speaker?.sharedBargeTaken) return false
      if (speaker) speaker.sharedBargeTaken = true
      this.setListenersSharedReply(source, false)
      // Stop what every listener hears now; then cancel the speaker's pending synthesis.
      this.clientMixer?.discardQueuedTts(source)
      if (speaker?.agent) {
        speaker.hostFlushesPending = (speaker.hostFlushesPending ?? 0) + 1
        void speaker.agent.flushTts().catch((error: unknown) => {
          console.error(`[voice ${source}] shared barge flush failed:`, error)
        })
      }
    }
    return true
  }

  /** Sets the shared-reply flag on every voice agent of this host except `except` (`null` = all). */
  private setListenersSharedReply(except: string | null, active: boolean): void {
    for (const [id, other] of this.sessions) {
      const agent = other.agent
      if (id === except || !agent) continue
      // Each native call is its own task: chain per agent so start/end never land reversed.
      other.sharedReplyChain = (other.sharedReplyChain ?? Promise.resolve())
        .then(() => agent.setSharedReplyActive(active))
        .catch((error: unknown) => {
          console.error(`[voice ${id}] setSharedReplyActive failed:`, error)
        })
    }
  }

  /** The config for one peer's agent: the per-peer option, else the project config. */
  private resolveVoiceConfigForPeer(peerId: string): VoiceAgentConfig {
    // Pipeline mode only (the constructor guarantees `voiceConfig` outside realtime mode).
    const projectConfig = this.options.voiceConfig as VoiceAgentConfig
    const fn = this.options.voiceConfigForPeer
    if (!fn) return projectConfig
    try {
      return fn({ sessionId: this.signaling.room, peerId }) ?? projectConfig
    } catch {
      this.log(
        `[voice ${peerId}] voiceConfigForPeer threw; using the project voice config (session=${this.signaling.room})`,
      )
      return projectConfig
    }
  }

  private isRealtimeMode(): boolean {
    return (
      this.options.realtimeConfig !== undefined || this.options.realtimeConfigForPeer !== undefined
    )
  }

  /** Realtime config for one peer: the per-peer option, else `realtimeConfig`. */
  private async resolveRealtimeConfigForPeer(peerId: string): Promise<RealtimeVoiceAgentConfig> {
    const base = this.options.realtimeConfig
    const fn = this.options.realtimeConfigForPeer
    if (!fn) return base as RealtimeVoiceAgentConfig
    try {
      const resolved = await fn({ sessionId: this.signaling.room, peerId })
      const config = resolved ?? base
      if (!config)
        throw new Error('realtimeConfigForPeer returned no config and realtimeConfig is not set')
      return config
    } catch (error: unknown) {
      if (!base) throw error
      this.log(
        `[voice ${peerId}] realtimeConfigForPeer threw; using the project realtime config (session=${this.signaling.room})`,
      )
      return base
    }
  }

  /**
   * The realtime (speech-to-speech) agent of a peer, also while it waits for the peer to reconnect;
   * `undefined` in pipeline mode or without such a peer.
   */
  getRealtimeAgent(peerId: string): RealtimeVoiceAgent | undefined {
    return this.sessions.get(peerId)?.realtimeAgent ?? this.parkedRealtime.get(peerId)?.agent
  }

  /**
   * Whether the peer is registered, `connected` and not in the transport-disconnect grace. `false`
   * for an unknown peer. It can stay `true` for some seconds after the page was reloaded (the
   * transport is only noticed as lost later); combine it with {@link isPeerSignalingJoined}.
   */
  isPeerTransportUp(peerId: string): boolean {
    const session = this.sessions.get(peerId)
    return (
      session !== undefined &&
      !session.closingLocally &&
      session.pc.connectionState === 'connected' &&
      session.transportDownSince === undefined
    )
  }

  /**
   * Whether the peer is registered and its signaling is still joined (no `peer-left` since its last
   * join or signaling resume). `false` for an unknown peer.
   */
  isPeerSignalingJoined(peerId: string): boolean {
    const session = this.sessions.get(peerId)
    return session !== undefined && session.signalingLeft !== true
  }

  /** Manual `flushTts()` emits no barge_in, so the host discards the mix queue itself. */
  private wrapAgentFlushTts(peerId: string, agent: VoiceAgent): void {
    const nativeFlushTts = agent.flushTts.bind(agent)
    agent.flushTts = async () => {
      await nativeFlushTts()
      this.discardMixerTts(peerId)
    }
  }

  /** Barge-in or manual flush stopped the agent reply: its TTS still queued in the client mix pump must not play. */
  private discardMixerTts(peerId: string): void {
    const mixer = this.clientMixer
    if (!mixer || !mixer.listRegisteredPeers().includes(peerId)) return
    mixer.discardQueuedTts(peerId)
  }

  private sendSpeechEventToControlChannel(
    channel: RTCDataChannel | undefined,
    event: SpeechEvent,
  ): void {
    if (!channel) return
    if (this.options.speechEventFilter && !this.options.speechEventFilter(event)) return
    if (channel.readyState !== 'open') return
    channel.send(
      JSON.stringify(speechEventToControlMessage(event, { ts: new Date().toISOString() })),
    )
  }

  private async onAnswerReceived(peerId: string, sdp: RTCSessionDescriptionInit): Promise<void> {
    const session = this.sessions.get(peerId)
    if (!session) {
      console.warn(`[voice ${peerId}] answer received but no session yet`)
      return
    }
    // The caller is back: applying the answer may take longer than the rest of the limit.
    session.answerReceived = true
    this.clearReofferAnswerTimer(session)
    if (!session.offerSent) {
      session.pendingAnswer = sdp
      return
    }
    await this.applyAnswer(peerId, sdp)
  }

  private clearMicTrackTimer(session: ClientSession): void {
    if (session.micTrackTimer !== undefined) {
      clearTimeout(session.micTrackTimer)
      session.micTrackTimer = undefined
    }
  }

  private startMicTrackTimer(peerId: string, session: ClientSession): void {
    this.clearMicTrackTimer(session)
    session.micTrackTimer = setTimeout(() => {
      session.rejectMicTrack?.(
        new Error(
          `timed out waiting for mic track from ${peerId} (check ICE — use http://127.0.0.1 and WEBRTC_NAT_1TO1_IPS=127.0.0.1 on the server)`,
        ),
      )
      session.rejectMicTrack = undefined
      session.resolveMicTrack = undefined
    }, 30_000)
  }

  private async applyAnswer(peerId: string, sdp: RTCSessionDescriptionInit): Promise<void> {
    const session = this.sessions.get(peerId)
    if (!session) return
    try {
      await session.pc.setRemoteDescription(new RTCSessionDescription(sdp))
      session.remoteDescriptionSet = true
      this.clientMixer?.setListenerReceivesStereo(peerId, opusStereoPreference(sdp.sdp))
      for (const candidate of session.pendingIce) {
        if (session.closingLocally || this.sessions.get(peerId) !== session) return
        await this.addIceToPc(peerId, session, candidate)
      }
      session.pendingIce = []
      const tag = this.sessionMode === 'data-only' ? 'data' : 'voice'
      this.log(`[${tag} ${peerId}] answer applied, connectionState=${session.pc.connectionState}`)
      this.noteAnswerApplied(peerId, session)
    } catch (error: unknown) {
      console.error(`Failed to apply answer from ${peerId}:`, error)
      this.voidCloseClient(peerId, session, { park: session.adoptedParkDeadline !== undefined })
    }
  }

  private async addRemoteIce(peerId: string, candidate: RTCIceCandidateInit): Promise<void> {
    const session = this.sessions.get(peerId)
    if (!session || !candidate.candidate) return
    if (!session.remoteDescriptionSet) {
      if (session.pendingIce.length >= VoiceAgentSessionHost.PENDING_ICE_MAX) {
        // Dropped like a refused candidate: same log policy, and the 8th closes the peer.
        this.onRemoteIceRejected(
          peerId,
          session,
          candidate,
          new Error(`pre-answer candidate queue full (${VoiceAgentSessionHost.PENDING_ICE_MAX})`),
        )
        return
      }
      session.pendingIce.push(candidate)
      return
    }
    await this.addIceToPc(peerId, session, candidate)
  }

  /**
   * Candidates queued per peer before its answer is applied. Real clients send a handful (one per
   * local interface and server); far beyond that is a flood, and the overflow is refused.
   */
  private static readonly PENDING_ICE_MAX = 64
  /** Remote ICE refusals logged per peer before the rest are only counted. */
  private static readonly REMOTE_ICE_REJECT_LOG_LIMIT = 3
  /** Remote ICE refusals after which the peer is closed, so a flood cannot spin. */
  private static readonly REMOTE_ICE_REJECT_CLOSE_AFTER = 8

  /** Adds one remote candidate; a refusal is counted and logged per peer, never thrown. */
  private async addIceToPc(
    peerId: string,
    session: ClientSession,
    candidate: RTCIceCandidateInit,
  ): Promise<void> {
    try {
      await session.pc.addIceCandidate(new RTCIceCandidate(candidate))
    } catch (error: unknown) {
      this.onRemoteIceRejected(peerId, session, candidate, error)
    }
  }

  /** Metadata-only log (first 64 chars of the candidate), rate-limited; closes the peer at the limit. */
  private onRemoteIceRejected(
    peerId: string,
    session: ClientSession,
    candidate: RTCIceCandidateInit,
    error: unknown,
  ): void {
    const count = (session.iceRejectCount ?? 0) + 1
    session.iceRejectCount = count
    const tag = this.sessionMode === 'data-only' ? 'data' : 'voice'
    const id = truncate(peerId, GUARD_PEER_ID_MAX)
    if (count <= VoiceAgentSessionHost.REMOTE_ICE_REJECT_LOG_LIMIT) {
      const text = typeof candidate.candidate === 'string' ? candidate.candidate : ''
      this.log(
        `[${tag} ${id}] remote ICE candidate rejected (n=${count}): ${describeError(error)} candidate_prefix=${JSON.stringify(text.slice(0, 64))}`,
      )
    }
    if (count === VoiceAgentSessionHost.REMOTE_ICE_REJECT_CLOSE_AFTER) {
      this.log(`[${tag} ${id}] ${count} remote ICE candidates rejected — closing peer`)
      this.voidCloseClient(peerId, session)
    }
  }

  /**
   * Runs an application handler on peer input. A throw or rejection is logged once per peer
   * (metadata only) and the peer stays connected: an application bug is not the peer's fault.
   */
  private callAppHandler(
    peerId: string,
    session: ClientSession,
    name: string,
    fn: () => unknown,
  ): void {
    guardCall(fn, (error) => {
      if (session.handlerErrorLogged) return
      session.handlerErrorLogged = true
      console.error(
        `[session ${truncate(peerId, GUARD_PEER_ID_MAX)}] voiceHandler.${name} failed: ${describeError(error)} (later handler errors for this peer are not logged)`,
      )
    })
  }

  /** Wraps the control channel `onmessage` so a `client_hangup` message closes the peer at once. */
  private installClientHangupInterceptor(
    peerId: string,
    session: ClientSession,
    channel: RTCDataChannel,
  ): void {
    const wired = channel.onmessage
    channel.onmessage = (event) => {
      if (isClientHangupMessage(event.data)) {
        session.clientHangup = true
        this.log(`[voice ${peerId}] client hung up — closing peer`)
        this.voidCloseClient(peerId, session)
        return
      }
      wired?.call(channel, event)
    }
  }

  private peerCloseReason(session: ClientSession): PeerDisconnectReason {
    if (session.clientHangup) return 'hangup'
    if (session.connectPhaseExpired) return session.connectPhaseExpired
    return session.transportExpired ? 'transport' : 'other'
  }

  private clearReofferAnswerTimer(session: ClientSession): void {
    if (session.reofferAnswerTimer) {
      clearTimeout(session.reofferAnswerTimer)
      session.reofferAnswerTimer = undefined
    }
  }

  private clearConnectPhaseTimers(session: ClientSession): void {
    this.clearReofferAnswerTimer(session)
    if (session.answerTimer) {
      clearTimeout(session.answerTimer)
      session.answerTimer = undefined
    }
    if (session.connectTimer) {
      clearTimeout(session.connectTimer)
      session.connectTimer = undefined
    }
  }

  /** Bounds offer → answer applied; see `answerTimeoutMs`. Re-armed for every offer sent. */
  private armAnswerTimer(peerId: string, session: ClientSession): void {
    if (session.answerTimer) {
      clearTimeout(session.answerTimer)
      session.answerTimer = undefined
    }
    const timeoutMs = session.answerTimeoutMsOverride ?? this.answerTimeoutMs
    if (!(timeoutMs > 0) || session.remoteDescriptionSet) return
    session.answerTimer = setTimeout(() => {
      session.answerTimer = undefined
      if (session.remoteDescriptionSet) return
      this.expireConnectPhase(peerId, session, 'answer-timeout', timeoutMs)
    }, timeoutMs)
  }

  /**
   * A server re-offer took over a kept speech-to-speech agent: without an answer the agent ends
   * {@link REOFFER_LATE_ANSWER_MS} after its window. A join of the caller has no such limit: some
   * clients answer only after full ICE gathering, and `answerTimeoutMs` bounds them.
   */
  private armReofferAnswerTimer(peerId: string, session: ClientSession): void {
    const deadline = session.adoptedParkDeadline
    if (!session.reoffer || deadline === undefined || session.answerReceived) return
    session.reofferAnswerTimer = setTimeout(
      () => {
        session.reofferAnswerTimer = undefined
        this.closeUnansweredReoffer(peerId, session)
      },
      Math.max(0, deadline + REOFFER_LATE_ANSWER_MS - Date.now()),
    )
  }

  /** Nobody answered the re-offer in time: closes the peer and stops its agent (never parks it). */
  private closeUnansweredReoffer(peerId: string, session: ClientSession): void {
    void this.enqueuePeerOp(peerId, async () => {
      // An answer that arrived while this close was queued wins.
      if (this.hostClosing || this.sessions.get(peerId) !== session || session.answerReceived) {
        return
      }
      this.log(
        `[voice ${peerId}] re-offer not answered ${REOFFER_LATE_ANSWER_MS}ms after the reconnect window — stopping the kept speech-to-speech session (signaling=${session.signalingLeft ? 'left' : 'joined'})`,
      )
      session.connectPhaseExpired = 'answer-timeout'
      await this.closeClientInner(peerId)
      // Next macrotask: a join queued behind this close counts as an active client by then.
      setTimeout(() => {
        if (!this.hostClosing) this.onRealtimeParkEnded?.(true)
      }, 0)
    }).catch((error: unknown) => {
      console.error(`[voice ${peerId}] closing the unanswered re-offer failed:`, error)
    })
  }

  /** Answer applied: the answer bound is met and the connect bound starts; see `connectTimeoutMs`. */
  private noteAnswerApplied(peerId: string, session: ClientSession): void {
    if (session.answerTimer) {
      clearTimeout(session.answerTimer)
      session.answerTimer = undefined
    }
    const base = this.connectTimeoutMs
    // A replacement offered after transport loss may have to wait out the rest of the outage.
    const timeoutMs = session.reoffer && base > 0 ? base + this.transportDisconnectGraceMs : base
    if (!(timeoutMs > 0) || session.connectTimer) return
    if (session.pc.connectionState === 'connected') return
    session.connectTimer = setTimeout(() => {
      session.connectTimer = undefined
      if (session.pc.connectionState === 'connected') return
      this.expireConnectPhase(peerId, session, 'connect-timeout', timeoutMs)
    }, timeoutMs)
  }

  /** The answer or connect bound expired: log the phase (metadata only) and close the peer. */
  private expireConnectPhase(
    peerId: string,
    session: ClientSession,
    phase: ConnectPhaseTimeout,
    afterMs: number,
  ): void {
    if (this.hostClosing || this.sessions.get(peerId) !== session || session.closingLocally) return
    const tag = this.sessionMode === 'data-only' ? 'data' : 'voice'
    const pc = session.pc
    const waitedFor = phase === 'answer-timeout' ? 'no answer' : 'not connected'
    this.log(
      `[${tag} ${peerId}] ${phase}: ${waitedFor} ${afterMs}ms after the ${phase === 'answer-timeout' ? 'offer' : 'answer'} (connection=${pc.connectionState} ice=${pc.iceConnectionState} signaling=${session.signalingLeft ? 'left' : 'joined'}${session.reoffer ? ' reoffer=true' : ''}) — closing peer`,
    )
    session.connectPhaseExpired = phase
    // Same guarded close the transport grace ends in; it also stops the other close timers.
    this.clearTransportDisconnectTimer(session)
    // Only an adopted agent can be running here; it goes back for the rest of its park time.
    this.voidCloseClient(peerId, session, { park: true })
  }

  private clearConnectStallTimer(session: ClientSession): void {
    if (session.connectStallTimer) {
      clearTimeout(session.connectStallTimer)
      session.connectStallTimer = undefined
    }
  }

  /**
   * ICE connected but connectionState is not `connected` yet: the DTLS handshake is still running.
   * The vendored DTLS never times out, so bound it here and close the peer (client reconnects).
   * One timer per peer; cleared on connected/failed/closed and in teardown.
   */
  private armConnectStallTimer(
    peerId: string,
    session: ClientSession,
    opts?: { reoffer?: boolean },
  ): void {
    const reoffer = opts?.reoffer === true
    // A replacement offered after transport loss may have to wait out the rest of the outage.
    const timeoutMs =
      reoffer && this.connectStallTimeoutMs > 0
        ? this.connectStallTimeoutMs + this.transportDisconnectGraceMs
        : this.connectStallTimeoutMs
    if (!(timeoutMs > 0) || session.connectStallTimer) return
    if (session.pc.connectionState === 'connected') return
    session.connectStallTimer = setTimeout(() => {
      session.connectStallTimer = undefined
      if (this.hostClosing || this.sessions.get(peerId) !== session || session.closingLocally) {
        return
      }
      const pc = session.pc
      const connectionState = pc.connectionState
      if (connectionState === 'connected' || connectionState === 'failed') return
      if (connectionState === 'closed') return
      const tag = this.sessionMode === 'data-only' ? 'data' : 'voice'
      const iceState = pc.iceConnectionState
      this.log(
        `[${tag} ${peerId}] connect stalled: ice=${iceState} connectionState=${connectionState} after ${timeoutMs}ms${reoffer ? ' reoffer=true' : ''} — closing peer`,
      )
      try {
        this.options.onConnectStall?.({ peerId, iceState, connectionState, afterMs: timeoutMs })
      } catch (error: unknown) {
        console.error(`[${tag} ${peerId}] onConnectStall failed:`, error)
      }
      // Same terminal close the transport-grace path ends in (releases the slot, closes the pc).
      this.voidCloseClient(peerId, session, { park: true })
    }, timeoutMs)
  }

  private clearTransportDisconnectTimer(session: ClientSession): void {
    if (session.transportDisconnectTimer) {
      clearTimeout(session.transportDisconnectTimer)
      session.transportDisconnectTimer = undefined
    }
    if (session.transportReofferTimer) {
      clearTimeout(session.transportReofferTimer)
      session.transportReofferTimer = undefined
    }
    session.transportDownSince = undefined
  }

  /**
   * Opt-in signaling-only resume. A phone peer (`participantKind: "phone"`) whose signaling
   * socket dropped while media kept flowing re-joins with `resume: true`: keep the PC,
   * VoiceAgent, mixer membership and tracks, send no new offer and fire no disconnect/connect
   * handlers, so the app does not see a leave/join.
   *
   * Opt-in because a browser client re-joins with the same peerId and a NEW peer connection and
   * waits for a fresh offer; for every join without `resume` (or from a browser) the caller
   * replaces the session as before.
   *
   * ICE `disconnected` is kept too: the transport-loss timers already armed for it stay armed
   * (`transportDisconnectGraceMs` closes, `transportReofferAfterMs` re-offers now that signaling
   * is back). No new timer: `peer-left` never tears down a connected peer, it only sets
   * `signalingLeft`.
   */
  private reattachSignalingOnResume(
    peerId: string,
    session: ClientSession,
    info: PeerJoinedInfo | undefined,
  ): boolean {
    if (info?.resume !== true || info.participantKind !== 'phone') return false
    if (session.clientHangup || session.closingLocally) return false
    const pc = session.pc
    const ice = pc.iceConnectionState
    if (
      pc.connectionState !== 'connected' ||
      (ice !== 'connected' && ice !== 'completed' && ice !== 'disconnected')
    ) {
      return false
    }
    const wasLeft = session.signalingLeft === true
    session.signalingLeft = false
    session.participantKind = this.takeJoinedPeerKind(peerId)
    const tag = this.sessionMode === 'data-only' ? 'data' : 'voice'
    this.log(
      `[${tag} ${peerId}] peer resumed signaling with transport up (ice=${ice}) — re-attached, keeping peer connection (signaling ${wasLeft ? 'had left' : 'was still joined'})`,
    )
    return true
  }

  private takeJoinedPeerKind(peerId: string): ParticipantKind | undefined {
    const kind = this.joinedPeerKinds.get(peerId)
    this.joinedPeerKinds.delete(peerId)
    return kind
  }

  /** Clears the pending disconnect timer and logs recovery when the transport had been down. */
  private noteTransportRestored(
    peerId: string,
    session: ClientSession,
    via: 'ice-restart' | 'rejoin',
  ): void {
    const downSince = session.transportDownSince
    this.clearTransportDisconnectTimer(session)
    if (downSince === undefined) return
    const tag = this.sessionMode === 'data-only' ? 'data' : 'voice'
    this.log(`[${tag} ${peerId}] transport restored after ${Date.now() - downSince}ms (${via})`)
  }

  private scheduleTransportDisconnect(peerId: string, session: ClientSession): void {
    if (session.transportDisconnectTimer) return
    const graceMs = this.transportDisconnectGraceMs
    session.transportDownSince = Date.now()
    {
      const tag = this.sessionMode === 'data-only' ? 'data' : 'voice'
      const state =
        session.pc.connectionState !== 'connected'
          ? session.pc.connectionState
          : session.pc.iceConnectionState
      this.log(`[${tag} ${peerId}] transport down (${state}) — keeping session for ${graceMs}ms`)
    }
    if (
      this.transportReofferAfterMs > 0 &&
      this.transportReofferAfterMs < graceMs &&
      !session.transportReofferTimer
    ) {
      session.transportReofferTimer = setTimeout(() => {
        session.transportReofferTimer = undefined
        this.maybeReofferAfterTransportLoss(peerId, session)
      }, this.transportReofferAfterMs)
    }
    session.transportDisconnectTimer = setTimeout(() => {
      session.transportDisconnectTimer = undefined
      session.transportDownSince = undefined
      session.transportExpired = true
      const current = this.sessions.get(peerId)
      if (!current || current !== session) return
      const pc = session.pc
      const iceState = pc.iceConnectionState
      const connState = pc.connectionState
      const tag = this.sessionMode === 'data-only' ? 'data' : 'voice'
      if (
        iceState === 'disconnected' ||
        iceState === 'failed' ||
        iceState === 'closed' ||
        connState === 'disconnected' ||
        connState === 'failed' ||
        connState === 'closed'
      ) {
        this.log(`[${tag} ${peerId}] transport still down after ${graceMs}ms — closing peer`)
        this.voidCloseClient(peerId, session, { park: true })
        return
      }
      // The client left signaling before its transport was established (no answer, or ICE still
      // checking): no state change will ever arrive, so `new` / `connecting` would stay forever.
      const established =
        connState === 'connected' || iceState === 'connected' || iceState === 'completed'
      if (session.signalingLeft && !established) {
        this.log(
          `[${tag} ${peerId}] transport never established (connection=${connState} ice=${iceState}) ${graceMs}ms after the client left signaling — closing peer`,
        )
        this.voidCloseClient(peerId, session, { park: true })
      }
    }, graceMs)
  }

  /**
   * The transport has been down for `transportReofferAfterMs` and the client may not have noticed
   * (one-way loss). While it is still on signaling, replace the peer with a fresh offer.
   */
  private maybeReofferAfterTransportLoss(peerId: string, session: ClientSession): void {
    if (this.hostClosing || this.sessions.get(peerId) !== session || session.clientHangup) return
    const tag = this.sessionMode === 'data-only' ? 'data' : 'voice'
    if (session.answerMode) {
      // The remote offered; we cannot re-offer to it. The disconnect grace closes the peer.
      this.log(
        `[${tag} ${peerId}] transport down — answer-mode peer is never re-offered (closing after ${this.transportDisconnectGraceMs}ms unless ICE recovers)`,
      )
      return
    }
    if (session.signalingLeft) {
      this.log(`[${tag} ${peerId}] transport down — not re-offering (client left signaling)`)
      return
    }
    if (session.participantKind === 'phone') {
      // A phone (SIP) leg cannot accept a re-offer: the gateway ends the call on one. The
      // transport-disconnect grace bounds recovery and closes the peer if ICE does not return.
      this.log(
        `[${tag} ${peerId}] transport down — not re-offering a phone peer (waiting up to ${this.transportDisconnectGraceMs}ms for ICE to recover)`,
      )
      return
    }
    const pc = session.pc
    const ice = pc.iceConnectionState
    if (pc.connectionState === 'connected' && (ice === 'connected' || ice === 'completed')) return
    this.log(
      `[${tag} ${peerId}] transport down for ${this.transportReofferAfterMs}ms with signaling joined — re-offering a replacement session`,
    )
    void this.enqueuePeerOp(peerId, async () => {
      if (this.hostClosing || this.sessions.get(peerId) !== session) return
      await this.closeClientInner(peerId, { park: true })
      await this.connectOrClose(peerId, { reoffer: true })
    }).catch((error: unknown) => {
      console.error(`Failed to re-offer client ${peerId} after transport loss:`, error)
    })
  }

  /** Close `peerId` only while `expected` is still its live session (a replaced peer's late events are ignored). */
  private voidCloseClient(
    peerId: string,
    expected: ClientSession,
    opts?: { park?: boolean },
  ): void {
    // A close is decided: no other close timer of this session may fire a second one.
    if (this.sessions.get(peerId) === expected) {
      this.clearConnectPhaseTimers(expected)
      this.clearConnectStallTimer(expected)
    }
    void this.enqueuePeerOp(peerId, async () => {
      if (this.sessions.get(peerId) !== expected) {
        this.log(
          `[${this.sessionMode === 'data-only' ? 'data' : 'voice'} ${peerId}] close ignored — session already replaced`,
        )
        return
      }
      await this.closeClientInner(peerId, opts)
    }).catch((error: unknown) => {
      console.error(`[voice ${peerId}] closeClient failed:`, error)
    })
  }

  /**
   * Tear down one peer. Must be invoked from {@link enqueuePeerOp} (or already-queued work).
   * Budget release happens after agent+peer teardown (or bounded timeout) in finally.
   * Lifecycle hooks are nonblocking so they cannot stall cleanup.
   *
   * `park` marks a close that follows a lost connection: a running realtime agent is kept for the
   * peer's reconnect. Without it (hangup, disconnect, host close) the agent is stopped.
   */
  private async closeClientInner(
    peerId: string,
    opts?: { park?: boolean },
  ): Promise<PeerCloseOutcome> {
    const inFlight = this.closingPeers.get(peerId)
    if (inFlight) {
      return inFlight
    }

    const flight = this.closeClientTeardown(peerId, opts?.park === true).finally(() => {
      this.closingPeers.delete(peerId)
      this.armRealtimeParkTimer(peerId)
    })
    this.closingPeers.set(peerId, flight)
    return flight
  }

  private quarantineLease(lease: VoiceSessionLease, peerId: string, reason: string): void {
    if (this.quarantinedLeases.has(lease)) return
    this.quarantinedLeases.add(lease)
    this.recycleRequired = true
    this.log(
      `[voice ${peerId}] quarantined lease after ${reason} (quarantined=${this.quarantinedLeases.size}) — capacity held; recycle required`,
    )
  }

  private releaseQuarantinedLease(lease: VoiceSessionLease, peerId: string): void {
    if (!this.quarantinedLeases.delete(lease)) return
    this.quarantineWaits.delete(lease)
    // Budget.release is token-idempotent — safe if already released.
    this.sessionBudget.release(lease)
    if (this.quarantinedLeases.size === 0) {
      this.recycleRequired = false
      this.log(`[voice ${peerId}] quarantine cleared — host assignable again`)
    } else {
      this.log(
        `[voice ${peerId}] released one quarantine; ${this.quarantinedLeases.size} remain — recycle still required`,
      )
    }
  }

  /**
   * Release capacity only when both PC close and agent stop are confirmed.
   * Otherwise quarantine and optionally wait for late dual convergence.
   * Peers that never reached transport-ready skip quarantine on timeout/failure.
   */
  private finalizeTeardownCapacity(
    peerId: string,
    lease: VoiceSessionLease,
    closeResult: NativeCloseRaceResult,
    agentResult: AgentStopRaceResult,
    tag: string,
    hadLiveSession: boolean,
  ): PeerCloseOutcome {
    const pcStatus: TeardownComponentStatus = closeResult.status
    const agentStatus: TeardownComponentStatus = agentResult.status
    const bothOk = componentOk(pcStatus) && componentOk(agentStatus)

    if (bothOk) {
      this.sessionBudget.release(lease)
      this.quarantinedLeases.delete(lease)
      this.quarantineWaits.delete(lease)
      if (this.quarantinedLeases.size === 0) {
        this.recycleRequired = false
      }
      this.log(
        `[${tag} ${peerId}] teardown confirmed (pc=${pcStatus}, agent=${agentStatus}) — capacity released`,
      )
      return {
        status: 'closed',
        // PC close race never yields `absent`; agent stop may.
        pc: 'ok',
        agent: agentStatus === 'absent' ? 'absent' : 'ok',
      }
    }

    const reasonParts: string[] = []
    if (!componentOk(pcStatus)) reasonParts.push(`pc=${pcStatus}`)
    if (!componentOk(agentStatus)) reasonParts.push(`agent=${agentStatus}`)
    const reason = reasonParts.join(', ')

    if (!hadLiveSession) {
      this.sessionBudget.release(lease)
      this.quarantinedLeases.delete(lease)
      this.quarantineWaits.delete(lease)
      this.log(
        `[${tag} ${peerId}] pre-transport teardown incomplete (${reason}) — capacity released without quarantine`,
      )
      const error = agentResult.error ?? closeResult.error
      return {
        status: 'closed',
        incomplete: true,
        pc: pcStatus,
        agent: agentStatus,
        ...(error !== undefined ? { error } : {}),
      }
    }

    this.quarantineLease(lease, peerId, reason)

    const wait = {
      peerId,
      pc: (pcStatus === 'timed_out' ? 'pending' : componentOk(pcStatus) ? 'ok' : 'failed') as
        | 'ok'
        | 'failed'
        | 'pending',
      agent: (agentStatus === 'timed_out'
        ? 'pending'
        : componentOk(agentStatus)
          ? 'ok'
          : 'failed') as 'ok' | 'failed' | 'pending',
    }
    this.quarantineWaits.set(lease, wait)

    if (closeResult.pending) {
      void closeResult.pending
        .then((result) => this.onLateTeardownComponent(lease, 'pc', result))
        .catch((error: unknown) => {
          console.error(`[voice ${peerId}] late PC close observer failed:`, error)
          this.onLateTeardownComponent(lease, 'pc', 'failed')
        })
    }
    if (agentResult.pending) {
      void agentResult.pending
        .then((result) => this.onLateTeardownComponent(lease, 'agent', result))
        .catch((error: unknown) => {
          console.error(`[voice ${peerId}] late agent stop observer failed:`, error)
          this.onLateTeardownComponent(lease, 'agent', 'failed')
        })
    }

    const error = agentResult.error ?? closeResult.error
    if (pcStatus === 'failed' || agentStatus === 'failed') {
      return {
        status: 'failed',
        pc: pcStatus,
        agent: agentStatus,
        ...(error !== undefined ? { error } : {}),
      }
    }
    return {
      status: 'timed_out',
      pc: pcStatus,
      agent: agentStatus,
    }
  }

  private onLateTeardownComponent(
    lease: VoiceSessionLease,
    side: 'pc' | 'agent',
    result: 'ok' | 'failed',
  ): void {
    const wait = this.quarantineWaits.get(lease)
    if (!wait || !this.quarantinedLeases.has(lease)) return
    wait[side] = result
    if (result === 'failed') {
      this.log(
        `[voice ${wait.peerId}] late ${side} cleanup failed while quarantined — recycle remains required`,
      )
      return
    }
    if (wait.pc === 'ok' && wait.agent === 'ok') {
      this.releaseQuarantinedLease(lease, wait.peerId)
    }
  }

  private async closeClientTeardown(peerId: string, park: boolean): Promise<PeerCloseOutcome> {
    const session = this.sessions.get(peerId)
    if (!session) {
      return { status: 'absent' }
    }
    const budgetLease = session.budgetLease
    session.closingLocally = true
    const iceRejects = session.iceRejectCount ?? 0
    if (iceRejects > VoiceAgentSessionHost.REMOTE_ICE_REJECT_LOG_LIMIT) {
      this.log(
        `[${this.sessionMode === 'data-only' ? 'data' : 'voice'} ${truncate(peerId, GUARD_PEER_ID_MAX)}] ${iceRejects} remote ICE candidates rejected in total (first ${VoiceAgentSessionHost.REMOTE_ICE_REJECT_LOG_LIMIT} logged)`,
      )
    }

    // Remove from the live map before teardown so reconnect can replace;
    // peer stays counted via closingPeers until this flight finishes.
    this.sessions.delete(peerId)
    this.reconnectAttempts.delete(peerId)
    // Before the mixer drops the peer and the pc closes: the agent stops using both here.
    if (park) this.parkRealtimeAgent(peerId, session)

    let preCloseStats: Promise<InboundAudioStats | null> | undefined
    if (session.peerTransportReadyNotified) {
      // The handler runs after the pc starts closing, so read the counters first (bounded) and
      // hand the handler that same promise.
      const snapshot = readInboundAudioStats(session.pc, {
        timeoutMs: PRE_CLOSE_INBOUND_STATS_TIMEOUT_MS,
      })
      preCloseStats = snapshot
      const ctx: VoiceSessionContext = {
        ...this.createSessionContext(
          peerId,
          session.agent,
          session.controlChannel,
          session.syncChannel,
          session.pc,
        ),
        getInboundAudioStats: () => snapshot,
      }
      const reason = this.peerCloseReason(session)
      void Promise.resolve()
        .then(() => this.options.voiceHandler?.onPeerDisconnected?.(ctx, reason))
        .catch((error: unknown) => {
          console.error(`[session ${peerId}] voiceHandler.onPeerDisconnected failed:`, error)
        })
    } else if (session.peerSignalingJoined || session.answerMode) {
      // Answer mode has no signaling join; a peer closed before transport-ready still reports
      // its reason here, so the embedder learns why the call ended.
      const ctx = this.createSessionContext(
        peerId,
        session.agent,
        session.controlChannel,
        session.syncChannel,
        session.pc,
      )
      const reason = this.peerCloseReason(session)
      void Promise.resolve()
        .then(() => this.options.voiceHandler?.onPeerSignalingLost?.(ctx, reason))
        .catch((error: unknown) => {
          console.error(`[session ${peerId}] voiceHandler.onPeerSignalingLost failed:`, error)
        })
    }

    this.clearMicTrackTimer(session)
    this.clearTransportDisconnectTimer(session)
    this.clearConnectStallTimer(session)
    this.clearConnectPhaseTimers(session)
    session.resolveMicTrack = undefined
    session.rejectMicTrack = undefined
    delete session.inboundPromise
    try {
      session.unwireControl?.()
    } catch (error: unknown) {
      console.error(`[session ${peerId}] unwireControl failed:`, error)
    }
    try {
      session.unwireSync?.()
    } catch (error: unknown) {
      console.error(`[session ${peerId}] unwireSync failed:`, error)
    }
    try {
      session.unwireSpeechForward?.()
    } catch (error: unknown) {
      console.error(`[session ${peerId}] unwireSpeechForward failed:`, error)
    }

    if (this.clientMixer) {
      this.unregisterMixPeer(this.clientMixer, peerId)
    }
    this.audioClips.onPeerDisconnected(peerId, {
      listRegisteredPeers: () => this.listMixRegisteredPeers(),
    })

    const tag = this.sessionMode === 'data-only' ? 'data' : 'voice'
    const agent = session.agent ?? session.realtimeAgent
    session.agent = undefined
    session.realtimeAgent = undefined
    // An adopted agent runs already: a resume in flight is not a start to wait for.
    const agentRunsAlready = session.adoptedParkDeadline !== undefined

    if (preCloseStats) {
      // Let the pre-close stats read settle (at most PRE_CLOSE_INBOUND_STATS_TIMEOUT_MS) so the
      // disconnect handler sees a live connection's counters.
      let statsTimer: ReturnType<typeof setTimeout> | undefined
      await Promise.race([
        preCloseStats,
        new Promise<void>((resolve) => {
          statsTimer = setTimeout(resolve, PRE_CLOSE_INBOUND_STATS_TIMEOUT_MS)
        }),
      ])
      if (statsTimer) clearTimeout(statsTimer)
    }

    // Bound PC close and agent stop independently; release only when both confirm.
    const [closeResult, agentResult] = await Promise.all([
      awaitPeerConnectionClosed(session.pc, PEER_NATIVE_CLOSE_TIMEOUT_MS),
      awaitAgentStopped(
        agent,
        PEER_NATIVE_CLOSE_TIMEOUT_MS,
        // Start in flight: wait for it. Start queued but not called yet: it never will be (it
        // re-checks the session map first), so the agent never ran and a stop is a clean release.
        agentRunsAlready
          ? undefined
          : (session.agentStartSettled ??
              (session.agentStartInProgress ? Promise.resolve('failed' as const) : undefined)),
      ),
    ])
    if (agentResult.status === 'failed' && agentResult.error !== undefined) {
      console.error(`[${tag} ${peerId}] VoiceAgent.stop failed:`, agentResult.error)
    }
    if (closeResult.status === 'failed' && closeResult.error !== undefined) {
      console.error(`[${tag} ${peerId}] native peer close failed:`, closeResult.error)
    }

    return this.finalizeTeardownCapacity(
      peerId,
      budgetLease,
      closeResult,
      agentResult,
      tag,
      session.peerTransportReadyNotified,
    )
  }

  /**
   * Native MixGraph is created on first voice session or mix API call.
   * Helpers unit tests (no `.node`) must not construct `JsMixGraph`.
   */
  private ensureClientMixer(): ClientAudioMixer | undefined {
    if (this.sessionMode === 'data-only') return undefined
    if (this.clientMixer) return this.clientMixer
    try {
      this.clientMixer = this.options.clientMixGraph
        ? new ClientAudioMixer({
            graph: this.options.clientMixGraph,
            warn: this.options.clientMixerWarn,
            ttsBroadcast: this.options.ttsBroadcast,
          })
        : new ClientAudioMixer({
            warn: this.options.clientMixerWarn,
            ttsBroadcast: this.options.ttsBroadcast,
          })
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error)
      if (/not a constructor|JsMixGraph/i.test(message)) {
        return undefined
      }
      throw error
    }
    return this.clientMixer
  }

  private assertMixCapable(): void {
    this.ensureClientMixer()
    if (this.sessionMode !== 'voice+data' || !this.clientMixer) {
      throw new Error(MIX_REQUIRES_VOICE_PLUS_DATA)
    }
  }

  /** Registers a voice peer with the mixer and, with `defaultMixGroupId`, joins it to that group. */
  private registerMixPeer(mixer: ClientAudioMixer, peerId: string): void {
    mixer.registerPeer(peerId)
    if (this.options.defaultMixGroupId) {
      mixer.moveToGroup(peerId, this.options.defaultMixGroupId)
    }
  }

  /** Unregisters a mix peer; when it was the `ttsBroadcast` speaker, reports the lost source once. */
  private unregisterMixPeer(mixer: ClientAudioMixer, peerId: string): void {
    const before = mixer.ttsBroadcastStats()
    mixer.unregisterPeer(peerId)
    if (!before.enabled || before.source !== peerId) return
    this.setListenersSharedReply(null, false)
    const discardedFrames =
      mixer.ttsBroadcastStats().handoverDiscardedFrames - before.handoverDiscardedFrames
    try {
      this.options.onTtsSourceLost?.({ peerId, discardedFrames })
    } catch (error: unknown) {
      console.error(`[voice ${peerId}] onTtsSourceLost failed:`, error)
    }
  }

  /** Mix-group membership works in voice and voice+data (not data-only). */
  private assertMixGroupCapable(): void {
    this.ensureClientMixer()
    if (this.sessionMode === 'data-only' || !this.clientMixer) {
      throw new Error(MIX_GROUPS_REQUIRE_VOICE)
    }
  }

  /**
   * `ttsBroadcast` only: the peer whose agent TTS every peer of the session hears (`null` =
   * nobody). Set by the embedder (e.g. the first client, or a remaining peer after
   * {@link VoiceAgentSessionHostOptions.onTtsSourceLost}); throws without `ttsBroadcast`. Moving
   * the source discards the old speaker's queued reply in every listener queue and returns the
   * number of frames discarded, so the two replies never overlap. `options.audience` is `'all'`
   * (default: every peer hears the reply) or `'self'` (only `clientId` hears it; other peers get
   * no frames and cannot interrupt it). The same client with a changed audience is a source
   * change: the queued reply is dropped and counted.
   */
  setTtsSource(clientId: string | null, options?: TtsSourceOptions): number {
    if (!this.options.ttsBroadcast) throw new Error(TTS_BROADCAST_REQUIRES_OPTION)
    const mixer = this.ensureClientMixer()
    if (!mixer) throw new Error(TTS_POSE_REQUIRES_VOICE)
    // Validate before any state changes.
    const requested = normalizeTtsAudience(options?.audience)
    const audience = clientId == null ? 'all' : requested
    const peerId = clientId == null ? null : this.resolveParticipantId(clientId)
    const before = mixer.ttsBroadcastStats()
    // A changed peer or audience drops the old reply, so the listeners' shared-reply flags reset.
    if (peerId !== before.source || audience !== before.audience) {
      this.setListenersSharedReply(null, false)
    }
    return mixer.setTtsSource(peerId, { audience })
  }

  private assertTtsPoseCapable(): void {
    this.ensureClientMixer()
    if (this.sessionMode === 'data-only' || !this.clientMixer) {
      throw new Error(TTS_POSE_REQUIRES_VOICE)
    }
  }

  /** Whether a client has a started voice agent on this host. */
  isVoiceClientActive(clientId: string): boolean {
    const session = this.sessions.get(clientId)
    return !!((session?.agent || session?.realtimeAgent) && session.agentStarted)
  }

  /**
   * Play an encoded clip (URL, path, or bytes) to selected voice clients.
   * Clips mix with TTS and other clients; they do not emit `agent_speaking` events.
   */
  async playAudio(request: PlayAudioRequest): Promise<{ playId: string }> {
    this.assertAudioPlayCapable()
    this.validateAudioPlayPeerIds(request.peerIds)
    return this.audioClips.play(request, this.createClipPlayDeps())
  }

  /** Query native clip player status for a {@link playAudio} session. */
  getAudioPlay(playId: string): ClipPlayerStatus | undefined {
    this.assertAudioPlayCapable()
    return this.audioClips.getPlay(playId)
  }

  /** Stop a clip started via {@link playAudio}. */
  stopAudioPlay(playId: string): boolean {
    this.assertAudioPlayCapable()
    return this.audioClips.stop(playId)
  }

  /** Live clip pose update for a playing {@link playAudio} session (mix graph only). */
  setPlayPose(playId: string, pose: ClientPose): boolean {
    this.assertAudioPlayCapable()
    return this.audioClips.setPlayPose(playId, pose)
  }

  private assertAudioPlayCapable(): void {
    if (this.sessionMode === 'data-only') {
      throw new Error(AUDIO_PLAY_REQUIRES_VOICE)
    }
  }

  private validateAudioPlayPeerIds(peerIds?: string[]): void {
    if (peerIds == null || peerIds.length === 0) return
    const mixPeers = new Set(this.listMixRegisteredPeers())
    for (const peerId of peerIds) {
      const resolved = this.resolveParticipantId(peerId)
      if (this.isVoiceClientActive(resolved)) continue
      if (mixPeers.has(resolved)) continue
      throw new Error(`No active voice session for client ${peerId}`)
    }
  }

  /**
   * Resolves mix participant ids: `client-*` peer ids pass through; orchestrator session
   * ids map via pod callback or this host's sole active peer when `signaling.room` matches.
   */
  resolveParticipantId(clientId: string): string {
    if (clientId.startsWith(this.clientPeerIdPrefix)) {
      return clientId
    }
    if (this.sessions.has(clientId) && this.isVoiceClientActive(clientId)) {
      return clientId
    }
    if (clientId === this.signaling.room) {
      const peers = this.listActiveVoicePeerIds()
      if (peers.length === 1) {
        return peers[0]
      }
    }
    const fromOption = this.options.resolveParticipantId?.(clientId)
    if (fromOption) {
      return fromOption
    }
    return clientId
  }

  /** Active voice client peer ids on this host (for pod-level participant resolution). */
  listActiveVoicePeerIds(): string[] {
    return [...this.sessions.keys()].filter((peerId) => this.isVoiceClientActive(peerId))
  }

  private listMixRegisteredPeers(): string[] {
    return this.clientMixer?.listRegisteredPeers() ?? this.listActiveVoicePeerIds()
  }

  private createClipPlayDeps() {
    return {
      resolveTargetPeerIds: (peerIds?: string[]) => {
        if (peerIds == null || peerIds.length === 0) {
          const mixPeers = this.listMixRegisteredPeers()
          if (mixPeers.length > 0) {
            return mixPeers
          }
          const active = this.listActiveVoicePeerIds()
          if (active.length === 0) {
            throw new Error('playAudio requires at least one active voice client')
          }
          return active
        }
        const resolved = peerIds.map((peerId) => this.resolveParticipantId(peerId))
        return [...new Set(resolved)]
      },
      getMixer: () => this.ensureClientMixer(),
      listRegisteredPeers: () => this.listMixRegisteredPeers(),
      getDirectOutbound: (peerId: string): MixPumpOutboundTrack | undefined => {
        const session = this.sessions.get(peerId)
        return session?.agentOut as MixPumpOutboundTrack | undefined
      },
      usesMixPump: (peerId: string) => {
        if (!this.clientMixer) return false
        if (this.clientMixer.listRegisteredPeers().includes(peerId)) return true
        const session = this.sessions.get(peerId)
        return !!session?.agentTtsOut
      },
    }
  }

  /**
   * Creates a mix group with exclusive listener routes (voice or voice+data). Members hear only
   * each other; peers never placed in a group stay in the open mix (hear everyone but themselves).
   */
  createMixGroup(options: CreateMixGroupOptions): void {
    this.assertMixGroupCapable()
    const clientIds = options.clientIds.map((clientId) => this.resolveParticipantId(clientId))
    this.clientMixer!.setGroupMembers(options.id, clientIds)
  }

  /** Moves a client into a mix group (exclusive; next 20 ms tick). */
  addClientToMix(groupId: string, clientId: string): void {
    this.assertMixGroupCapable()
    this.clientMixer!.moveToGroup(this.resolveParticipantId(clientId), groupId)
  }

  /**
   * Removes a client from their mix group. It then hears nobody (an empty route); this is not the
   * open mix of a peer that was never placed in a group.
   */
  removeClientFromMix(_groupId: string, clientId: string): void {
    this.assertMixGroupCapable()
    this.clientMixer!.removeFromGroup(this.resolveParticipantId(clientId))
  }

  setClientPose(clientId: string, pose: ClientPose): void {
    this.assertTtsPoseCapable()
    this.clientMixer!.setClientPose(this.resolveParticipantId(clientId), pose)
  }

  setPositionalMixing(enabled: boolean): void {
    this.assertTtsPoseCapable()
    this.clientMixer!.setPositionalEnabled(enabled)
  }

  setDefaultMixPlacement(placement: MixPlacement): void {
    this.assertMixCapable()
    this.clientMixer!.setDefaultMixPlacement(placement)
  }

  setTtsMixPlacement(placement: MixPlacement): void {
    this.assertTtsPoseCapable()
    this.clientMixer!.setTtsMixPlacement(placement)
  }

  async setTtsPose(clientId: string, pose: ClientPose): Promise<void> {
    this.assertTtsPoseCapable()
    await this.clientMixer!.setTtsPose(this.resolveParticipantId(clientId), pose)
  }

  /**
   * Unified TTS panning: named placement (listener-relative) or world pose per client.
   * Placement and pose are mutually exclusive; pose requires `clientId`.
   */
  async setTtsPosition(position: AudioPosition, options?: { clientId: string }): Promise<void> {
    this.assertTtsPoseCapable()
    assertAudioPositionExclusive(position)
    if (position.placement != null) {
      this.setTtsMixPlacement(position.placement)
      return
    }
    const clientId = options?.clientId
    if (!clientId) {
      throw new Error('setTtsPosition with pose requires clientId')
    }
    await this.setTtsPose(clientId, position.pose)
  }

  async clearTtsPose(clientId: string): Promise<void> {
    this.assertTtsPoseCapable()
    await this.clientMixer!.clearTtsPose(this.resolveParticipantId(clientId))
  }

  /**
   * Globally mute a client in the shared mix graph. Other listeners stop hearing them;
   * the client stays in their mix group. STT is disabled by default unless overridden.
   */
  async setGlobalMute(
    clientId: string,
    muted: boolean,
    options?: { sttEnabled?: boolean },
  ): Promise<void> {
    this.assertMixCapable()
    const peerId = this.resolveParticipantId(clientId)
    await this.clientMixer!.setGlobalMute(peerId, muted)
    await this.applyGlobalMuteStt(peerId, muted, options)
  }

  /** @internal STT side effects for {@link setGlobalMute} (SessionPod may call alone). */
  async applyGlobalMuteStt(
    clientId: string,
    muted: boolean,
    options?: { sttEnabled?: boolean },
  ): Promise<void> {
    const session = this.sessions.get(clientId)
    if (!session?.agent || !session.agentStarted) {
      return
    }

    if (muted) {
      if (options?.sttEnabled === true) {
        this.explicitSttEnabled.set(clientId, true)
        await session.agent.setSttEnabled(true)
        this.appliedSttEnabled.set(clientId, true)
      } else {
        await session.agent.setSttEnabled(false)
        this.appliedSttEnabled.set(clientId, false)
      }
      return
    }

    const restore = this.explicitSttEnabled.get(clientId) ?? true
    await session.agent.setSttEnabled(restore)
    this.appliedSttEnabled.set(clientId, restore)
  }

  /** @internal Test and SessionPod access to the per-host mixer (shared graph when injected). */
  getClientMixer(): ClientAudioMixer | undefined {
    return this.clientMixer
  }

  /** Per-listener mute: only `listenerId` stops hearing `targetId` (same mix group required). */
  async setListenerMute(listenerId: string, targetId: string, muted: boolean): Promise<void> {
    this.assertMixCapable()
    const listenerPeer = this.resolveParticipantId(listenerId)
    const targetPeer = this.resolveParticipantId(targetId)
    if (muted) {
      await this.clientMixer!.pauseMixPump(listenerPeer)
    }
    await this.clientMixer!.setListenerMute(listenerPeer, targetPeer, muted)
    if (muted) {
      try {
        await this.clientMixer!.burstOutboundMix(listenerPeer)
      } finally {
        this.clientMixer!.resumeMixPump(listenerPeer)
      }
    }
  }

  /** `mix_listener_mono_decoder` warnings emitted for this host's mix (0 without a mixer). */
  getMonoDecoderListenerWarnings(): number {
    return this.clientMixer?.getMonoDecoderListenerWarnings() ?? 0
  }

  getClientMixStatus(clientId: string): ClientMixStatus {
    this.assertMixCapable()
    const snapshot = this.clientMixer!.getMixSnapshot(clientId)
    return {
      ...snapshot,
      sttEnabled: this.resolveSttEnabledForStatus(clientId),
    }
  }

  listClientMixStatuses(): ClientMixStatus[] {
    this.assertMixCapable()
    return this.clientMixer!.listMixSnapshots().map((snapshot) => ({
      ...snapshot,
      sttEnabled: this.resolveSttEnabledForStatus(snapshot.clientId),
    }))
  }

  private resolveSttEnabledForStatus(clientId: string): boolean {
    return this.appliedSttEnabled.get(clientId) ?? this.explicitSttEnabled.get(clientId) ?? true
  }

  /**
   * Toggle STT for one connected client or all voice peers when `clientId` is omitted.
   */
  async setSttEnabled(options: SetSttEnabledOptions): Promise<void> {
    const { enabled, clientId } = options
    const targets: Array<{ peerId: string; agent: VoiceAgent }> = []
    if (clientId != null) {
      this.explicitSttEnabled.set(clientId, enabled)
      const session = this.sessions.get(clientId)
      if (!session?.agent || !session.agentStarted) {
        throw new Error(`No active voice session for client ${clientId}`)
      }
      targets.push({ peerId: clientId, agent: session.agent })
    } else {
      for (const [peerId, session] of this.sessions) {
        if (this.sessionMode === 'data-only' || !session.agentStarted || !session.agent) continue
        this.explicitSttEnabled.set(peerId, enabled)
        targets.push({ peerId, agent: session.agent })
      }
    }
    await Promise.all(
      targets.map(async ({ peerId, agent }) => {
        await agent.setSttEnabled(enabled)
        this.appliedSttEnabled.set(peerId, enabled)
      }),
    )
  }
}
