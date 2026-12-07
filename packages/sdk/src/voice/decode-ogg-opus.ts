import { decodeOggOpus as nativeDecodeOggOpus } from '@node-webrtc-rust/bindings'

/** Failure classes of {@link decodeOggOpus}. */
export type DecodeOggOpusErrorCode =
  | 'input_too_large'
  | 'not_ogg'
  | 'missing_opus_head'
  | 'unsupported_channels'
  | 'unsupported_sample_rate'
  | 'too_long'
  | 'decode_failed'

/** Rejection of {@link decodeOggOpus}. */
export class DecodeOggOpusError extends Error {
  readonly code: DecodeOggOpusErrorCode

  constructor(code: DecodeOggOpusErrorCode, message: string) {
    super(message)
    this.name = 'DecodeOggOpusError'
    this.code = code
  }
}

/** Options of {@link decodeOggOpus}. */
export interface DecodeOggOpusOptions {
  /** Output rate. Default 16000. */
  sampleRate?: 16000 | 24000 | 48000
  /** Output channels. Only 1 (stereo input is downmixed). */
  channels?: 1
}

/** Result of {@link decodeOggOpus}: mono s16 PCM. */
export interface OggOpusDecoded {
  pcm: Int16Array
  sampleRate: number
  channels: 1
  durationMs: number
}

const CODES: readonly DecodeOggOpusErrorCode[] = [
  'input_too_large',
  'not_ogg',
  'missing_opus_head',
  'unsupported_channels',
  'unsupported_sample_rate',
  'too_long',
  'decode_failed',
]

/** @internal Splits the native `<code>: <message>` error into a typed error. */
export function toDecodeOggOpusError(error: unknown): DecodeOggOpusError {
  const text = error instanceof Error ? error.message : String(error)
  const sep = text.indexOf(': ')
  const head = sep > 0 ? text.slice(0, sep) : ''
  const code = CODES.find((c) => c === head)
  return code
    ? new DecodeOggOpusError(code, text.slice(sep + 2))
    : new DecodeOggOpusError('decode_failed', text)
}

function toInt16(bytes: Buffer): Int16Array {
  if (bytes.byteOffset % 2 === 0) {
    return new Int16Array(bytes.buffer, bytes.byteOffset, bytes.byteLength / 2)
  }
  const copy = new Int16Array(bytes.byteLength / 2)
  for (let i = 0; i < copy.length; i++) copy[i] = bytes.readInt16LE(i * 2)
  return copy
}

/**
 * Decodes an Ogg/Opus file (for example a received voice-note style message) to mono PCM.
 *
 * Stereo streams are downmixed to mono. The input is at most 16 MiB and 10 minutes of audio.
 * Runs off the event loop. Rejects with {@link DecodeOggOpusError}.
 */
export async function decodeOggOpus(
  ogg: Buffer,
  opts: DecodeOggOpusOptions = {},
): Promise<OggOpusDecoded> {
  try {
    const out = await nativeDecodeOggOpus(ogg, opts.sampleRate, opts.channels)
    return {
      pcm: toInt16(out.pcm),
      sampleRate: out.sampleRate,
      channels: 1,
      durationMs: out.durationMs,
    }
  } catch (error) {
    throw toDecodeOggOpusError(error)
  }
}
