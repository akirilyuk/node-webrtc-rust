### Added

- **signaling:** `SignalingServerOptions.verifyUpgrade` lets a server refuse WebSocket upgrades from callers it does not trust. It runs before the handshake in both server modes; `false` or a throw answers HTTP 403.
- **signaling:** `SignalingServerOptions.requireJoinedSender` (default `false`) forwards `offer`, `answer` and `ice-candidate` only from a socket that is currently joined to that room, and sets their `peerId` to the joined id.
- **signaling:** `SignalingClientOptions.headers` sends extra HTTP headers on the upgrade request (Node only).
- **helpers:** `SessionPodOptions.signalingHeaders` sends extra headers on every session's signaling upgrade, including reconnects.
