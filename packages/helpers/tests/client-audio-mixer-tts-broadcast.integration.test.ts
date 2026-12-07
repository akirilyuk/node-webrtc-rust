import { LocalAudioTrack } from '@node-webrtc-rust/sdk'
import { AudioMixGraph } from '@node-webrtc-rust/sdk/mix'
import { afterEach, describe, expect, it } from 'vitest'

import { ClientAudioMixer } from '../src/client-audio-mixer.js'
import { PCM_FULL_FRAME_BYTES } from '../src/pcm.js'

function nativeAvailable(): boolean {
  try {
    const graph = new AudioMixGraph()
    graph.addInput('probe')
    graph.removeInput('probe')
    return typeof graph.startNativePump === 'function'
  } catch {
    return false
  }
}

function tagged(value: number): Buffer {
  const frame = Buffer.alloc(PCM_FULL_FRAME_BYTES)
  for (let i = 0; i < frame.length; i += 2) frame.writeInt16LE(value, i)
  return frame
}

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms))
}

async function until(cond: () => boolean, timeoutMs: number): Promise<boolean> {
  const end = Date.now() + timeoutMs
  while (Date.now() < end) {
    if (cond()) return true
    await sleep(10)
  }
  return cond()
}

type Peer = {
  /** Stands in for the VoiceAgent drain, which notifies the sidecar's write tee. */
  drain: (pcm: Buffer) => void
  pcOut: LocalAudioTrack
  captured: Buffer[]
  nonSilent: () => number[]
}

/** Real native tracks and the native pump; the sidecar tee is captured to drive it like the drain. */
function addPeer(mixer: ClientAudioMixer, graph: AudioMixGraph, peerId: string): Peer {
  mixer.registerPeer(peerId)
  const sidecar = new LocalAudioTrack(`agent-tts-${peerId}`, 'voice-agent')
  let tee: ((...args: unknown[]) => void) | null = null
  const origSet = sidecar.setWriteSampleTee.bind(sidecar)
  sidecar.setWriteSampleTee = (cb) => {
    tee = cb as typeof tee
    origSet(cb)
  }
  mixer.wireTtsSidecar(peerId, sidecar)
  const pcOut = new LocalAudioTrack(`pc-out-${peerId}`, 'broadcast-test')
  const captured: Buffer[] = []
  pcOut.setWriteSampleTee((data) => captured.push(Buffer.from(data)))
  mixer.startMixPump(peerId, pcOut)
  expect(graph.nativePumpStats(peerId)).not.toBeNull()
  return {
    drain: (pcm) => tee?.(pcm, 20),
    pcOut,
    captured,
    nonSilent: () => captured.map((f) => f.readInt16LE(0)).filter((v) => v !== 0),
  }
}

describe.skipIf(!nativeAvailable())('ClientAudioMixer ttsBroadcast (native pump)', () => {
  const cleanups: Array<() => void> = []
  afterEach(() => {
    for (const fn of cleanups.splice(0)) fn()
  })

  function setup(): { mixer: ClientAudioMixer; a: Peer; b: Peer } {
    const graph = new AudioMixGraph()
    const mixer = new ClientAudioMixer({ graph, ttsBroadcast: true })
    const a = addPeer(mixer, graph, 'a')
    const b = addPeer(mixer, graph, 'b')
    cleanups.push(() => {
      mixer.unregisterPeer('a')
      mixer.unregisterPeer('b')
      a.pcOut.setWriteSampleTee(null)
      b.pcOut.setWriteSampleTee(null)
    })
    mixer.setTtsSource('a')
    return { mixer, a, b }
  }

  it('both outbound tracks carry the speaker TTS exactly once, in order', async () => {
    const { a, b } = setup()
    const expected = Array.from({ length: 50 }, (_, i) => 1_000 + 10 * i)
    for (const v of expected) a.drain(tagged(v))
    expect(await until(() => a.nonSilent().length >= 50 && b.nonSilent().length >= 50, 5_000)).toBe(
      true,
    )
    await sleep(200)
    expect(a.nonSilent()).toEqual(expected)
    expect(b.nonSilent()).toEqual(expected)
  })

  it('pacing unchanged: ~50 frames/s per listener while broadcasting', async () => {
    const { a, b } = setup()
    for (let i = 0; i < 100; i++) a.drain(tagged(500))
    await sleep(200)
    const a0 = a.captured.length
    const b0 = b.captured.length
    await sleep(1_000)
    for (const n of [a.captured.length - a0, b.captured.length - b0]) {
      expect(n).toBeGreaterThanOrEqual(40)
      expect(n).toBeLessThanOrEqual(60)
    }
  })

  it('N3: the speaker unregistering mid-reply stops every feed within a bound; heard + discarded = reply', async () => {
    const graph = new AudioMixGraph()
    const mixer = new ClientAudioMixer({ graph, ttsBroadcast: true })
    const a = addPeer(mixer, graph, 'a')
    const b = addPeer(mixer, graph, 'b')
    const c = addPeer(mixer, graph, 'c')
    cleanups.push(() => {
      for (const id of ['a', 'b', 'c']) mixer.unregisterPeer(id)
      for (const p of [a, b, c]) p.pcOut.setWriteSampleTee(null)
    })
    mixer.setTtsSource('a')
    const REPLY = 100
    for (let i = 0; i < REPLY; i++) a.drain(tagged(1_000 + i))
    expect(await until(() => b.nonSilent().length >= 10 && c.nonSilent().length >= 10, 5_000)).toBe(
      true,
    )
    mixer.unregisterPeer('a')
    const atLeave = [b.nonSilent().length, c.nonSilent().length]
    await sleep(500)
    const final = [b.nonSilent().length, c.nonSilent().length]
    // At most the frame already inside each pump's write when the queue was emptied.
    for (let i = 0; i < 2; i++) expect(final[i] - atLeave[i]).toBeLessThanOrEqual(1)
    for (const p of [b, c]) {
      const h = p.nonSilent()
      expect(h).toEqual(Array.from({ length: h.length }, (_, i) => 1_000 + i))
    }
    const stats = mixer.ttsBroadcastStats()
    expect(stats.source).toBeNull()
    // Every frame of the reply is heard or discarded, per listener; none lost, none replayed.
    expect(final[0] + final[1] + stats.handoverDiscardedFrames).toBe(2 * REPLY)
  })

  it('a non-speaker TTS reaches nobody', async () => {
    const { mixer, a, b } = setup()
    for (let i = 0; i < 20; i++) b.drain(tagged(7_000))
    await sleep(600)
    expect(a.nonSilent()).toEqual([])
    expect(b.nonSilent()).toEqual([])
    expect(mixer.ttsBroadcastStats().droppedFrames).toBe(20)
  })
})
