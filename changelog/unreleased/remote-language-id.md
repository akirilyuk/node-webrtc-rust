### Added

- **sdk, speech:** Spoken-language detection can run in a speech pod instead of the process that holds the call. `languageId` takes `endpoint`, `apiKey` and `timeoutMs` (default 2500): with an endpoint set, the detection goes to that pod and no Whisper model is loaded locally. When the pod is slow or unreachable the call goes on, and `language_id_skipped` reports it. Without an endpoint nothing changes.

### Changed

- **speech:** The local allowlist scorer of the language detection computes its spectrum with an FFT, which takes less CPU. The detected languages and scores stay the same.
