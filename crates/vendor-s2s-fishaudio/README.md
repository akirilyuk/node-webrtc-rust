# vendor-s2s-fishaudio

Fish Audio Realtime (`realtime-1-mini`) speech-to-speech for `RealtimeVoiceAgent`. The protocol is
the OpenAI Realtime GA one, so this crate only supplies a profile for the shared
`RealtimeGaSession` in `vendor-s2s-openai` (its own crate, key and live workflow, so a Fish 402
never turns the OpenAI run red).

## Docs

| Topic    | URL                                                              |
| -------- | ---------------------------------------------------------------- |
| Realtime | https://docs.fish.audio/api-reference/endpoint/websocket/realtime.md |

## Environment

| Variable        | Use                                                           |
| --------------- | ------------------------------------------------------------- |
| `FISH_API_KEY`  | `Authorization: Bearer <key>` on the upgrade (never in URL).  |

## Notes

- URL `wss://api.fish.audio/v1/realtime?model=realtime-1-mini` (`endpoint` overrides the base).
- Voice: 32 lowercase hex characters (`audio.output.voice`), omitted when unset (the server
  default applies).
- `fish.language` is sent only when a language is set. With `userTranscripts` and a language,
  `audio.input.transcription` is `{"language": <lang>}`; without a language it is omitted.
- Input is streamed continuously (silence included), 24 kHz PCM.
- Barge-in: `input_audio_buffer.speech_started` gives one `Interrupted`; the server cancels, and
  `response.done` with status `cancelled` gives `ResponseEnd("cancelled")`. No client event is
  sent (`conversation.item.truncate` has no effect on Fish).
- Tool results: `conversation.item.create` with a `function_call_output`; no `response.create`
  (the agent continues by itself). Each result is due within 120 s (the agent's tool timeout
  answers earlier), results are capped at 240 KiB.
- Upgrade 402 (no credit or spend limit) is reported as billing, not a code bug; 429 means the
  team concurrency limit. Close codes: 1012 restart, 4002 spend limit.
