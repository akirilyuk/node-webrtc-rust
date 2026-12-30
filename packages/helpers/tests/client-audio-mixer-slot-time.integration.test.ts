import { AudioMixGraph } from '@node-webrtc-rust/sdk/mix'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

import { ClientAudioMixer } from '../src/client-audio-mixer.js'
import { PCM_FRAME_DURATION_MS, PCM_FULL_FRAME_BYTES } from '../src/pcm.js'

function nativeAvailable(): boolean {
  try {
    const graph = new AudioMixGraph()
    graph.addInput('probe')
    graph.removeInput('probe')
    return true
  } catch {
    return false
  }
}

/** One stereo frame whose every sample is `value` (a per-frame marker). */
function constantFrame(value: number): Buffer {
  const frame = Buffer.alloc(PCM_FULL_FRAME_BYTES)
  for (let i = 0; i < frame.length; i += 2) frame.writeInt16LE(value, i)
  return frame
}

describe.skipIf(!nativeAvailable())('ClientAudioMixer pump renders at its slot time', () => {
  let mixer: ClientAudioMixer
  let heard: number[]
  const out = {
    writeSample: vi.fn(async (data: Uint8Array | Buffer) => {
      heard.push(Buffer.from(data).readInt16LE(0))
    }),
  }

  beforeEach(async () => {
    vi.useFakeTimers({
      toFake: ['setTimeout', 'clearTimeout', 'setInterval', 'clearInterval', 'Date', 'performance'],
    })
    heard = []
    out.writeSample.mockClear()
    const graph = new AudioMixGraph()
    mixer = new ClientAudioMixer({ graph })
    mixer.registerPeer('speaker')
    mixer.registerPeer('listener')
    graph.setListenerSources('listener', ['speaker'])
    for (let i = 0; i < 16; i++) graph.pushFrame('speaker', constantFrame(1_000 * (i + 1)))
    mixer.startMixPump('listener', out)
    // Drive the ticks by hand: stop the interval but keep the pump clock.
    await mixer.pauseMixPump('listener')
  })

  afterEach(() => {
    mixer.stopMixPump('listener')
    vi.useRealTimers()
  })

  /** Heard markers after the start-up silence; per-frame gain is constant, so equal steps = consecutive frames. */
  function audible(): number[] {
    return heard.filter((v) => v !== 0)
  }

  function expectConsecutive(values: number[]): void {
    expect(values.length).toBeGreaterThanOrEqual(2)
    const step = values[1]! - values[0]!
    expect(step).toBeGreaterThan(0)
    for (let i = 1; i < values.length; i++) {
      expect(values[i]! - values[i - 1]!, JSON.stringify(values)).toBe(step)
    }
  }

  it('steady 20 ms ticks play consecutive frames', async () => {
    for (let i = 0; i < 8; i++) {
      vi.advanceTimersByTime(PCM_FRAME_DURATION_MS)
      await mixer.pumpMixFrame('listener', out)
    }
    expect(audible().length).toBeGreaterThanOrEqual(6)
    expectConsecutive(audible())
  })

  it('a catch-up double render yields two different consecutive frames, never a repeat', async () => {
    for (let i = 0; i < 3; i++) {
      vi.advanceTimersByTime(PCM_FRAME_DURATION_MS)
      await mixer.pumpMixFrame('listener', out)
    }
    const before = heard.length
    // The timer stalls for two slots, then one pump call renders both back-to-back.
    vi.advanceTimersByTime(2 * PCM_FRAME_DURATION_MS)
    await mixer.pumpMixFrame('listener', out)
    expect(heard.length - before).toBe(2)
    for (let i = 0; i < 3; i++) {
      vi.advanceTimersByTime(PCM_FRAME_DURATION_MS)
      await mixer.pumpMixFrame('listener', out)
    }
    expect(audible().length).toBeGreaterThanOrEqual(6)
    expectConsecutive(audible())
  })

  it.each([95, 180, 215, 580])(
    'a talker is heard once while a reply is paid back after a stall of %i ms',
    async (stallMs) => {
      const total = 120
      const graph = new AudioMixGraph()
      const m = new ClientAudioMixer({ graph })
      m.registerPeer('talker')
      m.registerPeer('payee')
      m.registerPeer('driver')
      graph.setListenerSources('payee', ['talker'])
      graph.setListenerSources('driver', ['talker'])
      let tee: (...args: unknown[]) => void = () => undefined
      m.wireTtsSidecar('payee', {
        setWriteSampleTee: (cb: ((...args: unknown[]) => void) | null) => {
          if (cb) tee = cb
        },
      } as never)
      const amp = (k: number) => 1_000 + 10 * k
      const table = new Map<number, number>()
      for (let k = 0; k < total; k++) {
        table.set(graph.panTtsFrame(constantFrame(amp(k)), 'payee').readInt16LE(0), k)
      }
      // Marker at the start and the end of each frame: a merged frame carries two ticks.
      const heardTicks: number[] = []
      let writes = 0
      const o = {
        writeSample: vi.fn(async (data: Uint8Array | Buffer) => {
          writes += 1
          const b = Buffer.from(data)
          const ids = [b.readInt16LE(0), b.readInt16LE(b.length - 2)]
            .map((v) => table.get(v))
            .filter((v): v is number => v !== undefined)
          heardTicks.push(...new Set(ids))
        }),
      }
      const render = vi.spyOn(graph, 'renderOutput')
      let driverRenders = 0
      const start = performance.now()
      let nextTick = 20
      for (let wall = 1; wall <= 20 * (total + 5); wall++) {
        vi.advanceTimersByTime(1)
        if (wall % 20 === 13) {
          const k = Math.floor(wall / 20)
          if (k < total) graph.pushFrame('talker', constantFrame(amp(k)))
          // The reply's PCM is silence, so the output carries only the talker.
          tee(constantFrame(0), PCM_FRAME_DURATION_MS)
        }
        // A listener on time keeps the media clock running during the stall.
        if (wall % 20 === 17) {
          graph.renderOutput('driver', start + wall)
          driverRenders += 1
        }
        if (wall !== nextTick) continue
        // One tick comes `stallMs` late.
        nextTick += wall === 780 ? 20 + stallMs : 20
        await m.pumpMixFrame('payee', o)
      }
      const stats = graph.mixStats('talker')!
      const info = JSON.stringify({ stats, heardTicks })
      const extra = writes - (render.mock.calls.length - driverRenders)
      expect(extra, info).toBe(Math.floor((20 + stallMs) / 20) - 4)
      // Up to the last frame; after it the queue conceals (a counted repeat).
      const flat = heardTicks.slice(0, heardTicks.indexOf(total - 1) + 1)
      expect(flat.length, info).toBeGreaterThan(0)
      for (let i = 1; i < flat.length; i++) expect(flat[i]!, info).toBeGreaterThan(flat[i - 1]!)
      expect(stats.listenerRepeated, info).toBe(0)
      expect(flat.at(-1)! - flat[0]! + 1 - flat.length, info).toBe(stats.listenerSkipped)
      expect(stats.listenerSkipped > 0, info).toBe(stallMs === 580)
    },
  )
})
