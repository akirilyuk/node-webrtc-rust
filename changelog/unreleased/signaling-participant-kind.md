### Added

- **signaling:** `SignalingServer` reads the optional `participantKind` (`"browser"` or `"phone"`) of a `join` frame, emits a `join` event (`{ room, peerId, participantKind }`) and exposes `getParticipantKind(room, peerId)`. Missing or unknown values are treated as `"browser"`; the join is never rejected for it. The value is only trustworthy behind a gateway that overwrites it from verified credentials (the VoiceThere signaling-gateway does).
