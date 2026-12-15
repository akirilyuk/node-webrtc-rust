# Sherpa TTS → STT roundtrip

Node integration test for on-device Sherpa speech: **text → TTS → WebRTC → STT → text**, with VAD and `gateStt` enabled on the listener.

Implementation: [`src/roundtrip.ts`](./src/roundtrip.ts).

## Can gaps come from our VAD?

**Yes — for timing inside and after an utterance.** **No — `minSilenceDurationMs` is not a “pause between batch phrases” knob.**

| Source                                      | What it does                                                                                                                                                                                                                                             |
| ------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **`minSilenceDurationMs` (1300 ms preset)** | How long silence must last **during** one utterance before VAD sees `SpeechEnd` (“maybe done”). Short pauses under ~1.3 s should not end the turn.                                                                                                       |
| **`sttGateHoldMs` (1000 ms default)**       | With **`gateStt: true`**, keep feeding STT after that internal speech end; **`user_speaking_end` is emitted when this hold expires** (not on the first short gap). If the user speaks again during hold, the utterance continues and no end event fires. |
| **Endpoint tail**                           | `minSilence` clamped **400–600 ms** of synthetic silence pushed to STT after hold reaches zero, then `finalize_utterance` (Rust; not duplicated on the harness speaker track).                                                                           |
| **`speechPadMs` / `minSpeechDurationMs`**   | Pre-roll and minimum voiced time before `user_speaking_start` — not inter-phrase gaps.                                                                                                                                                                   |

**Between batch phrases**, separation is:

1. Wait for `user_speech_final` (or the collector’s post-`user_speaking_end` fallback, aligned with hold + tail).
2. Trailing silence on the speaker track (duration derived from `sttGateHoldMs` + tail) so the listener still receives PCM while the gate drains.
3. Optional **`SHERPA_ROUNDTRIP_GAP_S`** — extra wall-clock silence (default `0`).

**Real-time pacing:** `streamSilence()` sends one 20 ms frame every ~20 ms wall time (same pattern as `browser-cosine-chat`), so `sttGateHoldMs` and trailing silence behave closer to a live call than a PCM burst.

## Architecture (two VoiceAgents)

The roundtrip uses **two separate `VoiceAgent` instances** on two WebRTC peers — not one agent with a PCM relay loopback.

```text
┌─────────────────────────────┐         WebRTC          ┌─────────────────────────────┐
│  Speaker (agent peer)       │   agentOut ──────────►  │  Listener (user peer)       │
│  VoiceAgent                 │      userInbound        │  VoiceAgent                 │
│  • Sherpa TTS only          │                         │  • Sherpa STT               │
│  • VAD disabled             │                         │  • VAD + gateStt (defaults) │
└─────────────────────────────┘                         └─────────────────────────────┘
```

This matches production:

- **Speaker** plays synthesized audio on its outbound track.
- **Listener** receives remote audio on its inbound track (like a phone call).
- The listener does **not** hear its own TTS; the browser does not loop playback into the mic send path either (separate capture vs speaker output, plus AEC).

The **listener** does not play TTS — its `bargeIn` setting does not stop the speaker. See [VOICE-VAD-AND-BARGE-IN.md](../../packages/sdk/VOICE-VAD-AND-BARGE-IN.md) for two-peer vs single-agent layouts.

## Quick start

```bash
cd node-webrtc-rust
npm run build:native   # after Rust changes
npm run download-stt:en --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa
npm run download-tts:en --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa

export SHERPA_STT_MODEL_PATH="$PWD/examples/voice-agent-local-sherpa/.models/sherpa-onnx-streaming-zipformer-en-kroko-2025-08-06"
export SHERPA_TTS_MODEL_PATH="$PWD/examples/voice-agent-local-sherpa/.models/vits-piper-en_US-amy-low"

npm run start:roundtrip --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa
```

## Run modes

| Mode                          | Command                                                                                                                                                                                                                                                           |
| ----------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Batch (default)**           | `npm run start:roundtrip` — 5 built-in sentences + similarity table                                                                                                                                                                                               |
| **Counting 1–20**             | `npm run start:roundtrip-counting` — one long utterance, single final (see below)                                                                                                                                                                                 |
| **Counting echo**             | `npm run start:roundtrip-counting-echo` — Agent1↔Agent2, one…ten both legs (see below)                                                                                                                                                                            |
| **Barge recovery**            | `npm run start:roundtrip-counting-barge-recovery` — full echo → barge → partial → recovery (see below)                                                                                                                                                            |
| **Concurrent 3-leg**          | `npm run start:roundtrip-concurrent-multi-client` — 3 speakers enqueue TTS with `nonBlocking: true`, STT finals overlap (see below)                                                                                                                               |
| **Load**                      | `npm run start:roundtrip-load` — 8 legs x 5 turns, gated on functional pass, reports latency/CPU/lag in a `perf_probe` line; `SHERPA_LOAD_CAPACITY=1` finds max legs before final latency degrades (see [§ Load roundtrip](#load-roundtrip-startroundtrip-load))  |
| **Language ID**               | `npm run start:roundtrip-language-id` — en/de/es TTS legs → `user_language` ISO codes (needs `download-lid` + per-lang TTS; see [§ Language ID roundtrip](#language-id-roundtrip-startroundtrip-language-id))                                                     |
| **TTS stream chunks**         | `npm run start:roundtrip-tts-stream` — compare `VOICE_TTS_STREAM_CHUNKS` buffered vs streaming first-audio + STT on both paths                                                                                                                                    |
| **Utterance timing**          | `npm run start:roundtrip-utterance-timing` — `user_speaking_end` → `user_speech_final` within 500 ms (see below)                                                                                                                                                  |
| **C1 timeouts**               | `npm run start:roundtrip-c1-timeouts` — STT no-partial timeouts: flowing frames close normally, a stopped sender waits for the 12 s bound, a 4.5 s gap mid-phrase is survived (see below)                                                                         |
| **Slow final**                | `npm run start:roundtrip-slow-final` — next turn and barge-in stay on time while a 6 s STT final is pending (see below)                                                                                                                                           |
| **Doubled word**              | `npm run start:roundtrip-doubled-first-word` — replay a committed fixture 20x on one reused listener agent; no final may start with "okay okay" (see below)                                                                                                       |
| **Two phrases**               | `npm run start:roundtrip-two-phrases` — count, pause, second sentence → **2×** `user_speech_final` (see below)                                                                                                                                                    |
| **Session record**            | `NWR_RECORD_FORMAT=wav npm run start:record` — short counting roundtrip + stereo WAV for listen-back (see below)                                                                                                                                                  |
| **Single phrase**             | `npm run start:roundtrip -- "I love America"`                                                                                                                                                                                                                     |
| **Single via env**            | `SHERPA_ROUNDTRIP_PHRASE="Hello world" npm run start:roundtrip`                                                                                                                                                                                                   |
| **Semantic barge-in**         | `npm run start:roundtrip-barge-in` — tone must not barge; spoken phrase must (see [§ Semantic barge-in E2E](#semantic-barge-in-e2e))                                                                                                                              |
| **Noisy bystander**           | `npm run start:roundtrip-noisy-bystander` — adaptive VAD + speaker gate: a bystander 15 dB below the caller must not barge in, the caller (also at -26 dBFS) must (see [§ Noisy bystander E2E](#noisy-bystander-e2e))                                             |
| **Noisy bystander, no pause** | `npm run start:roundtrip-noisy-bystander-nopause` — a bystander runs straight into the caller (0 to 250 ms gap): the speaker gate must split other→caller with no bystander words in the caller's final (see [§ No-pause bystander E2E](#no-pause-bystander-e2e)) |

All modes above are exercised in CI — see [§ CI (GitHub Actions)](#ci-github-actions).

## STT lifecycle evaluators

Shared Vitest helpers in [`src/roundtrip-stt-lifecycle-helpers.ts`](./src/roundtrip-stt-lifecycle-helpers.ts) assert **VAD/STT utterance lifecycle** event order (no Sherpa models required). Wired into counting, two-phrases, utterance-timing, barge-in, and barge-recovery E2E scripts.

| Evaluator                                | Asserts                                                                                                      |
| ---------------------------------------- | ------------------------------------------------------------------------------------------------------------ |
| `evaluateVadSttSessionOpen`              | Each VAD `SpeechStart`: `vad_triggered` → `user_stt_start` → `stt_stream_start` (tight gap, default ≤100 ms) |
| `evaluateUtteranceSessionCloseWithFinal` | Successful close: `stt_stream_end` → `user_stt_end` → `user_speaking_end` → `user_speech_final`              |
| `evaluateC1NotFoundPath`                 | Tone / no-transcript: `stt_stream_end` → `user_stt_not_found` → `user_stt_end`, **no** `user_speech_final`   |
| `evaluateNoPartialWithoutFinal`          | No orphan `user_speech_partial` without a final or C1                                                        |
| `evaluateSttLifecycleOnBargePath`        | After `agent_speaking_start`: `vad_triggered` before qualifying partial; STT stream open before partial      |
| `evaluateNormalUtteranceLifecycle`       | Open + close + no orphans (counting, two-phrases, utterance-timing)                                          |
| `evaluateBargePathLifecycle`             | Barge path open + close + no orphans (barge-in phase 3)                                                      |
| `evaluateTonePhaseLifecycle`             | Phase 2 tone: no `barge_in`, no `user_speech_final`; optional C1                                             |

```bash
npm run test:roundtrip-counting --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa
# includes src/roundtrip-stt-lifecycle.test.ts
```

When debugging failures, grep **`[speech]`** lines for `vad_triggered`, `stt_stream_*`, and `user_stt_*` before re-running — see [Debug logging](#debug-logging-e2e-failures).

## Counting roundtrip (one utterance, one final)

[`src/roundtrip-counting.ts`](./src/roundtrip-counting.ts) plays **one** long TTS phrase — the words _one_ through _twenty_ — and asserts the listener does **not** split it into multiple STT finals or extra `user_speaking_end` events (regression for mid-utterance VAD gaps while counting).

| Check               | Requirement                                                      |
| ------------------- | ---------------------------------------------------------------- |
| `user_speech_final` | **Exactly 1**                                                    |
| `user_speaking_end` | **Exactly 1**                                                    |
| Transcript          | At least **16/20** number words in the final text (configurable) |

```bash
npm run build:native
# models + SHERPA_*_MODEL_PATH as in Quick start
npm run start:roundtrip-counting --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa
```

Unit tests (no Sherpa models): `npm run test:roundtrip-counting --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa`

## Counting echo roundtrip (Agent1 ↔ Agent2, multi-round)

[`src/roundtrip-counting-echo.ts`](./src/roundtrip-counting-echo.ts) uses **two** full VoiceAgents on one loopback. **Agent 2** always replies with `You said: {recognized utterance}` (same as the multi-client `voice-handler`).

Each **round** is two legs (both must be **one** `user_speech_final` and **one** `user_speaking_end`):

| Round                 | Agent 1 speaks                             | Checks                                                                   |
| --------------------- | ------------------------------------------ | ------------------------------------------------------------------------ |
| **1 — counting**      | _one_ … _ten_                              | ≥8/10 number words; echo leg includes “you said” + ≥60% number retention |
| **2 — long sentence** | _This is a very long sentence…_ (built-in) | ≥75% word similarity; echo leg ≥60% similarity + “you said”              |

```bash
npm run build:native
# models + SHERPA_*_MODEL_PATH as in Quick start
npm run start:roundtrip-counting-echo --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa
```

| Env                                 | Default                | Purpose                                 |
| ----------------------------------- | ---------------------- | --------------------------------------- |
| `SHERPA_COUNTING_PHRASE`            | `one two … ten`        | Round 1 source phrase                   |
| `SHERPA_ECHO_LONG_SENTENCE`         | built-in long sentence | Round 2 source phrase                   |
| `SHERPA_COUNTING_ECHO_MIN_WORDS`    | `8`                    | Min number tokens on echo leg (round 1) |
| `SHERPA_ECHO_MIN_SIMILARITY`        | `0.75`                 | Min word match round 2 leg A            |
| `SHERPA_ECHO_LEG_MIN_SIMILARITY`    | `0.6`                  | Min word match round 2 echo leg B       |
| `SHERPA_ECHO_MIN_RETENTION`         | `0.6`                  | Echo content retention (both rounds)    |
| `SHERPA_COUNTING_INTER_LEG_GAP_S`   | `0.5`                  | Silence between A and B within a round  |
| `SHERPA_COUNTING_INTER_ROUND_GAP_S` | `1.0`                  | Silence between round 1 and round 2     |

Other `SHERPA_COUNTING_*` vars apply (`TIMEOUT_MS`, `VERBOSE`, etc.).

## Counting echo + language ID (staging echo-smoke order)

[`src/roundtrip-counting-echo-lid.ts`](./src/roundtrip-counting-echo-lid.ts) matches **staging echo-smoke**: Agent 1 speaks counting; Agent 2 enables Whisper LID (`minSpeechMs` **2500**, cloud default) and on `user_speech_final` **immediately** speaks `Okay. {recognized}` — no harness settle gap before echo TTS. Agent 1 inbound STT must include a **non-digit prefix** before the first number word (rejects counting-only transcripts like staging `local STT missing any prefix before counting`).

```bash
npm run build:native
npm run download-lid:whisper-tiny --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa
npm run start:roundtrip-counting-echo-lid --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa
```

Unit tests (no models): `npm run test:roundtrip-counting --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa` (includes `roundtrip-counting-echo-lid.test.ts`).

| Env                          | Default                            | Purpose                                           |
| ---------------------------- | ---------------------------------- | ------------------------------------------------- |
| `SHERPA_LID_MODEL_PATH`      | `.models/sherpa-onnx-whisper-tiny` | Whisper tiny for Agent 2 LID                      |
| `SHERPA_COUNTING_PHRASE`     | one … ten                          | Agent 1 source phrase                             |
| `SHERPA_COUNTING_TIMEOUT_MS` | `90000`                            | Wait for Agent 1 inbound echo transcript          |
| `SHERPA_LID_TTS_EXCLUSION`   | library default                    | `1`/`on` or `0`/`off` → `languageId.ttsExclusion` |

CI timeout: same bucket as `start:roundtrip-counting-echo` (`sherpa_roundtrip_timeout_sec`).

## Counting echo + LID — 10 concurrent sessions (two-process topology)

[`src/roundtrip-counting-echo-lid-multi.ts`](./src/roundtrip-counting-echo-lid-multi.ts) runs **ten** speaker↔echo pairs (default `SESSIONS=10`, ultimate tier `maxActiveConnectionsPerPod`) in a **production-shaped split**:

| Process                                                        | Role                                                                     | Sherpa pool                                                                                                                                 |
| -------------------------------------------------------------- | ------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------- |
| **Child** (`roundtrip-counting-echo-lid-multi-echo-server.ts`) | All echo agents via **`VoiceAgentSessionHost`**                          | Ultimate: `SHERPA_POOL_MAX_CONCURRENT_DECODE=2`, `SHERPA_STT_NUM_THREADS=1`, `SHERPA_POOL_MAX_CONCURRENT_TTS=2`, `SHERPA_TTS_NUM_THREADS=1` |
| **Parent**                                                     | Signaling + ten independent speaker clients (models ten client machines) | Generous: decode **10**, TTS **10**, threads **1**                                                                                          |

All sessions connect and run **concurrently** (`Promise.all`). On `user_speech_final`, the echo handler waits **100 ms** then `ctx.speak(formatEchoSmokeReply(text))` to model runner→child→`speak` IPC. LID uses cloud-default `minSpeechMs` **2500** with local-sherpa TTS (`ttsExclusion` derived — not set explicitly).

Per-hop PCM capture (`SHERPA_MULTI_PCM_CAPTURE=1` default): echo outbound metrics from the child via IPC; speaker `readSample` + STT-fed timing in the parent. Echo `[speech]` lines appear in the parent log with `[echo-sN]` prefix; `VOICE_DEBUG=1` forwards Rust `[voice-debug]` from the child.

Set `SHERPA_MULTI_SINGLE_PROCESS=1` for single-process comparison (shared ultimate pool).

**Proves:** no clipped first/middle/last counting words under concurrent load; inbound echo passes prefix matcher **and** full one…ten order; echo side `user_language` before `user_speech_final`; `user_speaking_end` immediately precedes final; no `agent_speaking_start` before `user_language`.

```bash
npm run build:native
npm run download-lid:whisper-tiny --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa
VOICE_DEBUG=1 SHERPA_COUNTING_VERBOSE=1 npm run start:roundtrip-counting-echo-lid-multi --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa
```

Unit tests (no models): `npx vitest run examples/voice-agent-local-sherpa/src/roundtrip-counting-echo-lid-multi-assert.test.ts` or `npm run test:roundtrip-counting --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa`.

| Env                           | Default         | Purpose                                                                                  |
| ----------------------------- | --------------- | ---------------------------------------------------------------------------------------- |
| `SHERPA_MULTI_SESSIONS`       | `10`            | Concurrent speaker↔echo pairs (1–20); legacy alias `SESSIONS`                            |
| `SHERPA_LID_TTS_EXCLUSION`    | library default | `1`/`on` or `0`/`off` → `languageId.ttsExclusion` on echo leg                            |
| `SHERPA_MULTI_SINGLE_PROCESS` | off             | Single-process comparison (shared ultimate pool)                                         |
| `SHERPA_MULTI_PCM_CAPTURE`    | `1` (on)        | Per-hop PCM table: echo outbound (child IPC), speaker `readSample`, STT-fed timing       |
| `SHERPA_MULTI_WAV_DIR`        | auto            | WAV dumps on failure under `.test-logs/multi-wav/<stamp>/`                               |
| `SHERPA_ROUNDTRIP_WALL_MS`    | `240000`        | Process wall clock (10 sessions @ 2-thread echo pool)                                    |
| `SHERPA_COUNTING_PHRASE`      | one … ten       | Speaker source phrase                                                                    |
| `SHERPA_COUNTING_TIMEOUT_MS`  | `90000`         | Per-session STT wait                                                                     |
| `VOICE_DEBUG`                 | off             | Rust `[voice-debug]` in parent + echo child when `1`                                     |
| `VOICE_FINALIZE_TRACE`        | off             | Only the Rust `[voice-debug] finalize path=…` timing lines when `1` (no per-frame noise) |

CI: `start:roundtrip-counting-echo-lid-multi` in `SHERPA_ROUNDTRIP_E2E_PARALLEL` (`run-sherpa-example-ci.sh`).

### Barge-in with the adaptive VAD

`roundtrip-barge-in.ts` reads `SHERPA_VAD_PROVIDER` (`energy`, the default, or `adaptive`; any other value throws) and logs it once. `scripts/ci/run-sherpa-example-ci.sh` runs `start:roundtrip-barge-in` a second time with `SHERPA_VAD_PROVIDER=adaptive` and the same assertions.

```bash
SHERPA_VAD_PROVIDER=adaptive npm run start:roundtrip-barge-in --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa
```

## Counting barge-in recovery roundtrip

[`src/roundtrip-counting-barge-recovery.ts`](./src/roundtrip-counting-barge-recovery.ts) extends the echo harness with a **barge-in** step and a **recovery** round:

| Step             | What happens                                                                                     | Pass criteria                                                                                                                                          |
| ---------------- | ------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------ |
| **1 — baseline** | Agent1 counts 1–10 → Agent2 → `You said: …` → Agent1                                             | Full echo (same as counting echo round 1)                                                                                                              |
| **2 — barge**    | Agent1 counts again → Agent2 starts `You said: …` → Agent1 Sherpa TTS barge phrase on `agentOut` | Agent1 hears **partial** echo (≤6 number words, similarity ≤55% vs full phrase); Agent2 **`user_speech_final`** matches barge phrase (≥60% similarity) |
| **3 — recovery** | Agent1 speaks recovery phrase → full `You said: …` again                                         | Echo leg includes “you said” and passes sentence echo checks                                                                                           |

```bash
npm run build:native
# models + SHERPA_*_MODEL_PATH as in Quick start
npm run start:roundtrip-counting-barge-recovery --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa
```

| Env                                  | Default                                   | Purpose                                                   |
| ------------------------------------ | ----------------------------------------- | --------------------------------------------------------- |
| `SHERPA_BARGE_RECOVERY_PHRASE`       | `good morning, this is the recovery test` | Round 3 source phrase                                     |
| `SHERPA_BARGE_RECOVERY_DELAY_MS`     | `400`                                     | Ms after Agent2 TTS starts before barge TTS on `agentOut` |
| `SHERPA_BARGE_RECOVERY_BARGE_PHRASE` | `sorry I have a question`                 | Sherpa TTS phrase Agent1 plays to barge Agent2            |
| `SHERPA_BARGE_RECOVERY_TONE_S`       | `1.0`                                     | Silence tail after barge TTS on `agentOut`                |

Interrupted leg B caps are derived, not configured: barge-in must fire within `SEMANTIC_BARGE_IN_WORST_CASE_LATENCY_MS` (2720 ms, `@node-webrtc-rust/sdk/voice`) of the barge onset, and leg B may hold at most the number words agent2 speaks in (onset + that bound) at the round 1 echo's speech rate, plus one word in flight (`deriveInterruptedLegCaps`).

Unit tests include `roundtrip-counting-barge-recovery.test.ts` in `npm run test:roundtrip-counting`.

## TTS stream-chunks roundtrip (`VOICE_TTS_STREAM_CHUNKS`)

[`src/roundtrip-tts-stream.ts`](./src/roundtrip-tts-stream.ts) runs the same **TTS → WebRTC → STT** loopback as other roundtrips, twice on one session:

1. **Buffered** — `VOICE_TTS_STREAM_CHUNKS=0` (legacy full-synth-then-play)
2. **Streaming** — `VOICE_TTS_STREAM_CHUNKS=1` (default; Sherpa progress-callback chunks)

| Check       | Requirement                                                                                                                                                                          |
| ----------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| First audio | Streaming `agent_speaking_start` beats buffered by ≥ `SHERPA_TTS_STREAM_MIN_IMPROVEMENT_MS` (default **40**), allowing `SHERPA_TTS_STREAM_MAX_REGRESSION_MS` jitter (default **80**) |
| STT         | Both modes recognize the phrase (word list + similarity ≥ 0.9)                                                                                                                       |
| Cache       | Forces `VOICE_TTS_PHRASE_CACHE=0` so the second mode is not served from cache                                                                                                        |

Also covered by ignored Rust tests (`tts_stream_chunks_integration_test`) in `run-sherpa-example-ci.sh rust|e2e`.

```bash
npm run build:native
npm run start:roundtrip-tts-stream --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa
```

Vitest (no models): `roundtrip-tts-stream.test.ts` in `npm run test:roundtrip-counting`.

## Concurrent multi-client roundtrip (3 legs, overlapping TTS)

[`src/roundtrip-concurrent-multi-client.ts`](./src/roundtrip-concurrent-multi-client.ts) spins up **three** independent speaker→listener loopbacks in one process. Each speaker calls `sendTextToTTS(phrase, { nonBlocking: true })` in a single `Promise.all` so enqueue is fast and Sherpa synthesis can overlap when `SHERPA_POOL_MAX_CONCURRENT_TTS` allows.

| Check                  | Requirement                                       |
| ---------------------- | ------------------------------------------------- |
| Enqueue wall time      | All 3 `nonBlocking` calls resolve in **< 200 ms** |
| `agent_speaking_start` | All 3 within **500 ms** spread                    |
| `user_speech_final`    | All 3 within **500 ms** spread; keyword per leg   |

```bash
npm run build:native
SHERPA_POOL_MAX_CONCURRENT_TTS=3 npm run start:roundtrip-concurrent-multi-client --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa
```

Vitest (no models): `roundtrip-concurrent-multi-client.test.ts` in `npm run test:roundtrip-counting`.

## Load roundtrip (`start:roundtrip-load`)

[`src/roundtrip-load.ts`](./src/roundtrip-load.ts) runs **N concurrent speaker→listener legs** in one process, each with several **sequential** turns (blocking `sendTextToTTS`, then trailing silence, then wait for the listener's `user_speech_final`). Phrases come from the same six-entry catalog as the concurrent example (leg `l`, turn `t` uses entry `(l + t) % 6`); leg `l` starts `(l * 137) % 500` ms after the others so legs are staggered, not lock-step.

| What         | Behavior                                                                                                                                                                                                                                                                                                               |
| ------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Gated**    | Every turn yields a `user_speech_final` containing the leg keyword; no thrown error or per-turn timeout. Exit 1 otherwise, naming `<leg> turn <n>`.                                                                                                                                                                    |
| **Reported** | One `perf_probe {json}` line: `final_latency_ms` p50/p95 (speaker `agent_speaking_end` → listener final), `tts_start_latency_ms` p50/p95 (`sendTextToTTS` call → first `agent_speaking_start`), `turn_success_rate`, `cpu_s_per_session_min`, `event_loop_lag_ms_p99`, `rss_mb_end`, `wall_s`. Latency is never gated. |

CPU, event-loop lag and wall time cover the turn phase only (after every leg is attached and warmed up).

**Phrase cache:** the six catalog phrases repeat, so with the runner TTS phrase cache (`VOICE_TTS_PHRASE_CACHE`) on, most turns would be served from memory and synthesis would not be measured. `start:roundtrip-load` and `start:roundtrip-load-ci` therefore run with `VOICE_TTS_PHRASE_CACHE=0` (a real synthesis per turn). `start:roundtrip-load-cached` is the same run with the cache on.

| Env                             | Default | Meaning                                                                     |
| ------------------------------- | ------- | --------------------------------------------------------------------------- |
| `SHERPA_LOAD_LEGS`              | `8`     | Concurrent legs (normal mode)                                               |
| `SHERPA_LOAD_TURNS`             | `5`     | Sequential turns per leg                                                    |
| `SHERPA_LOAD_CAPACITY`          | unset   | `1` = capacity mode                                                         |
| `SHERPA_LOAD_CAPACITY_MAX_LEGS` | `48`    | Capacity mode: last step to try                                             |
| `SHERPA_LOAD_SLO_DELTA_MS`      | `1000`  | Capacity mode: a step passes while final-latency p95 ≤ the 2-leg p95 + this |
| `SHERPA_LOAD_TURN_TIMEOUT_MS`   | `90000` | Per-turn STT wait                                                           |
| `SHERPA_ROUNDTRIP_WALL_MS`      | derived | Overall wall-clock limit (standard roundtrip variable)                      |

**Capacity mode** (`SHERPA_LOAD_CAPACITY=1`) runs 2, 4, 6, 8, 10, 12, 16, 20, 24, 32, 40, then 48 legs (capped by `SHERPA_LOAD_CAPACITY_MAX_LEGS`), printing one `perf_probe` line per step with the top-level keys `step_legs`, `passed`, `baseline_final_p95_ms` and `slo_delta_ms`. The 2-leg step is judged only functionally and its final-latency p95 is the baseline. Later steps pass while they have no failures and p95 ≤ baseline + `SHERPA_LOAD_SLO_DELTA_MS`; an absolute SLO would not work because final latency has a fixed VAD/gate-hold floor of about 2 s at every step. The run stops at the first failing step or at the cap, then prints `roundtrip-load capacity max_legs_at_slo=<n>`. It exits 0 unless the 2-leg step itself fails functionally.

```bash
npm run start:roundtrip-load --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa
SHERPA_LOAD_CAPACITY=1 SHERPA_LOAD_TURNS=2 npm run start:roundtrip-load --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa
```

CI runs `start:roundtrip-load-ci` (4 legs x 2 turns). Vitest (no models): `roundtrip-load-helpers.test.ts` in `npm run test:roundtrip-counting`.

## Language ID roundtrip (`start:roundtrip-language-id`)

Default LID is **once per utterance** at `minSpeechMs` of inbound PCM (not continuous). The example sets `LISTENER_MIN_SPEECH_MS` ≥ 4800 ms so the first identify scores enough Spanish before Whisper runs — GLaDOS `es` Piper can confuse `es`→`ja` in the first ~2 s. `LID_SETTLE_MS` waits for that single identify to finish, not a second mid-utterance correction pass.

## Two-phrase roundtrip (multi-client turn-taking)

[`src/roundtrip-two-phrases.ts`](./src/roundtrip-two-phrases.ts) simulates **two separate user turns** on one listener (same as one browser tab in multi-client):

| Turn      | TTS phrase                                       | Expected                                                   |
| --------- | ------------------------------------------------ | ---------------------------------------------------------- |
| **1**     | `one two … ten`                                  | `user_speaking_end` then `user_speech_final` (gap ≤500 ms) |
| **pause** | wall-clock silence (`interPhraseSilenceSeconds`) | Turn 1 fully finalized before turn 2                       |
| **2**     | `I have finished talking`                        | Second `user_speaking_end` + `user_speech_final`           |

In **multi-client**, each `user_speech_final` should trigger `voice-handler` → `You said: …` (**two agent replies**). This roundtrip does not run the handler; it only proves the Rust pipeline emits **2 finals**.

```bash
npm run build:native
npm run start:roundtrip-two-phrases --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa
```

| Env                             | Default                   | Purpose                                                           |
| ------------------------------- | ------------------------- | ----------------------------------------------------------------- |
| `SHERPA_TWO_PHRASE_FIRST`       | `one two … ten`           | Turn 1                                                            |
| `SHERPA_TWO_PHRASE_SECOND`      | `I have finished talking` | Turn 2                                                            |
| `SHERPA_TWO_PHRASE_EXTRA_GAP_S` | `1.5`                     | Extra silence between turns (on top of VAD-derived post-TTS tail) |

## Session record roundtrip (listen-back WAV)

[`src/roundtrip-record.ts`](./src/roundtrip-record.ts) runs a **short counting roundtrip** (one … ten) while capturing stereo audio via `@node-webrtc-rust/helpers` `SessionRecorder`:

| Channel | Source                                          |
| ------- | ----------------------------------------------- |
| **L**   | Speaker outbound TTS (`agentOut`)               |
| **R**   | Listener inbound received audio (`userInbound`) |

On success the script prints `LISTEN_BACK_WAV=/absolute/path/…` and writes:

`examples/voice-agent-local-sherpa/.recordings/sherpa-roundtrip-record.wav`

```bash
npm run build:native
npm run build --workspace=@node-webrtc-rust/helpers
NWR_RECORD_FORMAT=wav npm run start:record --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa
```

| Env                      | Default                                   | Purpose                                        |
| ------------------------ | ----------------------------------------- | ---------------------------------------------- |
| `NWR_RECORD_FORMAT`      | `opus` (forced `wav` in script)           | Export container                               |
| `NWR_RECORD_BITRATE_BPS` | `256000`                                  | Opus bitrate hint (native uses 256 kbps today) |
| `NWR_RECORD_MAX_SEC`     | `90`                                      | Capture cap                                    |
| `NWR_RECORD_OUTPUT_PATH` | `.recordings/sherpa-roundtrip-record.wav` | Override WAV path                              |
| `SHERPA_RECORD_PHRASE`   | `one two … ten`                           | TTS phrase                                     |

Included in Sherpa CI E2E (`start:record` in `run-sherpa-example-ci.sh`).

## C1 timeouts roundtrip (`start:roundtrip-c1-timeouts`)

[`src/roundtrip-c1-timeouts.ts`](./src/roundtrip-c1-timeouts.ts) checks the STT "no partial" safety net (C1) over real loopback WebRTC with `sttListenTimeoutMs: 4000` and the hard timeout unset (3 x 4 s = 12 s). A client writes PCM straight to a `LocalAudioTrack`, paced from an anchor, and a Sherpa listener `VoiceAgent` records speech events. Each phase is preceded by 3 s of silence frames.

| Phase | Input                                                                                | Expected                                                                                                      |
| ----- | ------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------- |
| A     | 600 ms noise, then 10 s of silence frames                                            | exactly one `user_stt_not_found` 1.5-6.5 s after the noise ends (normal endpoint close), no non-empty final   |
| B     | 400 ms of the same noise, then nothing for 16 s                                      | no `user_stt_not_found` earlier than 10 s after the sender stops, exactly one by 15 s (the 12 s hard timeout) |
| C     | TTS "one … ten" rendered once; first 1.6 s, 4.5 s of nothing, the rest, then silence | no `user_stt_not_found`; finals hold at least 8 number words in order, including one of seven to ten          |

The contract: while no PCM reaches the agent and VAD is in speech, only the hard timeout (12 s) closes the stream. A reader-side gap must not close it. Frames that keep flowing close through the normal endpoint and never wait for the 12 s bound.

Phase A shows unchanged behavior: 0.9.48 and 0.10 both close at about 2.3 s here (minSilence 1300 ms + gate hold 1000 ms). B (about 4 s on 0.9.48 vs about 11.8 s now) and C (false close at about 5.6 s and a truncated final on 0.9.48) separate the old and new behavior.

```bash
npm run start:roundtrip-c1-timeouts --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa
```

Runtime is about 75 s. Summary lines look like `[c1-smoke] phase=B notFoundAfterMs=11819 finals=[] PASS`.

## Slow final roundtrip (`start:roundtrip-slow-final`)

[`src/roundtrip-slow-final.ts`](./src/roundtrip-slow-final.ts) checks that a slow STT final does not hold up the next turn or a barge-in. The echo agent runs with `SPEECH_STT_TEST_FINAL_DELAY_MS=6000`, a test-only knob that delays every final of its STT by 6 s. The script sets it itself (not in `package.json`), so it cannot leak into other scripts. Echo agent and speaker share the process; the knob is process-wide, which is harmless because the speaker has no STT: Piper renders each phrase once into PCM, and a single paced writer (frame n due at `anchor + n x 20 ms`) sends it. Assertions use only echo-side speech events and the speaker's send time of each phrase's first voiced frame, plus the RMS of the audio the speaker receives. The echo VAD uses minSilence 500 ms and gate hold 500 ms, so the 1.5 s gap in phase A is a real utterance boundary.

| Phase | Input                                                                                                                                                                                                                                                                    | Expected                                                                                                                                                                                                                                             |
| ----- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| A     | P1 "one two three", then P2 "four five six" 1.5 s after P1's last frame (both inside the 6 s hold); the echo answers each final                                                                                                                                          | P2 `user_speaking_start` within 1000 ms of its first voiced frame; P1 final ("three", id of P1's start) before P2 final ("six", id of P2's start); no `user_stt_not_found`; two `agent_speaking_start`; P2's `user_speaking_start` before P1's final |
| B     | VAD barge-in (`useVad`, `requireSttPartial: false`). P3 "one two three"; 1.5 s after its last frame (speaker clock; `user_speaking_end` is paired with the delayed final) the echo speaks a long filler; 1 s after the filler starts, P4 "four five six" is sent over it | `barge_in` within 1000 ms of P4's first voiced frame; `agent_speaking_end` within 300 ms of `barge_in`; the speaker receives no audible agent audio from `barge_in` + 500 ms to + 1500 ms; P3 final before P4 final; `barge_in` before P3's final    |
| C     | Semantic barge-in (`requireSttPartial: true`). Same as B (three-sentence filler, about 14 s) with P5 "one two three" and P6 "four five six"                                                                                                                              | `barge_in` after P6's first `user_speech_partial`, which comes after P5's `user_speech_final`; P6 final contains "six"; `barge_in` at most 6000 + 1500 ms after P6's first voiced frame; P6's `user_speaking_start` before P5's final                |

The 1000 ms onset and barge-in bounds hold because the inbound path no longer waits for STT (VAD min-speech is 200 ms; the rest is a soft first phoneme, transport and host jitter). With the old behavior the next turn started and the barge-in fired about 6 s late. The assertions are pure functions in [`src/roundtrip-slow-final-helpers.ts`](./src/roundtrip-slow-final-helpers.ts), unit-tested in `src/roundtrip-slow-final.test.ts`.

```bash
npm run start:roundtrip-slow-final --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa
```

Expected result: exit 0 and `Slow-final roundtrip OK`, with a `PASS` line per check (`[slow-final] phase B VAD barge-in on time: PASS`). Runtime is about 60 s. A failure prints `phase A ...`, `phase B ...` or `phase C ...` plus the echo event timeline; a `[host-suspended]` line means the run is inconclusive. The knob exists only in builds that include the STT actor change; without it the finals are not delayed and the phases do not exercise the pending-final path.

## Doubled first word roundtrip (`start:roundtrip-doubled-first-word`)

[`src/roundtrip-doubled-first-word.ts`](./src/roundtrip-doubled-first-word.ts) guards against a stream-reuse bug in the Sherpa STT adapter. A reply that says "okay" once could come back as `user_speech_final` "okay okay seven three two six ten" in about 2 % of turns on staging load tests. The audio reached STT once; the online recognizer stream was reused across utterances (`InputFinished` plus `Reset`, which keeps the encoder state and the last tokens as context). The adapter now starts every utterance on a fresh stream (`finalize_utterance` in `crates/vendor-sherpa-onnx/src/stt.rs`).

| `DOUBLED_WORD_MODE`            | What it does                                                                                                                                                                                                                                                                                                 |
| ------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `replay-fixture` (default, CI) | Replays `crates/vendor-sherpa-onnx/tests/fixtures/okay-doubled-first-word-16k-mono.pcm` (upsampled to 48 kHz stereo) 20x on ONE listener agent, unpaced (`fast`), 6 s silence before and after each replay. Exit 1 on any doubled final or a replay without a final.                                         |
| `phrases`                      | 120 seeded phrases ("Okay. <4-5 number words>") rendered with Piper amy-medium at speed 0.8 and fed through a loopback with the client VAD config, 6 s apart. `DOUBLED_WORD_VARIANT=client\|nogate\|fast`, `DOUBLED_WORD_PHRASES`, `DOUBLED_WORD_SEED`. Saves doubled PCMs under `.test-logs/doubled-word/`. |

`DOUBLED_WORD_REPLAY=<path.pcm>` replays any saved 48 kHz stereo PCM instead (`DOUBLED_WORD_REPLAYS`, default 20; `DOUBLED_WORD_REPLAY_FRESH=1` for a new agent per replay). The vendor-level guard is `crates/vendor-sherpa-onnx/tests/fresh_stream_per_utterance_test.rs` (needs `SHERPA_STT_MODEL_PATH`, skips without it).

```bash
npm run start:roundtrip-doubled-first-word --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa
DOUBLED_WORD_MODE=phrases DOUBLED_WORD_VARIANT=nogate npm run start:roundtrip-doubled-first-word --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa
```

Runtime of the default mode is about 90 s. The summary line looks like `[doubled-smoke] replay variant=fast doubled=0/20 no_final=0`.

## Utterance timing roundtrip (`user_speaking_end` ↔ `user_speech_final`)

[`src/roundtrip-utterance-timing.ts`](./src/roundtrip-utterance-timing.ts) plays one counting phrase and asserts **`user_speaking_end` arrives at most 500 ms before `user_speech_final`** (regression for Sherpa finalize lag with the STT gate closed early).

```bash
npm run build:native
npm run start:roundtrip-utterance-timing --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa
```

| Env                                   | Default         | Purpose                                |
| ------------------------------------- | --------------- | -------------------------------------- |
| `SHERPA_MAX_SPEAKING_END_TO_FINAL_MS` | `500`           | Max allowed gap between the two events |
| `SHERPA_UTTERANCE_TIMING_PHRASE`      | `one two … ten` | Spoken phrase                          |

| Env                                | Default            | Purpose                    |
| ---------------------------------- | ------------------ | -------------------------- |
| `SHERPA_COUNTING_PHRASE`           | `one two … twenty` | Override spoken text       |
| `SHERPA_COUNTING_TIMEOUT_MS`       | `90000`            | Wait for transcript        |
| `SHERPA_COUNTING_MIN_NUMBER_WORDS` | `16`               | Min number tokens in final |
| `SHERPA_COUNTING_VERBOSE`          | off                | Log each speech event      |

### Default batch sentences

1. `I love America`
2. `The weather is nice today.`
3. `Hello world`
4. `Open the browser please`
5. `Speech recognition works locally`

## Similarity check

After each phrase, input and STT output are compared:

1. **Normalize** both strings: `toLowerCase()`, remove punctuation, collapse whitespace.
2. **Word similarity** = (input words found as whole tokens in recognized text) / (input word count).
3. **Pass** if similarity ≥ `SHERPA_ROUNDTRIP_MIN_SIMILARITY` (default `0.75`) and recognized text is non-empty.

Examples:

| Input (normalized)          | Recognized (normalized)              | Similarity                   |
| --------------------------- | ------------------------------------ | ---------------------------- |
| `i love america`            | `i love america`                     | 100%                         |
| `i love america`            | `thy love america`                   | 67% (fails at 75% threshold) |
| `the weather is nice today` | `the weather weather is nice to day` | 80%                          |

Exact character match is not required; STT may split or repeat words (`to day` vs `today`).

## Timing: VAD vs explicit silence

Gaps and pauses come from **two layers**: the **VoiceAgent VAD/STT pipeline** (listener) and **optional explicit PCM** on the speaker outbound track (test harness only).

### Within one phrase (listener VAD + gateStt)

| Setting                | Default                         | Role                                                                                                 |
| ---------------------- | ------------------------------- | ---------------------------------------------------------------------------------------------------- |
| `minSpeechDurationMs`  | 250                             | Voice must be present this long before `user_speaking_start`                                         |
| `minSilenceDurationMs` | 1300 (`VOICE_AGENT_VAD_PRESET`) | Silence this long before “maybe done” / gate hold (then `sttGateHoldMs` grace)                       |
| `speechPadMs`          | 300                             | Pre-roll ring size only (`speechPadMs + minSpeechDurationMs` ≈ 550 ms buffered before `SpeechStart`) |
| `gateStt`              | true                            | STT only while gate is open                                                                          |
| `gateSttOpenOnPending` | true                            | Gate opens during VAD **pending** speech (before `SpeechStart`) — covers WebRTC lead-in              |
| `sttGateHoldMs`        | 1000                            | After `SpeechEnd`, keep feeding STT for this many ms (trailing phonemes + relay)                     |
| Endpoint tail          | `minSilence` clamped 400–600 ms | Extra silence pushed to STT after hold expires, then `finalize_utterance` (Rust only)                |

**`minSilenceDurationMs` is not a gap between batch phrases.** It only controls how long silence must last **inside** an utterance before VAD declares speech ended. Natural pauses under the preset (default **1300 ms** + **1000 ms** gate hold) should not split one phrase.

### After each phrase (listener finalize path)

When the listener’s VAD fires `user_speaking_end`:

1. `sttGateHoldMs` counts down on incoming PCM frames (needs real audio/silence on the wire).
2. Hold expiry → endpoint tail silence → Sherpa `finalize_utterance` → `user_speech_final`.

The roundtrip waits for **`user_speech_final`** (or timeout / partial fallback) before starting the next phrase. That wait is the main **logical** separator between batch sentences.

### Trailing silence after TTS (speaker outbound, VAD-aligned)

After each `sendTextToTTS`, the harness waits for **`agent_speaking_end`** (or a phrase-length estimate cap), then streams trailing silence on the speaker outbound track **at real time** while the listener wait for `user_speech_final` is already in flight:

```text
postTtsSilenceS = (sttGateHoldMs + minSilenceDurationMs + margin) / 1000
```

Rust injects the STT **endpoint tail** on finalize (`minSilence` clamped 400–600 ms) — the harness does **not** add that again on the wire.

Defaults ≈ **1.55 s** trailing silence (800 + 500 + 250 ms of 20 ms frames) plus gate hold. End-to-end finalize after the user stops talking targets **~1.5–2 s** (`minSilence` + `sttGateHold` + endpoint tail). The old **~2.3 s** post-TTS padding and **multi-second estimate playback waits** after TTS had already ended were the main roundtrip slowdown.

### Harness playback timing (`AgentSpeakingEndLatch`)

Production apps do not need this — it is **test-harness-only** code in [`src/roundtrip-counting.ts`](./src/roundtrip-counting.ts), shared by all `start:roundtrip*` scripts.

#### Why it exists

Each phrase calls `playSpeakerTtsWithPostSilence`, which must:

1. Send text to Sherpa TTS on the **speaker** `VoiceAgent`.
2. Wait until outbound playback has **actually finished** before streaming trailing silence.
3. Stream trailing silence at real time so the **listener** VAD/STT gate can drain and emit `user_speech_final`.

Step 2 used to be a **fixed wall-clock estimate** (`~900 ms × word count + 3 s`, capped at 45 s). Piper often finishes much sooner; `agent_speaking_end` can fire at ~3 s while the harness still slept until ~5.7 s. That added **seconds of dead air** per phrase and made CI roundtrips feel stuck (the `[listener] still waiting for transcript (10s)` line is only a progress log every 10 s, not an extra wait).

#### Why not wait on the listener?

`agent_speaking_start` / `agent_speaking_end` are emitted by the **VoiceAgent that plays TTS** (the speaker). They appear on that agent’s `speechEvents()` async iterator.

The listener’s `speechEvents()` stream carries **user-leg** events (`user_speaking_*`, `user_speech_*`, `barge_in`). It does **not** include `agent_speaking_end` for the remote peer’s TTS. Waiting on the listener for agent end never resolves; the harness fell back to the long estimate every time.

#### Components

| Export                                                                     | Role                                                                                                                                                                                                                      |
| -------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **`AgentSpeakingEndLatch`**                                                | Counts `agent_speaking_end` on the speaker stream. `waitForNext(timeoutMs)` resolves on the **next** end event after the call (baseline pattern — safe across multi-phrase runs).                                         |
| **`startSpeakerSpeechPump(speaker, latch?)`**                              | For **speaker-only** agents (no `ListenerUtteranceCollector` on the same `VoiceAgent`). If the agent also has a collector, pass `agentEndLatch` into the collector instead — **one `speechEvents()` consumer per agent**. |
| **`waitAgentPlaybackEndRace({ phrase, waitForAgentSpeakingEnd, capMs })`** | `Promise.race` between latch wait and `estimateTtsPlaybackMs(phrase)`. Logs `playback ended (agent_speaking_end)` or `playback ended (estimate cap …)`.                                                                   |
| **`playSpeakerTtsWithPostSilence({ …, agentSpeakingEndLatch })`**          | `sendTextToTTS` → playback race → `streamSilence(postTtsSilenceS)`.                                                                                                                                                       |
| **`postTtsSilenceSeconds(config)`**                                        | `(sttGateHoldMs + minSilenceDurationMs + margin) / 1000` — does **not** include Rust endpoint tail.                                                                                                                       |

Echo / two-agent scripts use **one latch per TTS-speaking agent** (`agent1EndLatch`, `agent2EndLatch`) and pass the matching latch into `playTtsAndCollect` / `playSpeakerTtsWithPostSilence`.

#### Per-phrase timeline (typical)

```text
  sendTextToTTS
       │
       ├─► [parallel] listener already waiting for user_speech_final
       │
       ├─► waitAgentPlaybackEndRace
       │        ├─ agent_speaking_end  (~3 s)  ◄── preferred
       │        └─ or estimate cap      (~5.7 s for short phrase)  ◄── safety only
       │
       ├─► streamSilence(postTtsSilenceS)   (~1.75 s real-time PCM)
       │
       └─► listener: hold + endpoint tail → user_speaking_end → user_speech_final (~1–1.5 s after TTS end)
```

Example log (single phrase `"I love America"`):

```text
[speaker] playback wait ≤5.7s (agent_speaking_end or estimate)
[speech] [speaker] +3516ms agent_speaking_end
[speaker] playback ended (agent_speaking_end)
[speaker] post-TTS silence 1.8s
[speech] [listener] +4794ms user_speaking_end
[speech] [listener] +4794ms user_speech_final "I love America"
```

~1.3 s from `agent_speaking_end` to final — within the ~1.5–2 s target.

#### Wiring checklist (new roundtrip script)

1. Create `const agentEndLatch = new AgentSpeakingEndLatch()` (or two latches for echo).
2. Call `startSpeakerSpeechPump(speaker, agentEndLatch)` **once** after `speaker.start()` — before the first TTS.
3. Start the listener collector pump (`ListenerUtteranceCollector.startPump()`).
4. For each phrase: `const p = collector.waitForNext(…)` **before** TTS; then `playSpeakerTtsWithPostSilence({ agentSpeakingEndLatch: agentEndLatch, … })`; then `await p`.
5. Do **not** add a second `speaker.speechEvents()` loop.

#### Scripts using the harness

| Script                                 | Latches                                                                   |
| -------------------------------------- | ------------------------------------------------------------------------- |
| `roundtrip.ts`                         | 1× speaker                                                                |
| `roundtrip-counting.ts`                | 1× speaker                                                                |
| `roundtrip-utterance-timing.ts`        | 1× speaker (via `playTtsAndCollect`)                                      |
| `roundtrip-two-phrases.ts`             | 1× speaker                                                                |
| `roundtrip-counting-echo.ts`           | `agent1EndLatch`, `agent2EndLatch`                                        |
| `roundtrip-counting-barge-recovery.ts` | `agent1EndLatch`, `agent2EndLatch` (+ latch on agent2 for barge echo leg) |

`roundtrip-barge-in.ts` uses its own phase collector (no `playSpeakerTtsWithPostSilence` for the main flow).

### Between phrases (batch)

| Mechanism                    | Default                  | Purpose                                                    |
| ---------------------------- | ------------------------ | ---------------------------------------------------------- |
| Wait for `user_speech_final` | always                   | Next TTS starts only after previous utterance finalized    |
| Trailing silence (above)     | ~1.75 s from VAD timings | Lets hold + finalize complete on the listener              |
| `SHERPA_ROUNDTRIP_GAP_S`     | **0**                    | Extra explicit silence between phrases; **off by default** |

With `SHERPA_ROUNDTRIP_GAP_S=0` (default), **inter-phrase gaps come from VAD-driven finalize timing plus VAD-aligned trailing silence**, not from a separate fixed 1 s gap. The harness **must** stream that trailing PCM at real time (in parallel with waiting for `user_speech_final`) so `sttGateHoldMs` can count down on the wire; without it, the next phrase can start before finalize and STT can bleed across phrases.

Set `SHERPA_ROUNDTRIP_GAP_S=1` (or higher) only if you need extra separation beyond what hold + trailing silence provide.

### Before the first phrase

| Mechanism                   | Default | Purpose                                                                         |
| --------------------------- | ------- | ------------------------------------------------------------------------------- |
| `SHERPA_ROUNDTRIP_WARMUP_S` | 0.6 s   | Explicit silence on speaker outbound to prime WebRTC before first TTS (not VAD) |

## Environment variables

| Variable                          | Default | Purpose                                                                  |
| --------------------------------- | ------- | ------------------------------------------------------------------------ |
| `SHERPA_ROUNDTRIP_PHRASE`         | —       | Single phrase (skips 5-sentence batch)                                   |
| `SHERPA_ROUNDTRIP_MIN_SIMILARITY` | `0.75`  | Min word-match ratio to pass                                             |
| `SHERPA_ROUNDTRIP_TIMEOUT_MS`     | `45000` | Per-phrase STT timeout                                                   |
| `SHERPA_ROUNDTRIP_WARMUP_S`       | `0.6`   | Speaker warmup silence (seconds) before first TTS                        |
| `SHERPA_ROUNDTRIP_GAP_S`          | `0`     | **Extra** silence between phrases (seconds); VAD trailing usually enough |
| `SHERPA_ROUNDTRIP_VERBOSE`        | unset   | Set to `1` for per-frame VAD/STT logs                                    |

Model paths: `SHERPA_STT_MODEL_PATH`, `SHERPA_TTS_MODEL_PATH` (see main [README](./README.md)).

## Listener defaults (Sherpa example)

From [`src/resolve-voice-config.ts`](./src/resolve-voice-config.ts):

```typescript
vad: {
  enabled: true,
  threshold: 0.05,
  minSpeechDurationMs: 250,
  speechPadMs: 300,
  gateStt: true,
  sttGateHoldMs: 1000,
  bargeIn: { enabled: true, flushTts: true },
}
```

`minSilenceDurationMs` is omitted → library default **1300 ms** (see `VadConfig` in `crates/speech`).

## Expected output

```text
=== Summary ===
| # | Similarity | OK | Input | Recognized |
|---|------------|-----|-------|------------|
| 1 | 100% | yes | I love America | I LOVE AMERICA |
...

Roundtrip OK — 5 phrase(s) passed similarity check.
```

Exit code `1` if any phrase is empty or below the similarity threshold.

## Noisy bystander E2E

[`src/roundtrip-noisy-bystander.ts`](./src/roundtrip-noisy-bystander.ts) — loopback with `vad.provider: 'adaptive'` and `speakerGate: { enabled: true, modelPath, splitOnSpeakerChange: true }` (product defaults plus the opt-in split on speaker change). One client leg plays a generated `conversation` test scene: two caller enrollment utterances, then alternating caller and bystander turns at least 2.5 s apart. The bystander's voice is 15 dB below the caller and the background babble is at the scene level, also 15 dB below the caller. The agent answers every `user_speech_final` with a long reply, so every turn starts during playback. Two passes: caller at -20 dBFS, then a quiet caller at -26 dBFS (`_l26` scene), bystander and babble still -15 dB relative.

Asserted per pass (each turn takes the first `user_speaking_start` inside its scene slot; `barge_in` and finals are paired by `utteranceId`): no `barge_in` carries a bystander utterance's id and its final has `speaker: 'other'`; every caller turn barges in, its final has `speaker: 'caller'`, and qualified phrases match the manifest text (`wordSimilarity` >= 0.75; long sentences are not judged); the barge-in comes at most 300 ms after the later of `user_speaking_start` + `checkSpeechMs` (the speaker verdict) and the first `user_speech_partial` on that `utteranceId` with at least `minSttPartialTokens` tokens (what `requireSttPartial` waits for, counted as the product counts them), and at most 3 s after `user_speaking_start`. A bystander final `unknown` with `speakerUnknownReason: 'short'` (less speech than `minCheckSpeechMs`, 1500 ms) is accepted together with its barge-in, which is the documented behaviour with `suppressShortBargeIn` off; an unknown with any other reason, or none, fails. At least 1 bystander turn per pass must be `other` without a barge-in, so a pass cannot succeed without the gate scoring a bystander; how many of the -15 dB bystanders open the VAD varies per run, so no higher count is required.

**Sweeps are samples, not replays.** `phrase_sweep --seed` (the record's `leadSeed` and `babble.seed`) fixes only the tool's own draws: the clean lead, and the babble voices, sentences and phase. Piper samples its VITS noise from an unseeded RNG on every call, so every sweep renders new audio, and two runs of the same binary with the same seed give different counts ("wait a moment please", n=300 twice: 247/53 and 239/61 for its two top transcripts). A same-seed comparison between commits or settings is therefore not paired: compare pooled miss rates over several independent sweeps. Each record in `stt-phrase-qualification.json` declares its `criterion`: the `--keyword` flags it was swept with (`keywords`, `keywordFlag`), the similarity the judging test applies (`threshold`), and how many independent sweeps of `n` were clean (`sweeps`); babble entries carry their own `babble.criterion` (similarity >= 0.75, no keyword, the scene's oracle). Requalify with `phrase_sweep --record examples/voice-agent-local-sherpa/stt-phrase-qualification.json`: the sweep takes the record's keyword flags and refuses different ones, and `stt-phrase-qualification.test.ts` fails when a record's sweep output and its declared criterion disagree. A requalification lists each independent sweep in the entry's `sweepResults` (`babble.sweepResults` for babble); `criterion.sweeps` counts the clean ones, and `requalificationDefect` fails a judged phrase that missed in any of them, so a phrase needs 2 clean sweeps and one miss in either takes it out. A babble requalification once added `--keyword victor` to a record judged by similarity only and counted mishearings such as "Picture seven eight nine" (similarity 0.75, which the scene accepts) as misses.

The caller phrases the scene judges are qualified over babble, not only in silence. The clean sweep (`phrase_sweep --lead-range-ms agent`, 3000 syntheses, each with its onset drawn from the agent's range of 450-650 ms of digital silence) never puts a weak onset under background chatter, and the scene does: "excuse me please" was clean in all 3000 clean runs, yet one Piper roll of it over the scene's babble was heard as "X cuse me, please." `phrase_sweep --babble <voices-root>` repeats the scene's condition: per caller level (-20 and -26 dBFS) 1000 fresh syntheses, each over two of the scene's test-set voices reading background sentences 15 dB below the caller, already talking when the window starts, with 750 ms of babble before the onset (what the agent's STT receives) and no babble sentence starting in the last second before the caller. It scores with this test's oracle (`wordSimilarity` >= 0.75). The result is the `babble` entry of a phrase in `stt-phrase-qualification.json`, and `speaker_fixtures` only picks a scene caller phrase that met that threshold in 1000 of 1000 rolls at both caller levels (a roll can still mishear a word and pass, for example "Charlie won two three"). Since the scene now avoids phrases with a weak onset, the guard against losing the lead-in before a phrase ("excuse me" heard as "use me") is the deterministic unit tests in `crates/speech/tests/stt_split_onset_test.rs`, not this scene. S3 (noisy-bystander) caller phrases are judged only over babble (750 ms babble lead, the `babble` entry), so the guard does not require `leadRangeMs` on them; "victor seven eight nine" stays an S3 caller phrase (S3 judges by similarity >= 0.75), and swapping it needs regenerated speaker fixtures.

```bash
cargo run --release -p node-webrtc-rust-vendor-sherpa-onnx --example phrase_sweep -- \
  --stt examples/voice-agent-local-sherpa/.models/sherpa-onnx-streaming-zipformer-en-kroko-2025-08-06 \
  --tts examples/voice-agent-local-sherpa/.models/vits-piper-en_US-amy-low \
  --n 1000 --babble examples/voice-agent-local-sherpa/.models "charlie one two three"
```

`phrase_sweep --phone` sweeps a phrase over the telephony path instead of the wideband one: each synthesis, with its lead and tail silence, goes through nwr's G.711 mu-law encoder, is reduced to the exact 8 kHz samples a phone UA decodes, and is brought back to 16 kHz the way `transcribePcm` does. The `telephony-smoke` suite in the e2e repo judges the agent's reply over that path, so its phrase is qualified this way. The JSON carries `"path":"pcmu-8k"` (`"wideband"` without the flag); `--phone` cannot be combined with `--babble`.

```bash
cargo run --release -p node-webrtc-rust-vendor-sherpa-onnx --example phrase_sweep -- \
  --stt examples/voice-agent-local-sherpa/.models/sherpa-onnx-streaming-zipformer-en-kroko-2025-08-06 \
  --tts examples/voice-agent-local-sherpa/.models/vits-piper-en_US-amy-medium \
  --n 300 --phone --lead-range-ms 300-8000 "good morning, this is the recovery test"
```

```bash
npm run download-speaker --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa
cargo run --release -p node-webrtc-rust-vendor-sherpa-onnx --example speaker_fixtures -- \
  --models examples/voice-agent-local-sherpa/.models/speaker \
  --main-tts examples/voice-agent-local-sherpa/.models/vits-piper-en_US-amy-low \
  --phrases examples/voice-agent-local-sherpa/stt-phrase-qualification.json \
  --out examples/voice-agent-local-sherpa/.models/speaker-fixtures --main-levels -26 \
  --min-turn-gap-ms 2500 --bystander-db -15 --babble-clear-ms 1000 --babble-clear-pull --long-bystanders 2 --long-bystander-db -6 --only s3_test_m15
WEBRTC_INCLUDE_LOOPBACK_CANDIDATES=1 npm run start:roundtrip-noisy-bystander --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa
npm run test:roundtrip-counting --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa
```

Every turn gap in these scenes is at least 2.5 s (`--min-turn-gap-ms 2500`) and the bystander is at `--bystander-db -15`: with the product's default end of turn (1.5 s finalize plus VAD hangover), turns from two people closer than about 1.5 s merge into one transcript labelled by its first speaker. No babble sentence starts within 1 s before a caller turn (`--babble-clear-ms 1000`): Other speech that starts less than about 1 s before the caller (a voice in the background) can fall into the 1.5 s check and make it reject the caller, so the barge-in is suppressed and the final is labelled other. `--babble-clear-pull` moves such a sentence to start just before that 1 s window rather than pushing it past the caller turn, where it was usually dropped: dropped sentences left babble-free holes of 2.4 to 2.9 s, the adaptive VAD noise floor (70th percentile over the last 3 s) fell to silence, and when babble came back the next bystander turn held the VAD open into the next caller turn, which then had no speech start of its own. `--long-bystanders 2` gives the first two bystander turns a sentence from `long_background_sentences.txt` (17 to 19 words, about 4 to 6 s) instead of the short pool (7 to 10 words). The speaker gate scores only utterances with at least 1500 ms of speech from VAD start, and at −15 dB, 5 dB above the babble, the adaptive VAD trims the short sentences: in PR CI one roll had every bystander end `unknown`/`short` or never open the VAD at all (turns 1, 13, 15), so pass 2 had no bystander tagged other and failed the vacuous-pass guard, and pass 1 had only one. Both passes play the same scene, so two long bystanders cover each pass with a margin; babble and oracle are unchanged. `--long-bystander-db -6` plays those two long turns at −6 dB re the caller; the other bystander turns stay at −15 dB. At −15 dB over the babble the adaptive VAD swallowed the long bystanders: in an EU stress run both passes had no VAD start at all on turns 1 and 3 (and none on 9, 11, 13), so no bystander was tagged other (vacuous pass). At −6 dB the VAD opens on them and the speaker gate has to reject them, which is what the scene is for. `--only s3_test_m15` generates just the two scenes the roundtrip plays. CI generates the scenes in [`scripts/ci/ensure-speaker-fixtures.sh`](../../scripts/ci/ensure-speaker-fixtures.sh), called by `run-sherpa-roundtrip-e2e.sh`; the speaker model and Piper voices are baked into the CI test image (`docker/ci/Dockerfile.test`). Env: `SHERPA_SPEAKER_SCENES_DIR`, `SHERPA_SPEAKER_MODEL_PATH`. Evaluator logic: [`src/roundtrip-noisy-bystander-helpers.ts`](./src/roundtrip-noisy-bystander-helpers.ts) (Vitest, no models).

**Warm reply path (decision ii).** Before the scene clock starts, both noisy-bystander scripts make the agent synthesize one short reply (`WARM_REPLY_PHRASE`) through `sendTextToTTS` and wait for its `agent_speaking_end` (`warmReplyPath`, bound `WARM_REPLY_TIMEOUT_MS` = 30 s, named `WarmReplyTimeoutError`), while the caller leg keeps streaming silence. That loads the Piper engine pool outside the measured scene: in eu-load 43744251995 the cold first reply of pass 1 started 5581 ms after the preamble final (engine-pool load while the gate embedded the enrollment audio), 571 ms after turn 0's qualifying partial, and turn 0 had nothing to barge into. Events before the scene anchor (the warm-up) never reach the oracle. Each pass logs `first reply agent_speaking_start N ms after the first final`. A caller turn without barge-in whose qualifying partial came before the reply started fails as `harness: no reply playing at the qualifying partial at X ms (reply started at Y ms)` (`replyStartedAfterQualifyingPartial`), still a failure, never a skip; a reply that was playing and not interrupted stays a real `no barge_in`.

Reproduction (test-only hook): `NOISY_BYSTANDER_TEST_FIRST_TTS_DELAY_MS=<ms>` delays the first `sendTextToTTS` of each pass (`firstTtsDelayHook`). Without the warm-up that is the first scene reply and turn 0 fails every time at 6000 ms; with the warm-up only the warm-up waits. Never set in CI or eu-load:

```bash
WEBRTC_INCLUDE_LOOPBACK_CANDIDATES=1 NOISY_BYSTANDER_TEST_FIRST_TTS_DELAY_MS=6000 npm run start:roundtrip-noisy-bystander --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa
```

Piper synthesis is random per run and CI starts with an empty clip cache, so every CI run plays a different roll of the same scenes. To measure that variance, run the stress workflow with `reroll_fixtures: true` (`SPEAKER_FIXTURES_REROLL=1`): each iteration then generates the scenes once from a fresh, empty clip cache instead of reusing the stamped ones.

**Split on speaker change.** The babble keeps the adaptive VAD open across the 2.5 s turn gap, so without a split a caller turn and the long bystander after it end up in one STT decode, and words glue at the boundary: "victor seven eight nine" followed by "Two hikers followed the rocky trail…" came back as "Victor seven eight nineers followed the rocky trail beside the cliffs and stopped to watch the waves crash far below.". The scene turns on `speakerGate.splitOnSpeakerChange` (off by default): when the gate's further windows confirm that the caller has been replaced by another voice (two `other` windows in a row after a `caller` label; another voice followed by the caller never splits, it upgrades the utterance to the caller as with the flag off), the agent ends the caller utterance at the lowest-energy frame near the change, re-decodes only the audio before it (final reason `speaker_split`), and opens a new utterance for the rest (`user_utterance_split` with `fromUtteranceId`, `toUtteranceId`, `splitAtMs`, `from` (always `caller`), `to` (always `other`)). The run logs every split and prints per pass `user_utterance_split events: N; merged caller finals: M`. The oracle fails the pass on any merged caller final: a `caller` final whose text matches a caller phrase (`callerWindowSimilarity` >= 0.5 against the best caller-length window) and that also holds at least min(3, n) distinct words (4+ letters, not in the caller phrase) of the n such words in the bystander sentence that follows that caller turn in the manifest (`mergedCallerFinals`). An utterance that noise opened in the bystander gap, after that slot's own utterance, and that the caller's onset then joined (so no new speech start was emitted) is credited to the caller turn when its final is `caller`, it spans the caller's scene start, the caller turn has no utterance of its own and the deciding check window reaches the caller's start. Every caller turn needs a `caller` final of its own; the earlier temporary rule that accepted a caller turn absorbed into an earlier `caller` utterance is gone. The similarity threshold (0.75) and the phrase table are unchanged. Each split also prints a line `split <id> sceneSplitMs=… callerTurn=… callerEndMs=… distanceMs=… nextBystanderStartMs=…` (split point in scene time from `fromStartMs + splitAtMs − VoiceAgent.inboundMediaMs()` read just before the scene starts, against the end of the last caller turn that began before it), and the per-pass summary adds `split distance ms min/max`, `trailing glue finals`, `leading glue finals` and `exact-threshold (0.75) finals`; these are printed only, they never fail a pass. `sceneSplitMs` can read late by the inbound in-flight delay, about one 20 ms frame locally.

**Unscored-bystander leak (reported, not failing).** The VAD can open on a bystander turn that the gate only answers with `short` checks, and the caller's onset then joins the same utterance, so its first verdict comes from a window that already holds caller audio (eu-load run 43698709106, iteration 20: "Basil and crustones. Charlie one two three" as one `caller` utterance). The oracle counts it (`unscoredBystanderLeaks`) and logs the leaked words instead of failing when all of these hold: the bystander slot's utterance has a `caller` final with `speakerCheckWindows` >= 1 and its speech ends after the caller turn's scene start; the caller sentence is in that final (`wordSimilarity` >= 0.75 on the best caller-length window, the words before it are the leak); a `barge_in` exists for that utterance and every one is at or after the caller turn's scene start; the caller turn has no utterance of its own and no other final holds the caller sentence. The manifest's voiced time from the utterance start to the caller onset must also be under one check window (`CHECK_SPEECH_MS`, the product's 1500 ms `minCheckSpeechMs`): that much bystander speech means the gate scored it, so the `caller` label is a real failure (iteration 20 had about 600 ms). A barge before the caller's onset, no barge at all, a missing caller sentence, a bystander-only `caller` final or a second caller utterance still fail. This rule is weaker than a window-based one because the oracle cannot see `short` verdicts (they are native log lines, not speech events).

**Other→caller splits.** When a caller turn's utterance is cut by an other→caller `user_utterance_split` (`from: 'other'`, `to: 'caller'`), the oracle follows the split from U1 to U2 by `utteranceId` (chained) and judges the turn on U2's final, speaker and barge-in; U1's text is never credited to the turn, and a word (4+ letters, not in the caller phrase) of the bystander sentence before the turn in U2's caller final fails it. U2's check windows include those scored before the cut, so the "barge-in before the deciding window ends" bound does not apply to U2.

## No-pause bystander E2E

[`src/roundtrip-noisy-bystander-nopause.ts`](./src/roundtrip-noisy-bystander-nopause.ts) plays the no-pause scenes from `speaker_fixtures --other-to-caller 8 --only s4_test_n` (`s4_test_nNN`, out `.models/speaker-fixtures-nopause`, never committed). Each scene has a caller enrollment sentence, a 1.5 s gap, a bystander at 0 or -6 dB re the caller, then the caller 0 to 250 ms after the bystander's last word, all over babble. Every scene gets a fresh agent with the same config as the noisy-bystander roundtrip (adaptive VAD, `requireSttPartial`, speaker gate with `splitOnSpeakerChange`). The babble keeps the VAD open from the enrollment sentence to the end of the scene, and the gate enrolls only after a final, so the harness inserts 2.5 s of silence 200 ms after the enrollment sentence's end and shifts the later segments by the same amount.

```bash
WEBRTC_INCLUDE_LOOPBACK_CANDIDATES=1 npm run start:roundtrip-noisy-bystander-nopause --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa
```

The oracle ([`src/roundtrip-noisy-bystander-nopause-helpers.ts`](./src/roundtrip-noisy-bystander-nopause-helpers.ts), Vitest, no models) pairs splits and finals by `utteranceId` only. The caller's utterance is the to-utterance of an other→caller split with no later other→caller split on its chain. A scene fails when:

- a caller-labelled final holds bystander words (cut-point leak), unless it is a bounded leak (below);
- the caller's final starts with one of the bystander's last three words (leading glue), unless it is a bounded leak (below);
- the caller has no utterance of its own, no final, a final labelled other, no barge-in, or a qualified phrase below the similarity threshold;
- a barge-in lands on a bystander utterance.

A leak counts as a gate false accept, reported in its own class and not failing, only when the window that decided the split ended at or before the caller's voiced onset. That window ends at the cut utterance's `fromStartMs` + `speakerCheckWindows` × 1500 ms; the count includes the deciding window (scene `s4_test_n02`: window 3 scored 0.470 on bystander audio and ended at 13.2 s, the caller started at 14.8 s). A cut utterance without `speakerCheckWindows` fails. A cut-point leak or leading glue is a bounded leak, counted and reported in the summary line (count and words) and not failing, when the split is at or after the deciding window end minus 2 × 1500 ms (two check windows: the back-off and the fallback to the previous window start; `SpeakerGateConfig::default().check_speech_ms` in `crates/speech/src/config.rs`, mirrored by `CHECK_SPEECH_MS`). A split earlier than that bound fails. A final with a bounded leak must also have its cut at or before the caller's voiced onset (a later cut could have removed caller words; no tolerance, a missing cut time or onset fails) and, with the leaked words removed, meet the 0.75 similarity threshold (`long` callers too). A scene with no other→caller split is a reported, non-failing upgrade leak (decision ll: the gate upgraded the whole bystander utterance to `caller`, a known rare class, about 1 in 90 scenes) when all of these hold: the caller's final holds the caller's sentence (similarity 0.75 on the best caller-length window, `long` callers too) after bystander words, no other final holds that sentence, and a `barge_in` exists for that utterance with every one at or after the caller's voiced onset on the scene clock (no slack; no barge fails closed). The summary line always prints `upgrade leaks: N`, with the utterance ids and leaked words when N is above 0. A barge before the onset, a lost or cut caller sentence, a `caller` final with only bystander words and a split whose leak is out of bound still fail. Lost caller words, a scene with no caller utterance of its own and a caller final with no caller words still fail. The run also fails when no scene produced an other→caller split.

Bystander voices whose pair false-accept rate against the caller voice is 5 % or more in [`FALSE_ACCEPT_BENCH.md`](../../crates/vendor-sherpa-onnx/examples/FALSE_ACCEPT_BENCH.md) are skipped (today `libritts_r 120`, 51.5 %); a Vitest lockstep test parses the bench. `SHERPA_NOPAUSE_ONLY=s4_test_n02,...` plays only the listed scenes (debugging). Env: `SHERPA_SPEAKER_NOPAUSE_SCENES_DIR`, `SHERPA_SPEAKER_MODEL_PATH`. CI generates the scenes with `ensure_speaker_fixtures nopause` ([`scripts/ci/ensure-speaker-fixtures.sh`](../../scripts/ci/ensure-speaker-fixtures.sh)).

## Semantic barge-in E2E

[`src/roundtrip-barge-in.ts`](./src/roundtrip-barge-in.ts) — loopback with production `VOICE_AGENT_VAD_PRESET` + Sherpa STT. Tests **`requireSttPartial`** (default): interrupt only when STT sees words, not on noise.

### What barge-in is

**Barge-in** = the **listener agent** (playing TTS) stops playback and emits `barge_in` when the user is understood to have spoken over the agent.

With `requireSttPartial: true` (default in `VOICE_AGENT_VAD_PRESET`):

1. VAD `SpeechStart` while agent TTS plays → **`vad_triggered`** → **`user_stt_start`** → **`stt_stream_start`** (STT opens on VAD, not continuous pre-VAD feed).
2. First qualifying `user_speech_partial` → flush TTS + `barge_in` → `agent_speaking_end`.
3. Coughs / pure tones → often **C1** (`user_stt_not_found`) → **no barge** (UX improvement).

Set `requireSttPartial: false` to restore immediate energy-VAD barge on the same `SpeechStart` (legacy, noisier).

| Phase | Interrupt                                              | Pass criteria                                                                                                                                                                         |
| ----- | ------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 1     | None                                                   | Full phrase received on `userInbound`                                                                                                                                                 |
| 2     | 440 Hz tone on `userOut`                               | **No** `barge_in`; optional **C1** path; received audio ≥ ~75% of phase 1                                                                                                             |
| 3     | Sherpa TTS `SHERPA_BARGE_IN_BARGE_PHRASE` on `userOut` | **`vad_triggered` → STT open → `user_speech_partial` (≥2 tokens) → `barge_in` → `agent_speaking_end`**; partial includes **lead word**; `user_speech_final` ≥ **75%** word similarity |

CI runs the same harness twice:

| npm script                          | `VOICE_TTS_STREAM_CHUNKS` | Purpose                                 |
| ----------------------------------- | ------------------------- | --------------------------------------- |
| `start:roundtrip-barge-in`          | `1` (streaming)           | Product default progressive TTS enqueue |
| `start:roundtrip-barge-in-buffered` | `0`                       | Legacy fully-buffered TTS path          |

Between phases 2 and 3 the harness streams **`interPhaseSttDrainSeconds(config)`** (~3.15 s with the 1300 ms / 1000 ms preset) of silence on `userOut` so the listener STT stream from the tone phase fully closes before Phase 3 — otherwise Phase 3 can barge without a fresh `vad_triggered`.

```bash
npm run build:native
npm run test:roundtrip-counting --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa
npm run test:roundtrip-barge-in --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa
npm run start:roundtrip-barge-in --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa
npm run start:roundtrip-barge-in-buffered --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa
```

Event-order logic: [`src/roundtrip-barge-in-helpers.ts`](./src/roundtrip-barge-in-helpers.ts) + [`src/roundtrip-stt-lifecycle-helpers.ts`](./src/roundtrip-stt-lifecycle-helpers.ts) (Vitest, no Sherpa models).

| Variable                               | Default                   | Purpose                                                            |
| -------------------------------------- | ------------------------- | ------------------------------------------------------------------ |
| `SHERPA_BARGE_IN_PHRASE`               | long sentence             | Agent TTS under test                                               |
| `SHERPA_BARGE_IN_BARGE_PHRASE`         | `sorry I have a question` | User-leg TTS for phase 3                                           |
| `SHERPA_BARGE_IN_DELAY_MS`             | `700`                     | Ms after agent TTS starts before interrupt                         |
| `SHERPA_BARGE_IN_TONE_S`               | `1.0`                     | Phase 2 tone duration                                              |
| `SHERPA_BARGE_IN_MAX_RATIO`            | `0.65` local / `0.80` CI  | Phase 3 max inbound-meter `cutMs / fullMs` (same clock as Phase 1) |
| `SHERPA_BARGE_IN_MIN_FULL_AFTER_NOISE` | `0.75`                    | Phase 2 min `cutMs / fullMs`                                       |
| `SHERPA_BARGE_IN_MIN_SIMILARITY`       | `0.75`                    | Phase 3 min word similarity vs barge phrase                        |
| `SHERPA_BARGE_IN_VERBOSE`              | off                       | Log listener speech events                                         |

Success: `Semantic barge-in E2E OK — tone ignored, spoken phrase interrupted agent TTS.`

## Barge-in replay (B2) — `start:roundtrip-barge-replay`

[`src/roundtrip-barge-replay.ts`](./src/roundtrip-barge-replay.ts) — a regression guard for "replay after a barge-in plays the full phrase". It does not reproduce B2 on its own: Piper finishes the phrase (~0.5 s of synthesis) before the barge lands (~3.8 s into playback), so the cache already holds the full audio. The deterministic B2 reproduction is `crates/vendor-sherpa-onnx/tests/tts_cancel_not_cached_test.rs`.

A barge-in must not poison the TTS phrase cache. A cancelled synthesis used to be stored under the full text, so the next identical phrase played truncated (and, on the cluster path, for every later session of that project).

The phrase is four sentences plus ` Run <nonce>.` (`nonce = Date.now()`), so it is never cached before the run. `d(agent)` is the time from `agent_speaking_start` to `agent_speaking_end` for one `sendTextToTTS` call.

| Phase | Agent / cache scope                              | Action                                                                | Measured |
| ----- | ------------------------------------------------ | --------------------------------------------------------------------- | -------- |
| R     | user-leg agent, `projectId = ref-<nonce>`        | speaks P, no barge                                                    | `dRef`   |
| A     | main agent, `projectId = p1-<nonce>`             | speaks P; user leg says "sorry I have a question" 1500 ms after start | `dA`     |
| B     | main agent, `projectId = p1-<nonce>` (same as A) | speaks P again, no barge                                              | `dB`     |

Pass: `dA < 0.5 x dRef` (the barge happened) and `dB >= 0.85 x dRef` (the replay is complete). All three durations are printed on one `Barge replay:` line. Duration logic: `agentSpeakingDurationMs` and `evaluateBargeReplayDurations` in [`src/roundtrip-barge-in-helpers.ts`](./src/roundtrip-barge-in-helpers.ts) (Vitest in `roundtrip-barge-in.test.ts`). The crate-level counterpart is `crates/vendor-sherpa-onnx/tests/tts_cancel_not_cached_test.rs`.

```bash
npm run start:roundtrip-barge-replay --workspace=@node-webrtc-rust/example-voice-agent-local-sherpa
```

## What each roundtrip catches (confidence matrix)

Passing **unit tests alone** (`npm run test:roundtrip-counting`) does **not** run Sherpa — it only checks evaluators. For release confidence, run **native build + these E2E scripts** (with models):

| Script                                    | Catches                                                                                   | Does **not** catch                                                            |
| ----------------------------------------- | ----------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------- |
| `start:roundtrip-counting`                | One long utterance → **1** final; **lifecycle open/close**; no mid-count duplicate finals | Second phrase after pause; `speaking_end` without final; multi-client handler |
| `start:roundtrip-utterance-timing`        | `user_speaking_end` → `user_speech_final` within 500 ms; **lifecycle close**              | Dropped first turn when user speaks again; 2× finals                          |
| `start:roundtrip-two-phrases`             | **2×** `user_speech_final`; **2×** `vad_triggered` open sequences                         | Agent TTS echo; `voice-handler` ignore during `agent_speaking`                |
| `start:roundtrip-counting-echo`           | Bidirectional “You said” after **one** counting round                                     | Pending finalize cleared on new `SpeechStart` (fixed in Rust)                 |
| `start:roundtrip-counting-barge-recovery` | Barge truncates echo; recovery echo works; **lifecycle** on listen legs                   | Browser UI timing                                                             |
| `start:roundtrip-barge-in`                | Tone no barge (C1 ok); spoken phrase → **vad_triggered → partial → barge_in**             | Instant VAD barge; partial after agent end                                    |

**Why the bugs you saw slipped through:** earlier tests waited for **one** final per run and never simulated **phrase 1 → long pause → phrase 2** on the same listener. `SpeechStart` cleared `stt_finalize_pending`, so turn 1 never finalized until turn 2 merged in Sherpa.

**Recommended local check (matches CI):**

```bash
cd node-webrtc-rust
npm run build:native
bash scripts/ci/run-sherpa-example-ci.sh vitest   # evaluators only
bash scripts/ci/run-sherpa-example-ci.sh rust     # models + TTS phrase-cache ignored cargo tests
bash scripts/ci/run-sherpa-example-ci.sh e2e      # models + phrase-cache tests + all start:roundtrip-* scripts
# or: bash scripts/ci/run-pr-tests-full.sh        # full PR quality + integration
```

## CI (GitHub Actions)

Sherpa roundtrips run on every PR and on `main` when the **Test** job executes [`run-pr-integration.sh`](../../scripts/ci/run-pr-integration.sh).

| Job         | Script                                                                                                                                                   | Sherpa roundtrip coverage                                                                                                       |
| ----------- | -------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------- |
| **Quality** | [`run-pr-quality.sh`](../../scripts/ci/run-pr-quality.sh) → [`run-sherpa-example-ci.sh typecheck`](../../scripts/ci/run-sherpa-example-ci.sh) + `vitest` | Typecheck + **Vitest evaluators** (`test:roundtrip-counting`) — no model download                                               |
| **Test**    | [`run-pr-integration.sh`](../../scripts/ci/run-pr-integration.sh) → [`run-sherpa-example-ci.sh e2e`](../../scripts/ci/run-sherpa-example-ci.sh)          | Downloads EN Kroko STT + Piper TTS, runs **TTS phrase-cache** ignored cargo tests, then **all** `start:roundtrip*` entry points |

E2E order in CI (same as [`run-sherpa-example-ci.sh`](../../scripts/ci/run-sherpa-example-ci.sh)): phrase-cache rust tests → counting → utterance-timing → two-phrases → **barge-in** → counting-echo → counting-barge-recovery → concurrent-multi-client → language-id → tts-stream → **load-ci** → batch roundtrip.

Path filter: changes under `examples/**` trigger the **examples** filter and run quality + test when other filters also match — see [`scripts/ci/README.md`](../../scripts/ci/README.md#sherpa-roundtrip-e2e-integration-job).

## Host suspended (`[host-suspended]`)

Every roundtrip script watches its own event loop. If the process did not run for more than two seconds (a closed laptop lid, macOS maintenance sleep, `SIGSTOP`, or a blocked event loop), the failure report starts and ends with a `[host-suspended] host process did not run for N s ...` line. The wall-clock timeouts in that run expired while nothing executed, so the failure is not a test result. A local `ci:verify:checks` run that sleeps part-way through is invalid; run it again with the machine awake (for example under `caffeinate -i`).

To confirm on macOS, look for sleep entries around the failure time:

```bash
pmset -g log | grep -E "Sleep|DarkWake"
```

## Debug logging (E2E failures)

Every `start:roundtrip*` script calls `installRoundtripWallClockTimeout()` at startup.

| Context                                                                                | `[speech]` events                      | `[voice-debug]` / topology                                        |
| -------------------------------------------------------------------------------------- | -------------------------------------- | ----------------------------------------------------------------- |
| **Local** (`npm run start:roundtrip*`)                                                 | **On** (browser `speech_event` parity) | **On** by default                                                 |
| **CI** ([`run-sherpa-roundtrip-e2e.sh`](../../scripts/ci/run-sherpa-roundtrip-e2e.sh)) | **On** (streamed to CI log)            | **Off** on first pass; **re-run with `VOICE_DEBUG=1`** on failure |

| Output                                                          | Env                                  | Meaning                                                                                            |
| --------------------------------------------------------------- | ------------------------------------ | -------------------------------------------------------------------------------------------------- |
| `[ci-step] START/OK/FAIL (N/M)`                                 | CI scripts                           | Which integration step is running (see `scripts/ci/ci-step.sh`)                                    |
| `[topology] [signaling\|agent-pc\|user-pc\|listener\|user-sim]` | default on locally; `=0` in CI quiet | Loopback attach + ICE — [`roundtrip-topology-log.ts`](./src/roundtrip-topology-log.ts)             |
| `[e2e-phase]`                                                   | default on                           | Phase boundaries in multi-phase scripts (e.g. barge-in)                                            |
| `[voice-debug]` on **stderr**                                   | `VOICE_DEBUG=1`                      | Rust VAD/STT/gate-hold in `crates/speech`                                                          |
| `[speech] [Phase N] +Nms <event>` on **stderr**                 | `SHERPA_COUNTING_VERBOSE=1`          | Every speech event (like multi-client `speech_event` → browser log)                                |
| Structured failure dump                                         | on `exit 1`                          | Leg stats, finals, re-run hints — [`roundtrip-failure-debug.ts`](./src/roundtrip-failure-debug.ts) |

Opt out of speech events: `SHERPA_ROUNDTRIP_EVENT_LOG=0`. Opt out of rust debug locally: `VOICE_DEBUG=0` or `SHERPA_ROUNDTRIP_DEBUG=0`; topology banners `SHERPA_ROUNDTRIP_TOPOLOGY_LOG=0`. Wall-clock cap: `SHERPA_ROUNDTRIP_WALL_MS` (invalid/zero values fall back to per-script default). **Local CI parity:** `npm run ci:verify:pr-full` (host) or `npm run ci:verify:pr-test:docker` (optional Docker) — see [`scripts/ci/README.md`](../../scripts/ci/README.md).

## Related docs

- [`src/roundtrip-stt-lifecycle-helpers.ts`](./src/roundtrip-stt-lifecycle-helpers.ts) — shared VAD/STT lifecycle evaluators (Vitest)
- [`src/roundtrip-counting.ts`](./src/roundtrip-counting.ts) — shared harness: `AgentSpeakingEndLatch`, `startSpeakerSpeechPump`, `playSpeakerTtsWithPostSilence`, timing helpers
- [`packages/sdk/VOICE-API.md`](../../packages/sdk/VOICE-API.md) — SDK voice exports and speech events
- [`packages/sdk/VOICE-VAD-AND-BARGE-IN.md`](../../packages/sdk/VOICE-VAD-AND-BARGE-IN.md) — VAD/barge-in use cases and defaults
- [Example README](./README.md) — browser demo, model download
- [`crates/vendor-sherpa-onnx/README.md`](../../crates/vendor-sherpa-onnx/README.md) — model layout
- [`packages/sdk/README.md`](../../packages/sdk/README.md) — `VoiceAgent` / VAD config reference
