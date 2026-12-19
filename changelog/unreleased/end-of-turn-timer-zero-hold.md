### Fixed

- **speech:** With `sttGateHoldMs: 0`, the final of an utterance whose partial arrived before the end of speech no longer waits for the end of the agent's playback. The end-of-turn timer is now armed when speech ends.
