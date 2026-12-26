import { afterAll, beforeAll, describe, expect, it } from 'vitest'

import { LocalAudioTrack, RemoteAudioTrack, RTCPeerConnection } from '@node-webrtc-rust/sdk'
import { AudioMixGraph, type MixStats } from '@node-webrtc-rust/sdk/mix'
import { autoNegotiate, SignalingClient, SignalingServer } from '@node-webrtc-rust/signaling'

import { SessionPod } from '../src/session-pod.js'
import type { VoiceAgentSessionHost } from '../src/voice-agent-session-host.js'
import { VoiceSessionBudget, resetProcessVoiceSessionBudget } from '../src/voice-session-budget.js'
import { connectAllOrCloseAll } from './connect-all-or-close.js'
import {
  defaultIceConfig,
  delay,
  FRAME_BYTES,
  waitForConnection,
} from './mix-three-client-helpers.js'
import {
  analyseSequence,
  attributeMissing,
  compareReceived,
  detectIndex,
  FrameMarkerGenerator,
  type DetectedIndex,
  type SequenceAnalysis,
  type AccountingEntryLike,
  type Attribution,
  type ReceivedFault,
} from './support/frame-marker.js'

// Same-process loopback: do not set WEBRTC_NAT_1TO1_IPS (breaks ICE in CI).
//
// End-to-end audio continuity through the production path: SDK speaker client -> real Opus RTP
// -> SessionPod voice+data mix (MixGraph) -> real Opus RTP -> SDK listener client. The speaker
// sends frames carrying a frame-index marker (see support/frame-marker.ts); the listener decodes
// the marker of every 20 ms frame it reads and the sequence is checked for gaps and duplicates.

type SessionPodSlot = { sessionId: string; signaling: SignalingClient; host: VoiceAgentSessionHost }
type SessionPodTestAccess = SessionPod & { slots: Map<string, SessionPodSlot> }

function getVoiceHostForSession(
  pod: SessionPod,
  sessionId: string,
): VoiceAgentSessionHost | undefined {
  return (pod as SessionPodTestAccess).slots.get(sessionId)?.host
}

function nativeAvailable(): boolean {
  if (typeof RTCPeerConnection !== 'function') return false
  try {
    const graph = new AudioMixGraph()
    graph.addInput('probe')
    graph.removeInput('probe')
    return true
  } catch {
    return false
  }
}

// Client ids are unique per case so `waitForVoiceClientActive` can only be satisfied by the NEW
// connection's voice session, never by the previous case's one that is still being torn down.
const clientIds = (caseKey: string) => ({
  speaker: `client-fc-speaker-${caseKey}`,
  listener: `client-fc-listener-${caseKey}`,
})
const SPEAKER_SESSION = 'session-fc-speaker'
const LISTENER_SESSION = 'session-fc-listener'

/** Must stay below `MARKER_PERIOD`, so that no marker repeats within a stream. */
const MARKED_FRAMES = 150
const FRAME_MS = 20
/** Trailing silent frames (after the last marker) that mean the stream has ended. */
const END_SILENT_FRAMES = 15
const DEADLINE_MS = 30_000

interface ConnectedClient {
  pc: RTCPeerConnection
  signaling: SignalingClient
  mic: LocalAudioTrack
  agentAudio: RemoteAudioTrack
  teardownNegotiate: () => void
}

async function connectClientToSession(
  wsUrl: string,
  sessionId: string,
  peerId: string,
): Promise<ConnectedClient> {
  const pc = new RTCPeerConnection(defaultIceConfig)
  const mic = new LocalAudioTrack(`${peerId}-mic`, `stream-${peerId}`)
  await pc.addTrack(mic)
  const signaling = new SignalingClient({ url: wsUrl, room: sessionId, peerId })
  const agentAudioPromise = new Promise<RemoteAudioTrack>((resolve, reject) => {
    const timer = setTimeout(
      () => reject(new Error(`timed out waiting for agent audio track (${peerId})`)),
      30_000,
    )
    pc.ontrack = (event) => {
      if (event.track instanceof RemoteAudioTrack) {
        clearTimeout(timer)
        resolve(event.track)
      }
    }
  })
  const teardownNegotiate = autoNegotiate({ pc, signaling, polite: true })
  await signaling.connect()
  await waitForConnection(pc)
  await mic.writeSample(Buffer.alloc(960), 5)
  const agentAudio = await agentAudioPromise
  return { pc, signaling, mic, agentAudio, teardownNegotiate }
}

function closeClient(client: ConnectedClient): void {
  client.teardownNegotiate()
  client.pc.close()
  client.signaling.disconnect()
}

async function waitForVoiceClientActive(
  pod: SessionPod,
  clientId: string,
  timeoutMs = 15_000,
): Promise<void> {
  const deadline = Date.now() + timeoutMs
  while (Date.now() < deadline) {
    for (const sessionId of [SPEAKER_SESSION, LISTENER_SESSION]) {
      if (getVoiceHostForSession(pod, sessionId)?.isVoiceClientActive(clientId)) return
    }
    await delay(50)
  }
  throw new Error(`timed out waiting for active voice client ${clientId}`)
}

/**
 * Barrier before a burst: the listener's native mix pump has rendered at least once. A
 * listener's first render hears the newest tick only (join semantics, pinned by the mixer test
 * `a_listener_joining_after_the_onset_tick_hears_from_the_newest_tick`). The speaker's own
 * pump renders on the same graph, so a burst sent before the listener's first render can have
 * its onset ticks popped before the listener joins: lost and never logged (c5e/c5f evidence,
 * markers 0-1 in about 1 run of 5). Production listeners join mid-stream the same way; audio
 * before a listener's first render is not part of its stream, so that is not a loss.
 */
async function waitForListenerPumpFirstRender(
  host: VoiceAgentSessionHost,
  listenerClientId: string,
  label: string,
  timeoutMs = 15_000,
): Promise<void> {
  const graph = (
    host.getClientMixer() as unknown as
      | { graph?: { nativePumpStats?(id: string): { framesWritten: number } | null } }
      | undefined
  )?.graph
  const pid = host.resolveParticipantId(listenerClientId)
  if (typeof graph?.nativePumpStats !== 'function') {
    throw new Error(`${label}: the listener's mixer has no native pump stats (native pump off?)`)
  }
  const deadline = Date.now() + timeoutMs
  for (;;) {
    const stats = graph.nativePumpStats(pid)
    if (stats && stats.framesWritten >= 1) return
    if (Date.now() > deadline) {
      throw new Error(
        `${label}: listener ${pid} native mix pump ${stats ? 'wrote no frame' : 'not running'} ` +
          `within ${timeoutMs}ms`,
      )
    }
    await delay(5)
  }
}

type ClientMixer = NonNullable<ReturnType<VoiceAgentSessionHost['getClientMixer']>>

/**
 * The listener pump's write tee: every mixed frame the native pump writes to the listener's PC
 * outbound, before the Opus encoder. The mixer continuity oracle judges this sequence (a mixer
 * loss shows here; encoder, transport and receiver losses do not). The casts reach private
 * fields (`peers[..].pcOutbound`, `graph.nativePumpStats`): ClientAudioMixer has no public
 * accessor for either, and these are test-only reads.
 */
function attachListenerTee(mixer: ClientMixer, listenerPid: string, label: string) {
  const outbound = (
    mixer as unknown as { peers?: Map<string, { pcOutbound?: LocalAudioTrack }> }
  ).peers?.get(listenerPid)?.pcOutbound
  const stats = (
    mixer as unknown as {
      graph?: { nativePumpStats?(id: string): { framesWritten: number } | null }
    }
  ).graph?.nativePumpStats
  if (!outbound || typeof stats !== 'function') {
    throw new Error(`${label}: no native pump outbound or stats for listener ${listenerPid}`)
  }
  const written = () => stats.call((mixer as unknown as { graph: unknown }).graph, listenerPid)
  const writtenNow = () => written()?.framesWritten ?? -1
  const detected: DetectedIndex[] = []
  const times: number[] = []
  const t0 = performance.now()
  outbound.setWriteSampleTee((data: Buffer) => {
    times.push(Math.round(performance.now() - t0))
    for (let off = 0; off + FRAME_BYTES <= data.length; off += FRAME_BYTES) {
      detected.push(detectIndex(data.subarray(off, off + FRAME_BYTES)))
    }
  })
  const written0 = writtenNow()
  let detached = false
  return {
    detected,
    times,
    /**
     * Barrier: the tee has seen every frame the pump has written so far (read in one tick).
     * A tee that misses frames never catches up and fails loudly: the precondition of the
     * oracle on this sequence is written == seen.
     */
    async catchUp(what: string, timeoutMs = DEADLINE_MS): Promise<void> {
      const deadline = Date.now() + timeoutMs
      for (;;) {
        const w = writtenNow() - written0
        if (detected.length >= w) return
        if (Date.now() > deadline) {
          throw new Error(`${what}: tee saw ${detected.length} of ${w} written frames`)
        }
        await delay(5)
      }
    },
    /** Detaches the tee; returns written and seen at that tick. */
    detach(): { written: number; seen: number } {
      const out = { written: writtenNow() - written0, seen: detected.length }
      if (!detached) outbound.setWriteSampleTee(null)
      detached = true
      return out
    },
  }
}

/** Runs whose whole process is stopped from outside (MIX_FC_EXTERNAL_STALLS, see expectContinuous). */
const EXTERNAL_STALLS = Boolean(process.env.MIX_FC_EXTERNAL_STALLS)

/**
 * End-of-burst barrier. It replaces a 500 ms quiet wait: a timing guess that ended a stalled
 * run while the burst's tail was still queued in the mixer (c5f/batch/stall-1.log,
 * listener-pump-holds: markers 134-149 missing at the pump output too). Waits until every marked
 * frame is pushed, the speaker's source queue is empty and the listener has rendered past the
 * last pushed seq (the mixer's accounting `heard_hi`). Fails loudly with the counters.
 */
async function waitForBurstDrained(
  mixer: ClientMixer,
  listenerPid: string,
  speakerPid: string,
  lastSeq: number,
  label: string,
  timeoutMs = DEADLINE_MS,
): Promise<void> {
  const deadline = Date.now() + timeoutMs
  for (;;) {
    const s = mixer.mixStats(speakerPid)
    const heardHi = mixer.mixHeardHi(listenerPid, speakerPid)
    if (s && s.pushed > lastSeq && s.depth === 0 && heardHi !== null && heardHi >= lastSeq) return
    if (Date.now() > deadline) {
      throw new Error(
        `${label}: mix not drained within ${timeoutMs}ms ` +
          JSON.stringify({
            lastSeq,
            pushed: s?.pushed,
            played: s?.played,
            depth: s?.depth,
            heardHi,
          }),
      )
    }
    await delay(5)
  }
}

/**
 * Received side of the end of a burst: once the mixer has drained, the listener pump writes
 * only silence, so END_SILENT_FRAMES silent frames received after that point mean the stream
 * really ended (an `ended` armed earlier can fire inside a hold or a stall hole).
 */
async function waitForReceivedEnd(
  recorder: ReturnType<typeof startListenerRecorder>,
  label: string,
): Promise<void> {
  recorder.rearmEnd()
  await withDeadline(recorder.ended, `${label}: received stream end after the mix drained`)
}

/** Deterministic PRNG (mulberry32) so jitter patterns are identical on every run. */
function seededRandom(seed: number): () => number {
  let a = seed >>> 0
  return () => {
    a = (a + 0x6d2b79f5) >>> 0
    let t = a
    t = Math.imul(t ^ (t >>> 15), t | 1)
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61)
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296
  }
}

type SendPattern =
  | 'paced'
  | 'paced-stall-300ms'
  | 'paced-stall-1200ms'
  | 'bunched-3x20'
  | 'packet-60ms'
  | 'jitter-30ms'

/** `paced-stall-300ms`: the sender thread is blocked at this source frame, for this long. */
const STALL_AT_FRAME = 50
const STALL_MS = 300
/** `paced-stall-1200ms`: a stall longer than the 1 s queue capacity. */
const LONG_STALL_MS = 1_200
/** Source frames the 1.2 s stall leaves overdue; they are written back to back after it. */
const LONG_STALL_BACKLOG_FRAMES = LONG_STALL_MS / FRAME_MS
/** Per-source elastic queue capacity in frames (mixer `QUEUE_CAPACITY`, crates/mixer/src/elastic.rs). */
const SOURCE_QUEUE_CAPACITY = 50
/**
 * Furthest a listener may trail and still merge. Beyond it the listener jumps, which skips at
 * least this many frames (mixer `MAX_CATCHUP_TICKS`, crates/mixer/src/graph.rs).
 */
const MAX_CATCHUP_TICKS = 8
/** Holds of only the listener's pump, each long enough that the listener jumps once. */
const LISTENER_HOLD_MS = 220
const LISTENER_HOLD_EVERY_MS = 500
/** Bound on waiting for the held backlog to reach the source queue. */
const BACKLOG_ARRIVAL_TIMEOUT_MS = 10_000

/**
 * Hooks around the post-stall backlog of `paced-stall-1200ms`: `onStallEnd` runs before the
 * first overdue frame is written, `onBacklogWritten` after the last one.
 */
interface StallHooks {
  onStallEnd(): Promise<void>
  onBacklogWritten(): Promise<void>
}

/**
 * Streams MARKED_FRAMES marked frames through the speaker's real outbound track.
 * `onFirstWritten` (paced patterns) runs after the first frame is written and before the
 * second, so a caller can read the source queue after exactly one push.
 */
async function sendMarkedFrames(
  mic: LocalAudioTrack,
  pattern: SendPattern,
  stallHooks?: StallHooks,
  onFirstWritten?: () => Promise<void>,
): Promise<void> {
  const gen = new FrameMarkerGenerator()
  const frames = Array.from({ length: MARKED_FRAMES }, (_, i) => gen.next(i))
  let start = Date.now()
  // Coarse timer, then yield-spin for the last 2 ms so the send times are accurate to well
  // under a millisecond (a bare setTimeout can slip by several ms under load).
  const waitUntil = async (offsetMs: number) => {
    const target = start + offsetMs
    const coarse = target - 2 - Date.now()
    if (coarse > 0) await delay(coarse)
    while (Date.now() < target) await new Promise<void>((resolve) => setImmediate(resolve))
  }

  if (pattern === 'paced' || pattern === 'paced-stall-300ms' || pattern === 'paced-stall-1200ms') {
    for (let i = 0; i < frames.length; i++) {
      await waitUntil(i * FRAME_MS)
      if (
        (pattern === 'paced-stall-300ms' || pattern === 'paced-stall-1200ms') &&
        i === STALL_AT_FRAME
      ) {
        // Block the whole JS thread (the sender and the listener's reader share it) for 300 ms,
        // like a CPU-starved CI host. The native mix pump keeps rendering meanwhile.
        Atomics.wait(
          new Int32Array(new SharedArrayBuffer(4)),
          0,
          0,
          pattern === 'paced-stall-1200ms' ? LONG_STALL_MS : STALL_MS,
        )
        if (pattern === 'paced-stall-1200ms') await stallHooks?.onStallEnd()
      }
      const inBacklog =
        pattern === 'paced-stall-1200ms' &&
        i >= STALL_AT_FRAME &&
        i < STALL_AT_FRAME + LONG_STALL_BACKLOG_FRAMES
      // Reproduction knob: a CPU-starved host delivers the post-stall backlog slowly. Before
      // the pumps were held during the backlog, 5 ms here gave `overflowCompressed` 0 on
      // every run (CI run 41309444180), because the pump drained the queue as it filled.
      const spacing = Number(process.env.MIX_FC_BURST_SPACING_MS ?? 0)
      if (spacing > 0 && inBacklog) await delay(spacing)
      await mic.writeSample(frames[i]!, FRAME_MS)
      if (i === 0) await onFirstWritten?.()
      if (stallHooks && inBacklog && i === STALL_AT_FRAME + LONG_STALL_BACKLOG_FRAMES - 1) {
        await stallHooks.onBacklogWritten()
        // Re-anchor: the frames after the backlog are paced from now. Otherwise the time the
        // backlog took (and the hold) leaves them overdue too, and each one arriving at
        // capacity merges into the same head frame again (iteration 37 of the 50-run loop:
        // overflow 40). With the marker of that time, which repeated every 40 frames, such a
        // step was misread as `reordered`.
        start = Date.now() - (i + 1) * FRAME_MS
      }
    }
  } else if (pattern === 'bunched-3x20') {
    // Three 20 ms frames written back-to-back every 60 ms.
    for (let i = 0; i < frames.length; i += 3) {
      await waitUntil(i * FRAME_MS)
      for (let k = i; k < Math.min(i + 3, frames.length); k++) {
        await mic.writeSample(frames[k]!, FRAME_MS)
      }
    }
  } else if (pattern === 'packet-60ms') {
    // One 60 ms packet (3 frames, 11520 bytes) every 60 ms.
    for (let i = 0; i < frames.length; i += 3) {
      await waitUntil(i * FRAME_MS)
      await mic.writeSample(Buffer.concat(frames.slice(i, i + 3)), 3 * FRAME_MS)
    }
  } else {
    // Frame k is due at k*20 ms plus a seeded offset in [-30, +30] ms; order is preserved, so a
    // late frame is followed by an early burst.
    const rnd = seededRandom(0x5eed_f00d)
    let prevDue = 0
    for (let i = 0; i < frames.length; i++) {
      const due = Math.max(prevDue, i * FRAME_MS + Math.round((rnd() * 2 - 1) * 30))
      prevDue = due
      await waitUntil(due)
      await mic.writeSample(frames[i]!, FRAME_MS)
    }
  }
}

/**
 * Reads the listener mix until the marked stream has started and then ended (trailing
 * silence), or the deadline passes. Event-driven: no fixed sleeps as synchronisation.
 */
function startListenerRecorder(track: RemoteAudioTrack) {
  const detected: DetectedIndex[] = []
  let seenMarker = false
  let trailingSilent = 0
  let stopped = false
  let resolveEnded!: () => void
  let ended = new Promise<void>((resolve) => {
    resolveEnded = resolve
  })
  let resolveFirst!: () => void
  let firstMarker = new Promise<void>((resolve) => {
    resolveFirst = resolve
  })

  const loop = (async () => {
    while (!stopped) {
      const pcm = await track.readSample()
      for (let off = 0; off + FRAME_BYTES <= pcm.length; off += FRAME_BYTES) {
        const idx = detectIndex(pcm.subarray(off, off + FRAME_BYTES))
        detected.push(idx)
        if (idx === 'silence') {
          trailingSilent++
        } else {
          trailingSilent = 0
          if (!seenMarker) {
            seenMarker = true
            resolveFirst()
          }
        }
        if (seenMarker && trailingSilent >= END_SILENT_FRAMES) resolveEnded()
      }
    }
  })().catch(() => undefined)

  return {
    detected,
    get firstMarker() {
      return firstMarker
    },
    get ended() {
      return ended
    },
    /**
     * Starts watching for another marked stream on the same track (after a pause). Returns
     * the index in `detected` where the new stream's slice begins.
     */
    nextStream(): number {
      seenMarker = false
      trailingSilent = 0
      ended = new Promise<void>((resolve) => {
        resolveEnded = resolve
      })
      firstMarker = new Promise<void>((resolve) => {
        resolveFirst = resolve
      })
      return detected.length
    },
    /**
     * Re-arms the end detection without forgetting the stream has started: a hole in the
     * source stream (the 1.2 s stall) is longer than END_SILENT_FRAMES, so an `ended` armed
     * before the last frame was sent fires inside the hole and stops the recording while the
     * queue still holds the backlog. Call once the sender has finished.
     */
    rearmEnd(): void {
      trailingSilent = 0
      ended = new Promise<void>((resolve) => {
        resolveEnded = resolve
      })
    },
    /** Whether marker `i` has been detected so far. */
    heard(i: number): boolean {
      return detected.includes(i)
    },
    async stop() {
      stopped = true
      track.stop()
      await Promise.race([loop, delay(500)])
    },
  }
}

async function withDeadline<T>(p: Promise<T>, label: string): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | undefined
  const timeout = new Promise<never>((_, reject) => {
    timer = setTimeout(
      () => reject(new Error(`${label}: timed out after ${DEADLINE_MS}ms`)),
      DEADLINE_MS,
    )
  })
  try {
    return await Promise.race([p, timeout])
  } finally {
    if (timer) clearTimeout(timer)
  }
}

/**
 * Control: the same marked stream over a direct client-to-client Opus path (no mixer). It
 * shows the codec and the detector alone keep the sequence intact, so gaps seen in the
 * SessionPod cases come from the mix path.
 */
async function runDirectControl(pattern: SendPattern): Promise<SequenceAnalysis> {
  const server = new SignalingServer({ port: 0 })
  await server.listen(0, '127.0.0.1')
  const url = `ws://127.0.0.1:${server.port}`
  const room = `fc-control-${Date.now()}`
  const pcL = new RTCPeerConnection(defaultIceConfig)
  const pcS = new RTCPeerConnection(defaultIceConfig)
  const micL = new LocalAudioTrack('fc-ctl-l', 'stream-fc-ctl-l')
  const micS = new LocalAudioTrack('fc-ctl-s', 'stream-fc-ctl-s')
  await pcL.addTrack(micL)
  await pcS.addTrack(micS)
  const sigL = new SignalingClient({ url, room, peerId: 'fc-ctl-listener' })
  const sigS = new SignalingClient({ url, room, peerId: 'fc-ctl-speaker' })
  const listenerTrack = new Promise<RemoteAudioTrack>((resolve) => {
    pcL.ontrack = (event) => {
      if (event.track instanceof RemoteAudioTrack) resolve(event.track)
    }
  })
  const stopL = autoNegotiate({ pc: pcL, signaling: sigL, polite: true })
  const stopS = autoNegotiate({ pc: pcS, signaling: sigS, polite: false })
  try {
    await sigL.connect()
    await sigS.connect()
    await Promise.all([waitForConnection(pcL), waitForConnection(pcS)])
    await micS.writeSample(Buffer.alloc(960), 5)
    const track = await withDeadline(listenerTrack, 'control: remote track')
    const recorder = startListenerRecorder(track)
    try {
      const sending = sendMarkedFrames(micS, pattern)
      await withDeadline(recorder.firstMarker, 'control: first marker frame')
      await sending
      // No mixer here: the control expects every marker, so the last one received is the end.
      await withDeadline(
        (async () => {
          while (!recorder.heard(MARKED_FRAMES - 1)) await delay(5)
        })(),
        'control: last marker frame',
      )
    } finally {
      await recorder.stop()
    }
    const result = analyseSequence(recorder.detected)
    console.log(`MIXSTATS ${JSON.stringify({ pattern: `control-${pattern}`, ...result })}`)
    return result
  } finally {
    stopL()
    stopS()
    pcL.close()
    pcS.close()
    sigL.disconnect()
    sigS.disconnect()
    await server.close?.()
  }
}

/** Output frames the mixer reports as merged (cumulative counters). */
function mergedFrames(stats: MixStats | null): number {
  if (!stats) return 0
  return (
    stats.compressed +
    stats.overflowCompressed +
    stats.listenerCatchupCompressed +
    stats.listenerSkipped
  )
}

/** One burst of the speaker source, as the listener heard it and as the mixer accounted it. */
interface BurstAccounting {
  /** Source counters read before the burst's first write (a quiet point): `base.pushed` is the push seq of marker 0. */
  base: MixStats
  /** Marker frames sent in the burst. */
  sent: number
  /** Frames the mixer received for the burst (`pushed` at the end minus `base.pushed`). */
  pushed: number
  /** The mixer's accounting log for (listener, speaker) at the end of the burst. */
  log: AccountingEntryLike[]
  attribution: Attribution
}

/** What the bounds judge: the heard sequence, the burst's accounting and the cumulative totals. */
interface CaseResult {
  /** The received sequence (after encoder, transport and receiver). */
  seq: SequenceAnalysis
  burst: BurstAccounting
  /** The mixer's output (the pump's write tee): what the mixer oracle judges. */
  mix: { seq: SequenceAnalysis; burst: BurstAccounting }
  /** The received sequence compared with the tee, frame by frame (`compareReceived`). */
  afterMixer: { offset: number | null; faults: ReceivedFault[] }
  /** Cumulative counters of the source at the end of the burst. */
  totals: MixStats | null
}

/**
 * Reads the accounting of one burst at its end and attributes every marker index the listener
 * did not hear (`attributeMissing`).
 */
function accountBurst(
  detected: readonly DetectedIndex[],
  base: MixStats,
  totals: MixStats | null,
  log: AccountingEntryLike[] | null,
  onsetInsertedFrames?: number,
  codecSmear?: boolean,
): BurstAccounting {
  const entries = log ?? []
  return {
    base,
    sent: MARKED_FRAMES,
    pushed: (totals?.pushed ?? base.pushed) - base.pushed,
    log: entries,
    attribution: attributeMissing(detected, MARKED_FRAMES, base.pushed, entries, {
      capStandIns: true,
      onsetInsertedFrames,
      codecSmear,
    }),
  }
}

/**
 * Same bar for every send pattern: the mix must not lose a frame silently.
 *
 * The contract (plan 2026-10-11-mix-elastic-jitter-buffer) is "every pushed frame is played,
 * minus explicit, counted time-compression, and underruns are concealed and counted". Counter
 * budgets cannot judge that under host stalls: counters are read when the reader decodes a
 * marker, frames after the mixer rendered it, and merges cannot be seen in the audio (the
 * cross-fade is 10 ms, two markers 50 Hz apart are not separable in it, and Opus smears each
 * frame into the next). So each missing frame is attributed individually (plan
 * 2026-12-21-agent-start-during-stop-and-mix-repeat, chunk 5b):
 * - Every pushed frame has a push seq; marker i of a burst is seq `base.pushed + i`. The mixer
 *   logs, per (listener, source), every pushed frame that listener did not hear on its own: a
 *   skip as a seq range, a merge (queue slimming, queue overflow, listener catch-up) as one
 *   pair, either side of which may be the one heard. Concealment removes nothing.
 * - lost == []: every marker index not heard is in a skip range, or in a pair whose other side
 *   was heard; otherwise, within its gap, an ambiguous or interior-silent frame (a cross-fade,
 *   a faded concealment) stands in for one missing index, as in `analyseSequence`, and a pair
 *   with both sides missing then accounts for one of them. Anything left is a loss.
 * - Stand-ins are capped (plan 2026-12-21, chunk 5c): an undecodable frame needs a cause. A gap
 *   may use one stand-in per concealment the mixer logged inside it, per skip landing (range
 *   entry) touching it, per merged output frame decoded as neither side (pairs of two seqs,
 *   both unheard, stacked merges joined into one frame); each merge pair of two seqs also
 *   lends one stand-in (Opus smear) to one index no pair explains within 2 seqs of it, in any
 *   gap. Measured on 396 clean and stalled bursts,
 *   standInsUsed exceeds `concealed + 2` by up to 47 (backlog drains through merges), so a cap
 *   on concealments alone does not fit. On the received sequence a loss next to an unknown frame
 *   can still use a smear stand-in no frame needed (c5f/batch5, clean: 364/374 loss5 and 349/358
 *   loss10 caught there); the comparison with the tee below catches those.
 * - Two sequences (chunk 5f). The mixer oracle (everything below) judges the listener pump's
 *   write tee, the mixer's output before the Opus encoder, in every run, clean and stalled;
 *   its precondition is that the tee saw every frame the pump wrote. The received sequence
 *   (after encoder, transport and receiver) gets the same checks, plus `afterMixer.faults == []`:
 *   frame by frame it is the tee at one constant offset, except for Opus smear next to a tee
 *   discontinuity (`compareReceived`). That catches every injected loss5, loss10 and replay
 *   (frames removed or repeated; for packets concealed in place see `compareReceived`), also
 *   next to an unknown frame.
 * - Under MIX_FC_EXTERNAL_STALLS `lost` and `onsetExcess` are not asserted on the received
 *   sequence. Both want a logged cause for every unknown frame, and a stop can leave a silent
 *   output frame between two markers: it loses nothing, so the log has no entry, but Opus smears
 *   the frames next to it (`lost`: 7 of 88 unchanged bursts of c5f/batch5; `onsetExcess`: 3 of 87
 *   bursts recorded for this check). The tee comparison sees the silent frame and compares
 *   every slot there, the burst start included, but accepts `ambiguous` right next to the
 *   silent frame.
 * - Burst start (chunk 5f): at the tee nothing may precede marker 0 but the silence before the
 *   burst's first write: no unknown frame and no missing onset marker without a logged cause.
 *   The received sequence holds exactly one frame inserted after the mixer at the talkspurt
 *   start (an ambiguous frame, never in the tee); it stands in for nothing. Any further unknown
 *   frame there fails as `onsetExcess`. Each burst waits for the listener pump's first render,
 *   so no onset tick is popped before the listener joins, and ends on a drained mix (every
 *   frame pushed, the source queue empty, the listener past the last seq), not on a quiet time.
 * - heardInSkipped == []: a heard marker named as skipped is a wrong log (a test bug).
 * - pushed >= sent: the oracle assumes nothing is lost before the mixer pushes (loopback). Fewer
 *   pushes is a transport loss, reported as such.
 * - duplicates <= concealed + listenerRepeated (cumulative): a concealment frame is a faded
 *   repeat of the previous frame, and a render with no new mix tick (two renders at the same
 *   instant, or a burst slot whose tick lies before the listener's cursor) repeats the last
 *   heard tick and is counted as `listenerRepeated`. The mixer does not promise never to
 *   repeat; it promises to count each repeat.
 * - reordered 0, span <= sent - 1, decodeErrors 0, pushed == played + compressed +
 *   overflowCompressed + depth: order and conservation, nothing silently overwritten (on the
 *   cumulative `totals`: an identity of the queue's books, not a budget). `analyseSequence` is
 *   given the burst's merge count (counters at the end minus `base`), so a long run of merged
 *   frames that steps the marker more than half its period ahead is read as forward.
 */
function expectContinuous({ seq, burst, mix, afterMixer, totals }: CaseResult): void {
  const detail = JSON.stringify({ afterMixer, mix, seq, burst, totals })
  expect(burst.pushed, `transport loss before the mixer: ${detail}`).toBeGreaterThanOrEqual(
    burst.sent,
  )
  expect(totals, detail).not.toBeNull()
  const t = totals!
  const sides: Array<[string, { seq: SequenceAnalysis; burst: BurstAccounting }]> = [
    ['mixer output', mix],
    ['received', { seq, burst }],
  ]
  for (const [side, r] of sides) {
    const a = r.burst.attribution
    if (side === 'mixer output' || !EXTERNAL_STALLS) {
      expect(a.lost, `${side}: frames lost without a counted reason: ${detail}`).toEqual([])
      expect(a.onsetExcess, `${side}: unexplained frames at the burst start: ${detail}`).toBe(0)
    }
    expect(a.heardInSkipped, `${side}: heard markers logged as skipped: ${detail}`).toEqual([])
    expect(r.seq.reordered, `${side}: ${detail}`).toBe(0)
    expect(r.seq.span, `${side}: ${detail}`).toBeLessThanOrEqual(burst.sent - 1)
    expect(r.seq.duplicates, `${side}: ${detail}`).toBeLessThanOrEqual(
      t.concealed + t.listenerRepeated,
    )
  }
  expect(afterMixer.faults, `received differs from the mixer output: ${detail}`).toEqual([])
  expect(t.decodeErrors, detail).toBe(0)
  // `overflowCompressed` is not asserted to be 0: when the whole test process is starved for
  // about a second (a shared CI host), the source queue fills to its 50-frame capacity and the
  // two oldest frames are merged, logged as a pair like any other merge. Run 39394607747:
  // overflow 1, compressed 23.
  expect(t.pushed, detail).toBeGreaterThanOrEqual(MARKED_FRAMES)
  expect(t.pushed, detail).toBe(t.played + t.compressed + t.overflowCompressed + t.depth)
}

describe.skipIf(!nativeAvailable())('SessionPod mix frame continuity (JS to JS)', () => {
  let server: SignalingServer
  let wsUrl: string
  let pod: SessionPod

  beforeAll(async () => {
    resetProcessVoiceSessionBudget()
    server = new SignalingServer({ port: 0 })
    await server.listen(0, '127.0.0.1')
    wsUrl = `ws://127.0.0.1:${server.port}`
    pod = new SessionPod(server, {
      signalingUrl: wsUrl,
      iceServers: defaultIceConfig.iceServers,
      sessionMode: 'voice+data',
      teardownIdleSessions: false,
      voiceConfig: { stt: { provider: 'mock' }, tts: { provider: 'mock' } },
      sessionBudget: new VoiceSessionBudget(8),
      maxPreparedSessions: 8,
    })
    await pod.ensureSession(SPEAKER_SESSION)
    await pod.ensureSession(LISTENER_SESSION)
  })

  afterAll(async () => {
    await pod.close().catch(() => undefined)
    resetProcessVoiceSessionBudget()
  })

  /** `caseKey` names the clients and the mix group; it must be unique per case in this file. */
  async function runCase(
    pattern: SendPattern,
    caseKey: string = pattern,
    listenerHolds = 0,
  ): Promise<CaseResult & { heldBacklogDepth?: number }> {
    const ids = clientIds(caseKey)
    const [speaker, listener] = await connectAllOrCloseAll(
      [
        () => connectClientToSession(wsUrl, SPEAKER_SESSION, ids.speaker),
        () => connectClientToSession(wsUrl, LISTENER_SESSION, ids.listener),
      ],
      closeClient,
    )
    try {
      // The mix graph is shared by both sessions. A non-positional group with both clients:
      // each participant hears the others (mix-minus), so the listener's mix is only the
      // speaker (the listener's own mic is silent).
      const host = getVoiceHostForSession(pod, LISTENER_SESSION)
      expect(host).toBeDefined()
      host!.createMixGroup({ id: `fc-${caseKey}`, clientIds: [ids.speaker, ids.listener] })
      await listener.mic.writeSample(Buffer.alloc(960), 5)
      await waitForVoiceClientActive(pod, ids.speaker)
      await waitForVoiceClientActive(pod, ids.listener)
      await waitForListenerPumpFirstRender(host!, ids.listener, caseKey)
      // The mixer's accounting log is off by default (production never records it); the
      // oracle needs it from before the first burst. Idempotent on the shared graph.
      expect(
        host!.getClientMixer()?.setMixAccounting(true),
        `${caseKey}: native mix accounting`,
      ).toBe(true)

      const mixer = host!.getClientMixer()
      const speakerParticipant = host!.resolveParticipantId(ids.speaker)
      // Every mixer that runs a pump on the shared graph (one per session host).
      const mixers = [
        ...new Set(
          [SPEAKER_SESSION, LISTENER_SESSION]
            .map((sessionId) => getVoiceHostForSession(pod, sessionId)?.getClientMixer())
            .filter((m): m is NonNullable<typeof m> => m !== undefined),
        ),
      ]
      let heldBacklogDepth: number | undefined
      let pushedAtStallEnd = 0
      // The overflow precondition is that the backlog reaches the source queue faster than the
      // pump drains it. On a CPU-starved host the backlog trickles in and the pump keeps the
      // depth under capacity (overflow 0). Hold every pump on the graph while the backlog is
      // written and wait until all of it has been pushed, so the queue fills past capacity on
      // every host. The hold is shorter than the pump's slot-skip threshold, so the resumed
      // pumps skip nothing (`listenerSkipped` 0); the 50-frame queue drains through counted
      // pop compression (`compressed`).
      const stallHooks: StallHooks | undefined =
        pattern === 'paced-stall-1200ms'
          ? {
              async onStallEnd() {
                await Promise.all(mixers.map((m) => m.pauseAllMixPumps()))
                pushedAtStallEnd = mixer?.mixStats(speakerParticipant)?.pushed ?? 0
              },
              async onBacklogWritten() {
                try {
                  const deadline = Date.now() + BACKLOG_ARRIVAL_TIMEOUT_MS
                  for (;;) {
                    const s = mixer?.mixStats(speakerParticipant)
                    if (s && s.pushed - pushedAtStallEnd >= LONG_STALL_BACKLOG_FRAMES) {
                      heldBacklogDepth = s.depth
                      break
                    }
                    if (Date.now() > deadline) {
                      throw new Error(
                        `${pattern}: held backlog did not reach the source queue within ` +
                          `${BACKLOG_ARRIVAL_TIMEOUT_MS}ms (${JSON.stringify(s)})`,
                      )
                    }
                    await delay(5)
                  }
                } finally {
                  for (const m of mixers) m.resumeAllMixPumps()
                }
              },
            }
          : undefined

      const speakerStats = () =>
        host!.getClientMixer()?.mixStats(host!.resolveParticipantId(ids.speaker)) ?? null
      const accountingLog = () =>
        host!
          .getClientMixer()
          ?.mixAccountingLog(
            host!.resolveParticipantId(ids.listener),
            host!.resolveParticipantId(ids.speaker),
          ) ?? null
      const tee = attachListenerTee(mixer!, host!.resolveParticipantId(ids.listener), caseKey)
      const recorder = startListenerRecorder(listener.agentAudio)
      const base = speakerStats()
      expect(base, `${caseKey}: speaker stats before the burst`).toBeTruthy()
      const holdTimers: NodeJS.Timeout[] = []
      try {
        for (let h = 1; h <= listenerHolds; h++) {
          const at = h * LISTENER_HOLD_EVERY_MS
          holdTimers.push(
            setTimeout(() => void mixer!.pauseAllMixPumps(), at),
            setTimeout(() => mixer!.resumeAllMixPumps(), at + LISTENER_HOLD_MS),
          )
        }
        const sending = sendMarkedFrames(speaker.mic, pattern, stallHooks)
        // Surface a rejected write (e.g. an unsupported packet size) instead of timing out.
        const sendFailed = sending.then(() => new Promise<never>(() => undefined))
        await withDeadline(
          Promise.race([recorder.firstMarker, sendFailed]),
          `${pattern}: first marker frame`,
        )
        await sending
        await waitForBurstDrained(
          mixer!,
          host!.resolveParticipantId(ids.listener),
          host!.resolveParticipantId(ids.speaker),
          base!.pushed + MARKED_FRAMES - 1,
          `${caseKey}: end of marked stream`,
        )
        await waitForReceivedEnd(recorder, `${caseKey}: end of marked stream`)
        await tee.catchUp(`${caseKey}: end of marked stream`)
      } finally {
        holdTimers.forEach(clearTimeout)
        if (process.env.MIX_FC_DUMP) {
          const s = speakerStats()
          const heardHi = mixer?.mixHeardHi(
            host!.resolveParticipantId(ids.listener),
            host!.resolveParticipantId(ids.speaker),
          )
          console.log(
            `STOPSTATS ${caseKey} ${JSON.stringify({ pushed: s?.pushed, played: s?.played, depth: s?.depth, heardHi })}`,
          )
        }
        if (listenerHolds > 0) mixer!.resumeAllMixPumps()
        await recorder.stop()
        const teeMeta = tee.detach()
        if (process.env.MIX_FC_DUMP) console.log(`TEEMETA ${caseKey} ${JSON.stringify(teeMeta)}`)
        if (process.env.MIX_FC_DUMP) {
          const counts = new Map<string, number>()
          for (const d of recorder.detected) counts.set(String(d), (counts.get(String(d)) ?? 0) + 1)
          console.log(
            `RECORDED ${pattern} frames=${recorder.detected.length} ${JSON.stringify([...counts])}`,
          )
        }
      }
      const totals = speakerStats()
      const burst = accountBurst(recorder.detected, base!, totals, accountingLog())
      const counted = {
        mergedFrames: mergedFrames(totals) - mergedFrames(base),
        listenerCatchupFrames:
          (totals?.listenerCatchupCompressed ?? 0) - base!.listenerCatchupCompressed,
        listenerSkippedFrames: (totals?.listenerSkipped ?? 0) - base!.listenerSkipped,
      }
      const result = analyseSequence(recorder.detected, counted)
      const mix = {
        seq: analyseSequence(tee.detected, counted),
        burst: accountBurst(tee.detected, base!, totals, accountingLog(), 0, false),
      }
      const afterMixer = compareReceived(tee.detected, recorder.detected, base!.pushed, burst.log)
      // Machine-readable lines for aggregating repeated runs (and the evidence injector).
      if (process.env.MIX_FC_DUMP) {
        console.log(`SEQ ${caseKey} ${JSON.stringify(recorder.detected)}`)
        console.log(`TEE ${caseKey} ${JSON.stringify(tee.detected)}`)
        console.log(`TEETIMES ${caseKey} ${JSON.stringify(tee.times)}`)
        console.log(
          `ACCT ${caseKey} ${JSON.stringify({ base: base!.pushed, merged: mergedFrames(totals) - mergedFrames(base), catchup: (totals?.listenerCatchupCompressed ?? 0) - base!.listenerCatchupCompressed, skipped: (totals?.listenerSkipped ?? 0) - base!.listenerSkipped, sent: burst.sent, pushed: burst.pushed, concealed: totals?.concealed, listenerRepeated: totals?.listenerRepeated, concealedBurst: (totals?.concealed ?? 0) - base!.concealed, standInsUsed: burst.attribution.standInsUsed, standInGaps: burst.attribution.standInGaps, log: burst.log })}`,
        )
      }
      console.log(
        `MIXSTATS ${JSON.stringify({ pattern, ...result, attribution: burst.attribution, mixAttribution: mix.burst.attribution, afterMixer, totals, heldBacklogDepth })}`,
      )
      return { seq: result, burst, mix, afterMixer, totals, heldBacklogDepth }
    } finally {
      closeClient(speaker)
      closeClient(listener)
      await delay(200)
    }
  }

  /**
   * One speaker connection that streams a marked burst, stays silent for `pauseMs`, then
   * streams again under the SAME speaker (mix source) id. Returns one result per burst plus
   * the time from the first write of that burst to the first marker frame heard (logged
   * only: it includes host scheduling). After the pause, `resume` holds the source stats
   * read just before the second burst and right after its first frame was pushed.
   */
  async function runPausedCase(
    pattern: SendPattern,
    caseKey: string,
    pauseMs: number,
  ): Promise<{
    bursts: Array<CaseResult & { firstFrameMs: number }>
    resume: { beforeFirstPush: MixStats; afterFirstPush: MixStats }
  }> {
    const ids = clientIds(caseKey)
    const [speaker, listener] = await connectAllOrCloseAll(
      [
        () => connectClientToSession(wsUrl, SPEAKER_SESSION, ids.speaker),
        () => connectClientToSession(wsUrl, LISTENER_SESSION, ids.listener),
      ],
      closeClient,
    )
    try {
      const host = getVoiceHostForSession(pod, LISTENER_SESSION)
      expect(host).toBeDefined()
      host!.createMixGroup({ id: `fc-${caseKey}`, clientIds: [ids.speaker, ids.listener] })
      await listener.mic.writeSample(Buffer.alloc(960), 5)
      await waitForVoiceClientActive(pod, ids.speaker)
      await waitForVoiceClientActive(pod, ids.listener)
      await waitForListenerPumpFirstRender(host!, ids.listener, caseKey)
      // The mixer's accounting log is off by default (production never records it); the
      // oracle needs it from before the first burst. Idempotent on the shared graph.
      expect(
        host!.getClientMixer()?.setMixAccounting(true),
        `${caseKey}: native mix accounting`,
      ).toBe(true)

      const speakerStats = () =>
        host!.getClientMixer()?.mixStats(host!.resolveParticipantId(ids.speaker)) ?? null
      const accountingLog = () =>
        host!
          .getClientMixer()
          ?.mixAccountingLog(
            host!.resolveParticipantId(ids.listener),
            host!.resolveParticipantId(ids.speaker),
          ) ?? null
      const tee = attachListenerTee(
        host!.getClientMixer()!,
        host!.resolveParticipantId(ids.listener),
        caseKey,
      )
      const recorder = startListenerRecorder(listener.agentAudio)
      const results: Array<CaseResult & { firstFrameMs: number }> = []
      let resume: { beforeFirstPush: MixStats; afterFirstPush: MixStats } | undefined
      try {
        let from = 0
        let teeFrom = 0
        for (let burst = 0; burst < 2; burst++) {
          let onFirstWritten: (() => Promise<void>) | undefined
          let base = speakerStats()
          if (burst > 0) {
            await delay(pauseMs)
            from = recorder.nextStream()
            await tee.catchUp(`${caseKey}: tee before burst ${burst}`)
            teeFrom = tee.detected.length
            // The first push after the pause is the only one whose arrival gap spans the
            // pause, and host load can only make that gap longer. Hold the sender after its
            // first frame until that frame is in the source queue, so the queue state read
            // here follows exactly that one push on every host.
            const beforeFirstPush = speakerStats()
            base = beforeFirstPush
            expect(
              beforeFirstPush,
              `${caseKey}: speaker stats before the second burst`,
            ).toBeTruthy()
            onFirstWritten = async () => {
              const deadline = Date.now() + BACKLOG_ARRIVAL_TIMEOUT_MS
              for (;;) {
                const s = speakerStats()
                if (s && s.pushed > beforeFirstPush!.pushed) {
                  resume = { beforeFirstPush: beforeFirstPush!, afterFirstPush: s }
                  return
                }
                if (Date.now() > deadline) {
                  throw new Error(
                    `${caseKey}: first frame after the pause did not reach the source queue ` +
                      `within ${BACKLOG_ARRIVAL_TIMEOUT_MS}ms (${JSON.stringify(s)})`,
                  )
                }
                await delay(1)
              }
            }
          }
          const startedAt = Date.now()
          const sending = sendMarkedFrames(speaker.mic, pattern, undefined, onFirstWritten)
          // Reproduction knob: block the JS thread (sender and listener reader) shortly after
          // the second burst starts, like the CI host stall of run 41546081846 (first frame
          // heard 263 ms after the write, 25 frames merged, target 2).
          const pauseStallMs = Number(process.env.MIX_FC_PAUSE_STALL_MS ?? 0)
          if (burst > 0 && pauseStallMs > 0) {
            setTimeout(
              () => Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, pauseStallMs),
              5,
            )
          }
          const sendFailed = sending.then(() => new Promise<never>(() => undefined))
          await withDeadline(
            Promise.race([recorder.firstMarker, sendFailed]),
            `${pattern}: burst ${burst} first marker frame`,
          )
          const firstFrameMs = Date.now() - startedAt
          await sending
          await waitForBurstDrained(
            host!.getClientMixer()!,
            host!.resolveParticipantId(ids.listener),
            host!.resolveParticipantId(ids.speaker),
            base!.pushed + MARKED_FRAMES - 1,
            `${caseKey}: burst ${burst} end of marked stream`,
          )
          await waitForReceivedEnd(recorder, `${caseKey}: burst ${burst} end of marked stream`)
          await tee.catchUp(`${caseKey}: burst ${burst} end of marked stream`)
          if (process.env.MIX_FC_DUMP) {
            const s = speakerStats()
            console.log(
              `STOPSTATS ${caseKey}-burst${burst} ${JSON.stringify({ pushed: s?.pushed, played: s?.played, depth: s?.depth })}`,
            )
          }
          // Each burst is attributed from its own base seq (read before its first write).
          expect(base, `${caseKey}: speaker stats before burst ${burst}`).toBeTruthy()
          const totals = speakerStats()
          const detected = recorder.detected.slice(from)
          const accounting = accountBurst(detected, base!, totals, accountingLog())
          const counted = {
            mergedFrames: mergedFrames(totals) - mergedFrames(base),
            listenerCatchupFrames:
              (totals?.listenerCatchupCompressed ?? 0) - base!.listenerCatchupCompressed,
            listenerSkippedFrames: (totals?.listenerSkipped ?? 0) - base!.listenerSkipped,
          }
          const seq = analyseSequence(detected, counted)
          const teeSlice = tee.detected.slice(teeFrom)
          const mix = {
            seq: analyseSequence(teeSlice, counted),
            burst: accountBurst(teeSlice, base!, totals, accountingLog(), 0, false),
          }
          const afterMixer = compareReceived(teeSlice, detected, base!.pushed, accounting.log)
          console.log(
            `MIXSTATS ${JSON.stringify({ pattern: `${caseKey}-burst${burst}`, ...seq, firstFrameMs, attribution: accounting.attribution, afterMixer, totals, resume: burst > 0 ? resume : undefined })}`,
          )
          if (process.env.MIX_FC_DUMP) {
            console.log(`SEQ ${caseKey}-burst${burst} ${JSON.stringify(detected)}`)
            console.log(`TEE ${caseKey}-burst${burst} ${JSON.stringify(teeSlice)}`)
            console.log(
              `ACCT ${caseKey}-burst${burst} ${JSON.stringify({ base: base!.pushed, merged: mergedFrames(totals) - mergedFrames(base), catchup: (totals?.listenerCatchupCompressed ?? 0) - base!.listenerCatchupCompressed, skipped: (totals?.listenerSkipped ?? 0) - base!.listenerSkipped, sent: accounting.sent, pushed: accounting.pushed, concealed: totals?.concealed, listenerRepeated: totals?.listenerRepeated, concealedBurst: (totals?.concealed ?? 0) - base!.concealed, standInsUsed: accounting.attribution.standInsUsed, standInGaps: accounting.attribution.standInGaps, log: accounting.log })}`,
            )
          }
          results.push({ seq, burst: accounting, mix, afterMixer, totals, firstFrameMs })
        }
      } finally {
        await recorder.stop()
        const teeMeta = tee.detach()
        if (process.env.MIX_FC_DUMP) console.log(`TEEMETA ${caseKey} ${JSON.stringify(teeMeta)}`)
      }
      expect(resume, `${caseKey}: no first push observed after the pause`).toBeDefined()
      return { bursts: results, resume: resume! }
    } finally {
      closeClient(speaker)
      closeClient(listener)
      await delay(200)
    }
  }

  it('control (no mixer): direct paced path is intact', { timeout: 90_000 }, async () => {
    const r = await runDirectControl('paced')
    expect(r.gaps, JSON.stringify(r)).toBe(0)
    expect(r.duplicates, JSON.stringify(r)).toBe(0)
    expect(r.played, JSON.stringify(r)).toBeGreaterThanOrEqual(145)
  })

  it('paced 20 ms: no gaps, no duplicates', { timeout: 90_000 }, async () => {
    expectContinuous(await runCase('paced'))
  })

  it(
    'a 300 ms stall of the sender thread: merged frames are not read as reordered',
    { timeout: 90_000 },
    async () => {
      // The stall leaves ~15 frames to arrive as a burst, which the queue then merges (counted
      // as `compressed`). 11 to 13 merged outputs step the marker 23 to 25 ahead. That was
      // more than half the marker period of 40 used at first, and read as a backward jump
      // (`reordered` 13 to 17 on every run).
      const r = await runCase('paced-stall-300ms')
      expect(r.totals!.compressed, JSON.stringify(r)).toBeGreaterThanOrEqual(10)
      expectContinuous(r)
    },
  )

  it(
    'a 1.2 s stall of the sender thread: the queue overflow merge is counted, not a loss',
    { timeout: 90_000 },
    async () => {
      // The stall leaves 60 frames overdue. They are written back to back while every mix
      // pump is held (see `stallHooks` in runCase), so the source queue receives all 60 with
      // no pop in between: more than its 50-frame (1 s) capacity, and the two oldest frames
      // are merged (`overflowCompressed`). Without the hold the outcome depended on how fast
      // the backlog arrived (CI run 41309444180: overflow 0, the pump drained it in time).
      // A CPU-starved CI host does the same to any case (run 39394607747: overflow 1,
      // compressed 23 on a plain paced case).
      const r = await runCase('paced-stall-1200ms')
      const detail = JSON.stringify(r)
      // Precondition first: the queue was at capacity when the backlog had arrived.
      expect(r.heldBacklogDepth, detail).toBe(SOURCE_QUEUE_CAPACITY)
      // The 1.2 s hole in the source stream is interior silence in the recording; every
      // marker is still attributed (the hole delays frames, it does not remove any).
      expect(r.totals!.overflowCompressed, detail).toBeGreaterThanOrEqual(1)
      // Precondition of the hold, on the case's totals. It holds only when the hold is the
      // only stall: an external stall of the whole process (the evidence harness `stall.py`
      // SIGSTOPs the vitest worker, native pumps included, for 20 to 350 ms) makes a pump skip
      // slots and the listener jump once (8 ticks, counted as `listenerSkipped`; chunk 3 seeds 1
      // and 4: gaps 22 <= 83 and 39 <= 78 merges, no loss). Such runs set
      // MIX_FC_EXTERNAL_STALLS=1 and skip only this precondition; normal runs assert it.
      if (process.env.MIX_FC_EXTERNAL_STALLS !== '1') {
        expect(r.totals!.listenerSkipped, detail).toBe(0)
      }
      expectContinuous(r)
    },
  )

  it(
    'a listener whose pump stalls jumps ahead: the frame at each jump is accounted for',
    { timeout: 90_000 },
    async () => {
      // Only the listener's pump is held; the speaker's keeps the media clock running, so the
      // listener falls too far behind to merge and jumps.
      const r = await runCase('paced', 'listener-pump-holds', 5)
      // Precondition, asserted only without external stalls: a SIGSTOP of the whole process
      // (stall.py, MIX_FC_EXTERNAL_STALLS=1) freezes the speaker's pump too, so during such a
      // hold the listener does not fall more than 8 ticks behind and catches up by merging
      // instead of jumping (chunk 5b seeds 3 and 7: 3 of 5 holds jumped, listenerSkipped 33/36).
      if (process.env.MIX_FC_EXTERNAL_STALLS !== '1') {
        expect(r.totals!.listenerSkipped, JSON.stringify(r)).toBeGreaterThanOrEqual(
          5 * MAX_CATCHUP_TICKS,
        )
      }
      expectContinuous(r)
    },
  )

  it('bunched 3 x 20 ms writes every 60 ms', { timeout: 90_000 }, async () => {
    expectContinuous(await runCase('bunched-3x20'))
  })

  it('60 ms Opus packets (one write of 3 frames)', { timeout: 90_000 }, async () => {
    expectContinuous(await runCase('packet-60ms'))
  })

  it('seeded send jitter of +/-30 ms', { timeout: 90_000 }, async () => {
    expectContinuous(await runCase('jitter-30ms'))
  })

  it(
    'after an idle gap a new speaker is heard without gaps or duplicates',
    { timeout: 120_000 },
    async () => {
      // The first case leaves the shared graph's media clock stale; after 1 s idle the pump
      // of the next case's clients resyncs it on its first render, while the new speaker's
      // frames are already queued.
      expectContinuous(await runCase('paced', 'idle-warmup'))
      await delay(1_000)
      expectContinuous(await runCase('paced', 'after-idle'))
    },
  )

  it(
    'after a 1 s pause the same speaker is heard without gaps or duplicates',
    { timeout: 120_000 },
    async () => {
      const {
        bursts: [before, after],
        resume,
      } = await runPausedCase('paced', 'same-speaker-pause', 1_000)
      expectContinuous(before!)
      expectContinuous(after!)
      // A pause is not jitter: the queue keeps its target and the first frame after the pause
      // waits only for the normal prefill (at most `target` ticks), not the 160 ms an inflated
      // target would add. The prefill bound itself is asserted with a frozen clock in the
      // mixer (`a_pause_does_not_count_as_jitter`, crates/mixer/src/elastic.rs). Here the
      // oracle is the queue state right after the one push whose gap spans the pause. A
      // wall-clock latency comparison between the bursts also measures host stalls of the
      // sender, transport and reader (CI run 41546081846: 66 ms vs 263 ms, target 2).
      const detail = JSON.stringify({
        resume,
        firstFrameMs: [before!.firstFrameMs, after!.firstFrameMs],
      })
      expect(resume.afterFirstPush.pushed - resume.beforeFirstPush.pushed, detail).toBe(1)
      expect(resume.afterFirstPush.target, detail).toBe(resume.beforeFirstPush.target)
      // Precondition, asserted only without external stalls: SIGSTOPs during the second burst
      // (stall.py, MIX_FC_EXTERNAL_STALLS=1) are real arrival jitter and raise the estimate
      // (chunk 5b seed 8: target 4); the pause itself is checked by the resume lines above.
      if (process.env.MIX_FC_EXTERNAL_STALLS !== '1') {
        expect(after!.totals!.target, detail).toBeLessThanOrEqual(3)
      }
    },
  )
})
