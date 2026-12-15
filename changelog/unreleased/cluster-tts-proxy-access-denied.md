### Fixed

- **vendor-cluster-speech:** A synthesis start that a service mesh proxy refused with `PERMISSION_DENIED`
  `Access denied` (the pool had no live backend yet) failed at once. It now waits and retries like
  `UNAVAILABLE`, up to `SPEECH_TTS_OPEN_WAIT_MAX_MS`. Other `PERMISSION_DENIED` messages still fail at once.
