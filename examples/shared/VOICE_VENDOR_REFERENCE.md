# Voice STT/TTS vendor reference

Official API documentation for every speech provider supported by `@node-webrtc-rust/sdk/voice`.

**Streaming decisions** (what we implemented vs documented gaps) live in each crate README under `crates/vendor-*/README.md`.

Canonical machine-readable vendor allowlist: npm package **`@node-webrtc-rust/voice-catalog`** (`catalog/vendors.json` and `catalog/azure-tts-voices.json` in the library repo). [`voice-vendor-docs.ts`](./voice-vendor-docs.ts) derives README table helpers and doc links from that package — do not duplicate vendor rows by hand.  
Sherpa local model catalog (download scripts only): [`sherpa-local-model-catalog.json`](./sherpa-local-model-catalog.json).

---

## Speech-to-text (STT)

| Provider            | SDK id         | Default model (examples)                                                                                                                                                     | Official docs                                                                                                                                                                                       |
| ------------------- | -------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| OpenAI              | `openai`       | `whisper-1`                                                                                                                                                                  | [Speech to text](https://platform.openai.com/docs/guides/speech-to-text)                                                                                                                            |
| Deepgram            | `deepgram`     | `nova-2` / `nova-3` (listen `/v1`); `flux-general-*` (Flux `/v2/listen`)                                                                                                     | STT live WS `Results` + `interim_results` — [Live streaming](https://developers.deepgram.com/docs/live-streaming-audio) · Flux (`flux-general-*`) uses `/v2/listen` with server-side turn detection |
| ElevenLabs          | `elevenlabs`   | `scribe_v2_realtime` (STT); `scribe_v3_live` also accepted                                                                                                                   | [Realtime STT](https://elevenlabs.io/docs/api-reference/speech-to-text/v-1-speech-to-text-realtime) (`partial_transcript`, `committed_transcript`)                                                  |
| Fish Audio          | `fishaudio`    | `transcribe-2-pro` (STT)                                                                                                                                                     | [Realtime STT over the ElevenLabs-compatible socket](https://docs.fish.audio/developer-guide/compat/migrate-from-elevenlabs) (`committed_transcript` after a manual commit; no partials)            |
| Mistral             | `mistral`      | `voxtral-mini-transcribe-realtime-3-0` (STT); `voxtral-mini-transcribe-realtime-3-1` realtime; `voxtral-mini-transcribe-3-1` and `voxtral-small-transcribe-3-1` batch (http) | [Realtime transcription](https://docs.mistral.ai/studio/audio/speech-to-text/transcribe-in-realtime) (`transcription.text.delta` partials, `transcription.done` after `input_audio.end`)            |
| Inworld             | `inworld`      | catalog default (`inworld/inworld-stt-1.5`; also `inworld/inworld-stt-1`)                                                                                                    | [Streaming STT WebSocket](https://docs.inworld.ai/api-reference/sttAPI/speechtotext/transcribe-stream-websocket) · [Languages](https://docs.inworld.ai/stt/languages)                               |
| Soniox              | `soniox`       | catalog default (`stt-rt-v6`; also `stt-rt-v5`)                                                                                                                              | [WebSocket API](https://docs.soniox.com/api-reference/stt/websocket-api) · [Models](https://docs.soniox.com/stt/models)                                                                             |
| Speechify           | `speechify`    | catalog default (`homer-1.0`; English only)                                                                                                                                  | [Dictation WebSocket](https://docs.speechify.ai/build/api-reference/v1/audio/dictation/ws) (private beta)                                                                                           |
| Google Cloud        | `google`       | `latest_long` (REST); `chirp_3` / `chirp_2` (V2 streaming)                                                                                                                   | V2 `StreamingRecognize` + `interim_results` — [Chirp 3](https://docs.cloud.google.com/speech-to-text/docs/models/chirp-3) · [Speech-to-Text](https://cloud.google.com/speech-to-text/docs)          |
| AssemblyAI          | `assemblyai`   | `universal-streaming-english`                                                                                                                                                | v3 WS `Turn` events — [Streaming STT](https://www.assemblyai.com/docs/speech-to-text/streaming)                                                                                                     |
| Groq                | `groq`         | `whisper-large-v3-turbo`                                                                                                                                                     | [Speech to text](https://console.groq.com/docs/speech-to-text) — **file multipart only** (no live socket in Groq docs)                                                                              |
| Azure AI Speech     | `azure`        | `conversation` (REST short audio)                                                                                                                                            | [REST short STT](https://learn.microsoft.com/en-us/azure/ai-services/speech-service/rest-speech-to-text-short) — **final `DisplayText` only** (no partials)                                         |
| AWS                 | `aws`          | `en-US` (language code)                                                                                                                                                      | [Transcribe streaming](https://docs.aws.amazon.com/transcribe/latest/dg/streaming-setting-up.html) — SDK `StartStreamTranscription` partials + finals                                               |
| Sherpa-ONNX (local) | `local-sherpa` | `sherpa-onnx-streaming-zipformer-en-kroko-2025-08-06`                                                                                                                        | [Sherpa-ONNX](https://k2-fsa.github.io/sherpa/onnx/) · [Pre-trained models](https://github.com/k2-fsa/sherpa-onnx/releases/tag/asr-models)                                                          |
| Mock                | `mock`         | _(deterministic test harness)_                                                                                                                                               | [`crates/vendor-mock`](../../crates/vendor-mock/)                                                                                                                                                   |

### Local Sherpa-ONNX — free on-device STT (recommended)

**`local-sherpa` is the supported free STT path** — open-weight Sherpa-ONNX models run in Rust on your server. We encourage this flow when you control the worker:

- **Privacy:** user microphone audio is **not** streamed to third-party STT APIs (OpenAI, Deepgram, Google, etc.); only your WebRTC path and local inference see the PCM.
- **Latency:** no cloud STT HTTP/WebSocket round-trip — partial and final transcripts come from in-process `OnlineRecognizer`.
- **Cost:** no STT API keys or per-minute billing after you download model weights.

Example: [`voice-agent-local-sherpa`](../voice-agent-local-sherpa/README.md). Use cloud STT vendors above when you need a language or feature not covered by the local catalog.

On-device STT uses **streaming Zipformer transducer** bundles (encoder + decoder + joiner + `tokens.txt`). Weights are **not** bundled in npm — download via the example scripts below.

| Language              | Lang id     | npm download script                 | Sherpa bundle                                           |
| --------------------- | ----------- | ----------------------------------- | ------------------------------------------------------- |
| English (default)     | `en`        | `download-stt` or `download-stt:en` | `…-en-kroko-2025-08-06`                                 |
| English (2023 legacy) | `en-legacy` | `download-stt:en-legacy`            | `…-en-2023-06-26`                                       |
| Spanish               | `es`        | `download-stt:es`                   | `…-es-kroko-2025-08-06`                                 |
| French                | `fr`        | `download-stt:fr`                   | `…-fr-kroko-2025-08-06`                                 |
| German                | `de`        | `download-stt:de`                   | `…-de-kroko-2025-08-06`                                 |
| Chinese (Mandarin)    | `zh`        | `download-stt:zh`                   | `…-zh-int8-2025-06-30`                                  |
| Japanese              | `ja`        | `download-stt:ja`                   | `…-ar_en_id_ja_ru_th_vi_zh-2025-02-10` (multilingual)   |
| Arabic                | `ar`        | `download-stt:ar`                   | same multilingual bundle — set `SHERPA_STT_LANGUAGE=ar` |
| Russian               | `ru`        | `download-stt:ru`                   | `…-small-ru-vosk-int8-2025-08-16`                       |
| Bengali (South Asia)  | `bn`        | `download-stt:bn`                   | `…-bn-vosk-2026-02-09`                                  |
| Hindi                 | `hi`        | `download-stt:hi`                   | _No streaming Zipformer in official releases yet_       |
| Portuguese            | `pt`        | `download-stt:pt`                   | _Not available for `local-sherpa` yet_                  |
| Italian               | `it`        | `download-stt:it`                   | _Not available for `local-sherpa` yet_                  |

List every entry (including unavailable ones with notes):

```bash
npm run download-stt:list --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa
```

Download and configure (example — German):

```bash
npm run download-stt:de --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa
export SHERPA_STT_MODEL_PATH="$PWD/examples/voice-agent-local-sherpa/.models/sherpa-onnx-streaming-zipformer-de-kroko-2025-08-06"
export SHERPA_STT_LANGUAGE=de   # optional — inferred from model path when omitted
```

| Env var                 | Required | Purpose                                                                 |
| ----------------------- | -------- | ----------------------------------------------------------------------- |
| `SHERPA_STT_MODEL_PATH` | **Yes**  | Directory with `tokens.txt` and encoder/decoder/joiner `.onnx` files    |
| `SHERPA_STT_LANGUAGE`   | No       | Sets `stt.language` (must match bundle; required for multilingual pack) |

**Hindi / Portuguese / Italian:** Sherpa publishes some languages only in non–Zipformer bundles (e.g. `sherpa-onnx-cohere-transcribe-2-pro4-lang-int8-2026-04-01`), which are not wired to `local-sherpa` yet. Use cloud STT ([`voice-agent-browser`](../voice-agent-browser/README.md)) or Bengali (`bn`) as a South Asian alternative. **Future:** offline Sherpa STT plan — [`docs/offline-sherpa-stt-plan.md`](../../docs/offline-sherpa-stt-plan.md).

---

## Text-to-speech (TTS)

| Provider            | SDK id         | Default model (examples)                                                                                                                                            | Official docs                                                                                                                                                                                                                                                                                                                                                                                                                          |
| ------------------- | -------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| OpenAI              | `openai`       | `tts-1`                                                                                                                                                             | [Text to speech](https://platform.openai.com/docs/guides/text-to-speech) — chunked PCM or SSE (`speech.audio.delta`)                                                                                                                                                                                                                                                                                                                   |
| Deepgram            | `deepgram`     | `aura-asteria-en` (Aura `/v1`); `flux-haley-en` (Flux `/v2`)                                                                                                        | Aura REST + WS; Flux REST + WS (`SpeechStarted`, `SpeechMetadata`) — [Aura speak](https://developers.deepgram.com/reference/text-to-speech/speak) · [Flux TTS](https://developers.deepgram.com/docs/flux-tts/overview)                                                                                                                                                                                                                 |
| ElevenLabs          | `elevenlabs`   | `eleven_multilingual_v2` (also `eleven_v4`, `eleven_v4_turbo`: Text to Dialogue socket, websocket transport only)                                                   | HTTP `/stream` + WS `stream-input` (**not** `eleven_v3`) — [Stream API](https://elevenlabs.io/docs/api-reference/text-to-speech/stream) · [Realtime WS](https://elevenlabs.io/docs/eleven-api/guides/how-to/websockets/realtime-tts)                                                                                                                                                                                                   |
| Google Cloud        | `google`       | `en-US-Neural2-A` (batch); `en-US-Chirp3-HD-*` (streaming)                                                                                                          | REST `text:synthesize` or `StreamingSynthesize` (Chirp 3 HD only) — [Streaming TTS](https://docs.cloud.google.com/text-to-speech/docs/create-audio-text-streaming) · [Voices](https://cloud.google.com/text-to-speech/docs/voices)                                                                                                                                                                                                     |
| Cartesia            | `cartesia`     | `sonic-3`                                                                                                                                                           | WS `chunk` / `done` + `/tts/bytes` fallback — [WebSocket](https://docs.cartesia.ai/api-reference/tts/websocket) · [Bytes](https://docs.cartesia.ai/api-reference/tts/bytes)                                                                                                                                                                                                                                                            |
| Fish Audio          | `fishaudio`    | `drama-3` (also `s3-pro`, `s3-pro-free`)                                                                                                                            | Chunked HTTP `/v1/tts` + WS `/v1/tts/live` (MessagePack) fallback — [HTTP](https://docs.fish.audio/api-reference/endpoint/openapi-v1/text-to-speech) · [WebSocket](https://docs.fish.audio/api-reference/endpoint/websocket/tts-live) · [Drama 3](https://docs.fish.audio/features/text-to-speech/drama-3)                                                                                                                             |
| Mistral             | `mistral`      | `voxtral-mini-tts-3-0` (also `voxtral-mini-tts-3`, `voxtral-mini-tts-3-1`; `voxtral-mini-tts-realtime-3-0` is accepted but was not served to our key on 2026-10-21) | `POST /v1/audio/speech` with `stream: true`, SSE `speech.audio.delta` (WAV) — [Generate speech](https://docs.mistral.ai/studio/audio/text-to-speech/generate-speech) · [Stream speech](https://docs.mistral.ai/studio/audio/text-to-speech/stream-speech) · [Voices](https://docs.mistral.ai/studio/audio/text-to-speech/voices)                                                                                                       |
| Gradium             | `gradium`      | catalog default (`default`; also `gradium-tts-beta-202611`); a `voice` id is required                                                                               | [TTS WebSocket](https://docs.gradium.ai/api-reference/endpoint/tts-websocket) · [Voices](https://docs.gradium.ai/api-reference/endpoint/get-voices)                                                                                                                                                                                                                                                                                    |
| Groq                | `groq`         | `canopylabs/orpheus-v1-english`                                                                                                                                     | [TTS](https://console.groq.com/docs/text-to-speech) — full-body WAV (`POST …/audio/speech`); no documented progressive stream                                                                                                                                                                                                                                                                                                          |
| Azure AI Speech     | `azure`        | `en-US-JennyNeural` (voice ShortName; **761** voices in matrix)                                                                                                     | [REST TTS](https://learn.microsoft.com/en-us/azure/ai-services/speech-service/rest-text-to-speech) · [Language support TTS](https://learn.microsoft.com/en-us/azure/ai-services/speech-service/language-support?tabs=tts) · [GET voices/list](https://learn.microsoft.com/en-us/azure/ai-services/speech-service/rest-text-to-speech#get-a-list-of-voices) — SSML full-body PCM; hardcoded list = language-support snapshot 2026-09-28 |
| AWS                 | `aws`          | `Joanna` (Polly neural voice)                                                                                                                                       | Polly `SynthesizeSpeech` PCM — [API](https://docs.aws.amazon.com/polly/latest/dg/API_SynthesizeSpeech.html). **`StartSpeechSynthesisStream`** (generative) **not** implemented                                                                                                                                                                                                                                                         |
| Sherpa-ONNX (local) | `local-sherpa` | `vits-piper-en_US-amy-low`                                                                                                                                          | [Sherpa TTS](https://k2-fsa.github.io/sherpa/onnx/tts/index.html) · [TTS models](https://github.com/k2-fsa/sherpa-onnx/releases/tag/tts-models)                                                                                                                                                                                                                                                                                        |
| Mock                | `mock`         | _(deterministic test harness)_                                                                                                                                      | [`crates/vendor-mock`](../../crates/vendor-mock/)                                                                                                                                                                                                                                                                                                                                                                                      |

---

### Mistral STT transport

`stt.transport` `auto` or unset follows the model: the batch ids (`voxtral-mini-transcribe-3-1`, `voxtral-small-transcribe-3-1`) use `http` (one `POST /v1/audio/transcriptions` per utterance, no partials), the realtime ids use `websocket`. An explicit transport the model cannot use (`http` on a realtime id, `websocket` on a batch id) fails the config.

### ElevenLabs Eleven v4

`eleven_v4` and `eleven_v4_turbo` are served only by the Text to Dialogue socket (`/v1/text-to-dialogue/stream-input`). They need the `websocket` transport; `http` is a config error. `scribe_v3_live` is a second realtime STT model on the same Scribe socket.

### Mistral voices

Pick a voice with `voice` / `MISTRAL_VOICE_ID`. The 36 Voxtral 3 presets (`voice_478` Sheila is the default) are listed in the voice catalog as `ttsPresetVoices` (`id`, `name`, `language`) for a voice picker; the list is a suggestion, not a validation list. Voxtral 2 presets (for example `gb_jane_neutral`) and workspace or cloned voice ids also work. An unknown id returns Mistral's 404 as a named error.

## Streaming transport matrix (VoiceAgent)

How each vendor maps to **`user_speech_partial`** and progressive TTS playback. Matrices live in `crates/vendor-*/src/matrix.rs` (and `tts_matrix.rs` for Deepgram).

### STT — partials vs finalize-only

| Provider       | Transport (documented)                                                           | `user_speech_partial`                                                                     | Notes                                                                                                                                                                                                                                     |
| -------------- | -------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `openai`       | File JSON / file SSE / Realtime WS                                               | Model-dependent                                                                           | File models: partials only on SSE or Realtime; `whisper-1` is finalize-only file JSON                                                                                                                                                     |
| `deepgram`     | `wss://…/v1/listen` (`nova-2`, `nova-3`); `wss://…/v2/listen` (`flux-general-*`) | Yes (`interim_results`)                                                                   | Flux models turn-detect on the server: `flux-general-*` use `/v2/listen`                                                                                                                                                                  |
| `elevenlabs`   | Scribe v2 Realtime WS (`scribe_v3_live` also)                                    | Yes                                                                                       | `partial_transcript` / `committed_transcript`                                                                                                                                                                                             |
| `fishaudio`    | `wss://…/compat/elevenlabs/v1/speech-to-text/realtime`                           | **No**                                                                                    | Manual commit after VAD end; one final per commit. Use `vad.gateStt: true` (billed for streamed audio)                                                                                                                                    |
| `mistral`      | `wss://api.mistral.ai/v1/audio/transcriptions/realtime`                          | Yes (`transcription.text.delta`)                                                          | One session per utterance; `input_audio.end` then `transcription.done` is the final. Use `vad.gateStt: true` (billed per streamed minute)                                                                                                 |
| `inworld`      | `wss://api.inworld.ai/stt/v1/transcribe:streamBidirectional`                     | Yes (`isFinal: false` interims)                                                           | Final only after the client's `endTurn`; `finalize` waits at most 5 s                                                                                                                                                                     |
| `soniox`       | `wss://stt-rt.soniox.com/transcribe-websocket`                                   | Yes (non-final tokens)                                                                    | No endpoint detection; `finalize` ends the utterance, an unanswered one closes after 5 s                                                                                                                                                  |
| `speechify`    | `wss://api.speechify.ai/v1/audio/dictation/ws`                                   | No (finals only; the docs send the `dictation.partial` preview only for a long dictation) | English only; `dictation.done` is the final, waited for at most 7 s; private beta                                                                                                                                                         |
| `google`       | V2 `StreamingRecognize` or V1 REST                                               | Chirp streaming yes; `latest_long` REST finalize-only                                     | V2 recognizer path required for Chirp streaming                                                                                                                                                                                           |
| `assemblyai`   | v3 streaming WS                                                                  | Yes (`Turn`)                                                                              | STT-only vendor                                                                                                                                                                                                                           |
| `groq`         | Multipart `POST …/transcriptions` on VAD end                                     | **No**                                                                                    | No Groq live listen socket in public docs                                                                                                                                                                                                 |
| `azure`        | REST short audio                                                                 | **No**                                                                                    | Final `DisplayText` only. MS documents a conversation WebSocket URL and Voice Live realtime, but official STT guidance uses the Speech SDK; short-audio REST does not publish raw SDK frame protocols — **not implemented** in this crate |
| `aws`          | Transcribe streaming (AWS SDK)                                                   | Yes                                                                                       | Language code as `model`                                                                                                                                                                                                                  |
| `local-sherpa` | In-process Zipformer                                                             | Yes                                                                                       | No network                                                                                                                                                                                                                                |
| `mock`         | In-process                                                                       | Optional                                                                                  | Test harness                                                                                                                                                                                                                              |

### TTS — progressive vs full-body

| Provider       | Default progressive path                        | Full-body fallback            | Notes                                                                                                                                                                                     |
| -------------- | ----------------------------------------------- | ----------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `openai`       | Chunked PCM (`stream_format=audio`)             | Yes                           | SSE (`speech.audio.delta`) for supported models                                                                                                                                           |
| `deepgram`     | Aura/Flux REST or WS speak                      | Yes                           | Route `aura-*` → `/v1/speak`, `flux-*` → `/v2/speak`                                                                                                                                      |
| `elevenlabs`   | HTTP `/stream`                                  | Yes (`eleven_v3`)             | WS `stream-input` implemented; not for `eleven_v3`; `eleven_v4*` use the Text to Dialogue socket (`/v1/text-to-dialogue/stream-input`), websocket transport only (http is a config error) |
| `google`       | `StreamingSynthesize` (Chirp 3 HD)              | `text:synthesize` for Neural2 | Progressive only on documented streaming voices                                                                                                                                           |
| `cartesia`     | WebSocket contexts                              | `/tts/bytes`                  |                                                                                                                                                                                           |
| `fishaudio`    | Chunked HTTP `/v1/tts`                          | WebSocket `/v1/tts/live`      |                                                                                                                                                                                           |
| `mistral`      | SSE `/v1/audio/speech` (`stream: true`)         | —                             | No text-streaming socket; WAV header decoded, 24 kHz mono upsampled                                                                                                                       |
| `gradium`      | WebSocket `wss://api.gradium.ai/api/speech/tts` | —                             | One socket per synthesis; `voice` required; 48 kHz PCM                                                                                                                                    |
| `groq`         | —                                               | WAV response                  | Drains full response then frames for outbound track                                                                                                                                       |
| `azure`        | —                                               | REST SSML                     |                                                                                                                                                                                           |
| `aws`          | —                                               | Polly `SynthesizeSpeech`      | No Polly generative stream                                                                                                                                                                |
| `local-sherpa` | In-process Piper/VITS                           | —                             |                                                                                                                                                                                           |
| `mock`         | —                                               | Instant test audio            |                                                                                                                                                                                           |

### Dual-role vendors (STT + TTS in one SDK id)

| SDK id       | Example pairing (single API key where possible)  |
| ------------ | ------------------------------------------------ |
| `deepgram`   | `nova-2` listen + `aura-asteria-en` speak        |
| `elevenlabs` | `scribe_v2_realtime` + `eleven_multilingual_v2`  |
| `openai`     | `whisper-1` / `gpt-4o-mini-transcribe` + `tts-1` |
| `google`     | Chirp / `latest_long` + Neural2 or Chirp3 HD TTS |
| `groq`       | `whisper-large-v3-turbo` + Orpheus TTS           |
| `azure`      | REST STT + REST TTS (same speech key/region)     |
| `aws`        | Transcribe streaming + Polly neural              |

---

## Product home pages

| Provider             | Home                                                          |
| -------------------- | ------------------------------------------------------------- |
| OpenAI               | https://platform.openai.com/docs                              |
| Deepgram             | https://developers.deepgram.com/                              |
| ElevenLabs           | https://elevenlabs.io/docs                                    |
| Cartesia             | https://docs.cartesia.ai/                                     |
| Fish Audio           | https://docs.fish.audio/                                      |
| Mistral              | https://docs.mistral.ai/studio/audio                          |
| Inworld              | https://docs.inworld.ai/                                      |
| Soniox               | https://docs.soniox.com/                                      |
| Speechify            | https://docs.speechify.ai/                                    |
| Gradium              | https://docs.gradium.ai/                                      |
| AssemblyAI           | https://www.assemblyai.com/docs                               |
| Google Cloud Speech  | https://cloud.google.com/speech-to-text                       |
| Google Cloud TTS     | https://cloud.google.com/text-to-speech                       |
| Groq                 | https://console.groq.com/docs                                 |
| Azure AI Speech      | https://learn.microsoft.com/azure/ai-services/speech-service/ |
| AWS Transcribe/Polly | https://docs.aws.amazon.com/transcribe/                       |
| Sherpa-ONNX          | https://github.com/k2-fsa/sherpa-onnx                         |

---

## Where this is used in the repo

| Location                                                                      | Purpose                                          |
| ----------------------------------------------------------------------------- | ------------------------------------------------ |
| [`voice-vendor-presets.ts`](./voice-vendor-presets.ts)                        | Live cloud demo configs                          |
| [`sherpa-local-model-catalog.json`](./sherpa-local-model-catalog.json)        | Pinned Sherpa bundles + download script metadata |
| [`voice-agent/README.md`](../voice-agent/README.md)                           | Node loopback live demos                         |
| [`voice-agent-browser/README.md`](../voice-agent-browser/README.md)           | Browser + cloud vendors                          |
| [`voice-agent-local-sherpa/README.md`](../voice-agent-local-sherpa/README.md) | Browser + local Sherpa + per-language downloads  |
| [`packages/sdk/README.md`](../../packages/sdk/README.md)                      | SDK voice API                                    |

When adding a vendor, update **`packages/voice-catalog/catalog/vendors.json`** (and rebuild/publish `@node-webrtc-rust/voice-catalog`), then refresh narrative notes in this file.  
When adding a Sherpa STT language, update **`sherpa-local-model-catalog.json`**, the example `package.json` scripts, and this file.  
When adding a Sherpa TTS voice, update **`sherpa-tts-model-catalog.json`**, `download-tts:*` scripts, and this file.
