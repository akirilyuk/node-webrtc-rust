### Fixed

- **speech:** `gemini-live-1` sessions with tools no longer fail at the start with `Unknown name "additionalProperties"`. Tool parameters are now sent as `parametersJsonSchema`, the field that takes JSON Schema, so schemas from `defineTool` pass unchanged.
