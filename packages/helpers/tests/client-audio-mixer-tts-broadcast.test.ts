import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

import { ClientAudioMixer, type ClientMixGraph } from '../src/client-audio-mixer.js'
import { PCM_FRAME_DURATION_MS, PCM_FULL_FRAME_BYTES } from '../src/pcm.js'

/** Mock graph: the mix is silence, so every outbound frame is exactly the TTS frame. */
function createSilentGraph(): ClientMixGraph {
  const silence = Buffer.alloc(PCM_FULL_FRAME_BYTES)
  return {
    addInput: () => undefined,
    removeInput: () => undefined,
    pushFrame: () => undefined,
    renderOutput: () => Buffer.from(silence),
    panTtsFrame: (pcm) => Buffer.from(pcm),
    setPose: () => undefined,
    setPositionalEnabled: () => undefined,
    setDefaultMixPlacement: () => undefined,
    setTtsMixPlacement: () => undefined,
    setTtsPose: () => undefined,
    clearTtsPose: () => undefined,
    setGroupMembers: () => undefined,
    moveToGroup: () => undefined,
    removeFromGroup: () => undefined,
  } as unknown as ClientMixGraph
}

function createFakeSidecar(): {
  setWriteSampleTee: (cb: ((...args: unknown[]) => void) | null) => void
  tee: (...args: unknown[]) => void
} {
  let cb: ((...args: unknown[]) => void) | undefined
  return {
    setWriteSampleTee: (next) => {
      cb = next ?? undefined
    },
    tee: (...args) => cb?.(...args),
  }
}

/** A TTS frame tagged by its constant sample value. */
function tagged(value: number): Buffer {
  const frame = Buffer.alloc(PCM_FULL_FRAME_BYTES)
  for (let i = 0; i < frame.length; i += 2) frame.writeInt16LE(value, i)
  return frame
}

function tagOf(frame: Buffer): number {
  return frame.readInt16LE(0)
}

type Listener = { sidecar: ReturnType<typeof createFakeSidecar>; written: Buffer[] }

function addListener(mixer: ClientAudioMixer, peerId: string, startPump = true): Listener {
  mixer.registerPeer(peerId)
  const sidecar = createFakeSidecar()
  mixer.wireTtsSidecar(peerId, sidecar)
  const written: Buffer[] = []
  if (startPump) {
    mixer.startMixPump(peerId, {
      writeSample: async (data: Uint8Array | Buffer) => {
        written.push(Buffer.from(data))
      },
    })
  }
  return { sidecar, written }
}

const heard = (l: Listener): number[] => l.written.map(tagOf).filter((t) => t !== 0)

describe('ClientAudioMixer ttsBroadcast (JS pump)', () => {
  beforeEach(() => {
    vi.useFakeTimers({ toFake: ['setTimeout', 'setInterval', 'Date', 'performance'] })
  })
  afterEach(() => {
    vi.useRealTimers()
  })

  it('both listeners hear the speaker TTS exactly once, in order, one frame per 20 ms', async () => {
    const mixer = new ClientAudioMixer({ graph: createSilentGraph(), ttsBroadcast: true })
    const a = addListener(mixer, 'a')
    const b = addListener(mixer, 'b')
    mixer.setTtsSource('a')

    for (let i = 1; i <= 25; i++) {
      a.sidecar.tee(tagged(i), PCM_FRAME_DURATION_MS)
      await vi.advanceTimersByTimeAsync(PCM_FRAME_DURATION_MS)
    }
    await vi.advanceTimersByTimeAsync(10 * PCM_FRAME_DURATION_MS)

    const expected = Array.from({ length: 25 }, (_, i) => i + 1)
    expect(heard(a)).toEqual(expected)
    expect(heard(b)).toEqual(expected)
    // Pacing unchanged: one write per elapsed 20 ms slot, no burst, no doubled frames.
    expect(a.written.length).toBeLessThanOrEqual(35)
    expect(b.written.length).toBeLessThanOrEqual(35)
    expect(mixer.ttsBroadcastStats()).toEqual({ enabled: true, source: 'a', droppedFrames: 0 })
  })

  it('a non-speaker TTS is heard by nobody and is counted', async () => {
    const mixer = new ClientAudioMixer({ graph: createSilentGraph(), ttsBroadcast: true })
    const a = addListener(mixer, 'a')
    const b = addListener(mixer, 'b')
    mixer.setTtsSource('a')

    for (let i = 1; i <= 5; i++) {
      b.sidecar.tee(tagged(100 + i), PCM_FRAME_DURATION_MS)
      await vi.advanceTimersByTimeAsync(PCM_FRAME_DURATION_MS)
    }
    await vi.advanceTimersByTimeAsync(5 * PCM_FRAME_DURATION_MS)

    expect(heard(a)).toEqual([])
    expect(heard(b)).toEqual([])
    expect(mixer.ttsBroadcastStats().droppedFrames).toBe(5)
  })

  it('without ttsBroadcast each peer hears only its own sidecar (unchanged)', async () => {
    const mixer = new ClientAudioMixer({ graph: createSilentGraph() })
    const a = addListener(mixer, 'a')
    const b = addListener(mixer, 'b')
    for (let i = 1; i <= 3; i++) {
      a.sidecar.tee(tagged(i), PCM_FRAME_DURATION_MS)
      await vi.advanceTimersByTimeAsync(PCM_FRAME_DURATION_MS)
    }
    await vi.advanceTimersByTimeAsync(5 * PCM_FRAME_DURATION_MS)
    expect(heard(a)).toEqual([1, 2, 3])
    expect(heard(b)).toEqual([])
    expect(() => mixer.setTtsSource('a')).toThrow(/ttsBroadcast/)
  })

  it('a listener without a running pump gets no backlog; it hears from its pump start', async () => {
    const mixer = new ClientAudioMixer({ graph: createSilentGraph(), ttsBroadcast: true })
    const a = addListener(mixer, 'a')
    mixer.registerPeer('c')
    mixer.setTtsSource('a')
    for (let i = 1; i <= 5; i++) {
      a.sidecar.tee(tagged(i), PCM_FRAME_DURATION_MS)
      await vi.advanceTimersByTimeAsync(PCM_FRAME_DURATION_MS)
    }
    const cWritten: Buffer[] = []
    mixer.startMixPump('c', {
      writeSample: async (data: Uint8Array | Buffer) => {
        cWritten.push(Buffer.from(data))
      },
    })
    for (let i = 6; i <= 8; i++) {
      a.sidecar.tee(tagged(i), PCM_FRAME_DURATION_MS)
      await vi.advanceTimersByTimeAsync(PCM_FRAME_DURATION_MS)
    }
    await vi.advanceTimersByTimeAsync(5 * PCM_FRAME_DURATION_MS)
    expect(cWritten.map(tagOf).filter((t) => t !== 0)).toEqual([6, 7, 8])
    expect(heard(a)).toEqual([1, 2, 3, 4, 5, 6, 7, 8])
  })

  it('discarding the speaker TTS empties every listener queue; a non-speaker discard is a no-op', async () => {
    const mixer = new ClientAudioMixer({ graph: createSilentGraph(), ttsBroadcast: true })
    const a = addListener(mixer, 'a')
    const b = addListener(mixer, 'b')
    mixer.setTtsSource('a')
    for (let i = 1; i <= 10; i++) a.sidecar.tee(tagged(i), PCM_FRAME_DURATION_MS)
    expect(mixer.discardQueuedTts('b')).toBe(0)
    expect(mixer.discardQueuedTts('a')).toBe(20)
    await vi.advanceTimersByTimeAsync(10 * PCM_FRAME_DURATION_MS)
    expect(heard(a)).toEqual([])
    expect(heard(b)).toEqual([])
  })

  it('the source is cleared when the speaker unregisters', () => {
    const mixer = new ClientAudioMixer({ graph: createSilentGraph(), ttsBroadcast: true })
    addListener(mixer, 'a')
    mixer.setTtsSource('a')
    mixer.unregisterPeer('a')
    expect(mixer.ttsBroadcastStats().source).toBeNull()
  })
})
