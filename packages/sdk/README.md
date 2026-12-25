# @node-webrtc-rust/sdk

TypeScript SDK for **agentic voice workloads** and WebRTC in Node.js — backed by a Rust native engine ([NAPI-RS](https://napi.rs) + [webrtc-rs](https://github.com/webrtc-rs/webrtc)).

Build phone bots, browser voice assistants, and session workers where **Node runs your LLM and tools**, and **Rust owns media timing** (VAD, barge-in, STT/TTS vendors, outbound PCM at 20 ms cadence).

```bash
npm install @node-webrtc-rust/sdk @node-webrtc-rust/signaling @node-webrtc-rust/helpers
```

## Exports

| Import path                                          | Purpose                                                                                                                                                                                   |
| ---------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **`@node-webrtc-rust/sdk/voice`**                    | **VoiceAgent** — VAD, barge-in, STT/TTS vendors, speech events — [VOICE-API.md](./VOICE-API.md)                                                                                           |
| `@node-webrtc-rust/sdk/voice` (`RealtimeVoiceAgent`) | Speech-to-speech models (OpenAI, Fish Audio, Gemini, Meta, Soniox): the model hears and answers in audio, with tools — [VOICE-API.md](./VOICE-API.md#realtimevoiceagent-speech-to-speech) |
| `@node-webrtc-rust/sdk`                              | W3C-style `RTCPeerConnection`, tracks, data channels                                                                                                                                      |
| `@node-webrtc-rust/sdk/conference`                   | Conference room control plane (MCU mixing)                                                                                                                                                |

**WebRTC parity vs browser:** [`docs/webrtc-api-parity.md`](../../docs/webrtc-api-parity.md)

---

## Voice agent — build agentic workloads

Import **`@node-webrtc-rust/sdk/voice`** when you need a conversational loop without reimplementing PCM timing or vendor HTTP/WebSocket clients in Node.

**API reference:** [VOICE-API.md](./VOICE-API.md) (exports, speech events, [mid-session STT/TTS switch](./VOICE-API.md#mid-session-stttts-language-and-model-switch), data-channel bridge) · [VOICE-VAD-AND-BARGE-IN.md](./VOICE-VAD-AND-BARGE-IN.md) (tuning)

### Problem this solves

| Without VoiceAgent                          | With VoiceAgent                                                 |
| ------------------------------------------- | --------------------------------------------------------------- |
| Manual Opus decode + frame alignment        | Inbound loop via `RemoteAudioTrack.readSample()`                |
| Roll your own VAD / interrupt handling      | Configurable VAD + atomic TTS flush on barge-in                 |
| STT/TTS SDK calls in Node + glue to WebRTC  | Rust vendor adapters; Node gets text events + `sendTextToTTS()` |
| Race between user speech and agent playback | Native buffer flush **before** `barge_in` reaches JS            |

### Pipeline B (recommended)

STT final text **up** to Node → your LLM → TTS text **down** to Rust → outbound WebRTC track:

```typescript
import { LocalAudioTrack, RTCPeerConnection } from '@node-webrtc-rust/sdk'
import { VoiceAgent } from '@node-webrtc-rust/sdk/voice'

// 1. Connect WebRTC (browser, SIP gateway, or another Node peer)
const pc = new RTCPeerConnection({ iceServers: [...] })
const agentTrack = new LocalAudioTrack('agent', 'session-1')
await pc.addTrack(agentTrack)

// Resolve tracks after negotiation (see examples/voice-agent/)
let userTrack: RemoteAudioTrack
pc.ontrack = (e) => { if (e.track.kind === 'audio') userTrack = e.track as RemoteAudioTrack }

// 2. Configure one VoiceAgent per conversation (VAD preset = good defaults for phone bots)
import { VOICE_AGENT_VAD_PRESET } from '@node-webrtc-rust/sdk/voice'

const agent = new VoiceAgent({
  vad: VOICE_AGENT_VAD_PRESET,
  stt: { provider: 'deepgram', model: 'nova-2', language: 'en' },
  tts: { provider: 'openai', model: 'tts-1', voice: 'alloy' },
  events: { mode: 'both' },
})

// 3. Bind tracks — one attach() = one session
await agent.attach({ inboundTrack: userTrack, outboundTrack: agentTrack })
await agent.start()

// 4. Agent loop — your business logic stays in TypeScript
agent.on('user_speech_final', async (event) => {
  const stream = await myLLM.chat(event.text!)
  for await (const token of stream) {
    await agent.sendTextToTTS(token)
  }
})

agent.on('barge_in', () => {
  cancelLLMStream()
  // flushTts already ran in Rust if bargeIn.flushTts === true
})
```

### Attach model

`attach({ inboundTrack, outboundTrack })` binds **one peer connection session**:

| Track           | Direction                         | Used for                        |
| --------------- | --------------------------------- | ------------------------------- |
| `inboundTrack`  | User → agent (`RemoteAudioTrack`) | VAD + STT (`readSample` loop)   |
| `outboundTrack` | Agent → user (`LocalAudioTrack`)  | TTS PCM after `sendTextToTTS()` |

Multiple concurrent callers = multiple `VoiceAgent` instances (one per WebRTC connection). Use [`@node-webrtc-rust/helpers`](../../helpers/README.md) `SessionPod` to run many sessions on one server process.

### Server helpers (`@node-webrtc-rust/helpers`)

| Helper                  | Use when                                                                            |
| ----------------------- | ----------------------------------------------------------------------------------- |
| `SessionPod`            | One signaling entry point, many concurrent sessions (your host assigns `sessionId`) |
| `VoiceAgentSessionHost` | One signaling room; auto-spawns one agent per `client-*` peer                       |
| `createKickFrame`       | Prime outbound RTP before TTS PCM                                                   |

Runnable demo: [`examples/voice-agent-multi-session-pod`](../../examples/voice-agent-multi-session-pod/README.md).

### Configuration reference

```typescript
interface VoiceAgentConfig {
  vad?: {
    enabled?: boolean // default true
    provider?: 'energy' | 'silero' // default energy; silero needs custom build + local ONNX Runtime — see VOICE-VAD-AND-BARGE-IN.md
    threshold?: number // energy ~0.05–0.2; silero probability ~0.5
    minSpeechDurationMs?: number
    minSilenceDurationMs?: number
    speechPadMs?: number // pre-roll ring capacity (ms), default 300
    sampleRate?: 8000 | 16000
    bargeIn?: {
      enabled?: boolean // master switch (default true)
      useVad?: boolean // auto barge on VAD SpeechStart (default true); false = flushTts() only
      flushTts?: boolean // clear TTS buffer when barge-in runs (default true)
      requireSttPartial?: boolean // while agent TTS plays: barge only after STT partial (default true)
      minSttPartialTokens?: number // min whitespace tokens for semantic barge (default 2)
      minSttPartialChars?: number // legacy alias for minSttPartialTokens (same meaning)
      agentPlaybackGuardMs?: number // optional ms to ignore VAD barge after TTS starts (default 0)
    }
    gateStt?: boolean // only feed STT while gate is open (default false)
    gateSttOpenOnPending?: boolean // also open gate during VAD pending speech (default true)
    sttGateHoldMs?: number // keep feeding STT after speech end (default 400)
  }
  stt?: {
    provider:
      | 'openai'
      | 'deepgram'
      | 'google'
      | 'assemblyai'
      | 'inworld'
      | 'soniox'
      | 'speechify'
      | 'local-sherpa'
      | 'mock'
    model?: string
    modelPath?: string // local-sherpa: ONNX model directory
    language?: string
    apiKey?: string // or env var — see vendor table
    transport?: 'auto' | 'websocket' | 'http' // see "Transport" below (default 'auto')
  }
  tts?: {
    provider:
      | 'openai'
      | 'elevenlabs'
      | 'google'
      | 'cartesia'
      | 'fishaudio'
      | 'mistral'
      | 'gradium'
      | 'local-sherpa'
      | 'mock'
    model?: string
    modelPath?: string // local-sherpa: Piper/VITS directory
    voice?: string
    apiKey?: string
    transport?: 'auto' | 'websocket' | 'http' // see "Transport" below (default 'auto')
  }
  events?: {
    mode?: 'callback' | 'stream' | 'both' // default 'both'
  }
}
```

### STT/TTS vendors

Providers are **mix-and-match** per session. **Official API docs:** [`examples/shared/VOICE_VENDOR_REFERENCE.md`](../../examples/shared/VOICE_VENDOR_REFERENCE.md)

| Provider       | STT | TTS | Typical env var                                                         | API docs                                                                                                                                                                                                                                                                                                            |
| -------------- | --- | --- | ----------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `openai`       | ✓   | ✓   | `OPENAI_API_KEY`                                                        | [STT](https://platform.openai.com/docs/guides/speech-to-text) · [TTS](https://platform.openai.com/docs/guides/text-to-speech)                                                                                                                                                                                       |
| `deepgram`     | ✓   | ✓   | `DEEPGRAM_API_KEY`                                                      | [Listen](https://developers.deepgram.com/docs/live-streaming-audio) · [Speak](https://developers.deepgram.com/reference/text-to-speech/speak)                                                                                                                                                                       |
| `elevenlabs`   | ✓   | ✓   | `ELEVENLABS_API_KEY`                                                    | [Scribe STT](https://elevenlabs.io/docs/api-reference/speech-to-text/v-1-speech-to-text-realtime) · [TTS stream](https://elevenlabs.io/docs/api-reference/text-to-speech/stream)                                                                                                                                    |
| `cartesia`     | —   | ✓   | `CARTESIA_API_KEY`                                                      | [TTS WebSocket](https://docs.cartesia.ai/api-reference/tts/websocket) · [bytes](https://docs.cartesia.ai/api-reference/tts/bytes)                                                                                                                                                                                   |
| `fishaudio`    | ✓   | ✓   | `FISH_API_KEY`, optional `FISH_VOICE_ID`                                | [STT realtime (ElevenLabs-compatible socket, finals only)](https://docs.fish.audio/developer-guide/compat/migrate-from-elevenlabs) · [TTS HTTP](https://docs.fish.audio/api-reference/endpoint/openapi-v1/text-to-speech) · [WebSocket fallback](https://docs.fish.audio/api-reference/endpoint/websocket/tts-live) |
| `mistral`      | ✓   | ✓   | `MISTRAL_API_KEY`                                                       | [Realtime STT (partials + final)](https://docs.mistral.ai/studio/audio/speech-to-text/transcribe-in-realtime) · [TTS (SSE stream)](https://docs.mistral.ai/studio/audio/text-to-speech/generate-speech) · [Voices](https://docs.mistral.ai/studio/audio/text-to-speech/voices)                                      |
| `inworld`      | ✓   | —   | `INWORLD_API_KEY`                                                       | [Realtime STT (WebSocket)](https://docs.inworld.ai/api-reference/sttAPI/speechtotext/transcribe-stream-websocket)                                                                                                                                                                                                   |
| `soniox`       | ✓   | —   | `SONIOX_API_KEY`                                                        | [Real-time STT (WebSocket)](https://docs.soniox.com/api-reference/stt/websocket-api)                                                                                                                                                                                                                                |
| `speechify`    | ✓   | —   | `SPEECHIFY_API_KEY`                                                     | [Dictation (WebSocket, English only, private beta)](https://docs.speechify.ai/build/api-reference/v1/audio/dictation/ws)                                                                                                                                                                                            |
| `gradium`      | —   | ✓   | `GRADIUM_API_KEY`                                                       | [TTS (WebSocket)](https://docs.gradium.ai/api-reference/endpoint/tts-websocket) — a voice id is required                                                                                                                                                                                                            |
| `assemblyai`   | ✓   | —   | `ASSEMBLYAI_API_KEY`                                                    | [Streaming STT](https://www.assemblyai.com/docs/speech-to-text/streaming)                                                                                                                                                                                                                                           |
| `google`       | ✓   | ✓   | `GOOGLE_APPLICATION_CREDENTIALS`                                        | [STT](https://cloud.google.com/speech-to-text/docs) · [TTS](https://cloud.google.com/text-to-speech/docs)                                                                                                                                                                                                           |
| `groq`         | ✓   | ✓   | `GROQ_API_KEY`                                                          | [STT](https://console.groq.com/docs/speech-to-text) · [TTS](https://console.groq.com/docs/text-to-speech) — file STT, no live partials                                                                                                                                                                              |
| `azure`        | ✓   | ✓   | `AZURE_SPEECH_KEY`, `AZURE_SPEECH_REGION`, `AZURE_SPEECH_RESOURCE`      | [REST STT](https://learn.microsoft.com/azure/ai-services/speech-service/rest-speech-to-text-short) · [REST TTS](https://learn.microsoft.com/azure/ai-services/speech-service/rest-text-to-speech) — finals-only STT                                                                                                 |
| `aws`          | ✓   | ✓   | `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_REGION`              | [Transcribe stream](https://docs.aws.amazon.com/transcribe/latest/dg/streaming-setting-up.html) · [Polly](https://docs.aws.amazon.com/polly/latest/dg/API_SynthesizeSpeech.html)                                                                                                                                    |
| `local-sherpa` | ✓   | ✓   | `SHERPA_STT_MODEL_PATH`, `SHERPA_TTS_MODEL_PATH`, `SHERPA_STT_LANGUAGE` | [Sherpa-ONNX](https://k2-fsa.github.io/sherpa/onnx/) · [Models](https://github.com/k2-fsa/sherpa-onnx/releases/tag/asr-models)                                                                                                                                                                                      |
| `mock`         | ✓   | ✓   | _(none — use for CI/local)_                                             | —                                                                                                                                                                                                                                                                                                                   |

#### Transport

`stt.transport` / `tts.transport` choose how a cloud vendor is reached: `'websocket'`, `'http'` (streamed HTTP; HTTP/2 when the vendor negotiates it, otherwise HTTP/1.1) or `'auto'` (default, the vendor default listed in `@node-webrtc-rust/voice-catalog`). A value the vendor does not offer for that leg fails the config, naming the allowed values. Today's defaults are unchanged; they are measured against the vendors' live APIs in a later change.

| Vendor                           | TTS (default first)        | STT                                |
| -------------------------------- | -------------------------- | ---------------------------------- |
| `deepgram`                       | `websocket`, `http`        | `websocket`                        |
| `elevenlabs`                     | `http`, `websocket`        | `websocket`                        |
| `cartesia`                       | `websocket`, `http`        | — (no cloud STT)                   |
| `fishaudio`                      | `http`, `websocket`        | `websocket`                        |
| `mistral`                        | `http`                     | `websocket`, `http` (batch models) |
| `inworld`, `soniox`, `speechify` | —                          | `websocket`                        |
| `gradium`                        | `websocket`                | —                                  |
| `openai`                         | `http`                     | the model decides (`auto`)         |
| `assemblyai`                     | —                          | `websocket`                        |
| `groq`, `azure`, `aws`           | `http`                     | `http`                             |
| `google`                         | the voice decides (`auto`) | the model decides (`auto`)         |

Query the same lists in code with `ttsTransports(vendor)`, `sttTransports(vendor)`, `defaultTtsTransport(vendor)` and `defaultSttTransport(vendor)` from `@node-webrtc-rust/voice-catalog`.

Mistral STT: `transport` `auto` or unset follows the model. The batch transcription ids (`voxtral-mini-transcribe-3-1`, `voxtral-small-transcribe-3-1`) use `http` (one `POST /v1/audio/transcriptions` per utterance, no partials); the realtime ids use `websocket`. A realtime id with `http`, or a batch id with `websocket`, fails the config.

#### Internal vendors

`cluster-sherpa` is `@internal` (cloud runner transport only) and is not a public vendor.

Example pairings when a vendor only supports one direction:

```typescript
// Deepgram listen + Aura TTS (one API key)
stt: { provider: 'deepgram', model: 'nova-2', language: 'en' },
tts: { provider: 'deepgram', model: 'aura-asteria-en', voice: 'aura-asteria-en' },

// ElevenLabs Scribe + TTS (one API key)
stt: { provider: 'elevenlabs', model: 'scribe_v2_realtime', language: 'en' },
tts: { provider: 'elevenlabs', model: 'eleven_multilingual_v2', voice: '...' },

// AssemblyAI STT + OpenAI TTS (AssemblyAI is STT-only)
stt: { provider: 'assemblyai', model: 'universal-streaming-english' },
tts: { provider: 'openai', model: 'tts-1', voice: 'alloy' },
```

API keys via `apiKey` in config or env vars. Never logged or returned in speech events.

#### Local Sherpa-ONNX (`local-sherpa`) — free on-device STT + TTS

**Recommended when privacy and speech latency matter.** User speech is transcribed and agent replies synthesized on **your server** with Sherpa-ONNX — no cloud STT/TTS API keys or network round-trips.

Requires downloaded **Zipformer transducer** (STT) and **Piper/VITS** (TTS) directories.

| Variable                | Required      | Purpose                                                                                                                                              |
| ----------------------- | ------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------- |
| `SHERPA_STT_MODEL_PATH` | **Yes** (STT) | Path to extracted Zipformer STT directory                                                                                                            |
| `SHERPA_TTS_MODEL_PATH` | **Yes** (TTS) | Path to Piper/VITS directory (`tokens.txt`, `*.onnx`, `espeak-ng-data/`; lexicon models such as Melo use `lexicon.txt` instead of `espeak-ng-data/`) |
| `SHERPA_STT_LANGUAGE`   | No            | `stt.language` tag (inferred from path when omitted)                                                                                                 |
| `SHERPA_TTS_SPEAKER`    | No            | Piper speaker id for `tts.voice` (default `0`)                                                                                                       |

Automatic downloads (from repo root):

```bash
npm run download-stt --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa
npm run download-tts --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa
export SHERPA_STT_MODEL_PATH="$PWD/examples/voice-agent-local-sherpa/.models/sherpa-onnx-streaming-zipformer-en-kroko-2025-08-06"
export SHERPA_TTS_MODEL_PATH="$PWD/examples/voice-agent-local-sherpa/.models/vits-piper-en_US-amy-low"
```

Supported languages, bundle names, and unavailable locales (Hindi, Portuguese, Italian): [`examples/shared/VOICE_VENDOR_REFERENCE.md`](../../examples/shared/VOICE_VENDOR_REFERENCE.md#local-sherpa-onnx--multilingual-models). Full walkthrough: [`examples/voice-agent-local-sherpa/README.md`](../../examples/voice-agent-local-sherpa/README.md).

```typescript
stt: {
  provider: 'local-sherpa',
  language: process.env.SHERPA_STT_LANGUAGE ?? 'en',
  modelPath: process.env.SHERPA_STT_MODEL_PATH,
},
tts: {
  provider: 'local-sherpa',
  modelPath: process.env.SHERPA_TTS_MODEL_PATH,
  voice: process.env.SHERPA_TTS_SPEAKER ?? '0',
},
```

### Speech events

Three layers — **VAD activity**, **STT session / vendor feed**, and **text**:

| Event                                 | Source                            | Use in your agent                              |
| ------------------------------------- | --------------------------------- | ---------------------------------------------- |
| `vad_triggered`                       | VAD `SpeechStart`                 | STT listen opened; logging / `[speech]` traces |
| `user_stt_start` / `user_stt_end`     | STT session                       | Recognition session boundaries                 |
| `stt_stream_start` / `stt_stream_end` | STT vendor PCM gate               | Vendor feed on / off per utterance             |
| `user_stt_not_found`                  | C1 timeout (`sttListenTimeoutMs`) | VAD fired but no partial — no LLM turn         |
| `user_speaking_start`                 | VAD `SpeechStart`                 | User began talking (inbound voice activity)    |
| `user_speaking_end`                   | VAD + `sttGateHoldMs` (`gateStt`) | End-of-utterance hint (paired with final)      |
| `user_speech_partial`                 | STT                               | Live captions, semantic barge-in               |
| `user_speech_final`                   | STT (or C2 forced)                | **Primary LLM turn trigger**                   |
| `agent_speaking_start` / `end`        | TTS playback                      | UI / state machine                             |
| `barge_in`                            | Barge-in path (see below)         | Cancel agent TTS (after optional flush)        |
| `error`                               | Any                               | Vendor or pipeline failure                     |

Lifecycle detail: [VOICE-VAD-AND-BARGE-IN.md § STT utterance lifecycle](./VOICE-VAD-AND-BARGE-IN.md#stt-utterance-lifecycle-vad--stt-events).

User turns on the same session also expose **`utteranceId`** on `user_speaking_start` through `user_speech_final` (and on `user_language` when LID is enabled). Replay finals add `replay: true` and `replacesUtteranceId`.

### Mid-session STT/TTS language switch

Swap recognition or synthesis **without** renegotiating WebRTC:

| API                                      | Role                                                                                                                                                                       |
| ---------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `updateStt(config)`                      | New STT vendor/model/language; applies after the current utterance finalizes (or immediately when idle). Emits `stt_config_updated` (`language`, `modelPath`, `endpoint`). |
| `updateTts(config, { cancelInflight? })` | New TTS before the next `sendTextToTTS`; `cancelInflight: true` stops in-flight speech. Emits `tts_config_updated`.                                                        |
| `replayLastUtterance()`                  | Re-run the last finalized user PCM through the **new** STT so the triggering phrase is transcribed again (`user_speech_final` with `replay: true`).                        |

**LID does not auto-switch:** `user_language` from optional `languageId` is a hint only. Your application (or a host coordinator above `VoiceAgent`) must call `updateStt` / `updateTts` when you want a new locale or model. Auto-switch on LID is an **application policy** — not always-on in the SDK.

**Coordinator events:** `voice_language_switching`, `voice_language_changed`, and `voice_language_switch_failed` are typed for hosts that emit switch lifecycle on the same `speech_event` stream; native `VoiceAgent` emits `stt_config_updated` / `tts_config_updated` when configs apply.

Full timing, error cases, and flow diagram: [VOICE-API.md § Mid-session STT/TTS language and model switch](./VOICE-API.md#mid-session-stttts-language-and-model-switch). Headless mock check: `npm run start:replay-last-utterance --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa-multi-client`.

### VAD and barge-in

**Full guide:** [`VOICE-VAD-AND-BARGE-IN.md`](./VOICE-VAD-AND-BARGE-IN.md) — **energy vs Silero**, weight/comparison, use cases, defaults, when to tune.

**Quick start:** use `VOICE_AGENT_VAD_PRESET` (or omit `vad` and only set `gateStt: true` if you stream STT). Defaults: 250 ms min speech, 500 ms min silence, **`requireSttPartial: true`** (barge during agent TTS only after STT recognizes words), `sttGateHoldMs` 1000. See [VOICE-VAD-AND-BARGE-IN.md](./VOICE-VAD-AND-BARGE-IN.md#semantic-barge-in-requiresttpartial-default-true) and [STT flow fine-tuning](./VOICE-VAD-AND-BARGE-IN.md#stt-flow-fine-tuning-gatestt).

| Export                    | Use                                              |
| ------------------------- | ------------------------------------------------ |
| `VOICE_AGENT_VAD_PRESET`  | Recommended — `gateStt: true` + default barge-in |
| `DEFAULT_VOICE_AGENT_VAD` | Rust defaults (`gateStt: false`)                 |

Barge-in requires `vad.enabled` and `bargeIn.useVad` (both default `true`). With **`requireSttPartial: true`** (preset default), interrupt during **agent TTS** waits for a qualifying `user_speech_partial` before `barge_in` — coughs and tones alone do not cut playback. Set `requireSttPartial: false` for immediate energy-VAD barge (legacy). Set `useVad: false` and call `flushTts()` for manual interrupt only.

**Callback delivery:**

```typescript
agent.on('user_speech_final', (event) => {
  /* event.text */
})
agent.off('user_speech_final', handler)
```

**Stream delivery:**

```typescript
for await (const event of agent.speechEvents()) {
  switch (event.type) {
    case 'user_speech_final':
      await handleTurn(event.text!)
      break
    case 'barge_in':
      await cancelTurn()
      break
  }
}
```

Set `events.mode: 'both'` to use handlers and the iterator on the same session.

### Browser client over DataChannel

When the agent runs on Node and the user connects from a browser, mirror speech events and accept TTS requests on an `RTCDataChannel`:

```typescript
import {
  VOICE_CONTROL_CHANNEL_LABEL,
  wireVoiceAgentToDataChannel,
} from '@node-webrtc-rust/sdk/voice'

const dc = pc.createDataChannel(VOICE_CONTROL_CHANNEL_LABEL, { ordered: true })
dc.onopen = () => {
  wireVoiceAgentToDataChannel(agent, dc)
}
```

- `RTCDataChannel.nativeReady` resolves once the native channel exists. When you create the offer yourself, `await dc.nativeReady` after `createDataChannel` and before `createOffer`, so the offer includes the data channel (`m=application`). `pc.createOffer()` itself also waits (up to 5 s) for data channels whose native create is still in flight, so calling it right after `createDataChannel` is safe.
- **Server → client:** `{ type: 'speech_event', event: 'user_speech_final', text: '…' }` (STT, VAD, `barge_in`, …)
- **Client → server:** `{ type: 'speak', text: 'Hello' }` → `agent.sendTextToTTS(text)`

Full browser + Node demo: [`examples/voice-agent-browser`](../../examples/voice-agent-browser/README.md).

**Live vendors:** default is mock. Presets in [`examples/shared/voice-vendor-presets.ts`](../../examples/shared/voice-vendor-presets.ts) cover `openai`, `deepgram`, `elevenlabs`, `cartesia`, `fishaudio` (also `fishaudio-stt`), `mistral` (also `mistral-stt`), `inworld`, `soniox`, `speechify`, `gradium`, `assemblyai`, `google`, `groq`, `azure`, and `aws`. Browser demos: set `VOICE_VENDOR` + keys — see [`voice-agent-browser/README.md`](../../examples/voice-agent-browser/README.md). Streaming caveats (partials, Flux listen, Azure finals-only): [`VOICE_VENDOR_REFERENCE.md`](../../examples/shared/VOICE_VENDOR_REFERENCE.md#streaming-transport-matrix-voiceagent).

### API summary

| Method                                    | Description                                                          |
| ----------------------------------------- | -------------------------------------------------------------------- |
| `attach({ inboundTrack, outboundTrack })` | Bind one PC session                                                  |
| `start()`                                 | Start VAD/STT pipeline and inbound PCM loop                          |
| `stop()`                                  | Stop pipeline; ends `speechEvents()` iterator                        |
| `sendTextToTTS(text)`                     | Synthesize via TTS vendor → outbound track                           |
| `flushTts()`                              | Clear pending TTS (also used when `bargeIn.flushTts: false`)         |
| `on(type, fn)` / `off`                    | Callback handlers                                                    |
| `speechEvents()`                          | Async generator of all speech events                                 |
| `wireVoiceAgentToDataChannel(agent, dc)`  | Forward speech events + handle `{ type: 'speak' }` on a data channel |
| `updateStt(config)`                       | Mid-session STT swap (utterance boundary)                            |
| `updateTts(config, options?)`             | Mid-session TTS swap (next synthesis job)                            |
| `replayLastUtterance()`                   | Re-decode last utterance after STT swap                              |

### Examples and live vendor testing

From the repo root (after `npm run setup`):

| Command                                                                                                      | Purpose                                        |
| ------------------------------------------------------------------------------------------------------------ | ---------------------------------------------- |
| `npm run start:callback --workspace=@node-webrtc-rust/example-voice-agent`                                   | Mock vendors, `on()` handlers                  |
| `npm run start:stream --workspace=...`                                                                       | Mock vendors, `speechEvents()`                 |
| `npm run start:barge-in --workspace=...`                                                                     | VAD + `flushTts`                               |
| `npm run start --workspace=@node-webrtc-rust/example-voice-agent-browser`                                    | Browser mic + DataChannel events + TTS control |
| `OPENAI_API_KEY=sk-... npm run start:live:openai --workspace=@node-webrtc-rust/example-voice-agent-browser`  | Browser demo with live OpenAI STT/TTS          |
| `npm run start:live:deepgram` / `elevenlabs` / … `--workspace=@node-webrtc-rust/example-voice-agent-browser` | Live browser demo per vendor (see README)      |
| `OPENAI_API_KEY=sk-... npm run start:live:openai --workspace=...`                                            | Live OpenAI preset                             |
| `npm run start:live:deepgram` / `elevenlabs` / …                                                             | Per-vendor manual tests                        |

See [`examples/voice-agent/README.md`](../../examples/voice-agent/README.md) for env vars and track-direction notes.

**SDK live tests** (opt-in):

```bash
VOICE_LIVE_TEST=1 VOICE_LIVE_OPENAI=1 OPENAI_API_KEY=sk-... \
  npm run test --workspace=@node-webrtc-rust/sdk -- voice-live
```

Use **`mock`** providers for CI and learning the API. Live vendor HTTP/WebSocket runs in Rust `vendor-*` crates; default builds use stubs until optional `live` features are enabled.

---

## WebRTC core

Low-level transport for attaching `VoiceAgent` to browsers, telephony gateways, or Node peers:

```typescript
import { RTCPeerConnection, LocalAudioTrack, RemoteAudioTrack } from '@node-webrtc-rust/sdk'
import { SignalingServer, SignalingClient, autoNegotiate } from '@node-webrtc-rust/signaling'
```

**Recent APIs:** `addTransceiver`, `getTransceivers` / `getSenders` / `getReceivers`, `RTCRtpSender.replaceTrack`, `removeTrack`, `RemoteAudioTrack.readSample`, `getStats`, `setConfiguration`, `closeAsync()` (awaitable native cleanup; `close()` stays W3C-compatible).

Peer connection quick start: [root README](../../README.md#webrtc-core-and-conference).

PCM conventions (kick frame, 20 ms frames): [`@node-webrtc-rust/helpers/pcm`](../../packages/helpers/README.md#pcm-kick-frame) (also re-exported from [`examples/shared/pcm-streaming.ts`](../../examples/shared/pcm-streaming.ts)).

---

## Conference rooms

Multi-participant MCU mixing — separate from single-session `VoiceAgent`, but useful for group voice apps.

Conference APIs live under **`@node-webrtc-rust/sdk/conference`**. TypeScript manages room lifecycle and mute policy; Rust mixes Opus/PCM in `crates/conference`.

### Control plane vs data plane

| Layer         | Package / crate                  | Responsibility                              |
| ------------- | -------------------------------- | ------------------------------------------- |
| Control plane | `sdk/conference`                 | Room lifecycle, mute/kick, signaling bridge |
| Signaling     | `@node-webrtc-rust/signaling`    | WebSocket SDP/ICE relay                     |
| Data plane    | `bindings` → `crates/conference` | Peer connections, mixer graph               |

### Quick start

```typescript
import { createServer } from 'http'

import { ConferenceServer } from '@node-webrtc-rust/sdk/conference'
import { SignalingServer } from '@node-webrtc-rust/signaling'

const PORT = 3000
const httpServer = createServer()
const signaling = new SignalingServer({ server: httpServer, path: '/ws' })
await signaling.listen(PORT)

const conference = new ConferenceServer()
conference.attachSignaling({ url: `ws://127.0.0.1:${PORT}/ws` })

conference.on('participant-joined', ({ roomId, participantId }) => {
  console.log(`joined ${participantId} in ${roomId}`)
})

await conference.createRoom('demo', {
  maxParticipants: 16,
  iceServers: [{ urls: 'stun:stun.l.google.com:19302' }],
})
```

See [`examples/conference-room`](../../examples/conference-room/) for a browser demo.

### Mute modes

| Mode                  | API                                                      | Effect                                        |
| --------------------- | -------------------------------------------------------- | --------------------------------------------- |
| **Global mute**       | `muteParticipant(id, { scope: 'global' })`               | Target excluded from **all** listeners' mixes |
| **Listener mute**     | `muteParticipant(id, { scope: 'listener', listenerId })` | Only `listenerId` stops hearing `id`          |
| **Room-wide silence** | `setMixingEnabled(false)`                                | Mixer outputs silence; mute state preserved   |

### Authentication (production)

The library does not enforce roles. Gate admin actions in your app:

| Action                          | Recommended policy         |
| ------------------------------- | -------------------------- |
| Global mute / kick / mixing off | Admin / moderator only     |
| Listener-scoped mute            | Owning client (preference) |

### Events

`ConferenceServer` emits: `room-created`, `room-destroyed`, `participant-joined`, `participant-left`, `participant-kicked`, `participant-muted`, `mixing-enabled-changed`, `error`.

---

## Debug logging

```bash
WEBRTC_DEBUG=1 node your-agent.js
```

Traces SDK, bindings, and Rust core on stderr with `[webrtc-debug]` prefix.

---

## License

node-webrtc-rust is source-available under the [Business Source License 1.1](https://github.com/akirilyuk/node-webrtc-rust/blob/main/LICENSE), starting with version 0.14.0.

- You can build, run and sell your own applications and agents with it, commercially, in production.
- You cannot run a hosting platform for other people's applications or agents built with node-webrtc-rust (an "Agent Hosting Service") without a commercial license. Contact hello@voicethere.com for one.
- Using it through the VoiceThere platform is always allowed, including building and reselling services that run on VoiceThere.
- Each version converts to Apache License 2.0 four years after it is published.
- Versions 0.13.4 and earlier were published under the MIT License and remain MIT.

The LICENSE file is the binding text; this summary is not. Vendored third-party code keeps its own licenses, see THIRD_PARTY_NOTICES.md in the repository.

## Pre-warming ICE DNS

`prewarmIceServers(iceServers)` resolves STUN/TURN hostnames into the process-wide ICE resolve cache, so the first `RTCPeerConnection` created with those servers does no DNS lookup. A service calls it at boot and refreshes it while it lives. It returns `{ skipped: string[] }`, one notice per url that could not be resolved (a peer connection created now would drop that url); an empty list means every hostname is cached.

```ts
import { prewarmIceServers } from '@node-webrtc-rust/sdk'

const { skipped } = await prewarmIceServers([{ urls: 'stun:stun.l.google.com:19302' }])
```
