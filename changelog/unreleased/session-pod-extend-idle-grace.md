### Added

- **helpers:** `SessionPod.extendIdleGrace(sessionId, graceMs)` keeps the empty slot of one session open longer than `rejoinGraceMs` after its last client left. A server can call it from `onPeerDisconnected` when it knows that somebody will still join, for example a reloaded page that was turned away while its old connection was up. It applies to that one loss only; without a call nothing changes.
