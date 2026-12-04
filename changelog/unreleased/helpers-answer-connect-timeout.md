### Added

- **helpers:** `VoiceAgentSessionHost` and `SessionPod` options `answerTimeoutMs` (offer sent → answer applied, default `DEFAULT_ANSWER_TIMEOUT_MS` = 30000) and `connectTimeoutMs` (answer applied → connectionState `connected`, default `DEFAULT_CONNECT_TIMEOUT_MS` = 30000; a replacement offered after transport loss adds `transportDisconnectGraceMs`). `0` disables either bound. `PeerDisconnectReason` gains `'answer-timeout'` and `'connect-timeout'`, and `VoiceSessionHandler.onPeerSignalingLost` now receives the reason as an optional second argument.

### Security

- **helpers:** a client that stays on signaling without answering the host's offer, or answers and never connects, no longer holds its session, voice agent and session-budget slot for as long as it keeps its signaling socket open. The host's transport timers started only once ICE moved, and `SessionPod`'s never-connected grace only once the peer count was zero, so any client with signaling access could exhaust a host's capacity. The host now closes such a peer when `answerTimeoutMs` or `connectTimeoutMs` expires (one metadata-only log line naming the phase), and a `SessionPod` then tears the session down through its existing never-connected path.
