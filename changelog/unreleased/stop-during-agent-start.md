### Fixed

- **helpers:** a peer that disconnects or hangs up while `VoiceAgent.start` is still running (offer mode and answer mode) no longer quarantines the session lease or asks for a pod recycle. Teardown waits for start to settle, bounded by `AGENT_START_SETTLE_TIMEOUT_MS` (30 s), then stops the agent; a start that failed counts as a clean release. Only a stop that fails, or a start that hangs past the bound, still quarantines, and a start that settles late clears that quarantine once the agent is stopped.

### Added

- **helpers:** `AGENT_START_SETTLE_TIMEOUT_MS` export.
