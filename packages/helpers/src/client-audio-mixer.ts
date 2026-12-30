/**
 * Voice+Data client PCM mixer — tees inbound mic into {@link AudioMixGraph},
 * captures TTS on a sidecar track, and pumps mixed+TTS audio to the PC outbound track.
 *
 * VoiceAgent natively drains TTS to its attach outbound (sidecar) via `setWriteSampleTee`.
 * The peer-connection `LocalAudioTrack` is written only by the wall-clock 20 ms mix pump:
 * one outbound frame per due slot (TTS from the sidecar queue, or silence when idle).
 * During an active TTS stream (sidecar frame within 60 ms or queue was non-empty last tick),
 * empty due slots skip instead of inserting silence. After the active window expires, idle
 * silence resumes so conference mix and browser playout stay alive.
 */

import { LocalAudioTrack } from '@node-webrtc-rust/sdk'
import {
  AudioMixGraph,
  type ClientPose,
  type MixPlacement,
  type MixStats,
  type NativePumpStats,
} from '@node-webrtc-rust/sdk/mix'
import type { RemoteAudioTrack } from '@node-webrtc-rust/sdk'

import { PCM_FRAME_DURATION_MS, PCM_FULL_FRAME_BYTES } from './pcm.js'
import { pcmFromWriteSampleTeeArgs } from './session-recorder.js'

const WRAPPED_IN = Symbol('clientAudioMixerInbound')

function delayMs(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms))
}

/** Post-mute outbound bursts (~380ms) to replace pre-mute WebRTC playout buffer. */
const MIX_MUTE_FLUSH_FRAMES = 19
/** Sidecar TTS backlog (~1 s) above which the pump warns. The FIFO is unbounded: TTS frames are never dropped. */
const TTS_BACKLOG_WARN_FRAMES = 50
/** Max outbound frames emitted from one interval tick (avoids silence catch-up bursts). */
const PUMP_MAX_FRAMES_PER_TICK = 4
/** Sidecar enqueue within this window keeps the TTS stream "active" (skip silence on empty queue). */
const TTS_ACTIVE_WINDOW_MS = 60
/** After this many consecutive active-window skips (~60 ms), treat TTS as ended and write silence. */
const TTS_MAX_CONSECUTIVE_SKIPS = 3
/** How often the pump compares each source's queue counters with the previous snapshot. */
const QUEUE_STATS_CHECK_INTERVAL_MS = 1_000
/** Minimum spacing between queue-pressure warnings for one source. */
const QUEUE_WARN_MIN_INTERVAL_MS = 10_000

/** Sidecar track VoiceAgent drains; must support {@link LocalAudioTrack.setWriteSampleTee}. */
export type TtsSidecarTrack = {
  setWriteSampleTee(callback: ((...args: unknown[]) => void) | null): void
}

/** PC outbound track the mix pump writes to. */
export type MixPumpOutboundTrack = {
  writeSample(data: Uint8Array | Buffer, durationMs?: number): Promise<void>
}

/** Mix-only status snapshot (STT is filled by the owning {@link VoiceAgentSessionHost}). */
export type ClientMixSnapshot = {
  clientId: string
  globallyMuted: boolean
  pose: ClientPose | null
  ttsPose: ClientPose | null
  /** Listener client ids that have muted this target. */
  mutedBy: string[]
  groupId: string | null
  /**
   * Whether this client's SDP answer asked for stereo Opus (`stereo=1`); `null` when unknown.
   * `false` means its decoder may be mono, so server-side panning can collapse.
   */
  listenerReceivesStereo: boolean | null
}

export type ClientMixStatus = ClientMixSnapshot & {
  sttEnabled: boolean
}

/**
 * @internal Test-only: one accounting entry of the native mix graph. `pair`: push seqs `a` and
 * `b` were merged into one frame (at most one may be missing from what was heard); `range`:
 * every push seq in `a..=b` was not heard.
 */
export interface MixAccountingEntry {
  reason: string
  kind: string
  a: number
  b: number
}

/** PCM port used by {@link ClientAudioMixer} (native graph or test mock). */
export interface ClientMixGraph {
  addInput(participantId: string): void
  removeInput(participantId: string): void
  pushFrame(participantId: string, pcm: Buffer): void
  /**
   * Renders one 20 ms mixed frame. `atMs` is the scheduled render time on the
   * `performance.now()` clock; renders 20 ms apart play consecutive frames.
   */
  renderOutput(listenerId: string, atMs?: number): Buffer
  panTtsFrame(pcm: Buffer, listenerId: string): Buffer
  setPose(participantId: string, pose: ClientPose): void
  setPositionalEnabled(enabled: boolean): void
  setDefaultMixPlacement(placement: MixPlacement): void
  setSourceMixPlacement?(participantId: string, placement: MixPlacement): void
  clearSourceMixPlacement?(participantId: string): void
  setTtsMixPlacement(placement: MixPlacement): void
  setTtsPose(participantId: string, pose: ClientPose): void
  clearTtsPose(participantId: string): void
  setGroupMembers(groupId: string, members: string[]): void
  moveToGroup(participantId: string, groupId: string): void
  removeFromGroup(participantId: string): void
  setGlobalMute?(target: string, muted: boolean): void
  isGloballyMuted?(target: string): boolean
  setListenerMute?(listener: string, target: string, muted: boolean): void
  isListenerMuted?(listener: string, target: string): boolean
  pose?(participantId: string): ClientPose | null | undefined
  ttsPose?(participantId: string): ClientPose | null | undefined
  listenerSources?(listener: string): string[] | null
  setListenerSources?(listener: string, sources: string[]): void
  clearListenerRoutes?(listener: string): void
  /** Per-source queue counters; `null` when the source is unknown. */
  mixStats?(participantId: string): MixStats | null | undefined
  /** @internal Test-only: turns the accounting log on or off (native graph only, off by default). */
  __testSetMixAccounting?(enabled: boolean): void
  /** @internal Test-only accounting log (native graph only). */
  __testMixAccountingLog?(listenerId: string, sourceId: string): MixAccountingEntry[]
  /** @internal Test-only: last push seq the listener heard of the source (native graph only). */
  __testMixHeardHi?(listenerId: string, sourceId: string): number | null
  /** Native mix pump (Rust task per listener); absent on mock graphs. */
  startNativePump?(
    listenerId: string,
    pcOutbound: LocalAudioTrack,
    ttsSidecar: LocalAudioTrack,
  ): void
  stopNativePump?(listenerId: string, ttsSidecar?: LocalAudioTrack): void
  pauseNativePump?(listenerId: string): Promise<void>
  resumeNativePump?(listenerId: string): void
  burstNativePump?(listenerId: string, frames: number, paced: boolean): Promise<void>
  discardNativeTts?(listenerId: string): number
  nativePumpStats?(listenerId: string): NativePumpStats | null | undefined
}

type GraphGroupState = {
  memberGroups: Map<string, string>
  groups: Map<string, Set<string>>
  knownClientIds: Set<string>
}

const graphGroupState = new WeakMap<ClientMixGraph, GraphGroupState>()

function getGraphGroupState(graph: ClientMixGraph): GraphGroupState {
  let state = graphGroupState.get(graph)
  if (!state) {
    state = {
      memberGroups: new Map(),
      groups: new Map(),
      knownClientIds: new Set(),
    }
    graphGroupState.set(graph, state)
  }
  return state
}

/** Panning config shared by every mixer that wraps the same graph. */
type GraphPanState = {
  positionalEnabled: boolean
  defaultPlacement: MixPlacement
  ttsPlacement: MixPlacement
  sourcePlacements: Map<string, MixPlacement>
  mixers: Set<ClientAudioMixer>
}

const graphPanState = new WeakMap<ClientMixGraph, GraphPanState>()

function getGraphPanState(graph: ClientMixGraph): GraphPanState {
  let state = graphPanState.get(graph)
  if (!state) {
    state = {
      positionalEnabled: false,
      defaultPlacement: 'center',
      ttsPlacement: 'center',
      sourcePlacements: new Map(),
      mixers: new Set(),
    }
    graphPanState.set(graph, state)
  }
  return state
}

function recheckAllMixers(graph: ClientMixGraph): void {
  for (const mixer of getGraphPanState(graph).mixers) mixer.recheckMonoListeners()
}

/** @internal Shared group membership for hosts that inject the same graph. */
export function getSharedMixGroupState(graph: ClientMixGraph): GraphGroupState {
  return getGraphGroupState(graph)
}

function trackClientId(state: GraphGroupState, clientId: string): void {
  state.knownClientIds.add(clientId)
}

function removeClientFromGroupTracking(state: GraphGroupState, clientId: string): void {
  const groupId = state.memberGroups.get(clientId)
  if (groupId) {
    const members = state.groups.get(groupId)
    members?.delete(clientId)
    if (members && members.size === 0) {
      state.groups.delete(groupId)
    }
    state.memberGroups.delete(clientId)
  }
}

function assignClientToGroup(state: GraphGroupState, clientId: string, groupId: string): void {
  removeClientFromGroupTracking(state, clientId)
  trackClientId(state, clientId)
  state.memberGroups.set(clientId, groupId)
  let members = state.groups.get(groupId)
  if (!members) {
    members = new Set()
    state.groups.set(groupId, members)
  }
  members.add(clientId)
}

function syncGroupMembers(state: GraphGroupState, groupId: string, members: string[]): void {
  for (const clientId of members) {
    removeClientFromGroupTracking(state, clientId)
  }
  const existing = state.groups.get(groupId)
  if (existing) {
    for (const clientId of existing) {
      state.memberGroups.delete(clientId)
    }
    state.groups.delete(groupId)
  }
  const memberSet = new Set<string>()
  for (const clientId of members) {
    trackClientId(state, clientId)
    state.memberGroups.set(clientId, groupId)
    memberSet.add(clientId)
  }
  if (memberSet.size > 0) {
    state.groups.set(groupId, memberSet)
  }
}

export function clientsShareMixGroup(
  graph: ClientMixGraph,
  listenerId: string,
  targetId: string,
): boolean {
  const state = getGraphGroupState(graph)
  const listenerGroup = state.memberGroups.get(listenerId)
  const targetGroup = state.memberGroups.get(targetId)
  return listenerGroup != null && listenerGroup === targetGroup
}

/**
 * Sink for mixer warnings. `message` is the full single-line text (legacy format, so a
 * one-argument sink keeps every counter); `fields` carries the same values structured.
 * Queue-pressure fields: `{ peerId, compressed, concealed, overflowCompressed, decodeErrors,
 * listenerCatchupCompressed, listenerSkipped, listenerRepeated, depth, target }` (counter deltas
 * since the last warning, as numbers; depth and target are current values).
 */
export type ClientMixerWarn = (message: string, fields?: Record<string, unknown>) => void

/** Single-line text for the default `console.warn` sink (keeps stdout greps working). */
export function formatQueuePressureLine(message: string, fields: Record<string, unknown>): string {
  if (fields.depthMs !== undefined) {
    // TTS backlog warning: only peerId + depth fields.
    return (
      `${message} peerId=${String(fields.peerId)} depthMs=${String(fields.depthMs)} ` +
      `maxDepthMs=${String(fields.maxDepthMs)}`
    )
  }
  return (
    `${message} peerId=${String(fields.peerId)} compressed=+${String(fields.compressed)} ` +
    `concealed=+${String(fields.concealed)} overflowCompressed=+${String(fields.overflowCompressed)} ` +
    `decodeErrors=+${String(fields.decodeErrors)} depth=${String(fields.depth)} target=${String(fields.target)} ` +
    `listenerCatchupCompressed=+${String(fields.listenerCatchupCompressed)} ` +
    `listenerSkipped=+${String(fields.listenerSkipped)} ` +
    `listenerRepeated=+${String(fields.listenerRepeated)}`
  )
}

/** Who hears the `ttsBroadcast` source's reply: every listener (`'all'`) or only the source peer (`'self'`). */
export type TtsAudience = 'all' | 'self'

export type TtsSourceOptions = {
  /** Default `'all'`. */
  audience?: TtsAudience
}

/** Throws for a value that is not a known audience; `undefined` is `'all'`. */
export function normalizeTtsAudience(audience: unknown): TtsAudience {
  if (audience === undefined || audience === 'all') return 'all'
  if (audience === 'self') return 'self'
  throw new Error(
    `setTtsSource: invalid audience ${JSON.stringify(audience)} (expected 'all' or 'self')`,
  )
}

export type ClientAudioMixerOptions = {
  /** Inject a mock graph in unit tests; defaults to a new {@link AudioMixGraph}. */
  graph?: ClientMixGraph
  /**
   * Sink for rate-limited queue-pressure warnings. `message` is the full single-line text
   * (legacy format); `fields` is the same values structured:
   * `{ peerId, compressed, concealed, overflowCompressed, decodeErrors, listenerCatchupCompressed,
   * listenerSkipped, listenerRepeated, depth, target }`.
   * Default prints the message to `console.warn`.
   */
  warn?: ClientMixerWarn
  /**
   * Run the 20 ms mix pump as a native Rust task per listener (default `true`). Also needs a
   * native graph and native tracks, and `NWR_MIX_NATIVE_PUMP` not set to `0`; otherwise the
   * JS pump runs.
   */
  nativePump?: boolean
  /**
   * Shared agent voice for a multi-party session (default `false`). The sidecar TTS of the one
   * peer chosen with {@link ClientAudioMixer.setTtsSource} is mixed into every listener's
   * outbound pump; every other peer's sidecar TTS is dropped and counted
   * ({@link ClientAudioMixer.ttsBroadcastStats}). Each listener's pump stays the only writer of
   * its track and reads its own TTS queue (JS FIFO, or a per-listener native feed track).
   * Fixed for the mixer's lifetime: a native pump's TTS input is chosen when it starts.
   */
  ttsBroadcast?: boolean
}

/** Counters whose increase means audio was compressed, concealed or failed to decode. */
type QueuePressureCounters = Pick<
  MixStats,
  | 'compressed'
  | 'concealed'
  | 'overflowCompressed'
  | 'decodeErrors'
  | 'listenerCatchupCompressed'
  | 'listenerSkipped'
  | 'listenerRepeated'
>

type QueueStatsWatch = {
  /** Counters at the last warning (or zero before the first one). */
  baseline: QueuePressureCounters
  lastWarnAt: number | null
}

const ZERO_QUEUE_PRESSURE: QueuePressureCounters = {
  compressed: 0,
  concealed: 0,
  overflowCompressed: 0,
  decodeErrors: 0,
  listenerCatchupCompressed: 0,
  listenerSkipped: 0,
  listenerRepeated: 0,
}

type PeerMixState = {
  /** Full sidecar TTS frames queued for the mix pump. */
  ttsQueue: Buffer[]
  /** Deepest sidecar TTS backlog (frames) since the last backlog warning. */
  ttsQueueMaxDepth: number
  /** `performance.now()` of the last `[mix] tts backlog` warning for this peer. */
  ttsBacklogWarnAt: number | null
  /** Partial sidecar tee bytes not yet framed to {@link PCM_FULL_FRAME_BYTES}. */
  sidecarLeftover: Buffer
  pumpInterval?: ReturnType<typeof setInterval>
  sidecar?: TtsSidecarTrack
  pcOutbound?: MixPumpOutboundTrack
  /** Wall-clock pump origin (`performance.now()`). */
  pumpT0: number
  /**
   * Due 20 ms slots consumed since {@link pumpT0}: frames written plus active-window skips.
   * A skipped slot is consumed too — its wall time has passed and must not accumulate as backlog.
   */
  pumpWritten: number
  /** Last sidecar full-frame enqueue time (ms). */
  lastSidecarEnqueueAt: number | null
  /** Whether the TTS queue was non-empty at the previous pump tick. */
  queueWasNonEmptyLastTick: boolean
  /** Consecutive active-window skips without a write. */
  consecutiveTtsSkips: number
  /**
   * Slots the current reply lost to stalls and to an empty queue; paid back with at most one
   * extra frame per tick. An owed slot was never written, so frames written stay within the
   * elapsed slots.
   */
  owedTtsSlots: number
  /** A frame of the current reply was written and the stream has not ended since. */
  ttsReplyOpen: boolean
  /** A stall kept the reply active since its last frame; the next empty stall tick does not. */
  ttsStallGraceUsed: boolean
  /** The native Rust pump owns this peer's outbound; the JS pump and `ttsQueue` stay unused. */
  nativePump: boolean
  /**
   * `ttsBroadcast` + native pump: the track whose native TTS sink feeds this listener's pump.
   * Nothing writes it except the broadcast fan-out; the peer's own sidecar keeps its JS tee.
   */
  ttsFeed?: LocalAudioTrack
}

/** Saturating sum of two equal-length stereo PCM buffers (20 ms frames). */
export function sumStereoPcm(a: Buffer, b: Buffer): Buffer {
  const len = Math.min(a.length, b.length)
  const out = Buffer.alloc(len)
  for (let i = 0; i + 1 < len; i += 2) {
    const sum = a.readInt16LE(i) + b.readInt16LE(i)
    out.writeInt16LE(Math.max(-32_768, Math.min(32_767, sum)), i)
  }
  return out
}

/**
 * Per-room mix graph wiring for Voice+Data sessions.
 * Register peers on connect; unregister on peer close.
 */
export class ClientAudioMixer {
  private readonly graph: ClientMixGraph
  private readonly registered = new Set<string>()
  private readonly peers = new Map<string, PeerMixState>()
  private readonly silenceFrame = Buffer.alloc(PCM_FULL_FRAME_BYTES)
  /** Serializes mix pump writes per peer (interval + mute flush share one chain). */
  private readonly pumpWrites = new Map<string, Promise<void>>()
  private readonly warn: ClientMixerWarn
  private readonly queueWatch = new Map<string, QueueStatsWatch>()
  private lastQueueCheckAt: number | null = null
  private readonly nativePumpEnabled: boolean
  /** Shared 1 Hz poll for native pump stats and queue pressure. */
  private nativeStatsTimer?: ReturnType<typeof setInterval>
  /** Per listener: did its SDP answer ask for stereo Opus (`null` unknown). */
  private readonly listenerStereo = new Map<string, boolean | null>()
  private readonly monoWarned = new Set<string>()
  private monoDecoderListenerWarnings = 0
  private readonly ttsBroadcast: boolean
  /** `ttsBroadcast`: the peer whose sidecar TTS every listener hears (`null` = nobody). */
  private ttsSource: string | null = null
  private ttsAudience: TtsAudience = 'all'
  /** `ttsBroadcast`: full sidecar frames from peers that are not the TTS source (dropped). */
  private ttsBroadcastDropped = 0
  /**
   * `ttsBroadcast`: queued frames of an old speaker's reply discarded from every listener queue
   * because the speaker left or the embedder moved the source (hand-over).
   */
  private ttsHandoverDiscarded = 0

  constructor(options?: ClientAudioMixerOptions) {
    this.graph = options?.graph ?? new AudioMixGraph()
    this.warn = options?.warn ?? ((message) => console.warn(message))
    this.nativePumpEnabled = options?.nativePump !== false
    this.ttsBroadcast = options?.ttsBroadcast === true
    getGraphPanState(this.graph).mixers.add(this)
  }

  /** Per-source mix queue counters (`null` when the graph has no stats or the source is unknown). */
  mixStats(peerId: string): MixStats | null {
    return this.graph.mixStats?.(peerId) ?? null
  }

  /**
   * @internal Test-only, not public API: pushed frames of `peerId` that `listenerId` did not
   * hear on its own (see `AudioMixGraph.__testMixAccountingLog`); `null` on graphs without it.
   */
  mixAccountingLog(listenerId: string, peerId: string): MixAccountingEntry[] | null {
    return this.graph.__testMixAccountingLog?.(listenerId, peerId) ?? null
  }

  /**
   * @internal Test-only, not public API: highest push seq of `peerId` at or before the last tick
   * `listenerId` heard of it (see `AudioMixGraph.__testMixHeardHi`); `null` before that, with
   * the accounting off, or on graphs without it.
   */
  mixHeardHi(listenerId: string, peerId: string): number | null {
    return this.graph.__testMixHeardHi?.(listenerId, peerId) ?? null
  }

  /**
   * @internal Test-only, not public API: turns the native mix accounting on or off (off by
   * default). Returns `false` on graphs without it.
   */
  setMixAccounting(enabled: boolean): boolean {
    if (!this.graph.__testSetMixAccounting) return false
    this.graph.__testSetMixAccounting(enabled)
    return true
  }

  /** The mix graph this mixer renders from (native {@link AudioMixGraph} or a test mock). */
  getGraph(): ClientMixGraph {
    return this.graph
  }

  /** @internal Test access to the underlying graph. */
  getMixGraph(): ClientMixGraph {
    return this.graph
  }

  /** Registered peer ids on this host plus any peers registered on other mixers sharing this graph. */
  listRegisteredPeers(): string[] {
    const state = getGraphGroupState(this.graph)
    if (state.knownClientIds.size > 0) {
      return [...state.knownClientIds].sort()
    }
    return [...this.registered]
  }

  private peerState(peerId: string): PeerMixState {
    const state = this.peers.get(peerId)
    if (!state) {
      throw new Error(`ClientAudioMixer: peer ${peerId} is not registered`)
    }
    return state
  }

  private createPeerMixState(): PeerMixState {
    return {
      ttsQueue: [],
      ttsQueueMaxDepth: 0,
      ttsBacklogWarnAt: null,
      sidecarLeftover: Buffer.alloc(0),
      pumpT0: performance.now(),
      pumpWritten: 0,
      lastSidecarEnqueueAt: null,
      queueWasNonEmptyLastTick: false,
      consecutiveTtsSkips: 0,
      owedTtsSlots: 0,
      ttsReplyOpen: false,
      ttsStallGraceUsed: false,
      nativePump: false,
    }
  }

  /** The current reply ended or was discarded: nothing is owed to the next one. */
  private forgetTtsReply(state: PeerMixState): void {
    state.owedTtsSlots = 0
    state.ttsReplyOpen = false
    state.ttsStallGraceUsed = false
  }

  registerPeer(peerId: string): void {
    if (this.registered.has(peerId)) return
    this.graph.addInput(peerId)
    trackClientId(getGraphGroupState(this.graph), peerId)
    this.registered.add(peerId)
    this.peers.set(peerId, this.createPeerMixState())
  }

  unregisterPeer(peerId: string): void {
    if (!this.registered.has(peerId)) return
    this.stopMixPump(peerId)
    // The speaker left: its in-flight reply is cancelled in every listener queue (counted), and
    // nobody is heard until the embedder picks a new source.
    if (this.ttsBroadcast && this.ttsSource === peerId) this.dropSourceReply()
    this.graph.removeInput(peerId)
    this.queueWatch.delete(peerId)
    this.graph.removeFromGroup(peerId)
    removeClientFromGroupTracking(getGraphGroupState(this.graph), peerId)
    getGraphGroupState(this.graph).knownClientIds.delete(peerId)
    this.registered.delete(peerId)
    this.peers.delete(peerId)
    this.listenerStereo.delete(peerId)
    this.monoWarned.delete(peerId)
    getGraphPanState(this.graph).sourcePlacements.delete(peerId)
  }

  /**
   * `ttsBroadcast` only: chooses the peer whose sidecar TTS every listener's pump plays
   * (`null` = nobody). Moving the source to another peer (hand-over) discards the old speaker's
   * reply still queued in every listener queue, so it never overlaps the new speaker's reply;
   * the discarded frames are counted (`handoverDiscardedFrames`) and returned. Later frames from
   * any non-source peer are dropped and counted. Setting the current source again is a no-op.
   * Throws when the mixer was built without `ttsBroadcast`.
   */
  setTtsSource(peerId: string | null, options?: TtsSourceOptions): number {
    if (!this.ttsBroadcast) {
      throw new Error('ClientAudioMixer.setTtsSource requires the ttsBroadcast option')
    }
    const audience = normalizeTtsAudience(options?.audience)
    // Nobody is the source: the audience has no meaning and resets to 'all'.
    const nextAudience: TtsAudience = peerId == null ? 'all' : audience
    if (peerId === this.ttsSource && nextAudience === this.ttsAudience) return 0
    // A new peer, or the same peer with another audience, is a source change: the old reply
    // still queued would reach the wrong listeners, so it is discarded (counted).
    const discarded = this.dropSourceReply()
    this.ttsSource = peerId
    this.ttsAudience = nextAudience
    return discarded
  }

  /** Cancels the current source's queued reply everywhere and clears the source. Returns frames discarded. */
  private dropSourceReply(): number {
    const source = this.ttsSource
    if (source == null) return 0
    let n = 0
    for (const [listenerId, listener] of this.peers)
      n += this.discardListenerTts(listenerId, listener)
    const sourceState = this.peers.get(source)
    if (sourceState) sourceState.sidecarLeftover = Buffer.alloc(0)
    this.ttsHandoverDiscarded += n
    this.ttsSource = null
    this.ttsAudience = 'all'
    return n
  }

  /** Broadcast state: current TTS source and sidecar frames dropped from non-source peers. */
  ttsBroadcastStats(): {
    enabled: boolean
    source: string | null
    audience: TtsAudience
    droppedFrames: number
    handoverDiscardedFrames: number
  } {
    return {
      enabled: this.ttsBroadcast,
      source: this.ttsSource,
      audience: this.ttsAudience,
      droppedFrames: this.ttsBroadcastDropped,
      handoverDiscardedFrames: this.ttsHandoverDiscarded,
    }
  }

  /**
   * Mix-group routing (graph rule): a peer never placed in a group hears every other peer except
   * itself (open mix); a grouped peer hears only its group; a peer removed from a group hears nobody.
   */
  setGroupMembers(groupId: string, clientIds: string[]): void {
    syncGroupMembers(getGraphGroupState(this.graph), groupId, clientIds)
    this.graph.setGroupMembers(groupId, clientIds)
  }

  moveToGroup(clientId: string, groupId: string): void {
    assignClientToGroup(getGraphGroupState(this.graph), clientId, groupId)
    this.graph.moveToGroup(clientId, groupId)
  }

  removeFromGroup(clientId: string): void {
    removeClientFromGroupTracking(getGraphGroupState(this.graph), clientId)
    this.graph.removeFromGroup(clientId)
  }

  async setGlobalMute(targetId: string, muted: boolean): Promise<void> {
    if (!this.graph.setGlobalMute) {
      throw new Error('Mix graph does not support global mute')
    }
    await this.pauseAllMixPumps()
    this.graph.setGlobalMute(targetId, muted)
    if (muted) {
      this.graph.pushFrame(targetId, Buffer.alloc(PCM_FULL_FRAME_BYTES))
    }
    try {
      if (muted) {
        await this.flushAllListenerOutbounds(targetId)
      }
    } finally {
      this.resumeAllMixPumps()
    }
  }

  /** @internal Burst post-mute mix on every registered listener except the muted source. */
  async flushAllListenerOutbounds(
    excludedSourceId: string,
    frames = MIX_MUTE_FLUSH_FRAMES,
  ): Promise<void> {
    for (const peerId of this.registered) {
      if (peerId === excludedSourceId) continue
      await this.burstOutboundMix(peerId, frames)
    }
  }

  /** @internal Pause every mix pump and drain in-flight writes before graph mute. */
  async pauseAllMixPumps(): Promise<void> {
    await Promise.all([...this.registered].map((peerId) => this.pauseMixPump(peerId)))
  }

  /** @internal Resume mix pumps paused by {@link pauseAllMixPumps}. */
  resumeAllMixPumps(): void {
    for (const peerId of this.registered) {
      this.resumeMixPump(peerId)
    }
  }

  /** @internal Post-mute mix burst — one mixed frame per call, bypasses due accounting. */
  async burstOutboundMix(peerId: string, frames = MIX_MUTE_FLUSH_FRAMES): Promise<void> {
    const native = this.peers.get(peerId)
    if (native?.nativePump) {
      await this.graph.burstNativePump?.(peerId, frames, false)
      return
    }
    for (let i = 0; i < frames; i++) {
      await this.enqueueBurstMixFrame(peerId)
    }
  }

  /**
   * Real-time paced post-pose burst so WebRTC playout drains pre-flip pan before new TTS.
   * Fast back-to-back writes queue silence in the sender but do not advance listener playout.
   */
  private async pacedBurstOutboundMix(peerId: string, frames: number): Promise<void> {
    const native = this.peers.get(peerId)
    if (native?.nativePump) {
      await this.graph.burstNativePump?.(peerId, frames, true)
      return
    }
    for (let i = 0; i < frames; i++) {
      await this.enqueueBurstMixFrame(peerId)
      if (i + 1 < frames) {
        await delayMs(PCM_FRAME_DURATION_MS)
      }
    }
  }

  /** Pause one listener pump, burst post-mute mix, then resume. */
  async flushOutboundMix(peerId: string, frames = MIX_MUTE_FLUSH_FRAMES): Promise<void> {
    await this.pauseMixPump(peerId)
    try {
      await this.burstOutboundMix(peerId, frames)
    } finally {
      this.resumeMixPump(peerId)
    }
  }

  /** @internal Pause one listener mix pump and drain in-flight writes. */
  async pauseMixPump(peerId: string): Promise<void> {
    const state = this.peers.get(peerId)
    if (!state) return
    if (state.nativePump) {
      await this.graph.pauseNativePump?.(peerId)
      return
    }
    if (state.pumpInterval) {
      clearInterval(state.pumpInterval)
      state.pumpInterval = undefined
    }
    await (this.pumpWrites.get(peerId) ?? Promise.resolve())
  }

  /** @internal Resume one listener mix pump after {@link pauseMixPump}. */
  resumeMixPump(peerId: string): void {
    const state = this.peers.get(peerId)
    if (state?.nativePump) {
      this.graph.resumeNativePump?.(peerId)
      return
    }
    if (!state?.pcOutbound || state.pumpInterval) return
    const out = state.pcOutbound
    state.pumpT0 = performance.now()
    state.pumpWritten = 0
    state.consecutiveTtsSkips = 0
    this.forgetTtsReply(state)
    state.pumpInterval = setInterval(() => {
      void this.enqueuePumpMixFrame(peerId, out).catch(() => undefined)
    }, PCM_FRAME_DURATION_MS)
  }

  async setListenerMute(listenerId: string, targetId: string, muted: boolean): Promise<void> {
    if (listenerId === targetId) {
      throw new Error(`Cannot listener-mute self (${listenerId})`)
    }
    if (!clientsShareMixGroup(this.graph, listenerId, targetId)) {
      throw new Error(`Listener mute requires ${listenerId} and ${targetId} in the same mix group`)
    }
    if (!this.graph.setListenerMute) {
      throw new Error('Mix graph does not support listener mute')
    }
    this.graph.setListenerMute(listenerId, targetId, muted)
  }

  /** Mix snapshot without STT (host / SessionPod fills {@link ClientMixStatus.sttEnabled}). */
  getMixSnapshot(clientId: string): ClientMixSnapshot {
    const state = getGraphGroupState(this.graph)
    const mutedBy: string[] = []
    for (const listenerId of state.knownClientIds) {
      if (listenerId === clientId) continue
      if (this.graph.isListenerMuted?.(listenerId, clientId)) {
        mutedBy.push(listenerId)
      }
    }
    mutedBy.sort()
    const pose = this.graph.pose?.(clientId) ?? null
    const ttsPose = this.graph.ttsPose?.(clientId) ?? null
    return {
      clientId,
      globallyMuted: this.graph.isGloballyMuted?.(clientId) ?? false,
      pose: pose ?? null,
      ttsPose: ttsPose ?? null,
      mutedBy,
      groupId: state.memberGroups.get(clientId) ?? null,
      listenerReceivesStereo: this.listenerStereo.get(clientId) ?? null,
    }
  }

  listMixSnapshots(): ClientMixSnapshot[] {
    const state = getGraphGroupState(this.graph)
    return [...state.knownClientIds].sort().map((clientId) => this.getMixSnapshot(clientId))
  }

  setClientPose(clientId: string, pose: ClientPose): void {
    this.graph.setPose(clientId, pose)
  }

  setPositionalEnabled(enabled: boolean): void {
    this.graph.setPositionalEnabled(enabled)
    getGraphPanState(this.graph).positionalEnabled = enabled
    recheckAllMixers(this.graph)
  }

  setDefaultMixPlacement(placement: MixPlacement): void {
    this.graph.setDefaultMixPlacement(placement)
    getGraphPanState(this.graph).defaultPlacement = placement
    recheckAllMixers(this.graph)
  }

  setSourceMixPlacement(participantId: string, placement: MixPlacement): void {
    this.graph.setSourceMixPlacement?.(participantId, placement)
    getGraphPanState(this.graph).sourcePlacements.set(participantId, placement)
    recheckAllMixers(this.graph)
  }

  clearSourceMixPlacement(participantId: string): void {
    this.graph.clearSourceMixPlacement?.(participantId)
    getGraphPanState(this.graph).sourcePlacements.delete(participantId)
  }

  setTtsMixPlacement(placement: MixPlacement): void {
    this.graph.setTtsMixPlacement(placement)
    getGraphPanState(this.graph).ttsPlacement = placement
    recheckAllMixers(this.graph)
  }

  /**
   * Records whether a listener's SDP answer asked for stereo Opus (`null` unknown). A listener
   * known to decode mono while the mix can pan gets one `mix_listener_mono_decoder` warning.
   */
  setListenerReceivesStereo(peerId: string, receivesStereo: boolean | null): void {
    this.listenerStereo.set(peerId, receivesStereo)
    this.checkMonoListener(peerId)
  }

  /** Number of `mix_listener_mono_decoder` warnings emitted by this mixer. */
  getMonoDecoderListenerWarnings(): number {
    return this.monoDecoderListenerWarnings
  }

  private mayPan(): boolean {
    const pan = getGraphPanState(this.graph)
    if (pan.positionalEnabled) return true
    if (pan.defaultPlacement !== 'center' || pan.ttsPlacement !== 'center') return true
    for (const placement of pan.sourcePlacements.values()) {
      if (placement !== 'center') return true
    }
    return false
  }

  /** @internal Re-evaluates every known listener after a shared panning change. */
  recheckMonoListeners(): void {
    for (const peerId of this.listenerStereo.keys()) this.checkMonoListener(peerId)
  }

  private checkMonoListener(peerId: string): void {
    if (this.listenerStereo.get(peerId) !== false) return
    if (!this.mayPan() || this.monoWarned.has(peerId)) return
    this.monoWarned.add(peerId)
    this.monoDecoderListenerWarnings++
    this.warn(`mix_listener_mono_decoder peerId=${peerId}`, { peerId })
  }

  /** Updates TTS pan pose on the mix graph; queued sidecar PCM is panned at mix time. */
  async setTtsPose(clientId: string, pose: ClientPose): Promise<void> {
    this.graph.setTtsPose(clientId, pose)
  }

  async clearTtsPose(clientId: string): Promise<void> {
    this.graph.clearTtsPose(clientId)
  }

  /**
   * Tee inbound mic PCM into the graph; VoiceAgent still receives the original samples.
   */
  wrapInboundTrack(peerId: string, track: RemoteAudioTrack): RemoteAudioTrack {
    const flagged = track as RemoteAudioTrack & { [WRAPPED_IN]?: boolean }
    if (flagged[WRAPPED_IN]) return track

    let leftover = Buffer.alloc(0)
    const orig = track.readSample.bind(track)
    track.readSample = async () => {
      const pcm = await orig()
      if (this.graph.isGloballyMuted?.(peerId)) {
        return pcm
      }
      const combined = leftover.length > 0 ? Buffer.concat([leftover, pcm]) : pcm
      let offset = 0
      while (offset + PCM_FULL_FRAME_BYTES <= combined.length) {
        this.graph.pushFrame(peerId, combined.subarray(offset, offset + PCM_FULL_FRAME_BYTES))
        offset += PCM_FULL_FRAME_BYTES
      }
      leftover = offset < combined.length ? Buffer.from(combined.subarray(offset)) : Buffer.alloc(0)
      return pcm
    }
    flagged[WRAPPED_IN] = true
    return track
  }

  /**
   * Wires TTS capture on a sidecar track (not on the peer connection).
   * VoiceAgent.attach uses this track; native drain invokes the tee callback.
   */
  wireTtsSidecar(peerId: string, sidecar: TtsSidecarTrack): TtsSidecarTrack {
    const state = this.peerState(peerId)
    state.sidecar = sidecar
    sidecar.setWriteSampleTee((...args: unknown[]) => {
      const pcm = pcmFromWriteSampleTeeArgs(args)
      if (pcm == null) return
      const combined =
        state.sidecarLeftover.length > 0 ? Buffer.concat([state.sidecarLeftover, pcm]) : pcm
      let offset = 0
      while (offset + PCM_FULL_FRAME_BYTES <= combined.length) {
        this.routeTtsFrame(
          peerId,
          state,
          Buffer.from(combined.subarray(offset, offset + PCM_FULL_FRAME_BYTES)),
        )
        offset += PCM_FULL_FRAME_BYTES
      }
      state.sidecarLeftover =
        offset < combined.length ? Buffer.from(combined.subarray(offset)) : Buffer.alloc(0)
    })
    return sidecar
  }

  /**
   * One full sidecar frame from `peerId`. Default: the peer's own pump queue. `ttsBroadcast`:
   * the source's frame goes to every listener whose pump runs (one queue each, the pump stays
   * the only writer); a frame from any other peer is dropped and counted.
   */
  private routeTtsFrame(peerId: string, state: PeerMixState, frame: Buffer): void {
    if (!this.ttsBroadcast) {
      this.enqueueTtsFrame(peerId, state, frame)
      return
    }
    if (peerId !== this.ttsSource) {
      this.ttsBroadcastDropped += 1
      return
    }
    for (const [listenerId, listener] of this.peers) {
      // 'self': only the source's own pump hears its reply; every other listener gets no frame.
      if (this.ttsAudience === 'self' && listenerId !== peerId) continue
      if (listener.nativePump && listener.ttsFeed) {
        listener.ttsFeed.native.pushTtsSinkPcm(frame)
      } else if (listener.pumpInterval) {
        this.enqueueTtsFrame(listenerId, listener, frame)
      }
      // No pump yet: this listener hears the reply from its pump start, never a late backlog.
    }
  }

  /**
   * Creates a native sidecar {@link LocalAudioTrack} for VoiceAgent TTS drain.
   * Not added to the peer connection.
   */
  createTtsSidecar(peerId: string): LocalAudioTrack {
    const state = this.peers.get(peerId)
    if (state?.sidecar && state.sidecar instanceof LocalAudioTrack) {
      return state.sidecar
    }
    const sidecar = new LocalAudioTrack(`agent-tts-${peerId}`, 'voice-agent')
    return this.wireTtsSidecar(peerId, sidecar) as LocalAudioTrack
  }

  /**
   * Starts a 20 ms wall-clock pump that is the sole writer to the PC outbound track:
   * `sum(panTtsFrame(ttsOrSilence), renderOutput(listener))`.
   */
  startMixPump(peerId: string, pcOutbound: MixPumpOutboundTrack): void {
    this.startMixPumpInner(peerId, pcOutbound)
    this.checkMonoListener(peerId)
  }

  private startMixPumpInner(peerId: string, pcOutbound: MixPumpOutboundTrack): void {
    const state = this.peerState(peerId)
    if (state.pumpInterval || state.nativePump) return

    if (this.canUseNativePump(state, pcOutbound)) {
      // Broadcast: the pump reads a feed track only the fan-out writes, so the peer's own
      // sidecar (drain + JS tee) never reaches its pump directly.
      const ttsInput = this.ttsBroadcast
        ? new LocalAudioTrack(`agent-tts-feed-${peerId}`, 'voice-agent')
        : (state.sidecar as LocalAudioTrack)
      if (this.startNativeMixPump(peerId, state, pcOutbound, ttsInput)) return
    }

    state.pcOutbound = pcOutbound
    state.pumpT0 = performance.now()
    state.pumpWritten = 0
    state.consecutiveTtsSkips = 0
    this.forgetTtsReply(state)
    state.pumpInterval = setInterval(() => {
      void this.enqueuePumpMixFrame(peerId, pcOutbound).catch(() => undefined)
    }, PCM_FRAME_DURATION_MS)
  }

  private canUseNativePump(
    state: PeerMixState,
    pcOutbound: MixPumpOutboundTrack,
  ): pcOutbound is LocalAudioTrack {
    return (
      this.nativePumpEnabled &&
      process.env.NWR_MIX_NATIVE_PUMP !== '0' &&
      typeof this.graph.startNativePump === 'function' &&
      pcOutbound instanceof LocalAudioTrack &&
      state.sidecar instanceof LocalAudioTrack
    )
  }

  /** Returns `false` (nothing changed) when the native start throws, so the JS pump takes over. */
  private startNativeMixPump(
    peerId: string,
    state: PeerMixState,
    pcOutbound: LocalAudioTrack,
    sidecar: LocalAudioTrack,
  ): boolean {
    try {
      // The native sink is live from here: TTS the drain writes next goes to the native queue.
      this.graph.startNativePump!(peerId, pcOutbound, sidecar)
    } catch (err) {
      this.warn(`[mix] native pump start failed peerId=${peerId} error=${String(err)}`)
      return false
    }
    // Frames the JS pump had queued play first, in order, ahead of anything written from now on.
    const pending = state.ttsQueue
    state.ttsQueue = []
    // Synchronous native push keeps order ahead of later drain writes.
    for (const frame of pending) sidecar.native.pushTtsSinkPcm(frame)
    if (this.ttsBroadcast) {
      // `sidecar` is the feed track; the peer's real sidecar keeps its tee for the fan-out.
      state.ttsFeed = sidecar
    } else {
      state.sidecarLeftover = Buffer.alloc(0)
      sidecar.setWriteSampleTee(null)
    }
    state.nativePump = true
    state.pcOutbound = pcOutbound
    this.ensureNativeStatsTimer()
    return true
  }

  private ensureNativeStatsTimer(): void {
    if (this.nativeStatsTimer) return
    this.nativeStatsTimer = setInterval(() => this.pollNativePumps(), QUEUE_STATS_CHECK_INTERVAL_MS)
    this.nativeStatsTimer.unref()
  }

  private stopNativeStatsTimerIfIdle(): void {
    if (!this.nativeStatsTimer) return
    for (const state of this.peers.values()) {
      if (state.nativePump) return
    }
    clearInterval(this.nativeStatsTimer)
    this.nativeStatsTimer = undefined
  }

  private pollNativePumps(): void {
    const now = performance.now()
    this.checkQueueStats(now)
    for (const [peerId, state] of this.peers) {
      if (!state.nativePump) continue
      const stats = this.graph.nativePumpStats?.(peerId)
      if (!stats) continue
      if (stats.ttsQueueMaxDepthFrames > TTS_BACKLOG_WARN_FRAMES) {
        this.maybeWarnTtsBacklog(
          peerId,
          state,
          now,
          stats.ttsQueueFrames,
          stats.ttsQueueMaxDepthFrames,
        )
      }
    }
  }

  private stopNativeMixPump(peerId: string, state: PeerMixState): void {
    const sidecar = state.sidecar instanceof LocalAudioTrack ? state.sidecar : undefined
    this.graph.stopNativePump?.(peerId, state.ttsFeed ?? sidecar)
    state.nativePump = false
    state.pcOutbound = undefined
    state.ttsFeed = undefined
    // Back to the JS tee so a later JS pump sees sidecar TTS again (broadcast: still wired).
    if (state.sidecar && !this.ttsBroadcast) this.wireTtsSidecar(peerId, state.sidecar)
    this.stopNativeStatsTimerIfIdle()
  }

  stopMixPump(peerId: string): void {
    const state = this.peers.get(peerId)
    if (state?.nativePump) {
      this.stopNativeMixPump(peerId, state)
      return
    }
    if (!state?.pumpInterval) return
    clearInterval(state.pumpInterval)
    state.pumpInterval = undefined
    state.pcOutbound = undefined
    this.pumpWrites.delete(peerId)
  }

  private enqueuePumpMixFrame(peerId: string, pcOutbound?: MixPumpOutboundTrack): Promise<void> {
    const prev = this.pumpWrites.get(peerId) ?? Promise.resolve()
    const next = prev.catch(() => undefined).then(() => this.pumpMixFrame(peerId, pcOutbound))
    this.pumpWrites.set(peerId, next)
    return next
  }

  private enqueueBurstMixFrame(peerId: string): Promise<void> {
    const prev = this.pumpWrites.get(peerId) ?? Promise.resolve()
    const next = prev.catch(() => undefined).then(() => this.writeBurstMixFrame(peerId))
    this.pumpWrites.set(peerId, next)
    return next
  }

  private enqueueTtsFrame(peerId: string, state: PeerMixState, frame: Buffer): void {
    state.ttsQueue.push(frame)
    state.lastSidecarEnqueueAt = performance.now()
    state.consecutiveTtsSkips = 0
    const depth = state.ttsQueue.length
    if (depth > state.ttsQueueMaxDepth) state.ttsQueueMaxDepth = depth
    if (
      depth > TTS_BACKLOG_WARN_FRAMES &&
      this.maybeWarnTtsBacklog(
        peerId,
        state,
        state.lastSidecarEnqueueAt,
        depth,
        state.ttsQueueMaxDepth,
      )
    ) {
      state.ttsQueueMaxDepth = depth
    }
  }

  /** Throttled (QUEUE_WARN_MIN_INTERVAL_MS per peer) warning: the pump is behind the TTS producer. Frames are kept, never dropped. */
  private maybeWarnTtsBacklog(
    peerId: string,
    state: PeerMixState,
    now: number,
    depthFrames: number,
    maxDepthFrames: number,
  ): boolean {
    if (state.ttsBacklogWarnAt != null && now - state.ttsBacklogWarnAt < QUEUE_WARN_MIN_INTERVAL_MS)
      return false
    state.ttsBacklogWarnAt = now
    const fields = {
      peerId,
      depthMs: depthFrames * PCM_FRAME_DURATION_MS,
      maxDepthMs: maxDepthFrames * PCM_FRAME_DURATION_MS,
    }
    this.warn(formatQueuePressureLine('[mix] tts backlog', fields), fields)
    return true
  }

  /**
   * Discards queued sidecar TTS for one peer (barge-in / flush). Returns the number of frames discarded.
   * The agent stopped this reply; its queued frames must not play after the barge-in.
   */
  discardQueuedTts(peerId: string): number {
    const state = this.peers.get(peerId)
    if (!state) return 0
    if (this.ttsBroadcast) {
      state.sidecarLeftover = Buffer.alloc(0)
      // Only the source's reply is queued anywhere; it sits in every listener's queue.
      if (peerId !== this.ttsSource) return 0
      let n = 0
      for (const [listenerId, listener] of this.peers)
        n += this.discardListenerTts(listenerId, listener)
      return n
    }
    const n = this.discardListenerTts(peerId, state)
    state.sidecarLeftover = Buffer.alloc(0)
    return n
  }

  /** Empties one listener's pump TTS queue (native or JS). Returns frames discarded. */
  private discardListenerTts(listenerId: string, state: PeerMixState): number {
    if (state.nativePump) return this.graph.discardNativeTts?.(listenerId) ?? 0
    const n = state.ttsQueue.length
    state.ttsQueue = []
    state.queueWasNonEmptyLastTick = false
    this.forgetTtsReply(state)
    return n
  }

  private tryDequeueTts(state: PeerMixState): Buffer | null {
    return state.ttsQueue.shift() ?? null
  }

  private isTtsStreamActive(state: PeerMixState, now: number): boolean {
    if (state.queueWasNonEmptyLastTick) return true
    if (state.lastSidecarEnqueueAt == null) return false
    return now - state.lastSidecarEnqueueAt <= TTS_ACTIVE_WINDOW_MS
  }

  private async writeMixTick(
    peerId: string,
    out: MixPumpOutboundTrack,
    tts: Buffer,
    slotMs?: number,
  ): Promise<void> {
    const mixed = this.graph.renderOutput(peerId, slotMs)
    const panned = this.graph.panTtsFrame(tts, peerId)
    const frame = sumStereoPcm(panned, mixed)
    await out.writeSample(frame, PCM_FRAME_DURATION_MS)
  }

  /**
   * A late reply frame on top of the due slots, written without a mix render. The regular
   * renders catch up on the other talkers by themselves (merged, or counted as skipped); once
   * they have, one more render in the same slot finds no new tick and repeats the talkers' last
   * one (listenerRepeated).
   */
  private async writeTtsOnly(
    peerId: string,
    out: MixPumpOutboundTrack,
    tts: Buffer,
  ): Promise<void> {
    await out.writeSample(this.graph.panTtsFrame(tts, peerId), PCM_FRAME_DURATION_MS)
  }

  /** @internal One burst frame (mute/pose flush) — bypasses wall-clock due slots. */
  private async writeBurstMixFrame(peerId: string): Promise<void> {
    const state = this.peers.get(peerId)
    if (!state?.pcOutbound) return
    const tts = this.tryDequeueTts(state) ?? this.silenceFrame
    await this.writeMixTick(peerId, state.pcOutbound, tts)
  }

  /** @internal One wall-clock pump tick — exposed for unit tests with fake timers. */
  async pumpMixFrame(peerId: string, pcOutbound?: MixPumpOutboundTrack): Promise<void> {
    const state = this.peers.get(peerId)
    if (!state) return
    const out = pcOutbound ?? state.pcOutbound
    if (!out) return

    const now = performance.now()
    this.checkQueueStats(now)
    let due = Math.floor((now - state.pumpT0) / PCM_FRAME_DURATION_MS) - state.pumpWritten
    if (due <= 0) return

    // A stall: skip the oldest slots (their mix ticks are counted by the graph as
    // listenerSkipped) and write the newest PUMP_MAX_FRAMES_PER_TICK, never a burst.
    // `pumpWritten` counts the skipped slots, so `pumpT0` stays and later slots keep the 20 ms
    // grid; moving it to `now` would lose the part of a slot that has already passed.
    // Lockstep: native PumpScheduler.plan_tick, mixer OutboundPacer.
    let replyActiveBeforeStall = false
    if (due > PUMP_MAX_FRAMES_PER_TICK) {
      const givenUp = due - PUMP_MAX_FRAMES_PER_TICK
      if (state.ttsReplyOpen || (this.isTtsStreamActive(state, now) && state.ttsQueue.length > 0)) {
        state.owedTtsSlots += givenUp
      }
      // The stall may have held up the TTS drain too, so the queue can still be empty and the
      // last enqueue old: a reply that was playing before the stall is still active.
      // For one empty stall tick only, so that an ended reply also closes under back-to-back
      // stalls. A reply whose drain misses two stall ticks in a row loses its debt.
      replyActiveBeforeStall = state.ttsReplyOpen && !state.ttsStallGraceUsed
      if (replyActiveBeforeStall) state.ttsStallGraceUsed = true
      state.pumpWritten += givenUp
      due = PUMP_MAX_FRAMES_PER_TICK
    }
    const slotBudget = Math.min(due, PUMP_MAX_FRAMES_PER_TICK)
    let slotsAttempted = 0
    let framesWritten = 0
    let ttsPlayed = false

    while (slotsAttempted < slotBudget && due > 0) {
      const tts = this.tryDequeueTts(state)
      // Scheduled time of this slot: a catch-up render in the same tick gets the next
      // slot's time, so the graph plays the next frame instead of repeating the last.
      const slotMs = state.pumpT0 + (state.pumpWritten + 1) * PCM_FRAME_DURATION_MS
      if (tts != null) {
        state.ttsReplyOpen = true
        state.ttsStallGraceUsed = false
        ttsPlayed = true
        framesWritten += 1
        await this.writeMixTick(peerId, out, tts, slotMs)
        state.pumpWritten += 1
        state.consecutiveTtsSkips = 0
        due -= 1
        slotsAttempted += 1
        continue
      }

      if (
        (replyActiveBeforeStall || this.isTtsStreamActive(state, now)) &&
        state.consecutiveTtsSkips < TTS_MAX_CONSECUTIVE_SKIPS
      ) {
        state.consecutiveTtsSkips += 1
        if (state.ttsReplyOpen) state.owedTtsSlots += 1
        state.pumpWritten += 1
        due -= 1
        slotsAttempted += 1
        continue
      }

      framesWritten += 1
      await this.writeMixTick(peerId, out, this.silenceFrame, slotMs)
      state.pumpWritten += 1
      state.consecutiveTtsSkips = 0
      due -= 1
      slotsAttempted += 1
    }

    if (state.owedTtsSlots > 0 && framesWritten < PUMP_MAX_FRAMES_PER_TICK) {
      const tts = this.tryDequeueTts(state)
      if (tts != null) {
        state.owedTtsSlots -= 1
        ttsPlayed = true
        await this.writeTtsOnly(peerId, out, tts)
      }
    }

    const ttsActive = replyActiveBeforeStall || this.isTtsStreamActive(state, now)
    state.queueWasNonEmptyLastTick = state.ttsQueue.length > 0
    // A reply that just played a frame has not ended, also when the queue is empty again.
    if (!ttsActive && !state.queueWasNonEmptyLastTick && !ttsPlayed) this.forgetTtsReply(state)
  }

  /**
   * At most once per {@link QUEUE_STATS_CHECK_INTERVAL_MS}, compares every registered source's
   * counters with the last warned snapshot and logs one line per source when compression,
   * concealment, overflow merging or decode errors increased (at most one line per
   * {@link QUEUE_WARN_MIN_INTERVAL_MS} per source; increases in between are folded into the
   * next line).
   */
  private checkQueueStats(now: number): void {
    if (!this.graph.mixStats) return
    if (
      this.lastQueueCheckAt != null &&
      now - this.lastQueueCheckAt < QUEUE_STATS_CHECK_INTERVAL_MS
    ) {
      return
    }
    this.lastQueueCheckAt = now
    for (const peerId of this.registered) {
      const stats = this.graph.mixStats(peerId)
      if (!stats) continue
      let watch = this.queueWatch.get(peerId)
      if (!watch) {
        watch = { baseline: ZERO_QUEUE_PRESSURE, lastWarnAt: null }
        this.queueWatch.set(peerId, watch)
      }
      if (stats.played === 0) {
        // Start-up: concealment before the source's first frame is expected, not pressure.
        watch.baseline = { ...watch.baseline, concealed: stats.concealed }
      }
      const delta = {
        compressed: stats.compressed - watch.baseline.compressed,
        concealed: stats.concealed - watch.baseline.concealed,
        overflowCompressed: stats.overflowCompressed - watch.baseline.overflowCompressed,
        decodeErrors: stats.decodeErrors - watch.baseline.decodeErrors,
        listenerCatchupCompressed:
          stats.listenerCatchupCompressed - watch.baseline.listenerCatchupCompressed,
        listenerSkipped: stats.listenerSkipped - watch.baseline.listenerSkipped,
        listenerRepeated: stats.listenerRepeated - watch.baseline.listenerRepeated,
      }
      if (
        delta.compressed <= 0 &&
        delta.concealed <= 0 &&
        delta.overflowCompressed <= 0 &&
        delta.decodeErrors <= 0 &&
        delta.listenerCatchupCompressed <= 0 &&
        delta.listenerSkipped <= 0 &&
        delta.listenerRepeated <= 0
      ) {
        continue
      }
      if (watch.lastWarnAt != null && now - watch.lastWarnAt < QUEUE_WARN_MIN_INTERVAL_MS) {
        continue
      }
      watch.lastWarnAt = now
      watch.baseline = {
        compressed: stats.compressed,
        concealed: stats.concealed,
        overflowCompressed: stats.overflowCompressed,
        decodeErrors: stats.decodeErrors,
        listenerCatchupCompressed: stats.listenerCatchupCompressed,
        listenerSkipped: stats.listenerSkipped,
        listenerRepeated: stats.listenerRepeated,
      }
      const fields = {
        peerId,
        compressed: delta.compressed,
        concealed: delta.concealed,
        overflowCompressed: delta.overflowCompressed,
        decodeErrors: delta.decodeErrors,
        listenerCatchupCompressed: delta.listenerCatchupCompressed,
        listenerSkipped: delta.listenerSkipped,
        listenerRepeated: delta.listenerRepeated,
        depth: stats.depth,
        target: stats.target,
      }
      this.warn(formatQueuePressureLine('[mix] queue pressure', fields), fields)
    }
  }
}
