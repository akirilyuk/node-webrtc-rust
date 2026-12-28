### Added

- **helpers:** `realtimeHandler.onRealtimeStartFailed(ctx, { message })` on `VoiceAgentSessionHost` and `SessionPod`. It is called once when a realtime (speech-to-speech) session could not be created or started, with the peer's own context, so the host app can tell the caller and end the session. `message` has the API key and key-like values removed and is cut to 500 characters. It is not called when the peer left or was replaced meanwhile.

### Fixed

- **helpers:** The "Failed to start VoiceAgent" and "Failed to connect client" log lines now carry the session id and the peer id, and no longer print the raw error object; API keys in the error text are redacted.
