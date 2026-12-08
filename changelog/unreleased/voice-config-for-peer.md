### Added

- **helpers:** `VoiceAgentSessionHost` and `SessionPod` take a `voiceConfigForPeer({ sessionId, peerId })` option. It is called synchronously right before each peer's agent is constructed (including a same-peer reconnect) and returns a `VoiceAgentConfig` for that peer, or `undefined` for the project `voiceConfig`. A throw logs a metadata-only warning, uses the project config and still connects the peer. This lets each caller get its own STT/TTS language before its STT stream opens.
