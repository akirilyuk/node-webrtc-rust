### Fixed

- **speech:** An STT hold begun after an utterance had closed, but before its final arrived, held no audio: the old STT's final was ignored while held and the replay after the swap fed nothing, so the caller's sentence was lost. The hold now takes over the closing utterance's audio, and the replay after the swap produces its final with `replay: true` and `replacesUtteranceId`. When the old STT's own final is still pending at release or cancel, the audio is not fed twice.

### Added

- **speech / sdk:** `releaseSttHold` resolves with `{ holdOutcome, bufferedMs, droppedMs }` (Rust `release_stt_hold` returns `SttHoldRelease`; NAPI `JsSttHoldRelease`). New outcome `released_empty` (on the result and on `stt_hold_ended`): `replay: true` fed nothing and no utterance was open, so no replay final follows. `SttHoldOutcome` includes it and `SttHoldRelease` is exported.
