### Fixed

- **speech:** The local sherpa-onnx streaming STT encoder was loaded twice on every recognizer create, because sherpa builds a throwaway ONNX Runtime session to read `model_type` when none is set. nwr now reads `model_type` from the encoder file's metadata (about 1 ms, five known values only) and passes it, so the model loads once. Measured on `kroko-en`, macOS arm64: load 758-850 ms down to about 400-460 ms, same transcripts. An unreadable or unknown value falls back to the old behaviour.
