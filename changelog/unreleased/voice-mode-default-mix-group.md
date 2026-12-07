### Added

- **helpers:** `defaultMixGroupId` option on `VoiceAgentSessionHost`: every voice peer joins that mix group when it registers, so the peers of one session hear each other (never themselves) plus the agent. `createMixGroup`, `addClientToMix` and `removeClientFromMix` now work in `voice` mode as well as `voice+data` (data-only throws `MIX_GROUPS_REQUIRE_VOICE`); the other mix APIs still require `voice+data`.
- **helpers:** `SessionPod` passes `ttsBroadcast` to each session's host and `defaultMixGroupId` as `"<prefix>:<sessionId>"` (`sessionMixGroupId`), so peers of different sessions never share a group on a pod-wide mix graph. `SessionPod.setTtsSource(sessionId, clientId | null)` picks a session's speaker.
