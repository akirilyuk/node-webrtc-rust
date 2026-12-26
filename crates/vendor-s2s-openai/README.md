# vendor-s2s-openai

OpenAI speech-to-speech for `RealtimeVoiceAgent`. `gpt-realtime-*` models use the Realtime GA
protocol, `gpt-live-*` models the Live protocol.

## Docs

| Topic          | URL                                                                                                   |
| -------------- | ----------------------------------------------------------------------------------------------------- |
| Conversations  | https://developers.openai.com/api/docs/guides/realtime-conversations.md                               |
| Client events  | https://developers.openai.com/api/reference/resources/realtime/client-events                          |
| Server events  | https://developers.openai.com/api/reference/resources/realtime/server-events                          |
| Live reference | https://developers.openai.com/api/reference/resources/live                                            |
| Live guides    | https://developers.openai.com/api/docs/guides/voice-websockets.md?api=live (and `live-delegation.md`) |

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

## OpenAI Live (`live.rs`)

- Connects to `wss://api.openai.com/v1/live/sessions`, sends `session.start`, waits for
  `session.started`. Audio is `session.input_audio.append` (streamed continuously, no commit).
- `delegation` is always `{type:"responses", responses:{model, tools?, tool_choice?}}`. The
  delegate model is `delegateModel` or the catalog default. Omitting `delegation` selects client
  mode, where the model sends delegation requests and expects commentary back; nwr does not offer
  that (follow-up).
- Tool calls arrive inside `response.event` (`event.type == "response.output_item.done"`, function
  call item). Each answer is `response.item.create` with a `function_call_output`; one
  `response.create` follows once the delegation has no open call and no response in progress.
- Live documents no user-speech, cancel, truncate or response-end event. The adapter emits no
  `Interrupted` and no `ResponseEnd` (`emitsResponseEnd` is false), so agent items end on
  `AgentSpeakingEnd`.
- Transcripts are deltas only, and Live marks no completed turn, so nwr derives one
  `UserTranscriptFinal` and one `AgentTranscriptFinal` per turn (`emits_transcript_finals` is
  false). User fragments are collected while the agent talks, because the end of a question often
  overlaps the start of the answer. When the agent's turn closes, they are the finished user turn. A
  fragment that starts after the agent's text ended, and at least 1000 ms after the caller's earlier
  words, starts the next turn instead. A tool call and the end of the session also finish the user
  turn. An agent turn is final when its playback ends or the session does.
- The 1000 ms pause is our heuristic, not an OpenAI boundary. It is measured on the documented
  session timeline (`start_ms` / `end_ms`), never on arrival times. The evidence is one recorded
  speaker whose longest pause inside a phrase was 600 ms.
- Known limits: words the caller says over the agent's speech, or less than 1000 ms after their
  earlier words, join the previous user turn. If the caller is still talking when the agent's turn
  closes, the rest becomes a turn of its own. The user final arrives only at the end of the agent's
  turn or at a tool call.
- Live tests: `S2S_OPENAI_LIVE_REQUIRED=1` turns a missing key into a failure.
