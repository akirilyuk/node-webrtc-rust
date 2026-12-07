import { encodeOggOpus as nativeEncodeOggOpus } from '@node-webrtc-rust/bindings'

/** Failure classes of {@link encodeOggOpus}. */
export type EncodeOggOpusErrorCode =
  | 'empty_pcm'
  | 'invalid_pcm_length'
  | 'unsupported_sample_rate'
  | 'unsupported_channels'
  | 'unsupported_frame_ms'
  | 'invalid_bitrate'
  | 'too_long'
  | 'encode_failed'

/** Rejection of {@link encodeOggOpus}. */
export class EncodeOggOpusError extends Error {
  readonly code: EncodeOggOpusErrorCode

  constructor(code: EncodeOggOpusErrorCode, message: string) {
    super(message)
    this.name = 'EncodeOggOpusError'
    this.code = code
  }
}

/** Options of {@link encodeOggOpus}. */
export interface EncodeOggOpusOptions {
  /** 1 (mono, default) or 2 (interleaved stereo). */
  channels?: 1 | 2
  /** Opus target bitrate, 6000 to 510000. Default 24000. */
  bitrateBps?: number
  /** Opus frame duration. Only 20 is supported. */
  frameMs?: 20
}

const CODES: readonly EncodeOggOpusErrorCode[] = [
  'empty_pcm',
  'invalid_pcm_length',
  'unsupported_sample_rate',
  'unsupported_channels',
  'unsupported_frame_ms',
  'invalid_bitrate',
  'too_long',
  'encode_failed',
]

/** @internal Splits the native `<code>: <message>` error into a typed error. */
export function toEncodeOggOpusError(error: unknown): EncodeOggOpusError {
  const text = error instanceof Error ? error.message : String(error)
  const sep = text.indexOf(': ')
  const head = sep > 0 ? text.slice(0, sep) : ''
  const code = CODES.find((c) => c === head)
  return code
    ? new EncodeOggOpusError(code, text.slice(sep + 2))
    : new EncodeOggOpusError('encode_failed', text)
}

function pcmBytes(pcm: Int16Array | Buffer): Buffer {
  if (Buffer.isBuffer(pcm)) return pcm
  return Buffer.from(pcm.buffer, pcm.byteOffset, pcm.byteLength)
}

/**
 * Encodes interleaved s16le PCM to a complete Ogg/Opus file, for example a mono voice-note
 * style message from {@link synthesizeTts} output.
 *
 * `sampleRate` is 8000, 12000, 16000, 24000 or 48000 (encoded natively, no resampling). The
 * OpusHead carries the channel count and the input rate. At most 10 minutes of audio.
 * Runs off the event loop. Rejects with {@link EncodeOggOpusError}.
 */
export async function encodeOggOpus(
  pcm: Int16Array | Buffer,
  sampleRate: number,
  opts: EncodeOggOpusOptions = {},
): Promise<Buffer> {
  try {
    return await nativeEncodeOggOpus(
      pcmBytes(pcm),
      sampleRate,
      opts.channels,
      opts.bitrateBps,
      opts.frameMs,
    )
  } catch (error) {
    throw toEncodeOggOpusError(error)
  }
}
