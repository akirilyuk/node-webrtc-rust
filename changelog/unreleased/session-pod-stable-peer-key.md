### Added

- **signaling:** `SignalingClient` now emits `disconnected` with the WebSocket close `(code: number, reason: string)`. Listeners that take no arguments keep working.

### Fixed

- **helpers:** `SessionPod` uses one signaling peer key for its lifetime instead of a new key for every prepared session. With `protectPeerIds` on the signaling server, a session that was torn down and prepared again while a client stayed in its room is now accepted, where it was closed with 1008 (`peer id in use`) before.
- **helpers:** `SessionPod` waits before it reconnects an agent signaling socket that the server closed with code 1008: 1 s, doubling to 30 s, reset after a connection stayed open for 10 s. Other close codes still reconnect at once. Teardown cancels a pending reconnect.
