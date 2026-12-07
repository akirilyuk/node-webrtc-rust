### Added

- **core, sdk:** RFC 4733 DTMF. `telephone-event/8000` is now negotiated, and digits received on a remote audio track are reported once per tone (`RemoteAudioTrack.onDtmf`, Rust `RemoteTrack::subscribe_dtmf`). `LocalAudioTrack.sendDtmf(digits, { durationMs, gapMs })` sends `0-9*#A-D` (`,` pauses 500 ms, at most 32) on the audio track's own RTP stream and resolves to `sent`, `invalid_digits` or `unsupported` (no telephone-event negotiated, or the audio codec is not G.711).

### Changed

- **core:** The outbound audio track packetizes itself, so audio and telephone-event packets share one SSRC and sequence space. Opus packets are unchanged on the wire. The inbound stage seeds its decoder from the first negotiated media codec instead of always Opus.
