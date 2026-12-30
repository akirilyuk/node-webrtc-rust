import type { MixStats } from '@node-webrtc-rust/sdk/mix'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

import { ClientAudioMixer, type ClientMixGraph } from '../src/client-audio-mixer.js'
import { PCM_FULL_FRAME_BYTES } from '../src/pcm.js'

const range = (n: number) => Array.from({ length: n }, (_, i) => i + 1)

/** Same cases as the native pump tests in `packages/bindings/src/mixer/mix_pump.rs`. */
describe('ClientAudioMixer pays a late reply back after a stall', () => {
  let mixer: ClientAudioMixer
  let tee: (...args: unknown[]) => void
  let slot: number
  /** Reply frames produced so far; frame n carries marker n. */
  let produced: number
  /** Marker of every written frame, 0 for silence. */
  let written: number[]
  /** Slot times of every mix render. */
  let renders: number[]
  let t0: number
  const out = {
    writeSample: vi.fn(async (frame: Buffer) => {
      written.push(frame.readInt16LE(0))
    }),
  }

  function graph(): ClientMixGraph {
    const noop = () => undefined
    return {
      addInput: noop,
      removeInput: noop,
      pushFrame: noop,
      renderOutput: (_id, atMs) => {
        renders.push(atMs as number)
        return Buffer.alloc(PCM_FULL_FRAME_BYTES)
      },
      panTtsFrame: (pcm) => Buffer.from(pcm),
      setPose: noop,
      setPositionalEnabled: noop,
      setDefaultMixPlacement: noop,
      setTtsMixPlacement: noop,
      setTtsPose: noop,
      clearTtsPose: noop,
      setGroupMembers: noop,
      moveToGroup: noop,
      removeFromGroup: noop,
      mixStats: (): MixStats | null => null,
    }
  }

  function reset(): void {
    slot = 0
    produced = 0
    written = []
    renders = []
    mixer = new ClientAudioMixer({ graph: graph(), warn: vi.fn() })
    mixer.registerPeer('p')
    mixer.wireTtsSidecar('p', {
      setWriteSampleTee: (cb: ((...args: unknown[]) => void) | null) => {
        if (cb) tee = cb
      },
    } as never)
    t0 = performance.now()
  }

  beforeEach(() => {
    vi.useFakeTimers({
      toFake: ['setTimeout', 'clearTimeout', 'setInterval', 'clearInterval', 'performance'],
    })
    reset()
  })

  afterEach(() => {
    mixer.stopMixPump('p')
    vi.useRealTimers()
  })

  const heard = () => written.filter((m) => m !== 0)
  const depth = () => produced - heard().length

  function advanceMs(ms: number): void {
    vi.advanceTimersByTime(ms)
    slot = Math.floor((performance.now() - t0) / 20)
  }

  function advance(slots: number): void {
    advanceMs(20 * slots)
  }

  function push(n: number): void {
    for (let i = 0; i < n; i += 1) {
      produced += 1
      const frame = Buffer.alloc(PCM_FULL_FRAME_BYTES)
      frame.writeInt16LE(produced, 0)
      tee(frame, 20)
    }
  }

  /** The producer makes one frame per slot from slot 1 and catches up fully once it runs. */
  function produce(len: number): void {
    push(Math.max(0, Math.min(slot, len) - produced))
  }

  /** One pump tick; returns how many frames it wrote and how many of them were extra. */
  async function pump(): Promise<{ frames: number; extra: number }> {
    const [w, r] = [written.length, renders.length]
    await mixer.pumpMixFrame('p', out)
    const frames = written.length - w
    // Only an extra frame is written without a mix render.
    const extra = frames - (renders.length - r)
    expect(frames).toBeLessThanOrEqual(4)
    expect(extra).toBeLessThanOrEqual(1)
    expect(written.length).toBeLessThanOrEqual(Math.floor((performance.now() - t0) / 20))
    return { frames, extra }
  }

  async function step(slots: number, len = 1_000): Promise<{ frames: number; extra: number }> {
    advance(slots)
    produce(len)
    return pump()
  }

  /** Runs to the end of the reply; returns the slot in which its last frame was written. */
  async function finish(len: number): Promise<number> {
    while (heard().length < len) {
      await step(1, len)
      expect(slot).toBeLessThan(5_000)
    }
    expect(heard()).toEqual(range(len))
    return slot
  }

  it('pays the debt back with one extra frame per tick', async () => {
    // The reply is 20 frames ahead; one new frame per slot keeps the depth constant.
    push(20)
    const feed = (slots: number) => {
      advance(slots)
      push(slots)
      return pump()
    }
    await feed(1)
    expect(depth()).toBe(20)
    expect((await feed(10)).frames).toBe(4)
    expect(depth()).toBe(26)
    let ticks = 0
    while (depth() > 20) {
      await feed(1)
      ticks += 1
      expect(ticks, `depth ${depth()}`).toBeLessThanOrEqual(10)
    }
    for (let i = 0; i < 10; i += 1) expect((await feed(1)).frames).toBe(1)
    expect(depth()).toBe(20)
    expect(heard()).toEqual(range(heard().length))
    // Every regular slot renders at its own time, so no render goes back.
    for (let i = 1; i < renders.length; i += 1) {
      expect(renders[i]!).toBeGreaterThan(renders[i - 1]!)
    }
  })

  it('records the debt when the queue is empty on the stall tick', async () => {
    for (let i = 0; i < 10; i += 1) await step(1)
    expect(depth()).toBe(0)
    // The pump runs first after the stall: nothing is queued yet.
    advance(10)
    const before = heard().length
    await pump()
    expect(heard().length).toBe(before)
    // The producer has caught up by the next tick.
    await step(1)
    expect(depth()).toBeGreaterThanOrEqual(9)
    for (let i = 0; i < 10; i += 1) await step(1)
    // One slot was written as silence, so one frame of delay stays.
    expect(depth()).toBe(1)
    expect(await finish(100)).toBe(101)
  })

  it('three stalls end no later than one', async () => {
    const endAfter = async (stalls: number[]) => {
      reset()
      while (slot < 90) await step(stalls.includes(slot) ? 10 : 1, 120)
      return finish(120)
    }
    const one = await endAfter([20])
    expect(one).toBe(await endAfter([]))
    expect(await endAfter([20, 40, 60])).toBe(one)
  })

  it('many part-slot stalls inside one reply do not add up', async () => {
    const len = 150 // 3 s
    // A tick comes 20 ms after the last one; a stall makes it 95 ms later.
    const endAfter = async (stalls: number) => {
      reset()
      let stalled = 0
      for (let tick = 1; heard().length < len; tick += 1) {
        const stall = stalled < stalls && tick % 2 === 0
        if (stall) stalled += 1
        advanceMs(stall ? 115 : 20)
        produce(len)
        await pump()
        expect(slot).toBeLessThan(5_000)
      }
      expect(stalled).toBe(stalls)
      expect(heard()).toEqual(range(len))
      return performance.now() - t0
    }
    const without = await endAfter(0)
    expect(without).toBe(20 * len)
    expect(await endAfter(20)).toBeLessThanOrEqual(without + 40)
  })

  it.each([0, 1_000])(
    'slot times stay on the grid after a 95 ms stall (reply of %i frames)',
    async (len) => {
      await step(1, len)
      renders = []
      for (const gap of [115, 20, 20, 20]) {
        advanceMs(gap)
        produce(len)
        await pump()
      }
      expect(renders.map((at) => at - t0)).toEqual([60, 80, 100, 120, 140, 160, 180])
    },
  )

  it('an ended reply closes under back-to-back stalls', async () => {
    for (let i = 0; i < 10; i += 1) await step(1, 10)
    expect(heard()).toEqual(range(10))
    for (let tick = 1; tick <= 12; tick += 1) {
      advanceMs(120)
      const tickResult = await pump()
      if (tick >= 2) expect(tickResult, `tick ${tick}`).toEqual({ frames: 4, extra: 0 })
    }
    expect(heard()).toEqual(range(10))
    // The next reply starts without the old one's debt.
    for (let tick = 0; tick < 10; tick += 1) {
      advanceMs(20)
      if (tick === 0) push(30)
      expect(await pump(), `tick ${tick}`).toEqual({ frames: 1, extra: 0 })
    }
  })

  it.each([
    { name: 'the producer catches up fully after each', firstPush: Infinity, silence: 1 },
    { name: 'the first catch-up is cut off after 3 frames', firstPush: 3, silence: 2 },
  ])('back-to-back stalls inside a reply keep the debt: $name', async ({ firstPush, silence }) => {
    const len = 200
    for (let i = 0; i < 20; i += 1) await step(1, len)
    const before = written.length - heard().length
    // The pump wakes first after each stall of the clock, the producer after it.
    for (let stall = 0; stall < 10; stall += 1) {
      advanceMs(120)
      await pump()
      push(Math.min(slot - produced, stall === 0 ? firstPush : Infinity))
    }
    expect(written.length - heard().length - before).toBe(silence)
    // Only the slots written as silence stay as delay.
    expect(await finish(len)).toBe(len + silence)
  })

  it('two empty stall ticks in a row end the debt', async () => {
    // Known limit: this looks the same as an ended reply, so the delay of these stalls stays.
    const len = 100
    for (let i = 0; i < 10; i += 1) await step(1, len)
    for (let stall = 0; stall < 2; stall += 1) {
      advanceMs(120)
      await pump()
    }
    expect(heard()).toEqual(range(10))
    // The drain catches up: every frame plays, one per tick, 12 slots late.
    while (heard().length < len) expect((await step(1, len)).extra).toBe(0)
    expect(await finish(len)).toBe(112)
  })

  it.each([1, 2, 3, 4, 5, 6])(
    'a barge-in leaves no debt to a reply that starts %i slots later',
    async (gap) => {
      for (let i = 0; i < 10; i += 1) await step(1)
      await step(10)
      expect(depth()).toBe(6)
      expect(mixer.discardQueuedTts('p')).toBe(6)
      for (let i = 1; i < gap; i += 1) {
        advance(1)
        await pump()
      }
      // The next reply arrives in one piece: an extra frame would show at once.
      advance(1)
      push(30)
      for (let i = 0; i < 10; i += 1) {
        expect(await pump()).toEqual({ frames: 1, extra: 0 })
        advance(1)
      }
    },
  )

  it('a pause and resume forgets the debt', async () => {
    mixer.startMixPump('p', out)
    await mixer.pauseMixPump('p')
    for (let i = 0; i < 10; i += 1) await step(1)
    await step(10)
    expect(depth()).toBe(6)
    advance(25)
    produce(1_000)
    mixer.resumeMixPump('p')
    // Stop the interval again, keep the resumed clock: ticks are driven by hand.
    await mixer.pauseMixPump('p')
    for (let i = 0; i < 20; i += 1) expect(await step(1)).toEqual({ frames: 1, extra: 0 })
  })

  it('a stall without TTS writes the newest four slots and owes nothing', async () => {
    advance(1)
    await pump()
    advance(10)
    renders = []
    expect(await pump()).toEqual({ frames: 4, extra: 0 })
    expect(renders).toEqual([8, 9, 10, 11].map((n) => t0 + 20 * n))
    expect(heard()).toEqual([])
    // A reply that starts now is not late.
    advance(1)
    push(30)
    for (let i = 0; i < 10; i += 1) {
      expect(await pump()).toEqual({ frames: 1, extra: 0 })
      advance(1)
    }
  })

  it('random stalls never write more frames than slots', async () => {
    let seed = 12_345
    const rnd = (n: number) => {
      seed = (Math.imul(seed, 1_103_515_245) + 12_345) >>> 0
      return (seed >>> 8) % n
    }
    for (let run = 0; run < 40; run += 1) {
      reset()
      const len = 50 + rnd(100)
      while (heard().length < len) {
        advanceMs(rnd(6) === 0 ? 20 + rnd(800) : 20)
        // Either task can run first; the producer may miss a tick.
        const order = rnd(4)
        if (order > 1) produce(len)
        // `pump` checks frames <= slots, the burst and the extra frames on every tick.
        await pump()
        if (order === 0) produce(len)
        expect(slot).toBeLessThan(20_000)
      }
      expect(heard()).toEqual(range(len))
    }
  })
})
