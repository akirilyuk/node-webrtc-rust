import { describe, expect, test } from 'vitest'

import { DecodeOggOpusError, decodeOggOpus, encodeOggOpus } from '../src/voice'

function sineMono(sampleRate: number, seconds: number): Int16Array {
  const out = new Int16Array(Math.round(sampleRate * seconds))
  for (let i = 0; i < out.length; i++) {
    out[i] = Math.round(8000 * Math.sin((2 * Math.PI * 440 * i) / sampleRate))
  }
  return out
}

function errorOf(fn: () => unknown): DecodeOggOpusError {
  try {
    fn()
  } catch (error) {
    expect(error).toBeInstanceOf(DecodeOggOpusError)
    return error as DecodeOggOpusError
  }
  throw new Error('expected decodeOggOpus to throw')
}

describe('decodeOggOpus', () => {
  test('encode → decode keeps the duration within 20 ms and is mono (default 16 kHz)', () => {
    const ogg = encodeOggOpus(sineMono(24000, 1), 24000)
    const out = decodeOggOpus(ogg)
    expect(out.sampleRate).toBe(16000)
    expect(out.channels).toBe(1)
    expect(Math.abs(out.durationMs - 1000)).toBeLessThanOrEqual(20)
    expect(out.pcm).toBeInstanceOf(Int16Array)
    expect(Math.floor((out.pcm.length * 1000) / 16000)).toBe(out.durationMs)
  })

  test('decodes to 48 kHz when asked', () => {
    const out = decodeOggOpus(encodeOggOpus(sineMono(16000, 0.5), 16000), { sampleRate: 48000 })
    expect(out.sampleRate).toBe(48000)
    expect(Math.abs(out.durationMs - 500)).toBeLessThanOrEqual(20)
  })

  test('a stereo stream is downmixed to mono', () => {
    const mono = sineMono(48000, 0.5)
    const stereo = new Int16Array(mono.length * 2)
    mono.forEach((s, i) => {
      stereo[2 * i] = s
      stereo[2 * i + 1] = s
    })
    const ogg = encodeOggOpus(stereo, 48000, { channels: 2, bitrateBps: 64000 })
    const out = decodeOggOpus(ogg, { sampleRate: 24000 })
    expect(out.channels).toBe(1)
    expect(Math.abs(out.durationMs - 500)).toBeLessThanOrEqual(20)
    expect(Math.floor((out.pcm.length * 1000) / 24000)).toBe(out.durationMs)
  })

  test('garbage and invalid options are typed errors', () => {
    expect(errorOf(() => decodeOggOpus(Buffer.from('definitely not ogg'))).code).toBe('not_ogg')
    expect(errorOf(() => decodeOggOpus(Buffer.alloc(0))).code).toBe('not_ogg')
    expect(errorOf(() => decodeOggOpus(Buffer.alloc(16 * 1024 * 1024 + 1))).code).toBe(
      'input_too_large',
    )
    const ogg = encodeOggOpus(sineMono(16000, 0.1), 16000)
    expect(errorOf(() => decodeOggOpus(ogg, { sampleRate: 44100 as 16000 })).code).toBe(
      'unsupported_sample_rate',
    )
    expect(errorOf(() => decodeOggOpus(ogg, { channels: 2 as 1 })).code).toBe(
      'unsupported_channels',
    )
  })
})
