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
    expect(mixer.ttsBroadcastStats()).toEqual({
      enabled: true,
      source: 'a',
      audience: 'all',
      droppedFrames: 0,
      handoverDiscardedFrames: 0,
    })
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

  it('N3: the speaker leaving mid-reply cancels its queued reply in every listener queue (counted)', async () => {
    const mixer = new ClientAudioMixer({ graph: createSilentGraph(), ttsBroadcast: true })
    const a = addListener(mixer, 'a')
    const b = addListener(mixer, 'b')
    const c = addListener(mixer, 'c')
    mixer.setTtsSource('a')
    for (let i = 1; i <= 10; i++) a.sidecar.tee(tagged(i), PCM_FRAME_DURATION_MS)
    await vi.advanceTimersByTimeAsync(3 * PCM_FRAME_DURATION_MS)
    const heardBefore = heard(b).length
    expect(heardBefore).toBeGreaterThan(0)
    mixer.unregisterPeer('a')
    await vi.advanceTimersByTimeAsync(20 * PCM_FRAME_DURATION_MS)
    // b and c stop at the leave: nothing of a's reply plays after it.
    expect(heard(b).length).toBe(heardBefore)
    expect(heard(c)).toEqual(heard(b))
    const stats = mixer.ttsBroadcastStats()
    expect(stats.source).toBeNull()
    // Every frame of the reply is either heard or discarded from each of the 3 queues (a's too).
    expect(stats.handoverDiscardedFrames).toBe(3 * (10 - heardBefore))
  })

  it('N3: hand-over to a remaining peer: its next reply is heard once, the old tail never overlaps', async () => {
    const mixer = new ClientAudioMixer({ graph: createSilentGraph(), ttsBroadcast: true })
    const a = addListener(mixer, 'a')
    const b = addListener(mixer, 'b')
    const c = addListener(mixer, 'c')
    mixer.setTtsSource('a')
    for (let i = 1; i <= 10; i++) a.sidecar.tee(tagged(i), PCM_FRAME_DURATION_MS)
    await vi.advanceTimersByTimeAsync(2 * PCM_FRAME_DURATION_MS)
    const discarded = mixer.setTtsSource('b')
    expect(discarded).toBeGreaterThan(0)
    expect(mixer.setTtsSource('b')).toBe(0)
    // a is still alive and still synthesizing: dropped, never heard.
    a.sidecar.tee(tagged(99), PCM_FRAME_DURATION_MS)
    for (let i = 101; i <= 105; i++) b.sidecar.tee(tagged(i), PCM_FRAME_DURATION_MS)
    await vi.advanceTimersByTimeAsync(20 * PCM_FRAME_DURATION_MS)
    for (const l of [a, b, c]) {
      const h = heard(l)
      const tail = h.filter((t) => t > 100)
      expect(tail).toEqual([101, 102, 103, 104, 105])
      // Old reply only before the hand-over, strictly increasing, never after the new reply starts.
      const old = h.filter((t) => t <= 10)
      expect(h).toEqual([...old, ...tail])
      expect(old.length + discarded / 3).toBeLessThanOrEqual(10)
    }
    expect(mixer.ttsBroadcastStats()).toMatchObject({
      source: 'b',
      droppedFrames: 1,
      handoverDiscardedFrames: discarded,
    })
  })

  it('the source is cleared when the speaker unregisters', () => {
    const mixer = new ClientAudioMixer({ graph: createSilentGraph(), ttsBroadcast: true })
    addListener(mixer, 'a')
    mixer.setTtsSource('a')
    mixer.unregisterPeer('a')
    expect(mixer.ttsBroadcastStats().source).toBeNull()
  })

  it("audience 'self': only the source's own pump hears the reply, the others get no frame", async () => {
    const mixer = new ClientAudioMixer({ graph: createSilentGraph(), ttsBroadcast: true })
    const a = addListener(mixer, 'a')
    const b = addListener(mixer, 'b')
    const c = addListener(mixer, 'c')
    mixer.setTtsSource('b', { audience: 'self' })
    expect(mixer.ttsBroadcastStats()).toMatchObject({ source: 'b', audience: 'self' })

    for (let i = 1; i <= 25; i++) {
      b.sidecar.tee(tagged(i), PCM_FRAME_DURATION_MS)
      await vi.advanceTimersByTimeAsync(PCM_FRAME_DURATION_MS)
    }
    await vi.advanceTimersByTimeAsync(10 * PCM_FRAME_DURATION_MS)

    expect(heard(b)).toEqual(Array.from({ length: 25 }, (_, i) => i + 1))
    expect(heard(a)).toEqual([])
    expect(heard(c)).toEqual([])
    // Same pacing as broadcast: one write per slot, no burst.
    expect(b.written.length).toBeLessThanOrEqual(35)
  })

  it('the same peer with a changed audience drops the queued reply (counted)', async () => {
    const mixer = new ClientAudioMixer({ graph: createSilentGraph(), ttsBroadcast: true })
    addListener(mixer, 'a')
    const b = addListener(mixer, 'b')
    mixer.setTtsSource('b', { audience: 'self' })
    for (let i = 1; i <= 10; i++) b.sidecar.tee(tagged(i), PCM_FRAME_DURATION_MS)
    const discarded = mixer.setTtsSource('b', { audience: 'all' })
    expect(discarded).toBeGreaterThan(0)
    expect(mixer.ttsBroadcastStats()).toMatchObject({
      source: 'b',
      audience: 'all',
      handoverDiscardedFrames: discarded,
    })
  })

  it("setting the same source and audience again is a no-op; 'all' and omitted are the same", () => {
    const mixer = new ClientAudioMixer({ graph: createSilentGraph(), ttsBroadcast: true })
    addListener(mixer, 'a')
    expect(mixer.setTtsSource('a', { audience: 'self' })).toBe(0)
    expect(mixer.setTtsSource('a', { audience: 'self' })).toBe(0)
    expect(mixer.ttsBroadcastStats().audience).toBe('self')
    mixer.setTtsSource(null)
    expect(mixer.ttsBroadcastStats().audience).toBe('all')
    mixer.setTtsSource('a')
    expect(mixer.ttsBroadcastStats().audience).toBe('all')
  })

  it('an invalid audience throws and changes nothing', () => {
    const mixer = new ClientAudioMixer({ graph: createSilentGraph(), ttsBroadcast: true })
    addListener(mixer, 'a')
    mixer.setTtsSource('a')
    expect(() => mixer.setTtsSource('a', { audience: 'target' as never })).toThrow(
      /invalid audience/,
    )
    expect(mixer.ttsBroadcastStats()).toMatchObject({ source: 'a', audience: 'all' })
  })
})
