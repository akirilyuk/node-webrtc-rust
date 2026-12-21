# vendor-s2s-openai

OpenAI speech-to-speech for `RealtimeVoiceAgent`. This crate currently speaks the Realtime GA
protocol (`gpt-realtime-*`); the Live protocol (`gpt-live-*`) follows.

## Docs

| Topic         | URL                                                                              |
| ------------- | -------------------------------------------------------------------------------- |
| Conversations | https://developers.openai.com/api/docs/guides/realtime-conversations.md         |
| Client events | https://developers.openai.com/api/reference/resources/realtime/client-events    |
| Server events | https://developers.openai.com/api/reference/resources/realtime/server-events    |

## Environment

| Variable         | Use                                                          |
| ---------------- | ------------------------------------------------------------ |
| `OPENAI_API_KEY` | `Authorization: Bearer <key>` on the upgrade (never in URL). |

## Notes

- `realtime.rs` is a profile-driven Realtime GA session, reused by the Fish Audio adapter.
- Barge-in: the server cancels the response; after the agent's playback report the adapter sends
  `conversation.item.truncate` with the played milliseconds.
- Tool results: `conversation.item.create` with a `function_call_output`, then one
  `response.create` once every pending call of the response is answered.
