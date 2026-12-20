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
  detectIndex,
  FrameMarkerGenerator,
  type DetectedIndex,
  type SequenceAnalysis,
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
  let lastFrameAt = Date.now()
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
      lastFrameAt = Date.now()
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
    /** Resolves once no frame has arrived for `ms` (a stream with no idle frames has ended). */
    async quiet(ms: number): Promise<void> {
      while (Date.now() - lastFrameAt < ms) await delay(25)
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
      await withDeadline(
        Promise.race([recorder.ended, recorder.quiet(500)]),
        'control: end of marked stream',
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

/** Output frames the mixer reports as merged: each swallows one marker index. */
function mergedFrames(stats: MixStats | null): number {
  if (!stats) return 0
  return (
    stats.compressed +
    stats.overflowCompressed +
    stats.listenerCatchupCompressed +
    stats.listenerSkipped
  )
}

/**
 * Same bar for every send pattern: the elastic mix queue must not lose a frame silently.
 *
 * The contract (plan 2026-10-11-mix-elastic-jitter-buffer) is "every pushed frame is played,
 * minus explicit, counted time-compression, and underruns are concealed and counted". When the
 * test process is starved of CPU the sender bunches or stalls, which legitimately triggers
 * both, so the bounds are derived from `mixStats` and not fixed constants:
 * - gaps <= compressed + overflowCompressed + listenerCatchupCompressed + listenerSkipped: a
 *   merged pair of frames absorbs one marker index, which `analyseSequence` reports as one gap;
 *   a listener that rendered late merges two popped ticks (`listenerCatchupCompressed`) or, far
 *   behind, jumps over some (`listenerSkipped`). This is the hole detector: the heard marker
 *   sequence is complete apart from frames the mixer accounts for. Anything beyond that is a
 *   frame that vanished silently (before the listener catch-up fix, a 100 ms stall of the
 *   pump left holes of 8 to 9 frames with every counter clean).
 * - duplicates <= concealed: a concealment frame is a faded repeat of the previous frame.
 * - ambiguous <= 5 + concealed + compressed + listenerCatchupCompressed + jumps: each concealed
 *   frame (faded) and each cross-faded merge is ambiguous (an ambiguous frame stands in for its
 *   missing index, see `analyseSequence`). The 5 covers the stream edges and a few
 *   frames no counter explains (a stalled run had two ambiguous frames in place of one source
 *   frame, twice, with `concealed` 1).
 *   A jump (`listenerSkipped`) splices two distant frames, and the frame at the splice is
 *   ambiguous. A jump skips at least MAX_CATCHUP_TICKS frames in the arms a pump normally
 *   reaches, which bounds the jump count.
 * - reordered 0, decodeErrors 0, pushed == played + compressed + overflowCompressed + depth:
 *   conservation, nothing silently overwritten. `analyseSequence` is given the merge count, so a
 *   long run of merged frames that steps the marker more than half its period ahead is read as
 *   forward and not as a backward jump, while an adjacent swap still counts.
 * - played >= 145 - 2 * merged: a merge costs two advancing markers (the absorbed index and the
 *   cross-faded frame itself, which is ambiguous). The 5 are the same edge and stall frames as in
 *   the ambiguous bound.
 * - The pump renders at its scheduled slot time (`renderOutput(id, atMs)`), so a late timer
 *   or a catch-up double render plays the next frame and never repeats the previous.
 */
function expectContinuous({ seq, stats }: { seq: SequenceAnalysis; stats: MixStats | null }): void {
  const detail = JSON.stringify({ seq, stats })
  expect(stats, detail).not.toBeNull()
  const s = stats!
  const merged = mergedFrames(s)
  expect(seq.gaps, detail).toBeLessThanOrEqual(merged)
  expect(seq.reordered, detail).toBe(0)
  // A replay that the merge budget reads as a long forward step walks about one marker
  // period too far.
  expect(seq.span, detail).toBeLessThanOrEqual(MARKED_FRAMES - 1)
  expect(seq.duplicates, detail).toBeLessThanOrEqual(s.concealed)
  expect(seq.played, detail).toBeGreaterThanOrEqual(145 - 2 * merged)
  expect(seq.ambiguous, detail).toBeLessThanOrEqual(
    5 +
      s.concealed +
      s.compressed +
      s.listenerCatchupCompressed +
      Math.ceil(s.listenerSkipped / MAX_CATCHUP_TICKS),
  )
  expect(s.decodeErrors, detail).toBe(0)
  // `overflowCompressed` is not asserted to be 0: when the whole test process is starved for
  // about a second (a shared CI host), the source queue fills to its 50-frame capacity and the
  // two oldest frames are merged. That is the same counted, cross-faded merge as `compressed`
  // (it is in `mergedFrames` and in the conservation line below), so a hole beyond it still
  // fails the gap and conservation checks. Run 39394607747: overflow 1, compressed 23, every
  // other bound held.
  expect(s.pushed, detail).toBeGreaterThanOrEqual(MARKED_FRAMES)
  expect(s.pushed, detail).toBe(s.played + s.compressed + s.overflowCompressed + s.depth)
}

/** The accounting-only subset of the bar, for runs whose source stream itself has a long hole. */
function expectAccounted({ seq, stats }: { seq: SequenceAnalysis; stats: MixStats | null }): void {
  const detail = JSON.stringify({ seq, stats })
  expect(stats, detail).not.toBeNull()
  const s = stats!
  expect(seq.gaps, detail).toBeLessThanOrEqual(mergedFrames(s))
  expect(seq.reordered, detail).toBe(0)
  expect(seq.span, detail).toBeLessThanOrEqual(MARKED_FRAMES - 1)
  expect(seq.duplicates, detail).toBeLessThanOrEqual(s.concealed)
  expect(s.decodeErrors, detail).toBe(0)
  expect(s.pushed, detail).toBe(s.played + s.compressed + s.overflowCompressed + s.depth)
}

describe('continuity bounds', () => {
  it('a listener jump allows one more ambiguous frame (CI run 50477357862)', () => {
    expectContinuous({
      seq: {
        played: 100,
        gaps: 22,
        duplicates: 0,
        trailingDuplicates: 0,
        reordered: 0,
        ambiguous: 29,
        silent: 18,
        interiorSilence: 2,
        firstIndexAt: 3,
        span: 149,
      },
      stats: {
        pushed: 151,
        played: 131,
        compressed: 20,
        concealed: 3,
        overflowCompressed: 0,
        decodeErrors: 0,
        listenerCatchupCompressed: 0,
        listenerSkipped: 8,
        depth: 0,
        target: 2,
      },
    })
  })

  // A stalled run had two ambiguous frames in place of one source frame, twice: played 86 with 31
  // merges. This is the same run with a third such pair.
  it('three ambiguous pairs no counter explains are allowed', () => {
    expectContinuous({
      seq: {
        played: 85,
        gaps: 31,
        duplicates: 0,
        trailingDuplicates: 0,
        reordered: 0,
        ambiguous: 37,
        silent: 16,
        interiorSilence: 0,
        firstIndexAt: 3,
        span: 149,
      },
      stats: {
        pushed: 151,
        played: 120,
        compressed: 31,
        concealed: 1,
        overflowCompressed: 0,
        decodeErrors: 0,
        listenerCatchupCompressed: 0,
        listenerSkipped: 0,
        depth: 0,
        target: 2,
      },
    })
  })
})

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
  ): Promise<{ seq: SequenceAnalysis; stats: MixStats | null; heldBacklogDepth?: number }> {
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

      const recorder = startListenerRecorder(listener.agentAudio)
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
        recorder.rearmEnd()
        await withDeadline(
          Promise.race([recorder.ended, recorder.quiet(500)]),
          `${pattern}: end of marked stream`,
        )
      } finally {
        holdTimers.forEach(clearTimeout)
        if (listenerHolds > 0) mixer!.resumeAllMixPumps()
        await recorder.stop()
        if (process.env.MIX_FC_DUMP) {
          const counts = new Map<string, number>()
          for (const d of recorder.detected) counts.set(String(d), (counts.get(String(d)) ?? 0) + 1)
          console.log(
            `RECORDED ${pattern} frames=${recorder.detected.length} ${JSON.stringify([...counts])}`,
          )
        }
      }
      const stats =
        host!.getClientMixer()?.mixStats(host!.resolveParticipantId(ids.speaker)) ?? null
      const result = analyseSequence(recorder.detected, {
        mergedFrames: mergedFrames(stats),
        listenerCatchupFrames: stats?.listenerCatchupCompressed ?? 0,
        listenerSkippedFrames: stats?.listenerSkipped ?? 0,
      })
      // Machine-readable line for aggregating repeated runs.
      if (process.env.MIX_FC_DUMP) {
        console.log(`SEQ ${pattern} ${JSON.stringify(recorder.detected)}`)
      }
      console.log(`MIXSTATS ${JSON.stringify({ pattern, ...result, stats, heldBacklogDepth })}`)
      return { seq: result, stats, heldBacklogDepth }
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
    bursts: Array<{ seq: SequenceAnalysis; stats: MixStats | null; firstFrameMs: number }>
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

      const speakerStats = () =>
        host!.getClientMixer()?.mixStats(host!.resolveParticipantId(ids.speaker)) ?? null
      const recorder = startListenerRecorder(listener.agentAudio)
      const results: Array<{
        seq: SequenceAnalysis
        stats: MixStats | null
        firstFrameMs: number
      }> = []
      let resume: { beforeFirstPush: MixStats; afterFirstPush: MixStats } | undefined
      try {
        let from = 0
        for (let burst = 0; burst < 2; burst++) {
          let onFirstWritten: (() => Promise<void>) | undefined
          if (burst > 0) {
            await delay(pauseMs)
            from = recorder.nextStream()
            // The first push after the pause is the only one whose arrival gap spans the
            // pause, and host load can only make that gap longer. Hold the sender after its
            // first frame until that frame is in the source queue, so the queue state read
            // here follows exactly that one push on every host.
            const beforeFirstPush = speakerStats()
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
          await withDeadline(
            Promise.race([recorder.ended, recorder.quiet(500)]),
            `${pattern}: burst ${burst} end of marked stream`,
          )
          const stats = speakerStats()
          const seq = analyseSequence(recorder.detected.slice(from), {
            mergedFrames: mergedFrames(stats),
            listenerCatchupFrames: stats?.listenerCatchupCompressed ?? 0,
            listenerSkippedFrames: stats?.listenerSkipped ?? 0,
          })
          console.log(
            `MIXSTATS ${JSON.stringify({ pattern: `${caseKey}-burst${burst}`, ...seq, firstFrameMs, stats, resume: burst > 0 ? resume : undefined })}`,
          )
          results.push({ seq, stats, firstFrameMs })
        }
      } finally {
        await recorder.stop()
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
      expect(r.stats!.compressed, JSON.stringify(r)).toBeGreaterThanOrEqual(10)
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
      // The 1.2 s hole in the source stream is not a continuity failure of the mixer (the
      // recorder sees it as interior silence), so only the accounting is asserted.
      expect(r.stats!.overflowCompressed, detail).toBeGreaterThanOrEqual(1)
      expect(r.stats!.listenerSkipped, detail).toBe(0)
      expectAccounted(r)
    },
  )

  it(
    'a listener whose pump stalls jumps ahead: the frame at each jump is accounted for',
    { timeout: 90_000 },
    async () => {
      // Only the listener's pump is held; the speaker's keeps the media clock running, so the
      // listener falls too far behind to merge and jumps.
      const r = await runCase('paced', 'listener-pump-holds', 5)
      expect(r.stats!.listenerSkipped, JSON.stringify(r)).toBeGreaterThanOrEqual(
        5 * MAX_CATCHUP_TICKS,
      )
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
      expect(after!.stats!.target, detail).toBeLessThanOrEqual(3)
    },
  )
})
