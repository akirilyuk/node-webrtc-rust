### Added

- **speech:** `VoiceAgent.setLanguageId({ enabled })` switches spoken-language ID on or off during a call,
  from the next utterance. Enabling needs `languageId.modelPath`. An utterance in progress when language ID
  is switched emits no LID event, except the result of an identify that was already running
  (`user_language`, or `language_id_skipped` with `undetermined`). Disabling drops its buffered audio.
