### Fixed

- **speech-to-speech:** `RealtimeVoiceAgent` never emitted `user_transcript_final` or
  `agent_transcript_final` with OpenAI `gpt-live-*` and Gemini models. Gemini Live Interactions marks
  the end of a transcript, which is now the final. OpenAI Live and Gemini BidiGenerateContent send
  transcript deltas only, so nwr derives one final per turn, before the turn's tool call and
  `conversation_item`, and also when the session ends in the middle of a reply. The derived user
  final comes when the agent's turn ends or a tool is called. Where one
  caller turn ends and the next begins is an nwr heuristic for these models. With OpenAI Live, words
  the caller says after the agent has finished start a new turn only after a pause of at least
  1000 ms since their earlier words, and words spoken over the agent join the previous turn.
