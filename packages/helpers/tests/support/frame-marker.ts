/**
 * Frame-index marker for audio continuity tests.
 *
 * Each 20 ms source frame (960 samples @ 48 kHz, stereo, L=R) carries a sine at
 * `f(i) = 400 + 50 * (i mod 160)` Hz (400 to 8350 Hz), amplitude 0.3 FS, phase-continuous
 * across frames. The period is longer than the longest stream these tests send (150 frames),
 * so a marker never repeats within a stream and a step of any length is read at its real
 * length. The candidate frequencies are exact multiples of the 50 Hz bin spacing of a
 * 960-sample window, so the Goertzel detector sees them as orthogonal. A cross-faded merge of
 * two frames or concealment shows up as `ambiguous`, a missing frame as a gap in the unwrapped
 * sequence.
 *
 * Rust twin (same constants): crates/conference/tests/support/frame_marker.rs.
 */

export const MARKER_SAMPLE_RATE = 48_000
export const MARKER_SAMPLES_PER_FRAME = 960
export const MARKER_FRAME_BYTES = 3_840
/** Must stay above the number of frames in one marked stream, see the file comment. */
export const MARKER_PERIOD = 160
export const MARKER_BASE_HZ = 400
export const MARKER_STEP_HZ = 50
export const MARKER_AMPLITUDE = 0.3
/** Argmax must beat the runner-up by this many dB, else the frame is `ambiguous`. */
export const MARKER_MIN_MARGIN_DB = 6
/** Frames whose RMS is below this level (dBFS) are `silence`. */
export const MARKER_SILENCE_DBFS = -50

export type DetectedIndex = number | 'ambiguous' | 'silence'

export function markerFrequencyHz(i: number): number {
  const k = ((i % MARKER_PERIOD) + MARKER_PERIOD) % MARKER_PERIOD
  return MARKER_BASE_HZ + MARKER_STEP_HZ * k
}

export interface MarkedFrameOptions {
  /** Shared phase state; omit for a frame that starts at phase 0 (not continuous). */
  state?: MarkerPhaseState
  /** Amplitude as a fraction of full scale (default 0.3). */
  amplitude?: number
}

export interface MarkerPhaseState {
  /** Radians, kept in [0, 2*PI). */
  phase: number
}

export function createMarkerPhaseState(): MarkerPhaseState {
  return { phase: 0 }
}

/** One 3840-byte frame (48 kHz stereo s16le, L=R) carrying marker index `i`. */
export function markedFrame(i: number, opts: MarkedFrameOptions = {}): Buffer {
  const state = opts.state ?? createMarkerPhaseState()
  const amp = (opts.amplitude ?? MARKER_AMPLITUDE) * 32_767
  const step = (2 * Math.PI * markerFrequencyHz(i)) / MARKER_SAMPLE_RATE
  const pcm = Buffer.alloc(MARKER_FRAME_BYTES)
  let phase = state.phase
  for (let n = 0; n < MARKER_SAMPLES_PER_FRAME; n++) {
    const s = Math.round(amp * Math.sin(phase))
    pcm.writeInt16LE(s, n * 4)
    pcm.writeInt16LE(s, n * 4 + 2)
    phase += step
  }
  state.phase = phase % (2 * Math.PI)
  return pcm
}

/** Generator that owns the phase state: `next(i)` returns frame `i`. */
export class FrameMarkerGenerator {
  private readonly state = createMarkerPhaseState()
  next(i: number, amplitude?: number): Buffer {
    return markedFrame(i, { state: this.state, amplitude })
  }
}

function goertzel(x: Float64Array, freq: number): number {
  const n = x.length
  const omega = (2 * Math.PI * Math.round((n * freq) / MARKER_SAMPLE_RATE)) / n
  const coeff = 2 * Math.cos(omega)
  let s1 = 0
  let s2 = 0
  for (let i = 0; i < n; i++) {
    const s0 = x[i]! + coeff * s1 - s2
    s2 = s1
    s1 = s0
  }
  return s1 * s1 + s2 * s2 - coeff * s1 * s2
}

/** Detect the marker index of one 3840-byte frame (left channel). */
export function detectIndex(frame: Buffer): DetectedIndex {
  const n = Math.min(MARKER_SAMPLES_PER_FRAME, Math.floor(frame.length / 4))
  if (n < MARKER_SAMPLES_PER_FRAME) return 'silence'
  const x = new Float64Array(n)
  let energy = 0
  for (let i = 0; i < n; i++) {
    x[i] = frame.readInt16LE(i * 4)
    energy += x[i]! * x[i]!
  }
  const rms = Math.sqrt(energy / n)
  const dbfs = 20 * Math.log10(Math.max(rms, 1e-9) / 32_768)
  if (dbfs < MARKER_SILENCE_DBFS) return 'silence'
  let best = -1
  let bestP = -1
  let second = -1
  for (let k = 0; k < MARKER_PERIOD; k++) {
    const p = goertzel(x, markerFrequencyHz(k))
    if (p > bestP) {
      second = bestP
      bestP = p
      best = k
    } else if (p > second) {
      second = p
    }
  }
  const marginDb = 10 * Math.log10(Math.max(bestP, 1e-9) / Math.max(second, 1e-9))
  return marginDb >= MARKER_MIN_MARGIN_DB ? best : 'ambiguous'
}

export interface SequenceAnalysis {
  /** Frames that advanced the unwrapped sequence (first frame included). */
  played: number
  /** Marker indices missing between heard frames and not explained by an unknown frame. */
  gaps: number
  /** An index repeated back-to-back (replayed or concealed frame) before a later marker. */
  duplicates: number
  /** Repeats after the last advancing marker (the end-of-stream concealment tail). */
  trailingDuplicates: number
  /** Indices that went backwards (delta > half the period). */
  reordered: number
  /** Ambiguous frames between the first and the last marker. */
  ambiguous: number
  /** Silent frames after the first detected index (interior and trailing). */
  silent: number
  /** Silent frames between the first and the last marker. */
  interiorSilence: number
  /** Position in the input of the first numeric index, or -1. */
  firstIndexAt: number
  /**
   * Marker distance walked from the first to the last recognised frame: the sum of the
   * unwrapped forward steps between consecutive advancing markers (a long forward step counts
   * at its unwrapped length). A stream of N source frames has a span of at most N - 1, so a
   * backward step (a replay) that a merge budget lets through as forward shows up as a span
   * about one period too long.
   */
  span: number
}

export interface AnalyseOptions {
  /**
   * Marker period of `indices` (default `MARKER_PERIOD`). Only for sequences recorded with
   * another period.
   */
  period?: number
  /**
   * Output frames the mixer reports as merged (`mixStats`: `compressed + overflowCompressed +
   * listenerCatchupCompressed + listenerSkipped`). Each merge swallows one marker index, so a
   * run of merged (ambiguous) frames advances the index faster than one per frame.
   *
   * The sequence is unwrapped mod the period, which is only unambiguous for a forward step of
   * at most half of it (80). A longer run of merges or concealed frames can step further than
   * that. A step above half the period therefore counts as forward when the indices it skips
   * beyond its unknown frames are paid for by the merges not used yet, and at most one per frame
   * of the step. Anything else above half the period is `reordered`. Default 0: no merge
   * is accounted for, so only a run of unknown frames can explain a long forward step.
   */
  mergedFrames?: number
  /**
   * How many of `mergedFrames` are listener catch-up merges (`listenerCatchupCompressed`).
   * A catch-up output frame cross-fades two media ticks, and each tick may itself be a
   * queue-compressed pair (`compressed`: `pop` merges at most two queued frames). When both
   * kinds occur in a run, one output frame carries up to four source frames, so it can absorb
   * up to three indices, not one. `overflowCompressed` can stack more than two frames into one
   * tick (each overflow merges the queue front again), so with overflow this cap can be too
   * strict (a false `reordered`), never too loose. Default 0: every frame of a step absorbs at
   * most one index.
   */
  listenerCatchupFrames?: number
  /**
   * How many of `mergedFrames` a listener jumped over (`listenerSkipped`). A jump lands on one
   * output frame, so that step moves the marker by all the ticks it skipped, and each of those
   * ticks may itself be a queue-compressed pair. One step may therefore absorb up to two more
   * indices per skipped tick. The merge budget still has to pay for them. Default 0.
   */
  listenerSkippedFrames?: number
}

/**
 * Indices one output frame can absorb when listener catch-up merges two compressed ticks
 * (pop compression; overflow can stack more).
 */
const MAX_STACKED_MERGE_INDICES = 3

/**
 * Analyse detected indices, unwrapping mod the period. Leading silence is ignored. An ambiguous or
 * interior-silent frame stands in for one unknown frame, so it explains one missing index
 * (the Rust twin `analyze` in `crates/conference/tests/support/frame_marker.rs` does the same;
 * it has no counterpart of `AnalyseOptions.listenerSkippedFrames`).
 */
export function analyseSequence(
  indices: readonly DetectedIndex[],
  opts: AnalyseOptions = {},
): SequenceAnalysis {
  const out: SequenceAnalysis = {
    played: 0,
    gaps: 0,
    duplicates: 0,
    trailingDuplicates: 0,
    reordered: 0,
    ambiguous: 0,
    silent: 0,
    interiorSilence: 0,
    firstIndexAt: -1,
    span: 0,
  }
  const period = opts.period ?? MARKER_PERIOD
  let lastMarker = -1
  indices.forEach((idx, pos) => {
    if (typeof idx === 'number') lastMarker = pos
  })
  let prev = -1
  let unknown = 0
  let pendingDups = 0
  let mergesLeft = opts.mergedFrames ?? 0
  const catchup = Math.min(opts.listenerCatchupFrames ?? 0, mergesLeft)
  const jumped = 2 * (opts.listenerSkippedFrames ?? 0)
  // Listener catch-up merges stacked on queue compressions: one frame can absorb three indices.
  const perFrame = catchup > 0 && mergesLeft - catchup > 0 ? MAX_STACKED_MERGE_INDICES : 1
  indices.forEach((idx, pos) => {
    if (idx === 'silence' && out.firstIndexAt >= 0) out.silent++
    if (pos > lastMarker) return
    if (idx === 'ambiguous') {
      if (prev >= 0) {
        out.ambiguous++
        unknown++
      }
      return
    }
    if (idx === 'silence') {
      if (prev >= 0) {
        out.interiorSilence++
        unknown++
      }
      return
    }
    if (prev < 0) {
      out.firstIndexAt = pos
      out.played = 1
      prev = idx
      return
    }
    const delta = (((idx - prev) % period) + period) % period
    if (delta === 0) {
      pendingDups++
      return
    }
    // Indices this step skips that no unknown frame (ambiguous / interior silence) stands in for.
    const unexplained = Math.max(0, delta - 1 - unknown)
    // A step above half the period is ambiguous (forward by `delta` or back by
    // `period - delta`). It is forward when the unknown frames cover it, or when unused merges pay
    // for the rest and each frame of the step absorbed at most `perFrame` indices (one, or
    // three when listener catch-up merges two queue-compressed ticks), plus the ticks of a jump.
    const longForward =
      delta > period / 2 && unexplained <= Math.min(mergesLeft, perFrame * (unknown + 1) + jumped)
    if (delta > period / 2 && !longForward) {
      out.reordered++
    } else {
      if (longForward) mergesLeft -= unexplained
      out.gaps += unexplained
      out.played++
      out.span += delta
      prev = idx
      out.duplicates += pendingDups
      pendingDups = 0
    }
    unknown = 0
  })
  out.trailingDuplicates = pendingDups
  return out
}

/** One entry of the native mix accounting log (`AudioMixGraph.__testMixAccountingLog`). */
export interface AccountingEntryLike {
  reason: string
  /**
   * `pair`: `a` and `b` merged into one frame; `range`: every seq in `a..=b` was not heard;
   * `concealed`: a concealment frame played after seq `a` (-1 before the first frame).
   */
  kind: string
  a: number
  b: number
}

/** Result of {@link attributeMissing}: every marker index of the burst that is not explained. */
export interface Attribution {
  /** Marker indices heard (0-based within the burst). */
  heard: number[]
  /** Marker indices not heard and inside a skip range. */
  accounted: number[]
  /** Not heard, not in the log and not stood in for: lost, one entry per gap `{indices, standIns}`. */
  lost: Array<{ indices: number[]; standIns: number }>
  /** Heard markers that the log names as skipped (a test bug or a wrong log). */
  heardInSkipped: number[]
  /** Unknown frames (ambiguous / interior silence) that stood in for a missing index. */
  standInsUsed: number
  /**
   * With `capStandIns`: ambiguous frames before the first heard marker beyond the one
   * post-mixer onset frame ({@link ONSET_INSERTED_FRAMES}) and beyond what the first gap's own
   * causes used as stand-ins. Not 0 is an unexplained frame at the burst start.
   */
  onsetExcess: number
  /**
   * Gaps that used stand-ins: how many, and every unknown frame of the gap with its distance
   * (in detected frames) from the first and the last heard marker of the burst.
   */
  standInGaps: Array<{
    used: number
    frames: Array<{ kind: 'ambiguous' | 'silence'; fromStart: number; fromEnd: number }>
  }>
}

/**
 * Attributes every marker index `0..sent-1` of one burst that the listener did not hear.
 *
 * Marker `i` was the source's push seq `base + i` (`base` = `mixStats.pushed` read before the
 * burst's first write). An index is accounted when its seq lies in a `range` entry (a listener
 * skip). A `pair` entry (a merge: queue slimming, overflow, or listener catch-up) put two frames
 * into one, so it accounts for exactly one missing side, either one (the analyser may decode
 * either side of a cross-fade through Opus). Merges stack: a listener catch-up of two
 * queue-slimmed ticks is three pairs over four seqs in one output frame, so pairs are matched to
 * missing indices (each pair to at most one index of its own) rather than judged one by one.
 * Per gap between two heard markers each ambiguous or interior-silent frame stands in for one
 * missing index, as in `analyseSequence`. With `opts.capStandIns` each gap may use only as many
 * stand-ins as it has causes for an undecodable frame of its own (an unused allowance of one gap
 * is never spent in another), so a stand-in cannot absorb a real loss:
 * - a concealment whose position (`concealed` entry: after seq `a`) lies inside the gap,
 *   between the heard markers that bound it (a concealment outside every gap counts for nothing);
 * - a skip landing: one `range` entry touching the gap;
 * - a merged output frame decoded as neither side: `pair` entries with both seqs in the burst's
 *   window and neither heard, joined when they share a seq (stacked merges are one output frame),
 *   with a seq among the gap's missing indices. A merge decoded as one side leaves no unknown
 *   frame, and a pair of one seq (`a == b`, merged with concealment or silence) covers its seq
 *   and adds nothing;
 * - Opus onset: none. The first gap (frames before the first heard marker) holds up to
 *   {@link ONSET_INSERTED_FRAMES} frame inserted after the mixer at the talkspurt start; that
 *   frame stands in for nothing, so a missing onset marker needs a logged cause like any other
 *   (an extra unknown frame there is reported as `onsetExcess`). `opts.onsetInsertedFrames`
 *   sets that number: 0 for the pump's pre-encoder output (the tee), where no frame is inserted;
 * - Opus smear: each merge pair of two seqs lends one stand-in, used once, to one missing index
 *   within {@link SMEAR_DISTANCE} seqs of either side, in any gap (the smear can cross a heard
 *   marker).
 *   `opts.codecSmear: false` turns this off: the tee is before the encoder, so no codec smears a
 *   frame there and the allowance would only hide mixer losses.
 * Injected losses (c5f/batch5, runs of 5 and 10 heard frames removed next to an unknown frame): at
 * the tee (`codecSmear: false`) every loss is caught (clean 60/60 and 40/40, stalled 841/841 and
 * 353/353) with 0 unchanged recordings flagged. On the received sequence this log-only check
 * catches 364/374 and 349/358 (clean): the rest hides in the smear allowance, which cannot tell a
 * smeared frame from a lost one. It also flags 7/88 unchanged stalled recordings, see
 * {@link compareReceived}, which closes both by comparing with the tee.
 */
/**
 * Frames inserted after the mixer at a burst start (an ambiguous frame before marker 0, never
 * in the pump's pre-encoder output): measured 30/30 in plan 2026-12-21 chunk 5e, and exactly
 * one per burst start in 22/22 runs of chunk 5f. It stands in for no missing marker.
 */
export const ONSET_INSERTED_FRAMES = 1
/**
 * Opus smear: a frame heard alone next to a cross-fade can decode as ambiguous. Each merge pair
 * of two seqs lends one stand-in to one missing index at most this many seqs from either side.
 */
export const SMEAR_DISTANCE = 2

export function attributeMissing(
  detected: readonly DetectedIndex[],
  sent: number,
  base: number,
  log: readonly AccountingEntryLike[],
  opts: { capStandIns?: boolean; onsetInsertedFrames?: number; codecSmear?: boolean } = {},
): Attribution {
  const heardSet = new Set<number>()
  for (const d of detected) if (typeof d === 'number' && d < sent) heardSet.add(d)
  // Discontinuities that can leave an undecodable frame (see the doc comment above).
  const inWindow = (seq: number) => seq >= base && seq < base + sent
  const unheard = (seq: number) => inWindow(seq) && !heardSet.has(seq - base)
  const skipped = new Set<number>()
  const pairs: Array<[number, number]> = []
  for (const e of log) {
    const a = e.a - base
    const b = e.b - base
    if (e.kind === 'range') {
      for (let i = Math.max(0, a); i <= Math.min(sent - 1, b); i++) skipped.add(i)
    } else if (e.kind === 'pair' && (a >= 0 || b >= 0) && (a < sent || b < sent)) {
      pairs.push([a, b])
    }
  }
  // Gaps between heard markers, with the unknown frames inside each (stand-ins). Unknown frames
  // before the first marker count only when ambiguous (silence there is the stream not started).
  type UnknownFrame = { kind: 'ambiguous' | 'silence'; pos: number }
  // `lo`/`hi`: marker indices bounding the gap (heard markers, or the burst's ends).
  const gaps: Array<{
    missing: number[]
    unknown: number
    frames: UnknownFrame[]
    lo: number
    hi: number
  }> = []
  let prev = -1
  let unknown = 0
  let frames: UnknownFrame[] = []
  let firstMarkerPos = -1
  let lastMarkerPos = -1
  detected.forEach((d, pos) => {
    if (typeof d === 'number' && d < sent) {
      if (firstMarkerPos < 0) firstMarkerPos = pos
      lastMarkerPos = pos
    }
  })
  detected.forEach((d, pos) => {
    if (pos > lastMarkerPos) {
      if (d === 'ambiguous') {
        unknown++
        frames.push({ kind: d, pos })
      }
      return
    }
    if (d === 'ambiguous' || (d === 'silence' && prev >= 0)) {
      unknown++
      frames.push({ kind: d, pos })
      return
    }
    if (typeof d !== 'number' || d >= sent) return
    if (d > prev) {
      const missing: number[] = []
      for (let i = prev + 1; i < d; i++) if (!heardSet.has(i)) missing.push(i)
      gaps.push({ missing, unknown, frames, lo: Math.max(prev, 0), hi: d })
      prev = d
    }
    unknown = 0
    frames = []
  })
  const tail: number[] = []
  for (let i = prev + 1; i < sent; i++) if (!heardSet.has(i)) tail.push(i)
  gaps.push({ missing: tail, unknown, frames, lo: Math.max(prev, 0), hi: sent })
  // Concealments played inside a gap: after marker `lo` (or later) and before marker `hi`.
  const undecodedFrames = mergedFrameSeqs(log, unheard)

  const accounted: number[] = []
  const lost: Attribution['lost'] = []
  let standInsUsed = 0
  const standInGaps: Attribution['standInGaps'] = []
  // Unknown frames of a gap that may stand in: under the cap, the first gap's post-mixer onset
  // frame stands in for nothing.
  const onsetInserted = (g: (typeof gaps)[number]) =>
    opts.capStandIns && g === gaps[0] && firstMarkerPos >= 0
      ? Math.min(g.unknown, opts.onsetInsertedFrames ?? ONSET_INSERTED_FRAMES)
      : 0
  const avail = (g: (typeof gaps)[number]) => g.unknown - onsetInserted(g)
  let firstGapUsed = 0
  // Per gap: what the gap's own causes allow, and what is left for the smear of nearby merges.
  const judged: Array<{
    g: (typeof gaps)[number]
    rest: number[]
    unexplained: number[]
    needed: number
    own: number
  }> = []
  for (const g of gaps) {
    const rest: number[] = []
    for (const i of g.missing) {
      if (skipped.has(i)) accounted.push(i)
      else rest.push(i)
    }
    if (rest.length === 0) continue
    const byPair = matchPairs(rest, pairs)
    const unexplained = rest.filter((_, k) => !byPair[k])
    const needed = unexplained.length
    const inGap = (i: number) => i >= g.lo && i < g.hi
    const allowance =
      log.filter((e) => e.kind === 'concealed' && inGap(e.a - base)).length +
      log.filter((e) => e.kind === 'range' && e.a - base <= g.hi && e.b - base >= g.lo).length +
      undecodedFrames.filter((seqs) => seqs.some((x) => rest.includes(x - base))).length
    const own = opts.capStandIns ? Math.min(avail(g), allowance) : g.unknown
    judged.push({ g, rest, unexplained, needed, own })
  }
  // Opus smear: each merge pair of two seqs lends one stand-in to one index no pair explains,
  // within SMEAR_DISTANCE seqs of either side, in any gap; each pair and each index once.
  const smearPairs = pairs.filter(([a, b]) => a !== b)
  const smearIdx: Array<{ k: number; i: number }> = []
  for (const [k, j] of judged.entries()) {
    if (j.needed > j.own && avail(j.g) > j.own)
      for (const i of j.unexplained) smearIdx.push({ k, i })
  }
  const smeared =
    opts.capStandIns && opts.codecSmear !== false
      ? matchSlots(
          smearIdx.map(({ i }) =>
            smearPairs.flatMap(([a, b], p) =>
              Math.abs(i - a) <= SMEAR_DISTANCE || Math.abs(i - b) <= SMEAR_DISTANCE ? [p] : [],
            ),
          ),
        )
      : []
  for (const [k, j] of judged.entries()) {
    const lent = smearIdx.filter((x, n) => x.k === k && smeared[n]).length
    const usable = Math.min(avail(j.g), j.own + lent)
    const used = Math.min(j.needed, usable)
    if (j.g === gaps[0]) firstGapUsed = used
    if (used > 0) {
      standInsUsed += used
      standInGaps.push({
        used,
        frames: j.g.frames.map((f) => ({
          kind: f.kind,
          fromStart: f.pos - firstMarkerPos,
          fromEnd: lastMarkerPos - f.pos,
        })),
      })
    }
    if (j.needed > usable) lost.push({ indices: j.rest, standIns: usable })
  }
  // A concealment after seq `a` replays frame `a` faded: a skip landing on a concealment tick
  // names `a` as skipped while its faded copy is heard (exact at the tee, c5f/batch3 clean9).
  // Only a skip range that ends at `a` with a concealment after `a` lands this way.
  const landedCopies = new Set(
    log
      .filter((e) => e.kind === 'range' && log.some((c) => c.kind === 'concealed' && c.a === e.b))
      .map((e) => e.b - base),
  )
  const heardInSkipped = [...heardSet]
    .filter((i) => skipped.has(i) && !landedCopies.has(i))
    .sort((x, y) => x - y)
  const g0 = gaps[0]
  // Frames of the first gap a logged event explains even when they stand in for nothing: a
  // concealment played there, a skip landing touching it, a merge (cross-fade) with a seq in it.
  const firstGapCauses = g0
    ? log.filter((e) => e.kind === 'concealed' && e.a - base >= g0.lo && e.a - base < g0.hi)
        .length +
      log.filter((e) => e.kind === 'range' && e.a - base <= g0.hi && e.b - base >= g0.lo).length +
      log.filter(
        (e) => e.kind === 'pair' && [e.a - base, e.b - base].some((i) => i >= g0.lo && i <= g0.hi),
      ).length
    : 0
  const onsetExcess =
    opts.capStandIns && g0 && firstMarkerPos >= 0
      ? Math.max(0, avail(g0) - Math.max(firstGapUsed, firstGapCauses))
      : 0
  return {
    heard: [...heardSet].sort((x, y) => x - y),
    accounted: accounted.sort((x, y) => x - y),
    lost,
    heardInSkipped,
    standInsUsed,
    standInGaps,
    onsetExcess,
  }
}

/**
 * Output frames made by merges of which neither side was heard: pairs of two seqs, both unheard,
 * joined into one frame when they share a seq (union-find over seqs). Returns each frame's seqs.
 */
function mergedFrameSeqs(
  log: readonly AccountingEntryLike[],
  unheard: (seq: number) => boolean,
): number[][] {
  const parent = new Map<number, number>()
  const find = (x: number): number => {
    let r = x
    while (parent.get(r) !== r) r = parent.get(r)!
    parent.set(x, r)
    return r
  }
  for (const e of log) {
    // A pair with one seq (merged with concealment or silence) is covered by the pair alone.
    if (e.kind !== 'pair' || e.a === e.b || !unheard(e.a) || !unheard(e.b)) continue
    for (const x of [e.a, e.b]) if (!parent.has(x)) parent.set(x, x)
    parent.set(find(e.a), find(e.b))
  }
  const groups = new Map<number, number[]>()
  for (const x of parent.keys()) {
    const r = find(x)
    groups.set(r, [...(groups.get(r) ?? []), x])
  }
  return [...groups.values()]
}

/**
 * Maximum matching of slots to candidates (`candidates[s]`: candidate ids for slot `s`, each id
 * used once). Returns, per slot, whether it was matched. Augmenting paths (Kuhn).
 */
function matchSlots(candidates: readonly number[][]): boolean[] {
  const owner = new Map<number, number>()
  const tryAssign = (m: number, seen: Set<number>): boolean => {
    for (const k of candidates[m]!) {
      if (seen.has(k)) continue
      seen.add(k)
      const prev = owner.get(k)
      if (prev === undefined || tryAssign(prev, seen)) {
        owner.set(k, m)
        return true
      }
    }
    return false
  }
  for (let m = 0; m < candidates.length; m++) tryAssign(m, new Set())
  const matched = candidates.map(() => false)
  for (const m of owner.values()) matched[m] = true
  return matched
}

/**
 * Maximum matching of missing indices to pair entries that contain them (each pair hides one
 * frame, so it explains at most one index). Augmenting paths (Kuhn); sizes are a few hundred.
 */
function matchPairs(missing: readonly number[], pairs: ReadonlyArray<[number, number]>): boolean[] {
  return matchSlots(
    missing.map((i) => pairs.flatMap(([a, b], k) => (a === i || b === i ? [k] : []))),
  )
}

/** One output slot whose received frame the mixer output does not explain. */
export interface ReceivedFault {
  /** Position in the tee sequence (negative or past its end: received outside the tee's window). */
  slot: number
  tee: DetectedIndex
  /** `none`: the recording has no frame for this slot. */
  received: DetectedIndex | 'none'
}

/**
 * Compares the received sequence with the mixer output (the pump's tee) of the same burst, frame
 * by frame. The path after the mixer (Opus, RTP, receiver) delivers one frame per frame written,
 * so the received sequence is the tee shifted by one constant offset: measured on 396 of 396
 * recorded bursts, clean and stalled (c5f/batch4 and batch5). A frame removed or replayed after the
 * mixer shifts every later frame. A lost RTP packet does not: the receiver conceals up to 5 per
 * gap in place (`MAX_CONCEALED_PACKETS`), so the offset stays and the slot is judged on its own.
 * One concealed frame that decodes as `ambiguous` next to a tee discontinuity is accepted as
 * smear (one heard marker replaced by `ambiguous` on batch4, batch5 and the 2026-12-26
 * recordings: clean 42943/43999 caught here, 43423/43999 with the log-only check; stalled
 * 14497/18321).
 *
 * The offset is the one most shared markers agree on. At that offset every slot must hold the
 * tee's own value, except:
 * - Opus smear: a slot may be received as `ambiguous` when the tee is discontinuous right before
 *   or right after it (anything but `n, n+1` or silence, silence), or when the log names its
 *   marker in a `pair` (a merge the tee decoded as one side: the cross-fade is in that frame).
 *   The mixer need not have logged the discontinuity: a silent output frame between two markers
 *   loses nothing and is not in the log, yet it smears the marker before it.
 * - A merge the tee decoded as `ambiguous` may be received as a marker a `pair` names.
 * The first sounding slot may be received as `ambiguous` only if the frame inserted at the
 * talkspurt start ({@link ONSET_INSERTED_FRAMES}) comes before it; otherwise that frame would
 * take the place of a lost first marker.
 *
 * What the mixer itself lost is in both sequences and not reported here: `attributeMissing` on the
 * tee judges that.
 */
export function compareReceived(
  tee: readonly DetectedIndex[],
  received: readonly DetectedIndex[],
  base: number,
  log: readonly AccountingEntryLike[],
): { offset: number | null; faults: ReceivedFault[] } {
  const votes = new Map<number, number>()
  received.forEach((d, pos) => {
    const at = typeof d === 'number' ? tee.indexOf(d) : -1
    if (at >= 0) votes.set(pos - at, (votes.get(pos - at) ?? 0) + 1)
  })
  let offset: number | null = null
  for (const [o, n] of votes) if (offset === null || n > votes.get(offset)!) offset = o

  const merged = new Set<number>()
  for (const e of log) if (e.kind === 'pair') merged.add(e.a - base).add(e.b - base)
  const teeAt = (slot: number): DetectedIndex => tee[slot] ?? 'silence'
  const discontinuousBefore = (slot: number): boolean => {
    const a = teeAt(slot - 1)
    const b = teeAt(slot)
    if (typeof a === 'number' && typeof b === 'number') return b !== a + 1
    return !(a === 'silence' && b === 'silence')
  }
  const shift = offset ?? 0
  const onset = tee.findIndex((d) => d !== 'silence')
  const faults: ReceivedFault[] = []
  const end = Math.max(tee.length, received.length - shift)
  for (let slot = Math.min(0, -shift); slot < end; slot++) {
    const sent = teeAt(slot)
    const got: ReceivedFault['received'] | undefined = received[slot + shift]
    if (slot === onset && got === 'ambiguous' && received[slot + shift - 1] !== 'ambiguous') {
      faults.push({ slot, tee: sent, received: got })
      continue
    }
    // The two recordings start and stop at slightly different times, in silence.
    if (got === sent || (got === undefined && sent === 'silence')) continue
    const smeared =
      got === 'ambiguous' &&
      (discontinuousBefore(slot) ||
        discontinuousBefore(slot + 1) ||
        (typeof sent === 'number' && merged.has(sent)))
    const mergedSide = sent === 'ambiguous' && typeof got === 'number' && merged.has(got)
    if (!smeared && !mergedSide) faults.push({ slot, tee: sent, received: got ?? 'none' })
  }
  return { offset, faults }
}
