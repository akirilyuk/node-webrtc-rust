import { transcribePcm as nativeTranscribePcm } from '@node-webrtc-rust/bindings'

import { toJsSttConfig } from './VoiceAgent.js'
import type { SttConfig } from './types.js'

/** Failure classes of {@link transcribePcm}. */
export type TranscribePcmErrorCode =
  | 'invalid_input'
  | 'vendor_rate_limited'
  | 'vendor_key_invalid'
  | 'vendor_timeout'
  | 'vendor_error'
  | 'unsupported_vendor'

/** Rejection of {@link transcribePcm}. `message` never contains the api key. */
export class TranscribePcmError extends Error {
  readonly code: TranscribePcmErrorCode

  constructor(code: TranscribePcmErrorCode, message: string) {
    super(message)
    this.name = 'TranscribePcmError'
    this.code = code
  }
}

/** Options of {@link transcribePcm}. */
export interface TranscribePcmOptions {
  /** Bound on the whole call in ms (default 60000). */
  timeoutMs?: number
  /** Overrides `config.language` for this call. */
  language?: string
}

/** Result of {@link transcribePcm}. */
export interface PcmTranscription {
  /** Final segments joined with single spaces; empty when nothing was recognized. */
  text: string
  /** The language the recognizer was configured with, when one was set. */
  language?: string
  /** Duration of the input clip in ms. */
  durationMs: number
}

const CODES: readonly TranscribePcmErrorCode[] = [
  'invalid_input',
  'vendor_rate_limited',
  'vendor_key_invalid',
  'vendor_timeout',
  'vendor_error',
  'unsupported_vendor',
]

/** @internal Splits the native `<code>: <message>` rejection into a typed error. */
export function toTranscribePcmError(error: unknown): TranscribePcmError {
  const text = error instanceof Error ? error.message : String(error)
  const sep = text.indexOf(': ')
  const head = sep > 0 ? text.slice(0, sep) : ''
  const code = CODES.find((c) => c === head)
  return code
    ? new TranscribePcmError(code, text.slice(sep + 2))
    : new TranscribePcmError('vendor_error', text)
}

/**
 * Transcribes a whole mono 16-bit PCM clip once (for example a decoded voice note). Runs the same
 * vendor code and STT settings as {@link VoiceAgent}; pass the vendor key as `config.apiKey`.
 *
 * `pcm` is mono s16le at `sampleRate` (8000 to 48000 Hz), at most 10 minutes. The clip is
 * resampled to 16 kHz, sent without real-time pacing and finalized so every sample is decoded.
 * Multiple final segments are joined with spaces.
 *
 * Supported vendors: `local-sherpa`, `openai` (file transcription models), `groq`, `azure` (clips
 * up to 60 s). Vendors only reachable through a realtime streaming socket (`deepgram`,
 * `elevenlabs`, `fishaudio`, `mistral`, `inworld`, `soniox`, `speechify`, `google`, `assemblyai`, `aws`, and OpenAI realtime models)
 * reject with `unsupported_vendor`. Rejects with {@link TranscribePcmError}.
 */
export async function transcribePcm(
  config: SttConfig,
  pcm: Int16Array | Buffer,
  sampleRate: number,
  options?: TranscribePcmOptions,
): Promise<PcmTranscription> {
  const bytes = Buffer.isBuffer(pcm) ? pcm : Buffer.from(pcm.buffer, pcm.byteOffset, pcm.byteLength)
  try {
    const out = await nativeTranscribePcm(toJsSttConfig(config), bytes, sampleRate, {
      timeoutMs: options?.timeoutMs,
      language: options?.language,
    })
    return {
      text: out.text,
      ...(out.language != null ? { language: out.language } : {}),
      durationMs: out.durationMs,
    }
  } catch (error) {
    throw toTranscribePcmError(error)
  }
}
