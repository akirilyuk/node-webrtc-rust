import { describe, expect, it } from 'vitest'

import {
  analyseSequence,
  attributeMissing,
  compareReceived,
  detectIndex,
  FrameMarkerGenerator,
  MARKER_FRAME_BYTES,
  MARKER_PERIOD,
  markedFrame,
  type AnalyseOptions,
  type DetectedIndex,
} from './support/frame-marker.js'

function detectRun(indices: number[]): DetectedIndex[] {
  const gen = new FrameMarkerGenerator()
  return indices.map((i) => detectIndex(gen.next(i)))
}

function seq(from: number, count: number): number[] {
  return Array.from({ length: count }, (_, k) => from + k)
}

describe('frame-marker helper', () => {
  it('produces 3840-byte L=R frames', () => {
    const f = markedFrame(7)
    expect(f.length).toBe(MARKER_FRAME_BYTES)
    for (let n = 0; n < 960; n += 97) {
      expect(f.readInt16LE(n * 4)).toBe(f.readInt16LE(n * 4 + 2))
    }
  })

  it('detects every index of two periods with phase-continuous frames', () => {
    const detected = detectRun(seq(0, 2 * MARKER_PERIOD))
    expect(detected).toEqual(seq(0, 2 * MARKER_PERIOD).map((i) => i % MARKER_PERIOD))
  })

  it('reports silence for a zero frame', () => {
    expect(detectIndex(Buffer.alloc(MARKER_FRAME_BYTES))).toBe('silence')
  })

  it('a clean run of 150 frames spans 149 indices', () => {
    expect(analyseSequence(seq(0, 150))).toMatchObject({ span: 149, reordered: 0, gaps: 0 })
  })

  it('perfect sequence across the wrap: no gaps, no duplicates', () => {
    const r = analyseSequence(detectRun(seq(MARKER_PERIOD - 10, 60)))
    expect(r).toMatchObject({ played: 60, gaps: 0, duplicates: 0, ambiguous: 0 })
  })

  it('ignores leading silence and reports firstIndexAt', () => {
    const r = analyseSequence(['silence', 'silence', ...detectRun(seq(5, 10))])
    expect(r.firstIndexAt).toBe(2)
    expect(r).toMatchObject({ played: 10, gaps: 0, duplicates: 0 })
  })

  it('dropping one frame counts one gap', () => {
    const idx = seq(0, 50).filter((i) => i !== 20)
    const r = analyseSequence(detectRun(idx))
    expect(r).toMatchObject({ played: 49, gaps: 1, duplicates: 0 })
  })

  it('dropping one frame at the wrap counts one gap', () => {
    const idx = seq(MARKER_PERIOD - 20, 50).filter((i) => i !== MARKER_PERIOD)
    expect(analyseSequence(detectRun(idx))).toMatchObject({ gaps: 1, duplicates: 0 })
  })

  it('repeating one frame counts one duplicate', () => {
    const idx = [...seq(0, 20), 19, ...seq(20, 20)]
    const r = analyseSequence(detectRun(idx))
    expect(r).toMatchObject({ gaps: 0, duplicates: 1, played: 40 })
  })

  it('an ambiguous frame stands in for one missing index (no gap)', () => {
    const idx = detectRun(seq(0, 10)) as DetectedIndex[]
    idx[4] = 'ambiguous'
    expect(analyseSequence(idx)).toMatchObject({ played: 9, gaps: 0, duplicates: 0, ambiguous: 1 })
  })

  it('an ambiguous frame explains only one of two missing indices', () => {
    const idx: DetectedIndex[] = [...detectRun(seq(0, 4)), 'ambiguous', ...detectRun([6])]
    expect(analyseSequence(idx)).toMatchObject({ gaps: 1, ambiguous: 1 })
  })

  it('interior silence stands in for one missing index; trailing silence is not interior', () => {
    const idx: DetectedIndex[] = [...detectRun(seq(0, 4)), 'silence', ...detectRun(seq(5, 3))]
    idx.push('silence', 'silence')
    expect(analyseSequence(idx)).toMatchObject({
      gaps: 0,
      interiorSilence: 1,
      silent: 3,
      played: 7,
    })
  })

  it('repeats after the last marker are trailing duplicates, not duplicates', () => {
    const idx = [...seq(0, 10), 9, 9]
    expect(analyseSequence(detectRun(idx))).toMatchObject({
      played: 10,
      duplicates: 0,
      trailingDuplicates: 2,
    })
  })

  it('an index stepping backwards is reordered, not a duplicate', () => {
    const idx = [...seq(0, 10), 5, ...seq(10, 5)]
    expect(analyseSequence(detectRun(idx))).toMatchObject({ reordered: 1, duplicates: 0, gaps: 0 })
  })

  describe('a step of more than 40 frames (one period of the old marker)', () => {
    // 0..49 heard, 14 merged outputs carry 50..91, then 92..149: one step of 43. The mixer
    // counts 28 merges: each output is a catch-up merge of a compressed pair and a plain tick.
    const run = (tail: number[]): DetectedIndex[] => [
      ...detectRun(seq(0, 50)),
      ...Array.from({ length: 14 }, (): DetectedIndex => 'ambiguous'),
      ...detectRun(tail),
    ]
    const stats = { mergedFrames: 28, listenerCatchupFrames: 14 }

    it('is read at its full length, with exactly the counted merges as gaps', () => {
      const r = analyseSequence(run(seq(92, 58)), stats)
      expect(r).toMatchObject({ span: 149, gaps: 28, reordered: 0, duplicates: 0 })
    })

    it.each([1, 5, 10])('a loss of %i frames after it exceeds the counted merges', (lost) => {
      const heard = seq(92, 58).filter((i) => i < 120 || i >= 120 + lost)
      const r = analyseSequence(run(heard), stats)
      expect(r).toMatchObject({ span: 149, gaps: 28 + lost, reordered: 0 })
    })

    it('a replay of 10 frames after it is reordered', () => {
      const r = analyseSequence(run([...seq(92, 28), ...seq(110, 40)]), stats)
      expect(r.reordered).toBeGreaterThan(0)
    })

    it('period 40 read the step as 3 and hid the loss', () => {
      const heard = run(seq(92, 58).filter((i) => i < 120 || i >= 125))
      const mod40 = heard.map((i) => (typeof i === 'number' ? i % 40 : i))
      expect(analyseSequence(mod40, { ...stats, period: 40 })).toMatchObject({ span: 109, gaps: 5 })
    })
  })

  // Synthetic and recorded sequences from the time the marker repeated every 40 frames. They
  // keep their period: the rule for a step above half the period is the same for any period.
  describe('a forward step of more than half the period (sequences mod 40)', () => {
    const analyseMod40 = (indices: readonly DetectedIndex[], opts: AnalyseOptions = {}) =>
      analyseSequence(indices, { ...opts, period: 40 })
    /** Markers of source frames `from..from+count-1`, as the detector reports them. */
    const marks = (from: number, count: number): DetectedIndex[] =>
      seq(from, count).map((i) => i % 40)
    const ambiguous = (n: number): DetectedIndex[] => Array.from({ length: n }, () => 'ambiguous')

    // Shape of a stalled run (mixer stats: compressed 11): frames 0..20 heard, 11 merged
    // (ambiguous) outputs that together carry source frames 21..82, then frame 83 (marker 3).
    // The step 20 -> 3 is 23 mod 40, which is also a backward step of 17.
    const stalled = [...marks(0, 21), ...ambiguous(11), ...marks(83, 31)]

    it('is forward when the merges the mixer reports pay for it', () => {
      const r = analyseMod40(stalled, { mergedFrames: 11 })
      expect(r).toMatchObject({
        reordered: 0,
        gaps: 11,
        duplicates: 0,
        ambiguous: 11,
        played: 52,
      })
    })

    it('is reordered when no merge is accounted for', () => {
      // 17 frames (3..19) read as backward steps of 17..1 until the marker wraps.
      expect(analyseMod40(stalled).reordered).toBe(17)
      expect(analyseMod40(stalled, { mergedFrames: 10 }).reordered).toBeGreaterThan(0)
    })

    it('spends the merge budget: a second long step needs its own merges', () => {
      const twice = [...stalled, ...ambiguous(11), ...marks(83 + 31 + 22, 10)]
      expect(analyseMod40(twice, { mergedFrames: 22 })).toMatchObject({ reordered: 0, gaps: 22 })
      expect(analyseMod40(twice, { mergedFrames: 11 }).reordered).toBeGreaterThan(0)
    })

    it('an adjacent swap is still reordered with a large merge budget', () => {
      const idx = [...marks(0, 10), 11, 10, ...marks(12, 9)]
      expect(analyseMod40(idx, { mergedFrames: 100 })).toMatchObject({
        reordered: 1,
        gaps: 1,
        duplicates: 0,
      })
    })

    it('a listener jump over compressed ticks is one forward step', () => {
      // 12 ticks skipped, each a compressed pair: 24 source frames gone in one step.
      const idx = [...marks(0, 11), ...marks(35, 11)]
      expect(analyseMod40(idx, { mergedFrames: 24, listenerSkippedFrames: 12 })).toMatchObject({
        reordered: 0,
        gaps: 24,
        duplicates: 0,
        span: 45,
      })
      expect(analyseMod40(idx, { mergedFrames: 24 }).reordered).toBeGreaterThan(0)
    })

    it('a replay hidden by a jump budget walks a span longer than the stream', () => {
      const idx = [...marks(0, 31), ...marks(21, 129)]
      const r = analyseMod40(idx, { mergedFrames: 40, listenerSkippedFrames: 20 })
      expect(r.span).toBeGreaterThan(149)
    })

    it('a long run of unknown frames explains the step by itself', () => {
      // 25 unknown frames then marker 5 + 26: forward, with no merge needed.
      const idx = [...marks(0, 6), ...ambiguous(25), ...marks(31, 5)]
      expect(analyseMod40(idx)).toMatchObject({ reordered: 0, gaps: 0, ambiguous: 25 })
    })

    describe('listener catch-up merges stacked on queue compressions', () => {
      /** Parses a recorded `SEQ` dump: numbers, `A` = ambiguous, `.` = silence. */
      const parse = (s: string): DetectedIndex[] =>
        s
          .trim()
          .split(/\s+/)
          .map((t) => (t === 'A' ? 'ambiguous' : t === '.' ? 'silence' : Number(t)))

      // Recorded with MIX_FC_DUMP=1: the idle-gap case sent with a 300 ms sender stall while the
      // test process was SIGSTOP duty-cycled (150 ms stopped / 50 ms running), the same
      // signature as CI job 122629532201 (reordered 15, duplicates 1). Mixer stats: compressed
      // 11, listenerCatchupCompressed 40, concealed 2. After 18, 11 ambiguous frames carry
      // source frames up to 86 (marker 6): delta 28, 16 indices beyond the unknown frames, more
      // than one per frame because a catch-up frame merges two ticks that were each compressed.
      const recorded = parse(
        '. . A 0 1 2 3 4 5 6 7 8 9 A A A A A 20 21 22 23 24 25 26 27 28 29 30 31 A A A A A 2 ' +
          '3 4 5 6 7 8 9 A . . . . . . . A 10 A 13 14 15 16 17 18 A A A A A A A A A A A 6 7 8 9 ' +
          '10 11 12 13 14 15 16 17 18 A A A A A 29 30 31 32 33 34 35 36 37 38 A 0 A A A A A 11 ' +
          '12 13 14 15 16 17 18 19 20 21 22 A A A A . . . . . . . . . . . . . . . .',
      )
      const stats = { mergedFrames: 11 + 40, listenerCatchupFrames: 40 }

      it('reads the recorded run as forward when both merge kinds are reported', () => {
        const r = analyseMod40(recorded, stats)
        expect(r.reordered).toBe(0)
        expect(r.duplicates).toBe(0)
        expect(r.gaps).toBeLessThanOrEqual(stats.mergedFrames)
        expect(r.span).toBeLessThanOrEqual(150)
      })

      it('misread it as 12 backward steps and a duplicate before (one index per frame)', () => {
        expect(analyseMod40(recorded, { mergedFrames: stats.mergedFrames })).toMatchObject({
          reordered: 12,
          duplicates: 1,
        })
      })

      it('catch-up merges alone still allow one index per frame', () => {
        // 20 -> 42 (marker 2) over 5 unknown frames: 16 indices to pay for, more than one per
        // frame. No queue compression: a catch-up frame merges two plain ticks, absorbing one.
        const idx = [...marks(0, 21), ...ambiguous(5), ...marks(42, 10)]
        expect(
          analyseMod40(idx, { mergedFrames: 40, listenerCatchupFrames: 40 }).reordered,
        ).toBeGreaterThan(0)
        expect(analyseMod40(idx, { mergedFrames: 41, listenerCatchupFrames: 40 })).toMatchObject({
          reordered: 0,
          gaps: 16,
        })
      })

      it('a replay hidden by stacked merges walks a span longer than the stream', () => {
        // 41 source frames 0..40, but after 9 unknown frames the run steps back 15 (30 -> 15).
        // Mod 40 that is +25, which the stacked-merge budget pays for: not `reordered`.
        const idx = [...marks(0, 31), ...ambiguous(9), ...marks(15, 26)]
        const r = analyseMod40(idx, { mergedFrames: 60, listenerCatchupFrames: 30 })
        expect(r.reordered).toBe(0)
        // The span check catches it: 30 + 25 + 25 = 80 > 40.
        expect(r.span).toBe(80)
        expect(r.span).toBeGreaterThan(40)
      })

      it('an adjacent swap is still reordered with stacked merges', () => {
        const idx = [...marks(0, 10), 11, 10, ...marks(12, 9)]
        expect(analyseMod40(idx, { mergedFrames: 100, listenerCatchupFrames: 50 }).reordered).toBe(
          1,
        )
      })
    })
  })

  it('a cross-faded merge of frames i and i+1 is ambiguous', () => {
    const gen = new FrameMarkerGenerator()
    const a = gen.next(10)
    const b = gen.next(11)
    const mix = Buffer.alloc(MARKER_FRAME_BYTES)
    for (let n = 0; n < 960; n++) {
      const s = Math.round((a.readInt16LE(n * 4) + b.readInt16LE(n * 4)) / 2)
      mix.writeInt16LE(s, n * 4)
      mix.writeInt16LE(s, n * 4 + 2)
    }
    expect(detectIndex(mix)).toBe('ambiguous')
    const r = analyseSequence([detectIndex(gen.next(9)), detectIndex(mix), ...detectRun([12])])
    expect(r.ambiguous).toBe(1)
  })

  it('survives additive noise and attenuation', () => {
    const gen = new FrameMarkerGenerator()
    let seed = 12345
    const rnd = () => {
      seed = (seed * 1664525 + 1013904223) >>> 0
      return seed / 0xffffffff - 0.5
    }
    for (let i = 0; i < MARKER_PERIOD; i++) {
      const f = gen.next(i, 0.05)
      for (let n = 0; n < 960; n++) {
        const s = Math.max(
          -32_768,
          Math.min(32_767, f.readInt16LE(n * 4) + Math.round(rnd() * 400)),
        )
        f.writeInt16LE(s, n * 4)
        f.writeInt16LE(s, n * 4 + 2)
      }
      expect(detectIndex(f)).toBe(i)
    }
  })

  describe('attributeMissing', () => {
    const all = (except: number[] = []) =>
      Array.from({ length: 20 }, (_, i) => i).filter((i) => !except.includes(i))
    const pair = (reason: string, a: number, b: number) => ({ reason, kind: 'pair', a, b })
    const range = (a: number, b: number) => ({ reason: 'skipped', kind: 'range', a, b })

    const concealed = (after: number) => ({
      reason: 'concealed',
      kind: 'concealed',
      a: after,
      b: after,
    })
    const cap = { capStandIns: true }
    /** Markers 0..19 of a burst with `standIns` unknown frames in place of the indices `missing`. */
    const withUnknown = (missing: number[], standIns: DetectedIndex[]): DetectedIndex[] => [
      ...all().filter((i) => i < missing[0]!),
      ...standIns,
      ...all().filter((i) => i > missing[missing.length - 1]!),
    ]

    it('stand-in cap: one stand-in per concealment inside the gap, one over is lost', () => {
      // A concealment after seq 106 (marker 6) plays in the gap 6..8.
      const one = withUnknown([7], ['ambiguous'])
      expect(attributeMissing(one, 20, 100, [concealed(106)], cap).lost).toEqual([])
      expect(attributeMissing(one, 20, 100, [concealed(106)], cap).standInsUsed).toBe(1)
      const two = withUnknown([7, 8], ['ambiguous', 'silence'])
      expect(attributeMissing(two, 20, 100, [concealed(106)], cap).lost).toEqual([
        { indices: [7, 8], standIns: 1 },
      ])
      // Without the cap the analyser's tolerance alone accepts both.
      expect(attributeMissing(two, 20, 100, [concealed(106)]).lost).toEqual([])
    })

    it('stand-in cap: a concealment outside every gap counts for nothing', () => {
      const one = withUnknown([7], ['ambiguous'])
      for (const after of [99, 112]) {
        expect(attributeMissing(one, 20, 100, [concealed(after)], cap).lost).toEqual([
          { indices: [7], standIns: 0 },
        ])
      }
    })

    it('stand-in cap: a skip landing and an undecoded (stacked) merge each allow one stand-in', () => {
      // Skip of 105..106, the landing frame (marker 7) undecodable.
      const skip = withUnknown([5, 6, 7], ['ambiguous'])
      expect(attributeMissing(skip, 20, 100, [range(105, 106)], cap).lost).toEqual([])
      // Stacked merges over 107..110 in one ambiguous frame: one output frame, one stand-in.
      const log = [
        pair('compressed', 107, 108),
        pair('compressed', 109, 110),
        pair('merged', 108, 109),
      ]
      const stacked = withUnknown([7, 8, 9, 10], ['ambiguous'])
      expect(attributeMissing(stacked, 20, 100, log, cap).lost).toEqual([])
    })

    it('stand-in cap: a pair of one seq covers that seq and adds no stand-in', () => {
      // Seq 107 merged with concealment (a == b): the pair covers 7, nothing stands in for 8.
      const two = withUnknown([7, 8], ['ambiguous'])
      expect(attributeMissing(two, 20, 100, [pair('merged', 107, 107)], cap).lost).toEqual([
        { indices: [7, 8], standIns: 0 },
      ])
      expect(
        attributeMissing(withUnknown([7], []), 20, 100, [pair('merged', 107, 107)], cap).lost,
      ).toEqual([])
    })

    it('stand-in cap: an unused allowance of one gap is not spent in another', () => {
      // Gap 2..4 has a concealment and no missing index; gap 9..11 has none.
      const seq: DetectedIndex[] = [
        0,
        1,
        2,
        'ambiguous',
        3,
        4,
        5,
        6,
        7,
        8,
        'ambiguous',
        ...all().slice(10),
      ]
      expect(attributeMissing(seq, 20, 100, [concealed(102)], cap).lost).toEqual([
        { indices: [9], standIns: 0 },
      ])
      expect(attributeMissing(seq, 20, 100, [concealed(108)], cap).lost).toEqual([])
    })

    it('stand-in cap: one post-mixer onset frame before marker 0 is allowed', () => {
      const one: DetectedIndex[] = ['silence', 'ambiguous', ...all()]
      const at = attributeMissing(one, 20, 100, [], cap)
      expect(at.lost).toEqual([])
      expect(at.onsetExcess).toBe(0)
      expect(at.standInsUsed).toBe(0)
    })

    it('stand-in cap: two unknown frames before marker 0 are one too many', () => {
      const two: DetectedIndex[] = ['silence', 'ambiguous', 'ambiguous', ...all()]
      const at = attributeMissing(two, 20, 100, [], cap)
      expect(at.lost).toEqual([])
      expect(at.onsetExcess).toBe(1)
    })

    it('stand-in cap at the tee (no inserted onset frame): only silence may precede marker 0', () => {
      const tee = { capStandIns: true, onsetInsertedFrames: 0 }
      const clean: DetectedIndex[] = ['silence', 'silence', ...all()]
      expect(attributeMissing(clean, 20, 100, [], tee).onsetExcess).toBe(0)
      expect(attributeMissing(clean, 20, 100, [], tee).lost).toEqual([])
      const one: DetectedIndex[] = ['silence', 'ambiguous', ...all()]
      expect(attributeMissing(one, 20, 100, [], tee).onsetExcess).toBe(1)
      const missing: DetectedIndex[] = ['silence', 'ambiguous', ...all().slice(1)]
      expect(attributeMissing(missing, 20, 100, [], tee).lost).toEqual([
        { indices: [0], standIns: 0 },
      ])
      // A logged cause inside the first gap still allows its stand-in: a skip landing on 1.
      const skipped = attributeMissing(
        missing,
        20,
        100,
        [{ reason: 'skipped', kind: 'range', a: 100, b: 100 }],
        tee,
      )
      expect(skipped.lost).toEqual([])
      expect(skipped.onsetExcess).toBe(0)
      // A merge of markers 0 and 1 played as one cross-faded (ambiguous) frame, 1 heard next:
      // the pair explains marker 0 and its output frame (stalled run c5f/batch2/stall-1).
      const merged = attributeMissing(missing, 20, 100, [pair('compressed', 100, 101)], tee)
      expect(merged.lost).toEqual([])
      expect(merged.onsetExcess).toBe(0)
    })

    it('stand-in cap: the onset frame stands in for no missing onset marker', () => {
      // The c5e/c5f shape: marker 0 never heard, one ambiguous frame before marker 1.
      const lead: DetectedIndex[] = ['silence', 'ambiguous', ...all().slice(1)]
      const at = attributeMissing(lead, 20, 100, [], cap)
      expect(at.lost).toEqual([{ indices: [0], standIns: 0 }])
      expect(at.onsetExcess).toBe(0)
      // Without the cap nothing changes: the analyser's tolerance accepts it.
      expect(attributeMissing(lead, 20, 100, []).lost).toEqual([])
    })

    it('stand-in cap: a merge pair lends one smear stand-in within 2 seqs, in any gap', () => {
      // Pair 107/108 heard as 108 (explains 7); 10 heard alone but ambiguous, 2 seqs from 108,
      // in the next gap (the smear crosses heard markers 8 and 9).
      const near: DetectedIndex[] = [...all().slice(0, 7), 8, 9, 'ambiguous', ...all().slice(11)]
      expect(attributeMissing(near, 20, 100, [pair('compressed', 107, 108)], cap).lost).toEqual([])
      // 3 seqs away: no smear.
      const far: DetectedIndex[] = [...all().slice(0, 7), 8, 9, 10, 'ambiguous', ...all().slice(12)]
      expect(attributeMissing(far, 20, 100, [pair('compressed', 107, 108)], cap).lost).toEqual([
        { indices: [11], standIns: 0 },
      ])
      // A pair of one seq is no cross-fade of two frames: no smear.
      expect(attributeMissing(near, 20, 100, [pair('merged', 107, 107)], cap).lost).toEqual([
        { indices: [10], standIns: 0 },
      ])
    })

    it('stand-in cap at the tee: a merge pair lends no smear stand-in', () => {
      const near: DetectedIndex[] = [...all().slice(0, 7), 8, 9, 'ambiguous', ...all().slice(11)]
      const tee = { capStandIns: true, onsetInsertedFrames: 0, codecSmear: false }
      expect(
        attributeMissing(near, 20, 100, [pair('compressed', 107, 108)], tee).lost.length,
      ).toBeGreaterThan(0)
    })

    it("stand-in cap: one pair's smear is used once", () => {
      // 9 and 10 both ambiguous next to pair 107/108: one smear stand-in, one index left.
      const two: DetectedIndex[] = [
        ...all().slice(0, 7),
        8,
        'ambiguous',
        'ambiguous',
        ...all().slice(11),
      ]
      expect(attributeMissing(two, 20, 100, [pair('compressed', 107, 108)], cap).lost).toEqual([
        { indices: [9, 10], standIns: 1 },
      ])
      // Without the cap the analyser's tolerance alone accepts both.
      expect(attributeMissing(two, 20, 100, [pair('compressed', 107, 108)]).lost).toEqual([])
    })

    it('a complete burst has nothing to attribute', () => {
      const r = attributeMissing(all(), 20, 100, [])
      expect(r.lost).toEqual([])
      expect(r.accounted).toEqual([])
    })

    it('a frame missing with no log entry and no stand-in is lost', () => {
      const r = attributeMissing(all([7]), 20, 100, [])
      expect(r.lost).toEqual([{ indices: [7], standIns: 0 }])
    })

    it('a skip range covers its seqs (offset by base) and a heard seq in it is reported', () => {
      expect(attributeMissing(all([5, 6, 7]), 20, 100, [range(105, 107)]).lost).toEqual([])
      expect(attributeMissing(all([5, 6]), 20, 100, [range(105, 107)]).heardInSkipped).toEqual([7])
    })

    it('a skip landing on a concealment of its last seq: the faded copy heard is not a wrong log', () => {
      // Skip 105..107, then a concealment after 107 plays 107 faded (detected as 7).
      const log = [range(105, 107), concealed(107)]
      expect(attributeMissing(all([5, 6]), 20, 100, log).heardInSkipped).toEqual([])
      // Without that concealment, hearing 7 still contradicts the log.
      expect(
        attributeMissing(all([5, 6]), 20, 100, [range(105, 107), concealed(104)]).heardInSkipped,
      ).toEqual([7])
    })

    it('a concealed seq inside (not at the end of) a skip range is still a wrong log', () => {
      const log = [range(105, 107), concealed(106)]
      expect(attributeMissing(all([5, 7]), 20, 100, log).heardInSkipped).toEqual([6])
    })

    it('a pair covers the missing side when the other side was heard, either side', () => {
      expect(attributeMissing(all([8]), 20, 100, [pair('merged', 107, 108)]).lost).toEqual([])
      expect(attributeMissing(all([7]), 20, 100, [pair('compressed', 107, 108)]).lost).toEqual([])
    })

    it('a pair with both sides missing is lost unless a stand-in explains one side', () => {
      const log = [pair('overflow', 107, 108)]
      expect(attributeMissing(all([7, 8]), 20, 100, log).lost).toEqual([
        { indices: [7, 8], standIns: 0 },
      ])
      const withStandIn: DetectedIndex[] = [...all().slice(0, 7), 'ambiguous', ...all().slice(9)]
      expect(attributeMissing(withStandIn, 20, 100, log).lost).toEqual([])
    })

    it('stacked merges: three pairs over four seqs in one ambiguous frame account for all four', () => {
      // A listener catch-up of two queue-slimmed ticks (stalled run, seed 1, bunched-3x20).
      const log = [
        pair('compressed', 107, 108),
        pair('compressed', 109, 110),
        pair('merged', 108, 109),
      ]
      const stacked: DetectedIndex[] = [...all().slice(0, 7), 'ambiguous', ...all().slice(11)]
      expect(attributeMissing(stacked, 20, 100, log).lost).toEqual([])
      // One pair fewer leaves one index no merge explains.
      expect(attributeMissing(stacked, 20, 100, log.slice(0, 2)).lost).toEqual([
        { indices: [7, 8, 9, 10], standIns: 1 },
      ])
    })

    it('an ambiguous frame stands in for one missing index of its gap, not for five', () => {
      const one: DetectedIndex[] = [...all().slice(0, 7), 'ambiguous', ...all().slice(8)]
      expect(attributeMissing(one, 20, 100, []).lost).toEqual([])
      const five: DetectedIndex[] = [...all().slice(0, 7), 'ambiguous', ...all().slice(12)]
      expect(attributeMissing(five, 20, 100, []).lost).toEqual([
        { indices: [7, 8, 9, 10, 11], standIns: 1 },
      ])
    })

    it('missing markers at the stream end need a log entry or an ambiguous frame', () => {
      expect(attributeMissing(all([18, 19]), 20, 100, []).lost).toEqual([
        { indices: [18, 19], standIns: 0 },
      ])
      expect(attributeMissing(all([18, 19]), 20, 100, [range(118, 119)]).lost).toEqual([])
    })
  })

  describe('compareReceived', () => {
    /** `0-49` a run of markers, `_` silence, `?` ambiguous, `x12` a repeat count. */
    const parse = (text: string): DetectedIndex[] =>
      text.split(' ').flatMap((token): DetectedIndex[] => {
        const run = /^(\d+)(?:-(\d+))?$/.exec(token)
        if (run) return seq(Number(run[1]), Number(run[2] ?? run[1]) - Number(run[1]) + 1)
        const kind = token.startsWith('_') ? 'silence' : 'ambiguous'
        return Array.from({ length: Number(token.slice(2) || 1) }, () => kind)
      })
    const pairs = (reason: string, from: number, to: number) =>
      Array.from({ length: (to - from + 1) / 2 }, (_, k) => ({
        reason,
        kind: 'pair',
        a: 1 + from + 2 * k,
        b: 2 + from + 2 * k,
      }))
    const conceal = (a: number) => ({
      reason: 'concealed',
      kind: 'concealed',
      a: 1 + a,
      b: 1 + a,
    })
    const without = (d: readonly DetectedIndex[], at: number, n: number) => [
      ...d.slice(0, at),
      ...d.slice(at + n),
    ]
    const lostByLog = (d: readonly DetectedIndex[], log: Parameters<typeof attributeMissing>[3]) =>
      attributeMissing(d, 150, 1, log, { capStandIns: true }).lost

    // Recorded: c5f/batch5/clean10, paced-stall-300ms, base 1.
    const stall300 = {
      tee: parse('_ 0-49 49 _x13 50-59 ?x12 84-149 149 _x17'),
      received: parse('_x3 ? 0-49 ? _x12 ? 50-59 ?x12 84-149 ? _x16'),
      log: [conceal(49), ...pairs('compressed', 60, 83), conceal(149)],
    }
    // Recorded: c5f/batch5/stall-4, same-speaker-pause-burst0, base 1.
    const silentHole = {
      tee: parse('_ 0-49 49-50 ? 51-81 _ 82-83 ?x2 88-89 ?x9 109-131 ?x7 146-149 149 _x16'),
      received: parse(
        '_x10 ? 0-49 ? 50 ? 51-80 ?x2 82-83 ?x2 88-89 ?x9 109-131 ?x7 146-149 ? _x15',
      ),
      log: [
        conceal(49),
        conceal(50),
        ...pairs('compressed', 91, 108),
        ...pairs('compressed', 132, 145),
        conceal(149),
        ...pairs('merged', 84, 87),
        ...pairs('merged', 90, 91),
      ],
    }

    it('accepts a recorded clean burst at its constant offset', () => {
      expect(compareReceived(stall300.tee, stall300.received, 1, stall300.log)).toEqual({
        offset: 3,
        faults: [],
      })
    })

    it('reports ten recorded frames lost next to an ambiguous frame, which the log-only check misses', () => {
      const at = stall300.received.indexOf(50)
      const lossy = without(stall300.received, at, 10)
      // The ten lost markers borrow the twelve merged frames of the next gap.
      expect(lostByLog(lossy, stall300.log)).toEqual([])
      const { faults } = compareReceived(stall300.tee, lossy, 1, stall300.log)
      expect(faults.length).toBeGreaterThan(0)
    })

    it('accepts a recorded smear next to an unlogged silent frame, which the log-only check flags', () => {
      // Marker 81 is in the tee, followed by a silent output frame the log does not name.
      expect(lostByLog(silentHole.received, silentHole.log)).toEqual([
        { indices: [81], standIns: 0 },
      ])
      expect(
        compareReceived(silentHole.tee, silentHole.received, 1, silentHole.log).faults,
      ).toEqual([])
    })

    it('reports a loss of 1, 2, 5 or 10 frames at every position of a recorded burst', () => {
      for (const { tee, received, log } of [stall300, silentHole]) {
        const first = received.indexOf(0)
        const last = received.lastIndexOf(149)
        for (const n of [1, 2, 5, 10]) {
          for (let at = first; at + n - 1 <= last; at++) {
            if (!received.slice(at, at + n).some((d) => typeof d === 'number')) continue
            const { faults } = compareReceived(tee, without(received, at, n), 1, log)
            expect(faults.length, `${n} frames at ${at}`).toBeGreaterThan(0)
          }
        }
      }
    })

    it('reports ten replayed frames', () => {
      const { tee, received, log } = stall300
      const at = received.indexOf(20)
      const replayed = [...received.slice(0, at + 10), ...received.slice(at)]
      expect(compareReceived(tee, replayed, 1, log).faults.length).toBeGreaterThan(0)
    })

    it('an ambiguous frame needs a discontinuity in the tee or a merge of its own marker', () => {
      const tee = parse('_ 0-19 _')
      const received = parse('_ ? 0-6 ? 8-19 _')
      expect(compareReceived(tee, received, 1, [])).toEqual({
        offset: 1,
        faults: [{ slot: 8, tee: 7, received: 'ambiguous' }],
      })
      // As recorded in c5f/batch5/stall-3 (marker 6): the merge is inside the frame itself.
      const own = [{ reason: 'merged', kind: 'pair', a: 8, b: 8 }]
      expect(compareReceived(tee, received, 1, own).faults).toEqual([])
      const neighbour = [{ reason: 'merged', kind: 'pair', a: 9, b: 9 }]
      expect(compareReceived(tee, received, 1, neighbour).faults).toHaveLength(1)
    })

    it('a merge heard as ambiguous at the tee may be received as a side the log names', () => {
      const tee = parse('_ 0-6 ? 9-19 _')
      const received = parse('_ ? 0-7 9-19 _')
      expect(compareReceived(tee, received, 1, pairs('merged', 7, 8)).faults).toEqual([])
      expect(compareReceived(tee, received, 1, []).faults).toEqual([
        { slot: 8, tee: 'ambiguous', received: 7 },
      ])
    })

    it('silence never stands in for a marker, also next to a discontinuity', () => {
      const tee = parse('_ 0-9 _ 10-19 _')
      expect(compareReceived(tee, parse('_ ? 0-8 _ ? 10-19 _'), 1, []).faults).toEqual([
        { slot: 10, tee: 9, received: 'silence' },
      ])
    })

    it('burst start: one inserted ambiguous frame, no second one, and it hides no first marker', () => {
      const tee = parse('_x3 0-9 _')
      expect(compareReceived(tee, parse('_x3 ? 0-9 _'), 1, []).faults).toEqual([])
      expect(compareReceived(tee, parse('_x2 ?x2 0-9 _'), 1, []).faults).toEqual([
        { slot: 1, tee: 'silence', received: 'ambiguous' },
      ])
      expect(compareReceived(tee, parse('_x3 ? 1-9 _'), 1, []).faults).toEqual([
        { slot: 3, tee: 0, received: 'ambiguous' },
      ])
    })

    it('a received sequence with no marker of the tee is all faults', () => {
      const r = compareReceived(parse('_ 0-4 _'), parse('_x7'), 1, [])
      expect(r.offset).toBeNull()
      expect(r.faults.map((f) => f.tee)).toEqual([0, 1, 2, 3, 4])
    })
  })

  // Opus encode/decode survival is exercised by session-pod-mix-frame-continuity.integration.test.ts
  // (the SDK has no standalone Opus encoder usable from unit tests).
})
