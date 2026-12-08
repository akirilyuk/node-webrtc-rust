### Added

- **sdk:** `VoiceAgent.setSharedReplyActive(active)`. A multi-party listener's agent treats another agent's reply as its own playback for barge-in: the VAD barge, the STT-partial token rule, the playback guard (from the moment the flag is set) and speaker-gate held barges all apply unchanged. The barge clears the flag, so a shared reply is interrupted once.
- **helpers:** shared barge-in for `ttsBroadcast`. The host sets every listener's shared-reply flag while the speaker's agent speaks (cleared on `agent_speaking_end`, hand-over and speaker leave). A listener's `barge_in` empties every listener's queue and flushes the speaker's agent; the listener's `barge_in` is the only interrupt event (a `barge_in` the speaker's agent emits for that flush is not forwarded).
