# node-webrtc-rust-vendor-mock

Deterministic offline vendors for tests: `mock` STT, `mock` TTS and `mock` speech-to-speech.
They are registered in the default vendor registry, so `provider: 'mock'` works in the SDK
without a key or a network. Use them in tests only.

## Speech-to-speech mock

`MockS2s::new(rate)` is driven by the test (`send`, `pushes`, `tool_results`).
`MockS2s::scripted()` answers by itself, and the `mock` vendor of `RealtimeVoiceAgent` is a
`MockS2sFactory::scripted()` (one provider per session). It expects mono PCM at 24 kHz.

The script, counted in audio the agent pushes (no VAD, no silence detection):

- For every 1000 ms of inbound audio it emits one turn: a final `user_transcript`
  (`mock user turn N`).
- If a tool is configured, the first turn then emits one `tool_call` for the first tool
  (call id `mock-call-1`, arguments `{}`) and waits for `submitToolResult`.
- Otherwise, and after the tool result, it replies: a final `agent_transcript` (`mock reply`),
  480 ms of a 440 Hz tone at 24 kHz in three chunks, and `response_end` (`completed`).
- Later turns never call the tool again.
