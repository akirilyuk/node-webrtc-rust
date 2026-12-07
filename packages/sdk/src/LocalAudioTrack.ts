import { JsLocalAudioTrack as NativeLocalAudioTrack } from '@node-webrtc-rust/bindings'

import { debugFn } from './debug'
import { MediaStreamTrack } from './MediaStreamTrack'

/** Result of {@link LocalAudioTrack.sendDtmf}. */
export type SendDtmfResult = 'sent' | 'invalid_digits' | 'unsupported'

/** Timing options for {@link LocalAudioTrack.sendDtmf}. */
export interface SendDtmfOptions {
  /** Tone length in ms (default 100). */
  durationMs?: number
  /** Silence between digits in ms (default 70). */
  gapMs?: number
}

/**
 * Local audio track backed by the native PCM → RTP pipeline.
 *
 * Add to a peer connection with {@link RTCPeerConnection.addTrack}, then call
 * {@link writeSample} with **interleaved stereo PCM** after the connection is
 * established. The native layer encodes PCM to whatever audio codec was
 * negotiated during SDP (Opus for WebRTC peers).
 *
 * ## Streaming lifecycle (read this before integrating audio)
 *
 * Negotiation alone does **not** produce a remote track. Every sender must follow
 * this two-phase pattern after `connectionState === 'connected'`:
 *
 * 1. **Prime** — one `writeSample` with a **960-byte** buffer and **`durationMs: 5`**
 *    (5 ms of PCM). This delivers the first RTP packet and kicks the receiver's `ontrack`.
 * 2. **Stream** — repeated `writeSample` with **3840-byte** frames (20 ms of
 *    48 kHz stereo PCM). Await each call before sending the next.
 *
 * `durationMs` sets the RTP timestamp advance — it must match the PCM byte length
 * (960 B → 5 ms, 3840 B → 20 ms). A mismatched duration causes one blip then silence.
 *
 * @see {@link PCM_KICK_FRAME_BYTES} in `examples/shared/pcm-streaming.ts`
 */
export class LocalAudioTrack extends MediaStreamTrack {
  readonly native: NativeLocalAudioTrack

  /**
   * @param id - Track id exposed to the remote peer.
   * @param streamId - Stream id grouped in {@link RTCPeerConnection.ontrack} events.
   */
  constructor(id: string, streamId: string) {
    debugFn('sdk::LocalAudioTrack', 'constructor', `id=${id}, streamId=${streamId}`)
    const native = new NativeLocalAudioTrack(id, streamId)
    super(native)
    this.native = native
  }

  /**
   * Writes interleaved stereo PCM. Encoded to the negotiated RTP codec before send.
   *
   * @param data - Interleaved stereo 16-bit PCM (3840 bytes for 20 ms at 48 kHz).
   * @param durationMs - Sample duration in milliseconds; defaults to 20.
   */
  async writeSample(data: Buffer | Uint8Array, durationMs = 20): Promise<void> {
    debugFn(
      'sdk::LocalAudioTrack',
      'writeSample',
      `bytes=${data.byteLength}, durationMs=${durationMs}`,
    )
    const buffer = Buffer.isBuffer(data) ? data : Buffer.from(data)
    await this.native.writeSample(buffer, durationMs)
  }

  /**
   * Sends DTMF digits as RFC 4733 telephone-events on this track's own RTP stream.
   *
   * `digits` use `0-9*#A-D`; `,` pauses 500 ms; at most 32 characters. Audio written with
   * {@link writeSample} while digits are going out is dropped. Resolves to:
   * - `sent`: every digit went out;
   * - `invalid_digits`: empty, too long, or a character outside the set (nothing sent);
   * - `unsupported`: no `telephone-event/8000` negotiated, or the negotiated audio codec is
   *   not G.711 (PCMU/PCMA), so nothing was sent.
   *
   * @param options.durationMs - Tone length (default 100, clamped to 40..5000, whole 20 ms).
   * @param options.gapMs - Silence between digits (default 70, clamped to 0..5000).
   */
  async sendDtmf(digits: string, options: SendDtmfOptions = {}): Promise<SendDtmfResult> {
    debugFn('sdk::LocalAudioTrack', 'sendDtmf', `digits=${digits.length}`)
    const result = await this.native.sendDtmf(digits, options.durationMs, options.gapMs)
    return result as SendDtmfResult
  }

  /**
   * Optional listener for VoiceAgent TTS PCM drain (bypasses JS `writeSample` patches).
   * Callback is `(data, durationMs)` — not Node-style `(err, data, …)`.
   * Pass `null` to clear.
   */
  setWriteSampleTee(callback: ((data: Buffer, durationMs: number) => void) | null): void {
    this.native.setWriteSampleTee(callback ?? undefined)
  }
}
