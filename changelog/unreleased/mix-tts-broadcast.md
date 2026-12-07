### Added

- **helpers:** `ttsBroadcast` option on `ClientAudioMixer` and `VoiceAgentSessionHost`, with `setTtsSource(peerId | null)`. The agent TTS of the chosen speaker peer is mixed into every peer's outbound pump (each listener reads its own queue; the pump stays the only writer of its track, pacing unchanged); TTS from any other peer is dropped and counted (`ClientAudioMixer.ttsBroadcastStats()`). Discarding the speaker's TTS (barge-in, `flushTts`) empties every listener's queue. Until a source is set, no agent TTS is heard; the source clears when that peer unregisters.
