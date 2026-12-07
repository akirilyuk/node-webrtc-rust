import { execFileSync } from 'node:child_process'
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

import { describe, expect, test } from 'vitest'

import { EncodeOggOpusError, encodeOggOpus } from '../src/voice'

function sineMono(sampleRate: number, seconds: number): Int16Array {
  const out = new Int16Array(Math.round(sampleRate * seconds))
  for (let i = 0; i < out.length; i++) {
    out[i] = Math.round(8000 * Math.sin((2 * Math.PI * 440 * i) / sampleRate))
  }
  return out
}

/** Reads the first Ogg page's packet (OpusHead); single-segment header page. */
function opusHead(ogg: Buffer): { channels: number; preskip: number; inputRate: number } {
  expect(ogg.subarray(0, 4).toString('latin1')).toBe('OggS')
  const segments = ogg[26]
  const body = 27 + segments
  expect(ogg.subarray(body, body + 8).toString('latin1')).toBe('OpusHead')
  return {
    channels: ogg[body + 9],
    preskip: ogg.readUInt16LE(body + 10),
    inputRate: ogg.readUInt32LE(body + 12),
  }
}

/** Walks every Ogg page; returns the last page's header type and granule position. */
function lastPage(ogg: Buffer): { headerType: number; granule: bigint } {
  let off = 0
  let headerType = 0
  let granule = 0n
  while (off < ogg.length) {
    expect(ogg.subarray(off, off + 4).toString('latin1')).toBe('OggS')
    headerType = ogg[off + 5]
    granule = ogg.readBigUInt64LE(off + 6)
    const segments = ogg[off + 26]
    let size = 0
    for (let i = 0; i < segments; i++) size += ogg[off + 27 + i]
    off += 27 + segments + size
  }
  return { headerType, granule }
}

async function errorOf(promise: Promise<unknown>): Promise<EncodeOggOpusError> {
  const error = await promise.then(
    () => {
      throw new Error('expected a rejection')
    },
    (e: unknown) => e,
  )
  expect(error).toBeInstanceOf(EncodeOggOpusError)
  return error as EncodeOggOpusError
}

function hasFfprobe(): boolean {
  try {
    execFileSync('ffprobe', ['-version'], { stdio: 'ignore' })
    return true
  } catch {
    return false
  }
}

describe('encodeOggOpus', () => {
  test('1 s of 24 kHz mono Int16Array → mono Ogg/Opus with exact duration', async () => {
    const ogg = await encodeOggOpus(sineMono(24000, 1), 24000)
    const head = opusHead(ogg)
    expect(head.channels).toBe(1)
    expect(head.inputRate).toBe(24000)
    const last = lastPage(ogg)
    expect(last.headerType & 0x04).toBe(0x04) // end of stream
    expect(Number(last.granule) - head.preskip).toBe(48000)
    // 24 kbps for 1 s is 3000 bytes of audio, plus container overhead.
    expect(ogg.length).toBeGreaterThan(1500)
    expect(ogg.length).toBeLessThan(5000)
  })

  test('Buffer input and stereo option give a two-channel head', async () => {
    const mono = sineMono(48000, 0.1)
    const stereo = new Int16Array(mono.length * 2)
    mono.forEach((s, i) => {
      stereo[2 * i] = s
      stereo[2 * i + 1] = s
    })
    const pcm = Buffer.from(stereo.buffer)
    const head = opusHead(await encodeOggOpus(pcm, 48000, { channels: 2, bitrateBps: 64000 }))
    expect(head.channels).toBe(2)
    expect(head.inputRate).toBe(48000)
  })

  test('input validation errors are typed', async () => {
    expect((await errorOf(encodeOggOpus(Buffer.alloc(0), 24000))).code).toBe('empty_pcm')
    expect((await errorOf(encodeOggOpus(Buffer.alloc(3), 24000))).code).toBe('invalid_pcm_length')
    expect((await errorOf(encodeOggOpus(Buffer.alloc(4), 44100))).code).toBe(
      'unsupported_sample_rate',
    )
    expect((await errorOf(encodeOggOpus(Buffer.alloc(4), 24000, { bitrateBps: 1000 }))).code).toBe(
      'invalid_bitrate',
    )
    expect((await errorOf(encodeOggOpus(Buffer.alloc(4), 24000, { channels: 3 as 1 }))).code).toBe(
      'unsupported_channels',
    )
    expect((await errorOf(encodeOggOpus(Buffer.alloc(4), 24000, { frameMs: 40 as 20 }))).code).toBe(
      'unsupported_frame_ms',
    )
  })

  test('more than 10 minutes is rejected with too_long', async () => {
    const pcm = Buffer.alloc((8000 * 600 + 1) * 2)
    expect((await errorOf(encodeOggOpus(pcm, 8000))).code).toBe('too_long')
  })

  test.skipIf(!hasFfprobe())('ffprobe reads a mono opus stream', async () => {
    const dir = mkdtempSync(join(tmpdir(), 'nwr-ogg-opus-'))
    try {
      const file = join(dir, 'voice.ogg')
      writeFileSync(file, await encodeOggOpus(sineMono(24000, 1), 24000))
      const out = execFileSync(
        'ffprobe',
        ['-v', 'error', '-show_entries', 'stream=codec_name,channels', '-of', 'default=nw=1', file],
        { encoding: 'utf8' },
      )
      expect(out).toContain('codec_name=opus')
      expect(out).toContain('channels=1')
    } finally {
      rmSync(dir, { recursive: true, force: true })
    }
  })
})
