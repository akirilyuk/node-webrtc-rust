### Fixed

- **speech / bindings:** `VoiceAgent.start()` called while `stop()` was still running was accepted and could run
  against the half-stopped session. `start()` now waits for the running `stop()` (which stays bounded) and then
  starts a clean session. A `start()` that fails, or whose future is dropped, leaves the agent stopped instead of
  half running.
- **speech:** `stop()` now ends what belongs to the stopped session: finals still waiting for their speaker verdict
  (woken and bounded, so they never block later events), the replay snapshot, a language-ID result of the open
  utterance (waited for within its bound, a later one is dropped), and the speaking state of a playback that an
  unhealthy stop aborted. No event of the old session is emitted after `stop()` returned.
- **bindings:** The voice agent's `stopped` flag follows the order in which the native `start()`/`stop()` calls ran,
  also when calls overlap.
