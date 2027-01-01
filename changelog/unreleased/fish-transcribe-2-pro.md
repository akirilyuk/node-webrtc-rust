### Changed

- **vendor-fishaudio:** Fish Audio speech-to-text uses `transcribe-2-pro`. Fish retired `transcribe-1` on 2026-12-31; configs with the old name keep working and are sent as `transcribe-2-pro`.

### Fixed

- **vendor-fishaudio:** speaker markers such as `<|speaker:0|>` are removed from Fish transcripts, and a text that holds only markers counts as an empty transcript.
- **vendor-fishaudio:** a refusal on the Fish TTS WebSocket is reported with Fish's message instead of a 15 s first-audio timeout.
