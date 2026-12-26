### Fixed

- **speech-to-speech:** `RealtimeVoiceAgent` never emitted `user_transcript_final` or
  `agent_transcript_final` with OpenAI `gpt-live-*` models, because OpenAI Live sends transcript
  deltas only. It now derives one final per turn from the fragments and their session times, before
  the turn's tool call and `conversation_item`, and also when the session ends in the middle of a
  reply.
