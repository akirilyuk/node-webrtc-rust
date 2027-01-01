# Voice API reference (`@node-webrtc-rust/sdk/voice`)

TypeScript surface for the Rust speech pipeline (`node-webrtc-rust-speech`). For tuning VAD, barge-in, and `gateStt`, see [VOICE-VAD-AND-BARGE-IN.md](./VOICE-VAD-AND-BARGE-IN.md). For Sherpa E2E harness timing (`AgentSpeakingEndLatch`), see [examples/voice-agent-local-sherpa/ROUNDTRIP.md](../../examples/voice-agent-local-sherpa/ROUNDTRIP.md#harness-playback-timing-agentspeakingendlatch).

## Import

```typescript
import {
  VoiceAgent,
  VOICE_AGENT_VAD_PRESET,
  DEFAULT_VOICE_AGENT_VAD,
  SPEECH_EVENT_TYPE,
  wireVoiceAgentToDataChannel,
  forwardVoiceAgentSpeechToDataChannel,
} from '@node-webrtc-rust/sdk/voice'
```

## `VoiceAgent`

One instance per WebRTC conversation (one inbound + one outbound audio track).

| Method                                    | Description                                                                                                                                                                        |
| ----------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `constructor(config?)`                    | Builds native agent; optional `VoiceAgentConfig`.                                                                                                                                  |
| `attach({ inboundTrack, outboundTrack })` | Binds `RemoteAudioTrack` (user mic) and `LocalAudioTrack` (agent TTS out).                                                                                                         |
| `start()`                                 | Starts STT vendor, TTS drain worker, and inbound `readSample` → `processInboundPcm` loop.                                                                                          |
| `stop()`                                  | Stops STT and inbound loop.                                                                                                                                                        |
| `sendTextToTTS(text, options?)`           | Synthesizes and enqueues PCM on outbound track (20 ms frames). Options: `nonBlocking`, `interruptible`, `replyId` ([below](#sendtexttotts-options-and-non-interruptible-speech)).  |
| `flushTts()`                              | Clears pending TTS (manual barge / cancel).                                                                                                                                        |
| `waitTtsPlaybackIdle()`                   | Blocks until outbound queue drained and `agent_speaking` false (prefer events in app code).                                                                                        |
| `on(event, listener)`                     | Subscribe: event name or `'speech'` for all types.                                                                                                                                 |
| `off(event, listener)`                    | Unsubscribe.                                                                                                                                                                       |
| `speechEvents()`                          | Async iterator (`events.mode: 'stream'` or `'both'`). **Agent TTS events only on this agent’s stream** — not on the remote peer’s listener.                                        |
| `updateStt(config)`                       | Queue a new STT vendor config; applies at utterance boundary (or immediately when idle). See [Mid-session language / model switch](#mid-session-stttts-language-and-model-switch). |
| `updateTts(config, options?)`             | Queue a new TTS vendor config before the next `sendTextToTTS` job; optional `cancelInflight`. Same section.                                                                        |
| `replayLastUtterance()`                   | Re-decode the last finalized utterance with the current STT after a swap. Same section. Max age: `config.replay.maxAgeMs` (default 10 s, cap 120 s).                               |
| `beginSttHold({ mode, maxBufferMs? })`    | Stop feeding/polling the current STT and buffer user audio while a slow STT swap (cold pool) completes. See [STT hold](#stt-hold-slow-stt-swap).                                   |
| `releaseSttHold({ replay })`              | After `updateStt`: decode the held audio through the new STT (`replay: true`) or drop it. Same section.                                                                            |
| `cancelSttHold()`                         | Switch failed: resume the old STT, feeding it the buffered audio. Same section.                                                                                                    |

### Lifecycle

```text
new VoiceAgent(config)
  → attach(inbound, outbound)
  → start()
  → [ readSample loop → processInboundPcm ]
  → sendTextToTTS / flushTts
  → stop()
```

### `sendTextToTTS` options and non-interruptible speech

```typescript
await agent.sendTextToTTS(text, { nonBlocking?: boolean, interruptible?: boolean, replyId?: string })
```

**Call order:** replies are queued and played in the order `sendTextToTTS` was called (FIFO), also for concurrent calls that are not awaited one by one. The queue place is taken synchronously at call time. `flushTts()` (and a barge-in flush or `stop()`) cancels every call made before it, queued, still on its way to the queue, or taken by the synthesis worker but not started yet, with `TTS cancelled`; calls made after it are kept. A reply whose synthesis already started is cut off instead: its call resolves without an error and the reply gets an interrupted `agent_reply_end`. A call reaches the queue at once, also while another reply is being synthesized, so a `nonBlocking` call resolves without waiting for an earlier synthesis.

Rust: `send_text_to_tts_with_options(text, SendTextToTtsOptions { non_blocking, interruptible, reply_id })`. In Rust the queue place is taken when the returned future is first polled; to fix the order of concurrent sends, take the places synchronously with `reserve_tts_send_for_reply(reply_id)` (or `reserve_tts_send()` for a send without a reply id) and pass each ticket to `send_text_to_tts_reserved(ticket, text, options)`; `options.reply_id` must equal the ticket's reply id, otherwise the call fails with a config error. A flush that cancels a send before it is queued emits that reply's `agent_reply_end` after the queued replies' ends. `begin_flush_tts()` + `flush_tts_from(cut)` split a flush the same way. `SendTextToTtsOptions::default()` and the plain `sendTextToTTS(text)` call keep the old behavior (`interruptible: true`).

With **`interruptible: false`** the utterance is protected while it synthesizes and plays, for example a "please wait" message spoken while the user is still talking:

- VAD barge-in and STT-partial (semantic) barge-in do **not** flush or cancel it. No `barge_in` and no `agent_speaking_end` is emitted for the suppressed barge; `vad_triggered`, `user_speaking_*` and STT events keep flowing as usual.
- Jobs queued after it stay interruptible. A barge-in that happens while they play flushes them as usual. A barge-in that happened while the protected job played is not replayed afterwards.
- An explicit host cancel still stops it: `flushTts()`, `stop()`, `updateTts(config, { cancelInflight: true })`.

With **`replyId`** the reply is tagged for per-reply events (see `agent_reply_start` / `agent_reply_end` below). Use a unique id per call. Replies sent without it behave as before and emit none of these events.

## `synthesizeTts`

One-shot text-to-speech without a session: runs the same vendor code as `VoiceAgent` and returns the audio.

```ts
import { synthesizeTts, SynthesizeTtsError } from '@node-webrtc-rust/sdk/voice'

try {
  const { pcm, sampleRate, channels } = await synthesizeTts(
    { provider: 'openai', apiKey, voice: 'alloy' },
    'Hello there',
    10_000, // timeoutMs, default 15000
  )
  // pcm: mono s16le at 24000 Hz (sampleRate 24000, channels 1)
} catch (error) {
  if (error instanceof SynthesizeTtsError) console.log(error.code)
}
```

- `text` is 1 to 1000 characters.
- The vendor key goes in `config.apiKey` (never read from the environment by the caller's choice); error messages never contain it.
- `error.code` is one of `invalid_input`, `vendor_rate_limited`, `vendor_key_invalid`, `vendor_timeout` (the call did not finish within `timeoutMs`) or `vendor_error`. The rate-limit and key codes are set when the vendor error carries the HTTP status (429; 401 or 403): OpenAI, Azure, Groq, Deepgram, ElevenLabs, Cartesia, Fish Audio and Mistral do. Google and AWS errors, and any other failure, are `vendor_error`.
- Native name: `synthesizeTts` in `@node-webrtc-rust/bindings`; it rejects with a message starting `<code>: `, which the SDK wrapper turns into `error.code`.

## `transcribePcm`

One-shot speech-to-text without a session, for recorded audio such as a voice note: takes the same STT config as `VoiceAgent` and returns the whole transcript.

```ts
import { transcribePcm, TranscribePcmError } from '@node-webrtc-rust/sdk/voice'

try {
  const { text, language, durationMs } = await transcribePcm(
    { provider: 'openai', apiKey, model: 'whisper-1' },
    pcm, // Int16Array or Buffer, mono s16le
    48000, // sampleRate of pcm
    { timeoutMs: 30_000, language: 'en' }, // defaults: 60000 ms, config.language
  )
} catch (error) {
  if (error instanceof TranscribePcmError) console.log(error.code)
}
```

- `pcm` is mono 16-bit at `sampleRate` (8000 to 48000 Hz), at most 10 minutes. It is resampled to 16 kHz, sent without real-time pacing and finalized so every sample is decoded (the local Sherpa recognizer pads from its own chunk grid). Several final segments are joined with spaces.
- Supported vendors: `local-sherpa`, `openai` (file transcription models such as `whisper-1`), `groq`, `azure` (clips up to 60 s, the limit of its short-audio API; longer clips are `invalid_input`).
- `deepgram`, `elevenlabs`, `fishaudio`, `mistral`, `google`, `assemblyai`, `aws` and OpenAI realtime models are reached only through a realtime streaming socket, so they reject with `unsupported_vendor` instead of streaming a long clip at real time.
- `language` in the result is the language the recognizer was configured with (from `options.language` or `config.language`), not a detected one.
- `error.code` is one of `invalid_input` (empty, odd-length, over 10 minutes, unsupported rate, or a config the vendor rejects), `vendor_rate_limited`, `vendor_key_invalid`, `vendor_timeout` (not finished within `timeoutMs`), `vendor_error` or `unsupported_vendor`. Error messages never contain the api key.
- Native name: `transcribePcm` in `@node-webrtc-rust/bindings`; it rejects with a message starting `<code>: `, which the SDK wrapper turns into `error.code`.

## Speech events

| `SpeechEventType`              | When emitted                                                                                                                               | Typical use                                                                                                                                                                                                                                                                                                                                 |
| ------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `user_speaking_start`          | VAD `SpeechStart`                                                                                                                          | UI “listening” indicator                                                                                                                                                                                                                                                                                                                    |
| `user_speaking_end`            | End of user turn — see **gateStt** below                                                                                                   | End-of-utterance hint (not always first silence gap)                                                                                                                                                                                                                                                                                        |
| `user_speech_partial`          | STT streaming                                                                                                                              | Live captions, semantic barge-in                                                                                                                                                                                                                                                                                                            |
| `user_speech_final`            | STT utterance closed                                                                                                                       | **Primary LLM turn trigger**                                                                                                                                                                                                                                                                                                                |
| `agent_speaking_start`         | First TTS PCM written                                                                                                                      | UI “agent talking”; `firstAudioMs` (speak request to first outbound frame) and `firstChunkMs` (to first vendor PCM chunk), unset when the reply queued behind playing audio                                                                                                                                                                 |
| `agent_speaking_end`           | TTS queue drained                                                                                                                          | Harness playback boundary; do not assume remote peer receives this                                                                                                                                                                                                                                                                          |
| `vad_triggered`                | VAD `SpeechStart` when `vad.enabled`                                                                                                       | STT listen opens; logging / `[speech]` traces                                                                                                                                                                                                                                                                                               |
| `stt_stream_start`             | STT vendor PCM feed opened for an utterance                                                                                                | Pairs with `stt_stream_end`                                                                                                                                                                                                                                                                                                                 |
| `stt_stream_end`               | STT vendor PCM feed closed                                                                                                                 | After final, C1, or C2 close                                                                                                                                                                                                                                                                                                                |
| `user_stt_start`               | STT recognition session opened                                                                                                             | Pairs with `user_stt_end` or `user_stt_not_found`                                                                                                                                                                                                                                                                                           |
| `user_stt_end`                 | STT recognition session closed                                                                                                             | Normal or forced utterance close                                                                                                                                                                                                                                                                                                            |
| `user_stt_not_found`           | Utterance ended with no transcript; `reason`: `no_partial` (C1), `no_transcript`, `empty_final`                                            | Terminal event, alternative to a non-empty `user_speech_final` — nothing to reply to                                                                                                                                                                                                                                                        |
| `barge_in`                     | Barge-in path fired (VAD and/or STT partial)                                                                                               | Cancel LLM stream; TTS may already be flushed                                                                                                                                                                                                                                                                                               |
| `tts_wait`                     | A TTS synthesis start was refused (speech pod loading, full or restarting, or a proxy with no live backend yet) and retried                | `waitMs`, `attempts`, `reason` (gRPC code and message); count these in load tests                                                                                                                                                                                                                                                           |
| `agent_speak_failed`           | One reply could not be synthesized (also after the wait cap)                                                                               | `reason` (and `replyId` for a tagged reply); the session stays up and the agent keeps listening                                                                                                                                                                                                                                             |
| `tts_phrase_cache_hit`         | A reply (or one synthesis job of it) was served from the phrase cache instead of the TTS vendor                                            | `chars` (Unicode scalar count of the text, no text itself)                                                                                                                                                                                                                                                                                  |
| `agent_reply_start`            | First outbound frame of a reply sent with a `replyId` (each queued reply gets its own, unlike `agent_speaking_start`)                      | `replyId`, `firstChunkMs` (speak request to first vendor PCM chunk, includes the wait behind earlier replies)                                                                                                                                                                                                                               |
| `agent_reply_end`              | A reply sent with a `replyId` finished playing, was cut off (barge-in, `flushTts`, `stop`), or was dropped from the queue before it played | `replyId`, `playedMs` (audio written to the outbound track), `interrupted`, `synthesizedMs` (audio queued for the reply so far, ms), `synthesisComplete`. Exactly once per reply that produced audio or was dropped; a reply whose synthesis failed gets `agent_speak_failed` instead                                                       |
| `error`                        | Vendor or pipeline failure                                                                                                                 | Log / recover                                                                                                                                                                                                                                                                                                                               |
| `user_language`                | LID (optional `languageId`)                                                                                                                | **Detection only** — does not change STT/TTS; your app calls `updateStt` / `updateTts` if needed                                                                                                                                                                                                                                            |
| `language_id_skipped`          | LID (optional `languageId`)                                                                                                                | No language decision for this utterance: `reason` (`too_short` \| `deferred_tts` \| `no_audio` \| `undetermined`), `speechMs`; no transcript text. Stop holding the final for `user_language` (see below)                                                                                                                                   |
| `speaker_gate_ready`           | Speaker gate (`speakerGate.modelPath`)                                                                                                     | The speaker model finished loading and the gate verifies from now on; `waitMs` = load time. Emitted once per successful load: on start when the gate is built enabled (`waitMs` = constructor load time) and after `setSpeakerGate` enables a deferred load; a failed load emits `error` with `reason: 'speaker_model_load_failed'` instead |
| `stt_config_updated`           | After pending STT config is applied                                                                                                        | Confirm `language`, `modelPath`, `endpoint` on the active recognizer                                                                                                                                                                                                                                                                        |
| `tts_config_updated`           | After pending TTS config is applied                                                                                                        | Confirm `voice`, `modelPath`, `endpoint` on the active synthesizer                                                                                                                                                                                                                                                                          |
| `stt_hold_started`             | After `beginSttHold` accepted                                                                                                              | `holdMode`, `bufferedMs` (audio of the open utterance already held); no transcript text                                                                                                                                                                                                                                                     |
| `stt_hold_ended`               | After `releaseSttHold` / `cancelSttHold`                                                                                                   | `holdOutcome` (`released_replay` \| `released_drop` \| `released_empty` \| `cancelled` \| `failed`), `bufferedMs`, `droppedMs`; no transcript text                                                                                                                                                                                          |
| `voice_language_switching`     | Host coordinator (optional)                                                                                                                | UI “switching language…” — **not** emitted by `VoiceAgent` alone; typed for forwarded `speech_event` payloads                                                                                                                                                                                                                               |
| `voice_language_changed`       | Host coordinator (optional)                                                                                                                | Switch succeeded (host metadata in `text` / `language`)                                                                                                                                                                                                                                                                                     |
| `voice_language_switch_failed` | Host coordinator (optional)                                                                                                                | Switch rejected or vendor error (`error` may be set)                                                                                                                                                                                                                                                                                        |

**Utterance correlation:** `user_speaking_start`, `user_speech_partial`, `user_speech_final`, `user_speaking_end`, and `user_language` on the same turn share `utteranceId` when the native pipeline assigns one. Replay finals set `replay: true` and `replacesUtteranceId` to the original id.

Use `SPEECH_EVENT_TYPE` constants instead of string literals in tests.

### STT utterance lifecycle (event order)

When `vad.enabled` and STT are configured, each VAD `SpeechStart` opens a session:

```text
vad_triggered → user_stt_start → stt_stream_start → user_speaking_start
  → user_speech_partial* → [barge_in if agent TTS + barge config]
  → stt_stream_end → user_stt_end → user_speaking_end → user_speech_final
```

**C1 (no partial):** not armed for finals-only STT vendors (the provider reports `emits_partials() == false`: Fish, Groq, Azure, OpenAI file models, Google `latest_long` REST). They answer only after the utterance ends, so a long utterance reaches `user_speech_final` (or `user_stt_not_found` from an empty answer) through the normal gate-hold → finalize path, and `bargeIn.requireSttPartial` is treated as `false` for them (VAD barge-in), also after `updateStt`. For vendors that stream partials, C1 fires after `sttListenTimeoutMs` of decoder-observed silence (no partial while the recognizer is caught up); a hard cap `sttListenHardTimeoutMs` (default 3×) bounds the wait when the shared decoder is saturated; while the cluster STT stream open is refused (a speech pod at its stream cap) and retried, C1 keeps waiting for up to `sttOpenWaitMaxMs` (default 120000, `0` = off) and restarts its clock once the stream opens → `stt_stream_end` → `user_stt_not_found` → `user_stt_end` — **no** `user_speech_final`.

**Turn length with finals-only vendors:** there is no maximum utterance length (for any vendor). A turn ends when VAD sees `vad.minSilenceDurationMs` of silence (default 1300 ms) plus the gate hold, so normal speech splits at its own pauses. A finals-only vendor sends no text while the user speaks: the transcript, and so the agent's reply, arrives only after that pause (Fish `transcribe-2-pro`: about 0.5 s after the commit). A user who talks for a minute without pausing gets one transcript at the end. If you need live text or barge-in on words, use a streaming STT vendor (Deepgram, ElevenLabs Scribe, AssemblyAI, OpenAI Realtime, Google V2).

**Terminal event contract:** every utterance that opened a user STT session (`user_stt_start`) ends with exactly one terminal event: a non-empty `user_speech_final`, or `user_stt_not_found` with `reason` `no_partial` (C1), `no_transcript` (the stream closed with no partial text and no vendor final) or `empty_final` (the final text was empty). Never both, never neither, and an empty `user_speech_final` is never emitted. While a host STT hold is active, the hold release owns the outcome. New speech that supersedes a pending utterance first closes it the same way.

**C2 (stall):** after `utteranceFinalizeTimeoutMs` (starts when `sttGateHoldMs` drains if gate was open) → forced close with `user_speech_final` from last partial.

Full flows, timers, and barge matrix: [VOICE-VAD-AND-BARGE-IN.md § STT utterance lifecycle](./VOICE-VAD-AND-BARGE-IN.md#stt-utterance-lifecycle-vad--stt-events). Sherpa harness evaluators: [ROUNDTRIP.md § STT lifecycle evaluators](../../examples/voice-agent-local-sherpa/ROUNDTRIP.md#stt-lifecycle-evaluators).

### `gateStt` and `user_speaking_end`

With **`gateStt: true`** (`VOICE_AGENT_VAD_PRESET`):

1. STT receives audio only while the gate is open (speech, pending, post-speech hold, or utterance closing).
2. After VAD `SpeechEnd`, **`sttGateHoldMs`** keeps the gate open for word gaps.
3. When hold expires and VAD is idle, Rust pushes an **endpoint tail** (400–600 ms synthetic silence) and **`finalize_utterance`**.
4. **`user_speaking_end`** is emitted **paired with** `user_speech_final` (not on the first short pause mid-phrase).

Without STT, `user_speaking_end` may follow gate hold only.

## Mid-session STT/TTS language and model switch

Change recognition or synthesis **without** tearing down the `RTCPeerConnection` or calling `attach()` again. The same `VoiceAgent` instance keeps the inbound `readSample` loop and outbound TTS queue; only the Rust STT/TTS vendor instances are recreated from your new config.

**Application policy:** the library does **not** automatically swap STT/TTS when `user_language` fires. Spoken language ID (LID) is an optional hint event. Whether you switch on LID, on a UI locale picker, or on LLM-detected language is entirely up to your host code (or a session coordinator above `VoiceAgent`). A deployed voice product may opt into LID-driven auto-switch in **that** layer — that is not always-on behavior inside `@node-webrtc-rust/sdk`.

### Typical coordinator flow

```text
user_speech_final (or user_language)
  → decide target locale / model catalog ids
  → await agent.updateStt({ … language, modelPath, … })
  → optional: await agent.updateTts({ … voice, modelPath, … }, { cancelInflight: true })
  → optional: await agent.replayLastUtterance()  // re-decode phrase that triggered the switch
  → listen for stt_config_updated / tts_config_updated
  → handle new user_speech_final (check event.replay)
  → run LLM + sendTextToTTS with the updated TTS config
```

Keep the **PeerConnection** and **tracks** stable; only vendor configs change.

### `updateStt(config)`

Queues a full `SttConfig` (same shape as `VoiceAgent` constructor `stt`).

| When                                | Behavior                                                                                                                                                  |
| ----------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Idle** (no utterance in progress) | Applies immediately: stops the current STT provider, starts the new one, emits `stt_config_updated`.                                                      |
| **Mid-utterance**                   | Config is held until the current utterance finishes (finalize, `user_speech_final`, gate hold drained). Then the swap runs before the next listen window. |

“Utterance in progress” includes open STT stream, gate hold, and endpoint closing — not only visible partials.

After apply, `stt_config_updated` carries:

| Field on `SpeechEvent` | Source                                       |
| ---------------------- | -------------------------------------------- |
| `language`             | `stt.language`                               |
| `modelPath`            | `stt.modelPath` (e.g. Sherpa ONNX directory) |
| `endpoint`             | Custom STT endpoint when set                 |

### `updateTts(config, options?)`

Queues a full `TtsConfig`. The swap runs **before the next** `sendTextToTTS` synthesis job (not necessarily before the next inbound utterance).

| Option                            | Effect                                                                                                                                                                                               |
| --------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `cancelInflight: false` (default) | Pending synthesis and playback may finish on the old voice; the next phrase uses the new config.                                                                                                     |
| `cancelInflight: true`            | Cancels in-flight synthesis and calls the same flush path as barge-in before applying the new TTS provider. Use when the user changed language mid-reply and old-locale audio must stop immediately. |

`tts_config_updated` includes `voice`, `modelPath`, and `endpoint` from the applied config.

### `replayLastUtterance()`

After `updateStt`, the utterance that **triggered** the switch may already have been finalized with the **previous** recognizer. `replayLastUtterance()` re-feeds that turn’s **post-RNNoise** PCM (from an internal ring buffer) through the **current** STT, then emits a new `user_speech_final` with:

- `replay: true`
- `replacesUtteranceId` — id of the original final
- fresh `utteranceId` for the replay pass

It waits up to `SPEECH_STT_READY_WAIT_MS` (default 15 s) for the new STT to be ready before replaying.

Call **only when** no utterance is in progress (after the original final landed). Common pattern: on `user_language` or first final in the wrong locale → `updateStt` → `replayLastUtterance` → treat the replay final as the LLM turn input. Agent TTS playback ending does not count as an utterance in progress: `updateStt` applies immediately and `replayLastUtterance` works right after the agent finished speaking.

**Failures** (rejected promise / `error` event depending on binding):

| Condition                         | Meaning                                                                                                                                 |
| --------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------- |
| No snapshot yet                   | No finalized utterance buffered (demo: [`start:replay-last-utterance`](../../examples/voice-agent-local-sherpa-multi-client/README.md)) |
| Utterance still open              | Wait for `user_speech_final` before replay                                                                                              |
| Buffer overflow / empty / too old | PCM was not retained — user must speak again                                                                                            |

Full PCM + replay final behavior: Rust `cargo test -p node-webrtc-rust-speech replay_last_utterance`.

**Replay window:** `replayLastUtterance()` refuses audio older than `replay.maxAgeMs` (constructor config, default 10000 ms, capped at 120000 ms; the PCM ring itself keeps at most 15 s per utterance). Raise it only when the host knows the swap can take longer; for swaps that take seconds use the STT hold below, which also covers speech that continues during the wait.

### STT hold (slow STT swap)

A cold STT pool can take 4–45 s to come up. During that time the old recognizer must not emit finals (they would be in the wrong language), and the user keeps talking. `beginSttHold` / `releaseSttHold` / `cancelSttHold` give the host that window.

```text
LID says "de" (or the agent asks for German)
  → await agent.beginSttHold({ mode: 'buffer_replay' })      // stt_hold_started
  → (host plays a wait message, starts the cold pool …)
  → await agent.updateStt({ … German … })                     // pool ready
  → await agent.releaseSttHold({ replay: true })              // held audio → new STT
       → user_speech_final { replay: true, replacesUtteranceId }   then stt_hold_ended
  // or, when the pool never came up:
  → await agent.cancelSttHold()                               // old STT gets the audio back
```

| Behavior                             | Detail                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| ------------------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| After `beginSttHold` resolves        | The current STT is not fed and not polled: **no** `user_speech_partial` / `user_speech_final` from the old model is emitted. VAD and `user_speaking_*` / `vad_triggered` / `stt_stream_*` / `user_stt_*` events keep flowing; STT-partial semantic barge-in is inactive (VAD barge-in still works). C1/C2 forced finals are suppressed.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             |
| Where audio is held                  | In the native agent, in the same post-RNNoise mono 16 kHz stream that would have gone to STT (including the SpeechStart pre-roll). Silence between utterances is not stored. The utterance in progress is seeded from the utterance replay ring (up to 15 s).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| `buffer_replay`                      | Keeps everything until release, bounded by `maxBufferMs` (default 45000, cap 120000; values above the cap are clamped up to 120000 and values below 1 are clamped to 1 ms). When full, the oldest audio is dropped and counted in `droppedMs`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| `first_utterance`                    | Keeps only the triggering utterance (the one open at `beginSttHold`, else the first one that starts). After it ends, later speech is dropped and counted in `droppedMs`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| `releaseSttHold({ replay: true })`   | Applies a still-queued `updateStt` config, waits up to `SPEECH_STT_READY_WAIT_MS` (default 15 s) for the new STT to be ready before replaying (on timeout it replays anyway; a final that arrives later still carries `replay: true` for up to 15 s), then feeds the held audio to the new STT in order and finalizes it, emitting `user_speech_final` with `replay: true` (`replacesUtteranceId` = the original utterance when one existed). While the held audio is fed, live audio keeps being diverted into the same buffer; the hold is cleared atomically once the buffer is empty, so the order is held audio, then live audio, with no gap and no duplicate. If an utterance is still open at that moment, its final comes from the live path and carries `replay: true`; `replacesUtteranceId` is set only when an original final existed. |
| `releaseSttHold({ replay: false })`  | Drops the buffer; the new STT only sees audio from now on.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| `releaseSttHold` result              | Resolves with `{ holdOutcome, bufferedMs, droppedMs }` (the same values as `stt_hold_ended`). `holdOutcome` is `released_replay` (audio was fed or an utterance was still open, so a replay final follows), `released_drop` (`replay: false`) or `released_empty`: `replay: true` but nothing was fed and no utterance was open, so **no replay final will follow**. A host that needs a replay must treat `released_empty` as a failed replay. It also happens when the only held audio was a closed utterance whose own final is still owed by the old STT (see below): that final still arrives, without `replay`. Read the result, not the event: the event and the promise reach the host on separate paths.                                                                                                                                   |
| Hold begun after an utterance closed | A hold begun after an utterance closed but before its final arrived takes over that utterance's audio (`bufferedMs > 0` on `stt_hold_started`, `replacesUtteranceId` set). Its final from the old STT is ignored while held, and `releaseSttHold({ replay: true })` after a swap decodes it on the new STT: the final arrives with `replay: true`. `cancelSttHold()` finalizes it on the old STT. Without a swap, or when the old STT's final is still pending at release, the audio is not fed twice and the original final arrives once. When the utterance's final was already emitted, nothing is taken over.                                                                                                                                                                                                                                   |
| `cancelSttHold()`                    | Discards a queued `updateStt`, feeds the buffered audio to the old STT in order, and closes utterances that ended during the hold through the normal path (normal finals, `replay` not set).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| Errors                               | `beginSttHold` rejects if a hold is active or the agent is not running; `release`/`cancel` reject without an active hold. `replayLastUtterance()` rejects while held. A feed or finalize failure ends the hold with `holdOutcome: 'failed'` and rejects. The snapshot used by `replayLastUtterance()` is invalidated by a hold (speak again).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| Logging / events                     | `stt_hold_started` and `stt_hold_ended` carry counts only (`bufferedMs`, `droppedMs`, `holdMode`, `holdOutcome`), never transcript text.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |

`stop()` clears an active hold. Mock-vendor coverage: `cargo test -p node-webrtc-rust-speech --test stt_hold_test`.

### Host-level speech events (`voice_language_*`)

`SpeechEventType` includes `voice_language_switching`, `voice_language_changed`, and `voice_language_switch_failed` so **session coordinators** can mirror switch lifecycle on the same `speech_event` wire as STT/TTS events (for example when forwarding to a browser DataChannel). The native `VoiceAgent` pipeline emits `stt_config_updated` / `tts_config_updated`; the `voice_language_*` kinds are for **your** coordinator to emit when it orchestrates catalog lookups, secrets, and `updateStt` / `updateTts` as one logical “switch.”

### `languageId.endpoint`

`languageId.endpoint` (with `apiKey` and `timeoutMs`, default 2500 ms) sends each identify clip to an in-cluster detection pod instead of running Whisper in this process. `modelPath` is then the model path on the pod. The allowlist and `allowlistMaxGap` travel with the clip, so decisions are identical. A failed or timed-out call ends in `language_id_skipped`; there is no retry and no local fallback. Unset: local detection as before.

### `languageId.timing`

`minSpeechMs` counts speech (VAD-voiced audio): pauses between words count; silence after the caller stops speaking does not. The classifier still receives the whole buffered audio.

`languageId.timing` chooses when the identify runs:

| `timing`                     | Behaviour                                                                                                                                                                                                                                                                                                 | CPU                                                                                                      |
| ---------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------- |
| `end_of_utterance` (default) | One identify at utterance close, when at least `minSpeechMs` of speech is buffered.                                                                                                                                                                                                                       | One identify per utterance of at least `minSpeechMs`.                                                    |
| `early`                      | One identify as soon as `minSpeechMs` of speech is buffered while the user is still speaking, never again for that utterance. If the utterance closes first, `language_id_skipped` (`too_short`) is emitted. `user_language` normally arrives before the final, without waiting for the utterance to end. | Same as `end_of_utterance` (exactly one identify per utterance of at least `minSpeechMs`), just earlier. |
| `continuous`                 | The first identify like `early`, then repeated passes during a long utterance; a changed code emits `user_language` again.                                                                                                                                                                                | Repeated passes; can starve TTS.                                                                         |

`continuous: true` still works as an alias for `timing: 'continuous'` and is deprecated; an explicit `timing` takes precedence over it. Hosts opt in to `early`; the library default stays `end_of_utterance`. The one-outcome invariant below holds for all three timings.

### `language_id_skipped` (hosts that hold finals for `user_language`)

`language_id_skipped` is emitted with `utteranceId`, `reason` and `speechMs` (buffered user speech in ms at the decision point). It never carries transcript text. Exactly one is emitted per utterance, only when `languageId` is enabled (exception: an utterance in progress when `setLanguageId` switched language ID emits none, except the result of an identify that was already running):

| `reason`       | When                                                                                                                                                                               | Will `user_language` follow?                                                                                            |
| -------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------- |
| `too_short`    | The utterance closed and no identify was started because buffered speech was below `minSpeechMs` (all timings; in `early` and `continuous` no mid-utterance identify ran either).  | No                                                                                                                      |
| `no_audio`     | The utterance closed with no buffered speech.                                                                                                                                      | No                                                                                                                      |
| `undetermined` | An identify ran but returned no usable decision: no language code, an empty code, a code outside `allowlist` (unless `languageId.reportOutOfSet` is `true`), or an identify error. | No (for this identify)                                                                                                  |
| `deferred_tts` | Identify could not start because TTS was active; it is deferred to playback drain. Emitted at the point of deferral.                                                               | Maybe: if the deferred identify runs and yields a new language code, a normal `user_language` follows after TTS drains. |

Invariant (exception: an utterance in progress when `setLanguageId` switched language ID emits no outcome, except the result of an identify that was already running): the FIRST outcome per utterance is always reported, as either `user_language` or `language_id_skipped`, once `languageId` is enabled. Later results for the same utterance are reported only when they add information: a different code (continuous mode) emits `user_language`; the same code as the one already emitted for this utterance emits nothing. A first result for a new utterance is emitted as `user_language` even when the code equals the previous utterance's code (previously suppressed), so a host never waits for a decision that was silently dropped. After a `deferred_tts` skip the deferred identify may still emit `user_language` (a second event for that utterance); if it is undetermined nothing more is emitted.

Ordering: for `too_short` / `no_audio`, `language_id_skipped` is emitted before `user_speaking_end`, and therefore before the utterance's `user_speech_final` (the final is always emitted after `user_speaking_end`). For `deferred_tts` it is emitted when the identify is deferred (at or before utterance close with `end_of_utterance`, mid-utterance with `early` / `continuous`), also before `user_speech_final`. For `undetermined`, the event is emitted when the identify finishes: before `user_speaking_end` / `user_speech_final` when the identify finished before the utterance closed (always the case with `languageId.ttsExclusion` on, apart from the `lidGateMaxWaitMs` fault bound), otherwise after the final, at the moment it finishes. When an identify yields a code, no `language_id_skipped` is emitted for that utterance.

Host use: if you hold `user_speech_final` until `user_language` arrives, release the held final as soon as `language_id_skipped` arrives for the same `utteranceId` with `too_short` or `no_audio`, instead of waiting for your fallback timeout. For `deferred_tts` the language may still arrive after the agent finishes speaking; decide whether to keep waiting or release. If you switch language ID off while holding a final and no identify is running, release it yourself: no LID event follows.

### LID vs mid-session swap

| Mechanism                      | What it does                                                                          |
| ------------------------------ | ------------------------------------------------------------------------------------- |
| `languageId` + `user_language` | Offline identify → ISO 639-1 hint on the utterance (`utteranceId` when assigned).     |
| `updateStt` / `updateTts`      | Actually changes vendors/models/voices for subsequent audio.                          |
| Auto-switch on LID             | **Not built into the SDK** — implement in app code (or a host worker) if you want it. |

**Runtime switch:** `await agent.setLanguageId({ enabled })` turns language ID on or off from the next utterance. An utterance in progress when language ID is switched emits no LID event, except the result of an identify that was already running (`user_language`, or `language_id_skipped` with `undetermined`). With `timing: 'early'` and an `allowlist`, an early result held for the end of the utterance is still emitted there. Disabling drops its buffered audio. The runtime switch needs VAD: with VAD disabled the utterance record is not replaced after a final, so a switch after the first utterance leaves language ID silent. Enabling needs `languageId.modelPath` in the config and rejects with `languageId.modelPath not set` otherwise. The promise resolves before the model is loaded and does not report a load failure. Until it is loaded, identifies wait for it; if the load fails, each identified utterance emits `language_id_skipped` (`undetermined`) and the next identify retries. `await preloadLanguageId({ modelPath })` first to have the model resident before the switch.

**LID model residency:** the Whisper tiny identifier is loaded once per process and shared by every `VoiceAgent` with the same `languageId.modelPath` (inference calls serialise on one lock; each call uses its own stream). Constructing a `VoiceAgent` starts that load in the background. A host that starts before any session exists (a runner pod) should await `preloadLanguageId({ modelPath })` from `@node-webrtc-rust/sdk/voice` at boot so the first utterance never pays the load. Set `VOICE_DEBUG=1` to see `LID model load` and `LID identify` timings (no transcript text).

See [README § Spoken language identification](../../README.md#spoken-language-identification) for LID setup; see [packages/sdk/README.md](./README.md#mid-session-stttts-language-switch) for a Node-oriented summary.

### Headless SDK check (no Sherpa models)

```bash
npm run start:replay-last-utterance --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa-multi-client
```

Uses `mock` vendors to exercise `updateStt` and the error path when replay has no buffered utterance.

## Presets

| Export                    | `gateStt` | Use                                                    |
| ------------------------- | --------- | ------------------------------------------------------ |
| `DEFAULT_VOICE_AGENT_VAD` | `false`   | Matches Rust `VadConfig::default()` when `vad` omitted |
| `VOICE_AGENT_VAD_PRESET`  | `true`    | **Recommended** for production voice bots              |

Both include semantic barge-in defaults (`requireSttPartial: true`).

## Data channel bridge

| Export                                                              | Role                                                                                                                                                                                                     |
| ------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `VOICE_CONTROL_CHANNEL_LABEL`                                       | Recommended label: `'voice-control'`                                                                                                                                                                     |
| `wireVoiceAgentToDataChannel(agent, channel)`                       | Inbound `{ type: 'speak', text }` → `sendTextToTTS`                                                                                                                                                      |
| `forwardVoiceAgentSpeechToDataChannel(agent, channel, { filter? })` | `speechEvents()` → JSON `speech_event` on channel (call after `start()`); `filter(event) === false` keeps an event off the wire                                                                          |
| `parseVoiceControlClientMessage(raw)`                               | Parse client JSON                                                                                                                                                                                        |
| `speechEventToControlMessage(event)`                                | Serialize for wire: `text`, `language`, `error`, `reason`, `speechMs`, `utteranceId`, `replay`, `replacesUtteranceId`, `languageMismatch`, `holdMode`, `holdOutcome`, `bufferedMs`, `droppedMs` when set |

## Debug

| Export / env                  | Effect                                                                                                                       |
| ----------------------------- | ---------------------------------------------------------------------------------------------------------------------------- |
| `isVoiceDebugEnabled()`       | `VOICE_DEBUG=1`                                                                                                              |
| `voiceDebugLog(module, msg)`  | stderr `[voice-debug]` from TS                                                                                               |
| `VOICE_DEBUG` (Rust)          | stderr `[voice-debug]` from native pipeline                                                                                  |
| `VOICE_FINALIZE_TRACE` (Rust) | only the `[voice-debug] finalize path=…` timing line per finalize decision (no transcript text), without the per-frame noise |

## `RealtimeVoiceAgent` (speech-to-speech)

One model listens to the caller and answers in audio. There is no separate STT, VAD or TTS step: the provider hears the audio, decides when the caller is done, and speaks. Use it for assistants where the model's own turn-taking and voice are what you want. [`VoiceAgent`](#voiceagent) is unchanged and stays the choice when you pick STT and TTS vendors yourself.

```typescript
import { RealtimeVoiceAgent } from '@node-webrtc-rust/sdk/voice'

const agent = new RealtimeVoiceAgent({
  provider: 'openai',
  instructions: 'You are a short, friendly voice assistant.',
  tools: [
    {
      name: 'get_time',
      description: 'Current time for an IANA time zone.',
      parameters: { type: 'object', properties: { timeZone: { type: 'string' } } },
      handler: (args) => ({ time: new Date().toISOString(), args }),
    },
  ],
})
agent.on('user_transcript_final', (e) => console.log('user:', e.text))
agent.attach({ outboundTrack }) // before start(); a later attach throws
await agent.start({ inboundTrack }) // reads the caller natively, no JS loop
// ...
await agent.stop()
```

Audio runs natively in both directions. The SDK moves events and tool calls only. A runnable version is in [`examples/realtime-voice-agent`](../../examples/realtime-voice-agent/README.md).

### Lifecycle

| Method                                                                             | What it does                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| ---------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `new RealtimeVoiceAgent(config)`                                                   | Throws on an unknown `provider`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| `attach({ outboundTrack })`                                                        | Binds the track the agent speaks into. Call it before `start()`; once `start()` has been called, `attach` throws.                                                                                                                                                                                                                                                                                                                                                                                                     |
| `start({ inboundTrack, mixGraph?, participantId?, inboundMode? })`                 | Connects to the provider and starts reading `inboundTrack`. `inboundMode: 'native'` (default) reads it in Rust. `'js'` runs an SDK read loop (`readSample` → `pushInboundPcm`, one frame per 20 ms) for a wrapped `readSample`, `NWR_NATIVE_INBOUND=0` or a JS mixer; `mixGraph` and `participantId` are ignored there. The loop ends on `stop()`, `closed` or when the native agent stops accepting audio; it logs a read error once. Rejects when the provider refuses the session, for example without an API key. |
| `detachMedia()`                                                                    | Takes the agent off its peer connection while the provider session stays open. Call it before the old connection closes. Agent audio that was not played yet is held, inbound audio is ignored, events go on.                                                                                                                                                                                                                                                                                                         |
| `resume({ outboundTrack, inboundTrack, mixGraph?, participantId?, inboundMode? })` | Continues a detached agent on a new peer connection. The conversation is kept, held audio plays on, and no second `session_started` fires. Rejects when the agent is not running or not detached.                                                                                                                                                                                                                                                                                                                     |
| `isRunning()`                                                                      | `true` from `start()` until the session is stopped or closed, also while detached.                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| `on(type, listener)` / `off(type, listener)`                                       | Per-type listeners. A listener that throws never stops the event loop; the error goes to `voiceDebugLog`.                                                                                                                                                                                                                                                                                                                                                                                                             |
| `events()`                                                                         | Async iterator over all events, ending after `closed`. Call it before `start()`: earlier events are not replayed.                                                                                                                                                                                                                                                                                                                                                                                                     |
| `submitToolResult(callId, output, isError?)`                                       | Answers a tool call. Objects are sent as JSON.                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| `getConversation()`                                                                | Snapshot of the history (see below).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| `stop()`                                                                           | Closes the provider session.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |

### Reconnects

The provider session can outlive the peer connection. When the caller's connection drops, detach the agent, and resume it with the tracks of the next connection:

```typescript
agent.detachMedia() // before the old peer connection closes

// The caller is back on a new peer connection.
if (agent.isRunning()) {
  await agent.resume({ outboundTrack: newOutbound, inboundTrack: newInbound })
}
```

A detached agent keeps its provider session, and the vendor may bill for it. Call `stop()` when the caller does not come back. The provider can also end the session while the agent is detached: `closed` fires, and `resume()` rejects.

`SessionPod` and `VoiceAgentSessionHost` from `@node-webrtc-rust/helpers` do this for you when the same peer joins again: see `realtimeParkMs` in the [helpers README](../helpers/README.md) and `start:reconnect` in the [example](../../examples/realtime-voice-agent/README.md#reconnect).

### Config

| Field                  | Meaning                                                                                                                                                                                                                                                                                                                                                                                                                                                             |
| ---------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `provider`             | `openai`, `fishaudio`, `gemini`, `meta` or `soniox`. `mock` is an offline scripted provider for tests (no key, no network), like the `mock` STT/TTS vendors; not for production. For every 1000 ms of caller audio it emits a `user_transcript_final`, then (first turn, when a tool is configured) one `tool_call` for the first tool, else `agent_transcript_final` `mock reply`, 480 ms of a 440 Hz tone and `response_end`. See `crates/vendor-mock/README.md`. |
| `model`                | Model id from the table below. Omit for the provider default.                                                                                                                                                                                                                                                                                                                                                                                                       |
| `voice`                | Voice id. Omit for the default (see [Voices](#voices)).                                                                                                                                                                                                                                                                                                                                                                                                             |
| `instructions`         | System instructions.                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| `language`             | Language hint, for the vendors that have a language setting.                                                                                                                                                                                                                                                                                                                                                                                                        |
| `tools`                | Function tools: `{ name, description, parameters, handler? }`. `parameters` is a JSON Schema object. `handler` never leaves your process.                                                                                                                                                                                                                                                                                                                           |
| `apiKey`               | Overrides the provider's environment variable.                                                                                                                                                                                                                                                                                                                                                                                                                      |
| `endpoint`             | Overrides the vendor WebSocket URL (tests, proxies).                                                                                                                                                                                                                                                                                                                                                                                                                |
| `delegateModel`        | Model that runs tool steps, for providers that delegate tools (OpenAI Live, Meta). The catalog default is used when omitted.                                                                                                                                                                                                                                                                                                                                        |
| `userTranscripts`      | Emit user transcript events. Default `true`.                                                                                                                                                                                                                                                                                                                                                                                                                        |
| `toolTimeoutMs`        | Time a tool call may stay unanswered before the agent answers with an error itself. Default 60000.                                                                                                                                                                                                                                                                                                                                                                  |
| `postSpeechSilenceMs`  | Silence written to the outbound track after the last agent frame, before `agent_speaking_end`. Default 250.                                                                                                                                                                                                                                                                                                                                                         |
| `debug`                | Native debug output on stderr. `VOICE_DEBUG=1` turns on the SDK-side log.                                                                                                                                                                                                                                                                                                                                                                                           |
| `rawVendorEvents`      | Emit a `vendor_event` for every raw vendor message. Audio payloads are replaced by `"<N bytes>"`.                                                                                                                                                                                                                                                                                                                                                                   |
| `conversationMaxItems` | Items kept in `getConversation()`. Default 2000.                                                                                                                                                                                                                                                                                                                                                                                                                    |

### Providers, models and voices

The catalog (`@node-webrtc-rust/voice-catalog`, `s2sVendorIds()`, `s2sModels(id)`, `defaultS2sModel(id)`, `defaultS2sVoice(id)`) is the source of these values.

| Provider    | Models (first is the default)                                               | Key variable         | Default voice                                           |
| ----------- | --------------------------------------------------------------------------- | -------------------- | ------------------------------------------------------- |
| `openai`    | `gpt-live-1.2`, `gpt-live-1.1`, `gpt-realtime-2.1`, `gpt-realtime-2.1-mini` | `OPENAI_API_KEY`     | `marin` for `gpt-live-*`; none set for `gpt-realtime-*` |
| `fishaudio` | `realtime-1-mini`                                                           | `FISH_API_KEY`       | `2321552f1b0d4120b89e59a108bfa9d7` (Reese)              |
| `gemini`    | `gemini-live-1`, `gemini-live-duplex-1`                                     | `GEMINI_API_KEY`     | none: the vendor default applies                        |
| `meta`      | `muse-realtime-voice-1.0`                                                   | `META_MODEL_API_KEY` | `jade`                                                  |
| `soniox`    | `omnio-v1`                                                                  | `SONIOX_API_KEY`     | `Emma`                                                  |

`gpt-live-*` models use the Live protocol, `gpt-realtime-*` models the Realtime protocol. Fish Audio uses the Realtime protocol with its own key.

#### Voices

- OpenAI `gpt-live-*`: `marin` unless you set `voice`. The catalog lists the accepted ids per model (`s2sVoicesByModel`).
- OpenAI `gpt-realtime-*`: when `voice` is unset the agent sends none, so the server default (`alloy`) applies. The `marin` catalog default belongs to Live and is not applied here.
- Fish Audio and Gemini: any voice id the vendor accepts (`s2sVoiceIds: 'open'`).
- Meta: an unknown voice id silently falls back to `jade`.
- Soniox: `Emma` unless you set `voice`. List the other ids with `GET https://api.soniox.com/v1/interaction-models` (`voices[].id`). `instructions` is required: the session is refused without it, and it is limited to 32000 characters.
- Gemini: both models close an idle session (Bidi after 120 s), so the agent sends silence whenever the inbound track has had no audio for 100 ms; the host does not need to send it. `stop()` on `gemini-live-duplex-1` sends `interaction.cancel`, which ends the server-side interaction and its per-minute billing; Bidi closes the socket.

### Events

Every event has a `type`. Fields not listed for a type are absent.

| `type`                                                | Fields                                                 | Fires when                                                                                                                                                             |
| ----------------------------------------------------- | ------------------------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `session_started`                                     |                                                        | The provider accepted the session.                                                                                                                                     |
| `user_transcript_partial` / `user_transcript_final`   | `text`                                                 | Caller speech was transcribed. Not every vendor sends partials.                                                                                                        |
| `agent_transcript_partial` / `agent_transcript_final` | `text`                                                 | The model's speech as text.                                                                                                                                            |
| `tool_call`                                           | `callId`, `name`, `arguments`                          | The model calls a tool. Always emitted, also when a `handler` answers.                                                                                                 |
| `tool_result`                                         | `callId`, `output`, `isError`, `source`, `durationMs?` | A call was answered. `source` is `handler`, `host` or `timeout`.                                                                                                       |
| `tool_call_cancelled`                                 | `callIds`                                              | The vendor cancelled pending calls (Gemini `toolCallCancellation`, Soniox `tool_cancel`, or a Meta delegation that ended `cancelled`, `superseded` or `failed`).       |
| `interrupted`                                         | `playedMs?`                                            | The caller cut the agent off. Queued agent audio is dropped.                                                                                                           |
| `agent_speaking_start` / `agent_speaking_end`         |                                                        | The agent started or finished writing audio to the outbound track.                                                                                                     |
| `response_end`                                        | `reason?`                                              | The vendor finished a response. `reason` is the vendor status.                                                                                                         |
| `conversation_item`                                   | `item`                                                 | A history item was finished or updated.                                                                                                                                |
| `vendor_event`                                        | `json`                                                 | A raw vendor message. Only with `rawVendorEvents`.                                                                                                                     |
| `usage`                                               | `json`                                                 | Usage report from the vendor.                                                                                                                                          |
| `error`                                               | `code?`, `error?`, `fatal`                             | A vendor or session error. `fatal: true` means the session cannot continue. Codes set by the agent: `push_audio_failed` (see below), `tool_result_too_large` (Soniox). |
| `closed`                                              | `reason?`                                              | The session ended. It is always the last event.                                                                                                                        |

`gpt-live-*` and `gemini-live-1` send no end marker for transcripts, so nwr derives one final per turn from its own grouping. For these models `user_transcript_final` arrives when the agent finishes its turn, at a tool call or when the session ends, so it can come seconds after the caller spoke. A `tool_call` that comes within 400 ms of the caller's last words is held for up to 400 ms, so that a last word that arrives late is still part of that final. Words spoken over the agent join the previous user turn.

### Tools

Tools are JavaScript functions that you declare in `tools`. Two ways to answer a call:

- With a `handler`: the SDK parses `arguments` as JSON, awaits `handler(args, { callId })` and sends the result. A string is sent as it is, anything else as JSON. A throw, or arguments that are not valid JSON, becomes an error result (`isError: true`) with the message. Calls may overlap; a slow handler does not block events.
- Without a `handler`: listen for `tool_call` and call `submitToolResult(callId, output, isError?)` when you have the answer.

`tool_call` listeners run first, so you can log the call before the handler runs. `tool_result` confirms every answer; its `source` is `handler` when your tool `handler` answered, `host` when you called `submitToolResult`, and `timeout` when the agent answered with an error after `toolTimeoutMs`. A call that nobody answers within `toolTimeoutMs` (default 60 s) gets an error result from the agent, so the vendor never waits forever. Soniox is told the timeout plus 1 s (`timeout_seconds`), so the agent's own error result arrives first. A Soniox tool result over 65,536 bytes is not sent: the vendor gets an error result saying it was too large, and the host gets a non-fatal `error` event with code `tool_result_too_large`. Meta and OpenAI Live run tools through delegation: set `delegateModel` or accept the catalog default.

### Inbound audio errors

Caller audio is pushed to the vendor on a background task, so `start()` and the other calls never reject because of it. When a push fails, the agent emits one non-fatal `error` event with `code: 'push_audio_failed'` and the vendor message, once per session. Treat the event as the signal; there is no rejected promise to catch.

### Conversation history

`conversation_item` events and `getConversation()` carry the same items. An item with the same `id` can be emitted again when later data arrives (for example `heardText` after the item ended), so upsert by `id`.

| Item        | Fields                                                                                                                                                                  |
| ----------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `user`      | `id`, `text`, `textSource`, `startedAtMs`, `endedAtMs`                                                                                                                  |
| `agent`     | `id`, `text` (what the model produced), `heardText?` (what the caller heard), `interrupted`, `playedMs`, `textSource`, `startedAtMs`, `endedAtMs`                       |
| `tool_call` | `id`, `callId`, `name`, `arguments`, `output?`, `isError`, `source?` (`handler`, `host`, `timeout`), `cancelled`, `startedAtMs` (call time), `endedAtMs?` (answer time) |

Times are milliseconds since `start()`. `textSource` is `vendor_final` when the vendor sent the final text and `assembled_deltas` when the agent joined the partials.

- An agent item with text but no audio has `playedMs: 0`.
- On barge-in every open agent item is marked `interrupted`, and the ones that were never played get `playedMs: 0`.
- `heardText` is set only by vendors that report it. Today that is Soniox (`agent_output_heard`). For the others, use `playedMs` to see how much of the item was played.

### Interruption

| Provider                | What happens when the caller talks over the agent                                                                                                                                                                                                                                                                                                            |
| ----------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| OpenAI `gpt-realtime-*` | The server cancels the response on `speech_started`. The agent stops playback and sends `conversation.item.truncate` with the played milliseconds.                                                                                                                                                                                                           |
| OpenAI `gpt-live-*`     | The server handles barge-in and sends no interruption event, so there is no `interrupted` or `response_end`. The agent ends an item when its playback drains.                                                                                                                                                                                                |
| Fish Audio              | The server cancels on `speech_started`. The agent drops buffered playback. Fish ignores truncate, so none is sent.                                                                                                                                                                                                                                           |
| Gemini                  | `gemini-live-1` (Bidi): `serverContent.interrupted` stops playback. `gemini-live-duplex-1`: the model goes quiet by itself and sends no interruption event, so there is no `interrupted`. Duplex sends no turn boundary, so it emits no `response_end`.                                                                                                      |
| Meta                    | The server cancels and trims. The agent drops audio that arrives before the next response starts. A barge-in during the tail of the last response, after `response.done` while the agent still plays queued audio, also emits `interrupted`. A delegation that ends `cancelled`, `superseded` or `failed` emits `tool_call_cancelled` for the pending calls. |
| Soniox                  | `agent_output_cancel` stops playback; `tool_cancel` emits `tool_call_cancelled`. The agent reports playback to Soniox (`position`) about every 250 ms and once more when an output ends; without it Soniox assumes nothing was heard.                                                                                                                        |

### Debugging

- `debug: true` prints native debug lines on stderr.
- `VOICE_DEBUG=1` turns on `[voice-debug]` logging in the SDK and the native layer, including listener errors.
- `rawVendorEvents: true` emits a `vendor_event` for each vendor message, with audio replaced by `"<N bytes>"`. API keys are never part of events or errors.

## Rust crate (`node-webrtc-rust-speech`)

Public Rust API mirrors the NAPI config types:

| Module         | Contents                                                    |
| -------------- | ----------------------------------------------------------- |
| `agent`        | `VoiceAgent` — `process_inbound_pcm`, TTS/STT orchestration |
| `config`       | `VadConfig`, `BargeInConfig`, `VoiceAgentConfig`, vendors   |
| `events`       | `SpeechEvent`, `SpeechEventKind`, `SpeechEventBus`          |
| `vad`          | `VadEngine`, `VadTransition`, `handle_barge_in`             |
| `stt_pre_roll` | Pre-roll ring when `gate_stt` + VAD enabled                 |
| `pipeline`     | `SttProvider`, `TtsProvider` traits                         |
| `pcm`          | `stereo_48k_to_mono_16k`, sample-rate helpers               |

NAPI bindings in `@node-webrtc-rust/bindings` expose `JsVoiceAgent` to Node; application code should use this SDK package.

## Vendor streaming semantics

VoiceAgent always emits the same speech events; vendors differ in **when** partial text and TTS PCM arrive.

### STT: partials vs finalize-only

| Pattern                                            | `user_speech_partial`              | Examples                                                                                                                                                                                                                                                                   |
| -------------------------------------------------- | ---------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Live WebSocket** with documented interim results | Yes, while the user talks          | Deepgram `nova-*` listen, ElevenLabs Scribe, AssemblyAI v3, Google Chirp V2 streaming, AWS Transcribe streaming, Sherpa, OpenAI Realtime                                                                                                                                   |
| **Live WebSocket, manual commit, finals only**     | No; one final per commit           | Fish Audio `transcribe-2-pro` (ElevenLabs-compatible realtime socket; set `vad.gateStt: true`, billed for the audio streamed. Fish STT sends no partial transcripts; the agent skips C1 and treats `bargeIn.requireSttPartial` as `false` for it, so no setting is needed) |
| **File / REST on utterance end**                   | No until finalize (then one final) | Groq Whisper multipart, Azure REST short audio, Google `latest_long` REST, OpenAI file JSON (`whisper-1`)                                                                                                                                                                  |
| **File SSE / committed Realtime**                  | Text deltas per vendor rules       | OpenAI file SSE, Realtime committed-turn models                                                                                                                                                                                                                            |

`poll_transcript` in Rust vendors blocks until an in-flight file POST or WS commit finishes so `finalize_utterance` can return without stalling the inbound PCM loop.

**Documented gaps:** Groq has no live listen socket; Azure REST returns finals only (Voice Live not in `vendor-azure`); Deepgram **Flux listen** is not in the documented listen matrix — use `nova-2` / `nova-3`.

### TTS: progressive vs full-body

| Pattern                  | Playback                                          | Examples                                                                                                                                       |
| ------------------------ | ------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------- |
| **Progressive**          | PCM chunks before the HTTP/WS response completes  | OpenAI chunked PCM, Deepgram Aura/Flux speak WS, ElevenLabs HTTP `/stream`, Google `StreamingSynthesize`, Cartesia WS, Fish Audio chunked HTTP |
| **Full-body then frame** | Entire audio buffered, then 20 ms outbound frames | Groq Orpheus WAV, Azure REST, Polly `SynthesizeSpeech`, ElevenLabs `eleven_v3`, many fallbacks                                                 |

`sendTextToTTS` enqueues on the outbound track at 20 ms cadence regardless; progressive vendors start playback sooner.

Full transport × model tables: [`examples/shared/VOICE_VENDOR_REFERENCE.md`](../../examples/shared/VOICE_VENDOR_REFERENCE.md#streaming-transport-matrix-voiceagent). Per-crate matrices: `crates/vendor-*/src/matrix.rs`.

## Related

- [README.md](./README.md) — quick start, Pipeline B, [mid-session language switch](./README.md#mid-session-stttts-language-switch)
- [VOICE-VAD-AND-BARGE-IN.md](./VOICE-VAD-AND-BARGE-IN.md) — tuning guide
- [crates/speech/src/lib.rs](../../crates/speech/src/lib.rs) — rustdoc entry point
