### Fixed

- **speech:** End-of-turn timing changes when the first STT partial of an utterance arrives just after the caller
  stopped speaking, while the STT gate hold (`sttGateHoldMs`) is still running. The end-of-turn timer was lost in
  that case, so the final waited for more inbound audio or for the end of the agent's playback. It now comes after
  the normal `utteranceFinalizeTimeoutMs`, counted from the end of the hold.
