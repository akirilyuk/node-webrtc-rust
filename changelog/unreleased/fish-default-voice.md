### Changed

- **fishaudio:** Every Fish Audio TTS request now carries a `reference_id`. Without one, Fish can speak in a different voice on each request. The order is the project voice (`tts.voice`), then `FISH_VOICE_ID`, then the new catalog default voice "Sarah" (`933563129e564b19a115bedd57b7406a`, `defaultTtsVoice` of `fishaudio` in the voice catalog). `reference_id` is no longer omitted.
