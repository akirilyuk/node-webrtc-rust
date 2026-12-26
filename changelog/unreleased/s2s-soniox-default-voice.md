### Fixed

- **speech / voice-catalog:** A Soniox speech-to-speech session without a `voice` no longer fails to start with "soniox omnio needs a voice id". Soniox requires a voice and has no default of its own, so the catalog now has one (`defaultS2sVoice('soniox')` is `Emma`) and the adapter sends it when `voice` is unset.
