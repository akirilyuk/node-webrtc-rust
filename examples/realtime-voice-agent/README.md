# realtime-voice-agent

A browser tab talks to a speech-to-speech model through `RealtimeVoiceAgent`. The model listens to your microphone, answers in audio, and can call a `get_time` tool that runs in the Node server. You can interrupt it while it speaks.

## Run

From the repo root:

```bash
npm run start --workspace=@node-webrtc-rust/example-realtime-voice-agent
```

The default provider is OpenAI and needs `OPENAI_API_KEY`. Open <http://localhost:3005>, press Connect, allow the microphone and talk. Ask "what time is it in Berlin?" to see the tool call. Transcripts, tool calls and interruptions are printed in the terminal.

Check the setup without a key or a network connection:

```bash
npm run start:dry-run --workspace=@node-webrtc-rust/example-realtime-voice-agent
```

Without a key, `start` exits with `Missing OPENAI_API_KEY`.

## Reconnect

```bash
npm run start:reconnect --workspace=@node-webrtc-rust/example-realtime-voice-agent
```

`src/reconnect.ts` runs a server and a caller in one process with the offline `mock` provider, so it needs no key and no browser. The caller speaks, joins again on a new peer connection and speaks again. The output shows one provider session and a turn counter that goes on:

```text
--- first connection
[agent] provider session started
[user]  mock user turn 1
[agent] mock reply
--- the caller reconnects
[agent] same session continues on the new connection
[agent] still knows 2 items of the conversation
[user]  mock user turn 2
[agent] mock reply
OK: one provider session, two connections
```

On macOS, set `WEBRTC_INCLUDE_LOOPBACK_CANDIDATES=1` when the firewall blocks the connection.

## Other providers

| Variable            | Meaning                                                         |
| ------------------- | --------------------------------------------------------------- |
| `REALTIME_PROVIDER` | `openai` (default), `fishaudio`, `gemini`, `meta` or `soniox`   |
| `REALTIME_MODEL`    | Model id from the voice catalog. Omit for the provider default. |
| `REALTIME_VOICE`    | Voice id. Omit for the provider default.                        |
| `PORT`              | Server port, default 3005                                       |

Key variables: `OPENAI_API_KEY`, `FISH_API_KEY`, `GEMINI_API_KEY`, `META_MODEL_API_KEY`, `SONIOX_API_KEY`.

## What to read

`src/index.ts` is commented from top to bottom:

- the offer carries the agent's outbound track, and `start` runs when the browser's microphone track arrives;
- the audio runs natively in both directions, so the SDK only moves events and tool calls;
- the `get_time` tool has a `handler`, so the SDK answers the model itself. A tool without a `handler` is answered with `submitToolResult`.

See [VOICE-API.md](../../packages/sdk/VOICE-API.md#realtimevoiceagent-speech-to-speech) for the events, the tool flow and the conversation history.
