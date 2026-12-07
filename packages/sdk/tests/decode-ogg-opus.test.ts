import { describe, expect, test } from 'vitest'

import { DecodeOggOpusError, decodeOggOpus, encodeOggOpus } from '../src/voice'

function sineMono(sampleRate: number, seconds: number): Int16Array {
  const out = new Int16Array(Math.round(sampleRate * seconds))
  for (let i = 0; i < out.length; i++) {
    out[i] = Math.round(8000 * Math.sin((2 * Math.PI * 440 * i) / sampleRate))
  }
  return out
}

async function errorOf(promise: Promise<unknown>): Promise<DecodeOggOpusError> {
  const error = await promise.then(
    () => {
      throw new Error('expected a rejection')
    },
    (e: unknown) => e,
  )
  expect(error).toBeInstanceOf(DecodeOggOpusError)
  return error as DecodeOggOpusError
}

describe('decodeOggOpus', () => {
  test('encode → decode keeps the exact sample count and is mono (default 16 kHz)', async () => {
    const ogg = await encodeOggOpus(sineMono(24000, 1), 24000)
    const out = await decodeOggOpus(ogg)
    expect(out.sampleRate).toBe(16000)
    expect(out.channels).toBe(1)
    expect(out.durationMs).toBe(1000)
    expect(out.pcm).toBeInstanceOf(Int16Array)
    expect(out.pcm.length).toBe(16000)
  })

  test('decodes to 48 kHz when asked', async () => {
    const out = await decodeOggOpus(await encodeOggOpus(sineMono(16000, 0.5), 16000), {
      sampleRate: 48000,
    })
    expect(out.sampleRate).toBe(48000)
    expect(out.durationMs).toBe(500)
    expect(out.pcm.length).toBe(24000)
  })

  test('a stereo stream is downmixed to mono', async () => {
    const mono = sineMono(48000, 0.5)
    const stereo = new Int16Array(mono.length * 2)
    mono.forEach((s, i) => {
      stereo[2 * i] = s
      stereo[2 * i + 1] = s
    })
    const ogg = await encodeOggOpus(stereo, 48000, { channels: 2, bitrateBps: 64000 })
    const out = await decodeOggOpus(ogg, { sampleRate: 24000 })
    expect(out.channels).toBe(1)
    expect(out.durationMs).toBe(500)
    expect(out.pcm.length).toBe(12000)
  })

  test('garbage and invalid options are typed errors', async () => {
    expect((await errorOf(decodeOggOpus(Buffer.from('definitely not ogg')))).code).toBe('not_ogg')
    expect((await errorOf(decodeOggOpus(Buffer.alloc(0)))).code).toBe('not_ogg')
    expect((await errorOf(decodeOggOpus(Buffer.alloc(16 * 1024 * 1024 + 1)))).code).toBe(
      'input_too_large',
    )
    const ogg = await encodeOggOpus(sineMono(16000, 0.1), 16000)
    expect((await errorOf(decodeOggOpus(ogg, { sampleRate: 44100 as 16000 }))).code).toBe(
      'unsupported_sample_rate',
    )
    expect((await errorOf(decodeOggOpus(ogg, { channels: 2 as 1 }))).code).toBe(
      'unsupported_channels',
    )
  })
})
