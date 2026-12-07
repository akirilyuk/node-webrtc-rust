### Added

- **sdk:** `encodeOggOpus(pcm, sampleRate, opts?)` in `@node-webrtc-rust/sdk/voice` encodes
  s16le PCM (`Int16Array` or `Buffer`) at 8, 12, 16, 24 or 48 kHz to a complete Ogg/Opus file,
  for example a voice note. Defaults: mono, 24 kbps, 20 ms frames; `channels: 2` takes
  interleaved stereo. It is asynchronous: the encode runs off the event loop and the call
  returns `Promise<Buffer>`. At most 10 minutes of audio. It rejects with `EncodeOggOpusError`,
  whose `code` is `empty_pcm`, `invalid_pcm_length`, `unsupported_sample_rate`,
  `unsupported_channels`, `unsupported_frame_ms`, `invalid_bitrate`, `too_long` or
  `encode_failed`.
- **sdk:** `decodeOggOpus(ogg, opts?)` in `@node-webrtc-rust/sdk/voice` decodes a mono or stereo
  Ogg/Opus file to mono PCM at 16 kHz (default), 24 kHz or 48 kHz and resolves to
  `{ pcm: Int16Array, sampleRate, channels: 1, durationMs }`. Stereo is downmixed. It is
  asynchronous and runs off the event loop. Input is at most 16 MiB and 10 minutes of audio.
  It rejects with `DecodeOggOpusError`, whose `code` is `input_too_large`, `not_ogg`,
  `missing_opus_head`, `unsupported_channels`, `unsupported_sample_rate`, `too_long` or
  `decode_failed`.
