### Fixed

- **speech:** Noise suppression no longer runs on digital silence. After 100 ms of all-zero input
  (a muted microphone, for example) the silence is passed through. On x86 CPUs the filter needed
  several times more CPU for exact silence than for speech.
