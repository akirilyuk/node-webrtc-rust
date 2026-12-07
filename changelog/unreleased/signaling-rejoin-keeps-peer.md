### Added

- **signaling:** Optional `resume` flag on the `join` frame (`SignalingClientOptions.resume`). Only `true` is kept; any other value is treated as absent, never rejected. The server now announces each joining peer with its validated `participantKind` and, when the join carried it, `resume: true` on `peer-joined`. `SignalingClient` passes both to `peer-joined` listeners as a second argument (`PeerJoinedInfo`). Older clients and servers ignore the extra fields.
- **signaling:** `SignalingClientOptions.participantKind` sends the join's `participantKind`.

### Changed

- **helpers:** `VoiceAgentSessionHost` resumes a phone peer after a signaling-only drop. When a peer re-joins with the same `peerId`, `participantKind: "phone"` and `resume: true` while its peer connection is still `connected` (ICE connected, completed or disconnected), the host re-attaches signaling to the existing session. It keeps the same peer connection, VoiceAgent, mix membership and tracks, sends no new offer, and does not call `onPeerDisconnected` / `onPeerConnected`. Any other re-join (no `resume`, a browser client, a transport that is down, failed or closed, a client hangup, or a peer already closing) replaces the peer with a fresh offer, as before. Browser clients that reconnect with a new peer connection keep working unchanged.
- **helpers:** `VoiceAgentSessionHost` never re-offers a `phone` peer after a transport loss (a SIP leg cannot take a re-offer); `transportDisconnectGraceMs` bounds its recovery and closes it if ICE does not return. Browser peers are re-offered as before.
