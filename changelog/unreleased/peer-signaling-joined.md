### Added

- **helpers:** `isPeerSignalingJoined(peerId)` on the host and `isPeerSignalingJoined(roomId, peerId)` on `SessionPod` tell whether a peer's signaling is still joined. `isPeerTransportUp` can stay true for some seconds after a page was reloaded; combine the two.
