# Examples

Runnable TypeScript demo applications for node-webrtc-rust.

Each example is an npm workspace package under this directory, authored in **TypeScript** and run with `tsx` (no separate compile step).

**Voice STT/TTS vendor API docs:** [`shared/VOICE_VENDOR_REFERENCE.md`](./shared/VOICE_VENDOR_REFERENCE.md)

**Free local STT + TTS:** we recommend [`voice-agent-local-sherpa`](./voice-agent-local-sherpa/README.md) (`local-sherpa`) when you want **privacy** (mic audio not sent to third-party speech APIs) and **lower latency** (no cloud STT/TTS round-trips). Download open-weight Sherpa models once — no speech API keys.

## Available examples

| Package                                                                | Type                    | Default port     | Description                                                                                                                                                                                                                                                                                                  |
| ---------------------------------------------------------------------- | ----------------------- | ---------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| **peer-connection**                                                    | CLI (exits on success)  | 8080 (signaling) | Two Node peers, DataChannel over WebSocket signaling                                                                                                                                                                                                                                                         |
| **peer-connection** `start:binary`                                     | CLI (exits on success)  | 8080             | Binary ArrayBuffer round-trip (20-byte game state frame)                                                                                                                                                                                                                                                     |
| **peer-connection** `start:binary-mesh`                                | CLI (exits on success)  | 8080             | Three Node peers mesh-sync binary state over `game-sync` DataChannels                                                                                                                                                                                                                                        |
| **peer-connection** `start:parity`                                     | CLI (exits on success)  | 8080             | Transceivers, `getStats`, `setConfiguration`, `replaceTrack`, `readSample` tour                                                                                                                                                                                                                              |
| **audio-cosine**                                                       | CLI (runs ~5s)          | 8080 (signaling) | Local audio track streaming a 440 Hz cosine tone in PCM                                                                                                                                                                                                                                                      |
| **audio-cosine** `start:replace-track`                                 | CLI (runs ~4s)          | 8080             | `replaceTrack` + `RemoteAudioTrack.readSample` with 440→880 Hz swap                                                                                                                                                                                                                                          |
| **browser-cosine-chat**                                                | Browser + Node server   | 3000             | Browser tabs hear a server cosine tone and mesh chat via data channels                                                                                                                                                                                                                                       |
| **conference-room**                                                    | Browser + Node server   | 8080             | Browser mic → Rust mixer → personalized mixed audio; mute/kick UI                                                                                                                                                                                                                                            |
| **conference-room-manual-signaling**                                   | Browser + Node server   | 8081             | Same as conference-room; hand-rolled WebSocket signaling                                                                                                                                                                                                                                                     |
| **voice-agent** `start:callback`                                       | CLI (exits on success)  | 8080 (signaling) | Mock VoiceAgent with callback speech events                                                                                                                                                                                                                                                                  |
| **voice-agent** `start:stream`                                         | CLI (exits on success)  | 8080             | Mock VoiceAgent with `speechEvents()` stream                                                                                                                                                                                                                                                                 |
| **voice-agent** `start:barge-in`                                       | CLI (exits on success)  | 8080             | Barge-in flush when VAD detects inbound speech                                                                                                                                                                                                                                                               |
| **voice-agent** `start:live:*`                                         | CLI (exits on success)  | 8080             | Per-vendor live manual test (API keys; see `voice-agent/README.md`)                                                                                                                                                                                                                                          |
| **voice-agent-browser**                                                | Browser + Node server   | 3001             | Browser mic → STT events via DataChannel; client triggers TTS + barge-in demo                                                                                                                                                                                                                                |
| **voice-agent-browser** `start:live:*`                                 | Browser + Node server   | 3001             | Same UI with live cloud STT/TTS (`VOICE_VENDOR` + API keys; see README)                                                                                                                                                                                                                                      |
| **voice-agent-local-sherpa**                                           | Browser + Node server   | 3002             | Sherpa browser demo + CI roundtrip E2E scripts — [`ROUNDTRIP.md`](./voice-agent-local-sherpa/ROUNDTRIP.md) (incl. `roundtrip-language-id`, `roundtrip-barge-in` / `roundtrip-barge-in-buffered`, `roundtrip-noisy-bystander`, `roundtrip-tts-stream`, counting/echo/…)                                       |
| **voice-agent-local-sherpa** `start:roundtrip-load`                    | CLI (exits on success)  | —                | Full-stack load: 8 concurrent speaker→listener legs x 5 turns, gated on functional pass; prints a `perf_probe` line (latency p50/p95, CPU, event-loop lag, RSS); `SHERPA_LOAD_CAPACITY=1` finds max legs at SLO — [ROUNDTRIP.md](./voice-agent-local-sherpa/ROUNDTRIP.md#load-roundtrip-startroundtrip-load) |
| **voice-agent-local-sherpa** `start:roundtrip-language-id`             | CLI (exits on success)  | —                | Multi-language TTS legs → `user_language` ISO 639-1 (needs `download-lid` + per-lang TTS) — [ROUNDTRIP.md](./voice-agent-local-sherpa/ROUNDTRIP.md#run-modes)                                                                                                                                                |
| **voice-agent-local-sherpa** `start:roundtrip-counting-echo-lid-multi` | CLI (exits on success)  | —                | **10 concurrent** echo+LID sessions (ultimate `maxActiveConnectionsPerPod`) via `VoiceAgentSessionHost`, ultimate pool env, full one…ten + LID ordering — [ROUNDTRIP.md](./voice-agent-local-sherpa/ROUNDTRIP.md#counting-echo--lid--10-concurrent-sessions-ultimate-pool-env)                               |
| **voice-agent-local-sherpa-multi-client**                              | Browser + Node (3 tabs) | 3004             | **Three clients, one room**; bundled WAV via `playAudio` on connect; `start:mix-groups` for Voice+Data positional mix; `start:replay-last-utterance` (headless mock `updateStt` / `replayLastUtterance` / `beginSttHold` demo, no models) — [README](./voice-agent-local-sherpa-multi-client/README.md)      |
| **voice-agent-multi-session-pod**                                      | Browser + Node server   | 3003             | One pod, many sessions via `@node-webrtc-rust/helpers` `SessionPod`                                                                                                                                                                                                                                          |
| **voice-agent-echo-pod**                                               | Node server (headless)  | 8090             | **Layer isolation:** SessionPod + inline echo handler — no runner, no agent child; pairs with `e2e` `test:local-direct-voice-reconnect` — [README](./voice-agent-echo-pod/README.md)                                                                                                                         |
| **realtime-voice-agent**                                               | Browser + Node server   | 3005             | Speech-to-speech `RealtimeVoiceAgent`: browser mic to the model and back, with a `get_time` tool; `start:dry-run` checks the setup without a key; `start:reconnect` keeps the conversation across a new connection (offline)                                                                                 |

## Run examples locally

### Prerequisites

- **Node.js** ≥ 18 and **npm** ≥ 9
- **[Rust](https://rustup.rs)** (stable) — required to build the native `.node` addon
- **Network** — examples use public STUN (`stun.l.google.com:19302`); no TURN required for local demos
- **Browser examples** — Chrome, Firefox, or Safari with microphone permission (conference demos only)

### One-time setup (from repo root)

```bash
npm run setup
```

This runs, in order:

1. `npm run install:all` — install root + all workspace deps (`packages/*`, `examples/*`)
2. `npm run build:native` — build the host debug `.node` in `packages/bindings/`
3. `npm run build:ts` — compile `@node-webrtc-rust/sdk` and `@node-webrtc-rust/signaling`

Verify the native binding loads:

```bash
node -e "require('./packages/bindings').version()"
```

### Start an example

Always run from the **repo root**:

```bash
npm run start --workspace=@node-webrtc-rust/example-<name>
```

Replace `<name>` with `peer-connection`, `audio-cosine`, `browser-cosine-chat`, `conference-room`, or `conference-room-manual-signaling`.

**Run one example at a time.** Several CLI demos bind signaling on port **8080**; only one process can listen. Stop the previous example (`Ctrl+C`) before starting the next, or override the port where supported (`PORT=8090 npm run start --workspace=...` for browser servers).

Optional debug logging:

```bash
WEBRTC_DEBUG=1 npm run start --workspace=@node-webrtc-rust/example-conference-room
```

### Quick reference

| Example                               | Command                                                                                                                                                                                                                   | How to verify                                                                                                                                                                                         |
| ------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| peer-connection                       | `npm run start --workspace=@node-webrtc-rust/example-peer-connection`                                                                                                                                                     | Prints `Received: Hello from peer 1!` and exits                                                                                                                                                       |
| peer-connection binary                | `npm run start:binary --workspace=@node-webrtc-rust/example-peer-connection`                                                                                                                                              | Prints `Binary player-state round-trip OK` and exits                                                                                                                                                  |
| peer-connection binary mesh           | `npm run start:binary-mesh --workspace=@node-webrtc-rust/example-peer-connection`                                                                                                                                         | Three peers mesh-sync; prints `Mesh binary sync OK` and exits                                                                                                                                         |
| peer-connection parity                | `npm run start:parity --workspace=@node-webrtc-rust/example-peer-connection`                                                                                                                                              | Runs three parity scenarios; prints `All parity scenarios completed`                                                                                                                                  |
| audio-cosine                          | `npm run start --workspace=@node-webrtc-rust/example-audio-cosine`                                                                                                                                                        | Logs remote track + streams tone for ~5s, then exits                                                                                                                                                  |
| audio-cosine replace                  | `npm run start:replace-track --workspace=@node-webrtc-rust/example-audio-cosine`                                                                                                                                          | Swaps 440→880 Hz via `replaceTrack`; logs `readSample` byte lengths                                                                                                                                   |
| browser-cosine-chat                   | `npm run start --workspace=@node-webrtc-rust/example-browser-cosine-chat`                                                                                                                                                 | Open `http://localhost:3000`, same room in multiple tabs                                                                                                                                              |
| conference-room                       | `npm run start --workspace=@node-webrtc-rust/example-conference-room`                                                                                                                                                     | Open `http://localhost:8080`, join room, allow mic                                                                                                                                                    |
| conference-room-manual-signaling      | `npm run start --workspace=@node-webrtc-rust/example-conference-room-manual-signaling`                                                                                                                                    | Open `http://localhost:8081` (see its README)                                                                                                                                                         |
| voice-agent callback                  | `npm run start:callback --workspace=@node-webrtc-rust/example-voice-agent`                                                                                                                                                | Prints callback speech events and exits                                                                                                                                                               |
| voice-agent stream                    | `npm run start:stream --workspace=@node-webrtc-rust/example-voice-agent`                                                                                                                                                  | Prints stream events from mock TTS                                                                                                                                                                    |
| voice-agent barge-in                  | `npm run start:barge-in --workspace=@node-webrtc-rust/example-voice-agent`                                                                                                                                                | Logs barge-in after simulated user speech                                                                                                                                                             |
| voice-agent live OpenAI               | `OPENAI_API_KEY=sk-... npm run start:live:openai --workspace=@node-webrtc-rust/example-voice-agent`                                                                                                                       | Live vendor demo; see `examples/voice-agent/README.md`                                                                                                                                                |
| voice-agent live (any)                | `npm run start:live:deepgram` / `elevenlabs` / `cartesia` / `fishaudio` / `fishaudio-stt` / `mistral` / `mistral-stt` / `inworld` / `soniox` / `speechify` / `gradium` / `assemblyai` / `google`                          | Same pattern with vendor env vars                                                                                                                                                                     |
| voice-agent-browser                   | `npm run start --workspace=@node-webrtc-rust/example-voice-agent-browser`                                                                                                                                                 | Open `http://localhost:3001`, connect, speak, use TTS form and barge-in button                                                                                                                        |
| voice-agent-browser live OpenAI       | `OPENAI_API_KEY=sk-... npm run start:live:openai --workspace=@node-webrtc-rust/example-voice-agent-browser`                                                                                                               | Live STT/TTS via browser mic + DataChannel; see `voice-agent-browser/README.md`                                                                                                                       |
| voice-agent-browser live (any)        | `start:live:deepgram` / `elevenlabs` / `cartesia` / `fishaudio` / `fishaudio-stt` / `mistral` / `mistral-stt` / `inworld` / `soniox` / `speechify` / `gradium` / `assemblyai` / `google`                                  | Set `VOICE_VENDOR` + vendor env vars; full table in README                                                                                                                                            |
| voice-agent-local-sherpa              | `download-stt:en` + `download-tts:en`; `NWR_RECORD_FORMAT=wav npm run start:record --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa` (listen-back WAV) or `bash scripts/ci/run-sherpa-example-ci.sh e2e`    | Sherpa E2E scripts in CI Test job — [ROUNDTRIP.md](./voice-agent-local-sherpa/ROUNDTRIP.md#ci-github-actions)                                                                                         |
| voice-agent-local-sherpa language-id  | `npm run download-lid --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa` + `download-tts` for en/de/es; `npm run start:roundtrip-language-id --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa` | Prints `user_language` per leg (en/de/es); exits 0 when all ISO codes match — [ROUNDTRIP.md](./voice-agent-local-sherpa/ROUNDTRIP.md#run-modes)                                                       |
| voice-agent-local-sherpa load         | `download-stt:en` + `download-tts:en`; `npm run start:roundtrip-load --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa` (add `SHERPA_LOAD_CAPACITY=1 SHERPA_LOAD_TURNS=2` for capacity mode)                 | Prints one `perf_probe` line; exits 0 when every turn's final contains its keyword — [ROUNDTRIP.md](./voice-agent-local-sherpa/ROUNDTRIP.md#load-roundtrip-startroundtrip-load)                       |
| voice-agent-local-sherpa-multi-client | `download-stt:en` + `download-tts:en`; `npm run start --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa-multi-client`                                                                                        | Open **three tabs** at `http://127.0.0.1:3004`, Connect in each — [README](./voice-agent-local-sherpa-multi-client/README.md#quick-start)                                                             |
| voice-agent-multi-session-pod         | `npm run start --workspace=@node-webrtc-rust/example-voice-agent-multi-session-pod`                                                                                                                                       | Open `http://localhost:3003`, different session IDs in multiple tabs; `GET /api/sessions` for pod metrics                                                                                             |
| voice-agent-echo-pod                  | `npm run start --workspace=@node-webrtc-rust/example-voice-agent-echo-pod`                                                                                                                                                | Headless echo pod on `:8090`; `cd e2e && npm run test:local-direct-voice-reconnect` — [README](./voice-agent-echo-pod/README.md)                                                                      |
| voice-agent-echo-pod (answer mode)    | `npm run start:answer-mode --workspace=@node-webrtc-rust/example-voice-agent-echo-pod`                                                                                                                                    | Answers a gateway offer (`acceptOffer`), outbound gate, `hangup`; exits 0 — `src/answer-mode.ts`                                                                                                      |
| realtime-voice-agent                  | `OPENAI_API_KEY=<key> npm run start --workspace=@node-webrtc-rust/example-realtime-voice-agent` (`start:dry-run` and `start:reconnect` need no key)                                                                       | Open `http://localhost:3005`, allow the mic and ask for the time; the log shows `[tool_call] get_time` then `[tool_result]`. `start:reconnect` ends with `OK: one provider session, two connections`. |

### Troubleshooting

| Problem                            | Fix                                                                                                                                                                                                                                                                                                                                                                                  |
| ---------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `Failed to load native binding`    | Run `npm run build:native` from repo root                                                                                                                                                                                                                                                                                                                                            |
| `EADDRINUSE` on example ports      | Re-run `npm run start`. **Multi-client:** npm `prestart` runs [`scripts/free-port.sh`](../scripts/free-port.sh) before Node starts; most browser examples also call [`shared/free-port.ts`](./shared/free-port.ts) at bind time. Set `VOICE_SKIP_FREE_PORT=1` to disable both. Manual: `PORT=3004 bash scripts/free-port.sh` — [scripts/README.md](../scripts/README.md#free-portsh) |
| Browser page loads but no audio    | Allow microphone (conference demos); check browser console; try `WEBRTC_DEBUG=1`                                                                                                                                                                                                                                                                                                     |
| After changing Rust or TS packages | `npm run build:native && npm run build:ts` then restart the example                                                                                                                                                                                                                                                                                                                  |

---

## Running an example (details)

### DataChannel demo

```bash
npm run start --workspace=@node-webrtc-rust/example-peer-connection
```

Set `WEBRTC_DEBUG=1` to trace WebRTC and signaling calls (see the root README).

### WebRTC parity APIs (v0.2)

Commented CLI tours for transceivers, statistics, configuration, and media lifecycle:

```bash
npm run start:parity --workspace=@node-webrtc-rust/example-peer-connection
npm run start:replace-track --workspace=@node-webrtc-rust/example-audio-cosine
```

Shared helpers and PCM notes: [`examples/shared/`](shared/).

Browser demo: open `http://localhost:3000?debug` to log ICE/signaling state and `getStats` RTP counters.

### Audio track + cosine generator

Streams interleaved stereo 16-bit PCM at 48 kHz from a `CosineGenerator` through
`LocalAudioTrack.writeSample`. The receiver logs when the remote track arrives.

```bash
npm run start --workspace=@node-webrtc-rust/example-audio-cosine
```

Tune the tone in `examples/audio-cosine/src/index.ts` (`TONE_HZ`, `STREAM_SECONDS`).
Adjust waveform shape in `examples/audio-cosine/src/cosine-generator.ts`.

### Browser clients + cosine stream + room chat

Node runs the signaling server, HTTP static host, and a cosine tone broadcaster
that fans out the same 440 Hz tone to every browser tab in a room. Clients use
native browser `RTCPeerConnection` for audio from the server and mesh data
channels for room chat.

```bash
npm run start --workspace=@node-webrtc-rust/example-browser-cosine-chat
```

Open `http://localhost:3000` in multiple tabs, enter the same room name, and
click **Connect**. Each tab hears the cosine tone; messages propagate to every
connected peer in that room via WebRTC data channels. The page shows a live
waveform and spectrum graph of the incoming server audio track.

### Conference room (audio mixing)

Browser clients send microphone audio to a Rust-side mixer and receive a personalized
mixed stream (excluding self-audio). The demo exposes global mute, per-listener mute,
room-wide mixing on/off, and kick via REST admin routes.

```bash
npm run start --workspace=@node-webrtc-rust/example-conference-room
```

Open `http://localhost:8080` in multiple tabs, join the same room, and allow microphone
access. Live waveform graphs show your outgoing microphone and the incoming mixed
track from the Rust mixer. Set `WEBRTC_DEBUG=1` to trace conference and WebRTC calls. See
[`conference-room/README.md`](conference-room/README.md) for a manual test script.

### Conference room — manual signaling

Identical browser UI and Rust mixer, but the server implements WebSocket room relay and the
conference bridge inline in `src/manual-signaling.ts` instead of using
`@node-webrtc-rust/signaling` or `ConferenceServer.attachSignaling()`.

```bash
npm run start --workspace=@node-webrtc-rust/example-conference-room-manual-signaling
```

Runs on **port 8081** by default so it can coexist with the standard conference demo.
See [`conference-room-manual-signaling/README.md`](conference-room-manual-signaling/README.md).

## Non-interruptible speech

No example demonstrates `sendTextToTTS(text, { interruptible: false })` yet. It protects one utterance from VAD and STT-partial barge-in (for example a "please wait" notice spoken while the user is still talking); see [`packages/sdk/VOICE-API.md`](../packages/sdk/VOICE-API.md#sendtexttotts-options-and-non-interruptible-speech) and the Rust test `crates/speech/tests/noninterruptible_speak_test.rs`.
