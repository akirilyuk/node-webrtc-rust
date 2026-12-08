import { describe, expect, test } from 'vitest'

import { TranscribePcmError, transcribePcm } from '../src/voice'

/** One second of 16 kHz mono silence. */
const ONE_SECOND_16K = new Int16Array(16000)

/** One second of a 440 Hz tone at 16 kHz (not silent, so file vendors upload it). */
const TONE_16K = Int16Array.from({ length: 16000 }, (_, i) =>
  Math.round(8000 * Math.sin((2 * Math.PI * 440 * i) / 16000)),
)

describe('transcribePcm', () => {
  test('mock vendor accepts Int16Array and Buffer and reports the clip duration', async () => {
    const fromArray = await transcribePcm({ provider: 'mock' }, ONE_SECOND_16K, 16000)
    expect(fromArray.durationMs).toBe(1000)
    expect(typeof fromArray.text).toBe('string')
    const fromBuffer = await transcribePcm({ provider: 'mock' }, Buffer.alloc(48000 * 2), 48000)
    expect(fromBuffer.durationMs).toBe(1000)
  })

  test('language option is echoed', async () => {
    const out = await transcribePcm({ provider: 'mock' }, ONE_SECOND_16K, 16000, {
      language: 'de',
    })
    expect(out.language).toBe('de')
  })

  test('empty input rejects with invalid_input', async () => {
    const error = await transcribePcm({ provider: 'mock' }, new Int16Array(0), 16000).catch(
      (e: unknown) => e,
    )
    expect(error).toBeInstanceOf(TranscribePcmError)
    expect((error as TranscribePcmError).code).toBe('invalid_input')
  })

  test('over 10 minutes rejects with invalid_input', async () => {
    const tooLong = new Int16Array(8000 * 600 + 8)
    const error = await transcribePcm({ provider: 'mock' }, tooLong, 8000).catch((e: unknown) => e)
    expect((error as TranscribePcmError).code).toBe('invalid_input')
  })

  test('unsupported sample rate rejects with invalid_input', async () => {
    const error = await transcribePcm({ provider: 'mock' }, ONE_SECOND_16K, 96000).catch(
      (e: unknown) => e,
    )
    expect((error as TranscribePcmError).code).toBe('invalid_input')
  })

  test('streaming-only vendor rejects with unsupported_vendor', async () => {
    const error = await transcribePcm(
      { provider: 'deepgram', apiKey: 'k' },
      ONE_SECOND_16K,
      16000,
    ).catch((e: unknown) => e)
    expect(error).toBeInstanceOf(TranscribePcmError)
    expect((error as TranscribePcmError).code).toBe('unsupported_vendor')
  })

  test('bad config (missing sherpa model) rejects with invalid_input', async () => {
    const error = await transcribePcm(
      { provider: 'local-sherpa', modelPath: '/nonexistent/sherpa-model-dir' },
      ONE_SECOND_16K,
      16000,
    ).catch((e: unknown) => e)
    expect((error as TranscribePcmError).code).toBe('invalid_input')
  })

  test('error message never contains the api key', async () => {
    const apiKey = 'sk-test-SECRET-123'
    // Unreachable endpoint: the vendor call fails fast and the message must not echo the key.
    const error = await transcribePcm(
      { provider: 'openai', apiKey, endpoint: 'http://127.0.0.1:1' },
      TONE_16K,
      16000,
      { timeoutMs: 5000 },
    ).catch((e: unknown) => e)
    expect(error).toBeInstanceOf(TranscribePcmError)
    expect((error as TranscribePcmError).message).not.toContain(apiKey)
  })
})
