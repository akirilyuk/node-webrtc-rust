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

function constant(value: number): Buffer {
  const frame = Buffer.alloc(PCM_FULL_FRAME_BYTES)
  for (let i = 0; i < frame.length; i += 2) frame.writeInt16LE(value, i)
  return frame
}

function peak(frame: Buffer): number {
  let max = 0
  for (let i = 0; i + 1 < frame.length; i += 2) max = Math.max(max, Math.abs(frame.readInt16LE(i)))
  return max
}

const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms))

/**
 * Voice-mode multi-party mix as the host wires it with `defaultMixGroupId` + `ttsBroadcast`:
 * real native graph, tracks and pumps; mic frames enter through `pushFrame` like the inbound tee.
 */
describe.skipIf(!nativeAvailable())('default mix group (native pump)', () => {
  const cleanups: Array<() => void> = []
  afterEach(() => {
    for (const fn of cleanups.splice(0)) fn()
  })

  function setup(group: string | null) {
    const graph = new AudioMixGraph()
    const mixer = new ClientAudioMixer({ graph, ttsBroadcast: true })
    const peers = ['A', 'B'].map((id) => {
      mixer.registerPeer(id)
      if (group) mixer.moveToGroup(id, group)
      const sidecar = new LocalAudioTrack(`agent-tts-${id}`, 'voice-agent')
      let tee: ((...args: unknown[]) => void) | null = null
      const origSet = sidecar.setWriteSampleTee.bind(sidecar)
      sidecar.setWriteSampleTee = (cb) => {
        tee = cb as typeof tee
        origSet(cb)
      }
      mixer.wireTtsSidecar(id, sidecar)
      const pcOut = new LocalAudioTrack(`pc-out-${id}`, 'group-test')
      const captured: Buffer[] = []
      pcOut.setWriteSampleTee((data) => captured.push(Buffer.from(data)))
      mixer.startMixPump(id, pcOut)
      cleanups.push(() => {
        mixer.unregisterPeer(id)
        pcOut.setWriteSampleTee(null)
      })
      return { id, drain: (pcm: Buffer) => tee?.(pcm, 20), captured }
    })
    mixer.setTtsSource('A')
    return { graph, a: peers[0]!, b: peers[1]! }
  }

  async function speakMic(graph: AudioMixGraph, peerId: string, frames: number, value: number) {
    for (let i = 0; i < frames; i++) {
      graph.pushFrame(peerId, constant(value))
      await sleep(20)
    }
    await sleep(200)
  }

  it("in the group, A's mic reaches B and not A", async () => {
    const { graph, a, b } = setup('session')
    await speakMic(graph, 'A', 25, 8_000)
    expect(b.captured.filter((f) => peak(f) > 1_000).length).toBeGreaterThanOrEqual(10)
    expect(a.captured.filter((f) => peak(f) > 0)).toHaveLength(0)
  })

  // Pinned default: a peer never placed in a group is in the open mix. Changing this is a
  // deliberate break for voice+data embedders; the runner sets defaultMixGroupId explicitly.
  it("no group: A's mic reaches B", async () => {
    const { graph, a, b } = setup(null)
    await speakMic(graph, 'A', 25, 8_000)
    expect(b.captured.filter((f) => peak(f) > 1_000).length).toBeGreaterThanOrEqual(10)
    expect(a.captured.filter((f) => peak(f) > 0)).toHaveLength(0)
  })

  it('agent TTS from the speaker reaches both group members once', async () => {
    const { a, b } = setup('session')
    for (let i = 0; i < 20; i++) a.drain(constant(3_000 + i))
    await sleep(800)
    const tags = (p: { captured: Buffer[] }) =>
      p.captured.map((f) => f.readInt16LE(0)).filter((v) => v !== 0)
    const expected = Array.from({ length: 20 }, (_, i) => 3_000 + i)
    expect(tags(a)).toEqual(expected)
    expect(tags(b)).toEqual(expected)
  })
})
