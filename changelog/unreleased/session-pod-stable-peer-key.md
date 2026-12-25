### Fixed

- **helpers:** `SessionPod` uses one signaling peer key for its lifetime instead of a new key for every prepared session. With `protectPeerIds` on the signaling server, a session that was torn down and prepared again while a client stayed in its room is now accepted, where it was closed with 1008 (`peer id in use`) before.
