### Fixed

- **speech:** End-of-turn timing changes when the caller speaks over the agent and the first STT partial arrives
  just after they stopped, while the STT gate hold (`sttGateHoldMs`) is still running. The end-of-turn timer was
  lost in that case, so the final normally came only after the agent's playback had ended and more inbound audio
  had arrived. It now comes after `utteranceFinalizeTimeoutMs`, counted from the end of the hold, even while the
  agent is still speaking. Turns that end while the agent is silent are unchanged.
