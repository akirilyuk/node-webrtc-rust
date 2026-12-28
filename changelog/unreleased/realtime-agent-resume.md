### Added

- **sdk:** `RealtimeVoiceAgent.detachMedia()` and `resume({ outboundTrack, inboundTrack, ... })` move a running speech-to-speech session to a new peer connection. The provider session and the conversation are kept, and agent audio that was not played yet plays after the resume. `isRunning()` tells whether the session is still open.
- **helpers:** A speech-to-speech peer that loses its connection and comes back within the rejoin window continues its conversation. `SessionPod` and `VoiceAgentSessionHost` keep the running agent for `realtimeParkMs` (the pod uses `rejoinGraceMs`) and move it to the new connection; `realtimeHandler.onRealtimeResumed` fires. A new join needs a verified peer key for this (`SignalingServer({ protectPeerIds: true })` and a client that repeats its `peerKey`). Any other join gets a new session, as before.
- **helpers:** `isPeerTransportUp(peerId)` on the host and `isPeerTransportUp(roomId, peerId)` on `SessionPod` tell whether a peer's connection is up.
- **signaling:** `peer-joined` carries `peerKeyVerified: true` when a server with `protectPeerIds` matched the join's `peerKey` with the key it had already recorded for that peer id in the room.
