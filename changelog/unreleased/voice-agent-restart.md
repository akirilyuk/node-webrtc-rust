### Fixed

- **speech:** Fixed several problems when a voice agent is stopped and started again on the same instance. Before, a turn after which no more audio arrived could stay without its final, because the end-of-turn timer did not run again. Speech that went on over the restart was not heard. An audio frame or a transcript that was still being processed at `stop()` could cause a `user_stt_not_found` or a final with the old words after the restart, and an STT hold begun right after it could replay the old audio. `stop()` now waits for such a frame or transcript, for a limited time.
