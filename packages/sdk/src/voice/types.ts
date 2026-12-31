/**
 * Speech event and configuration types for {@link VoiceAgent}.
 *
 * Runtime behavior (VAD, `gateStt`, barge-in, finalize) is implemented in Rust
 * (`node-webrtc-rust-speech`). See [VOICE-API.md](../../VOICE-API.md) and
 * [VOICE-VAD-AND-BARGE-IN.md](../../VOICE-VAD-AND-BARGE-IN.md).
 *
 * @packageDocumentation
 */

import type { LocalAudioTrack } from '../LocalAudioTrack'
import type { AudioMixGraph } from '../mix/AudioMixGraph'
import type { RemoteAudioTrack } from '../RemoteAudioTrack'

/** How {@link SpeechEvent} is delivered: Node callbacks, `speechEvents()` iterator, or both. */
export type EventDeliveryMode = 'callback' | 'stream' | 'both'

/** VAD internal sample rate. Inbound WebRTC PCM is resampled to mono 16 kHz for STT. */
export type VadSampleRate = 8000 | 16000

/**
 * Barge-in: stop agent TTS playback and emit `barge_in`.
 *
 * With `requireSttPartial: true` (default), interrupt during **agent TTS** waits for a
 * qualifying `user_speech_partial` — coughs and tones that do not transcribe do not cut playback.
 */
export interface BargeInConfig {
  /** Master switch for flush + `barge_in` event. Default true. */
  enabled?: boolean
  /**
   * When true (default), inbound VAD `SpeechStart` can trigger barge-in (`vad.enabled` required).
   * When false, only {@link VoiceAgent.flushTts} triggers barge-in — no auto-interrupt on noise.
   */
  useVad?: boolean
  /** Clear pending TTS PCM when barge-in runs. Default true. */
  flushTts?: boolean
  /**
   * While agent TTS is playing, defer barge-in until STT emits a qualifying partial
   * (semantic interrupt). Default true. Requires STT on the agent.
   */
  requireSttPartial?: boolean
  /**
   * Minimum whitespace-separated tokens (with ≥1 alphanumeric) in the STT partial before
   * barge when `requireSttPartial` is true. Default **2** — rejects mid-word fragments
   * (`"St"`) and single-token noise.
   */
  minSttPartialTokens?: number
  /**
   * @deprecated Use {@link minSttPartialTokens}. Legacy alias — same numeric meaning
   * (token count, not character length). Ignored when `minSttPartialTokens` is set.
   */
  minSttPartialChars?: number
  /**
   * Optional: ignore VAD barge for this many ms after agent TTS starts (speaker echo).
   * Default 0. Prefer `requireSttPartial` for most setups.
   */
  agentPlaybackGuardMs?: number
}

/** Parameters of the `adaptive` VAD provider. Defaults are provisional until the bench picks them. */
export interface AdaptiveVadConfig {
  /** Start of the call (ms) where the plain energy rule (`vad.threshold`) decides. Default 400. */
  warmupMs?: number
  /** Window (ms) of inactive frames the noise level is read from. Default 3000, min 500. */
  noiseWindowMs?: number
  /** Percentile (1-99) of that window taken as the noise level. Default 70. */
  noisePercentile?: number
  /** Speech must be this many dB above the noise level (0-30). Default 6. */
  noiseMarginDb?: number
  /** Also raise the threshold to halfway between noise and the caller's level. Default true. */
  useSpeechLevel?: boolean
  /** Once speaking, stay active while within this many dB below the threshold (0-30). Default 3. */
  hysteresisDb?: number
  /** Lower clamp of the threshold, dBFS. Default -50. */
  minThresholdDbfs?: number
  /** Upper clamp of the threshold, dBFS (at most 0). Default -10. */
  maxThresholdDbfs?: number
  /** If an utterance stays open longer than `stuckActiveMs`, its active frames also feed the noise window until the utterance ends, so a level step in the background noise cannot hold the VAD open. Default 8000, min 1000. */
  stuckActiveMs?: number
}

/**
 * Voice activity detection and STT gating.
 *
 * Prefer {@link VOICE_AGENT_VAD_PRESET} for voice bots; use {@link DEFAULT_VOICE_AGENT_VAD}
 * to match Rust defaults exactly.
 */
export interface VadConfig {
  /** Master VAD switch. Default true. */
  enabled?: boolean
  /**
   * `energy` = RMS VAD (default native build).
   * `adaptive` = energy VAD whose threshold follows the noise floor and the caller's level
   * (see {@link AdaptiveVadConfig}); opt-in, for noisy or quiet callers.
   * `silero` = neural VAD if the `.node` was built with `silero-vad`. Silero treats continuous
   * background voices as speech and does not end turns in babble, so it is not recommended for
   * noisy calls; it is not in the default build.
   */
  provider?: 'energy' | 'adaptive' | 'silero'
  /**
   * Energy: ~0.05–0.2. Silero: speech probability ~0.3–0.6.
   * Adaptive: only the warm-up threshold (first `adaptive.warmupMs`); afterwards the level
   * follows the noise floor.
   */
  threshold?: number
  /** Parameters of `provider: 'adaptive'`; ignored by the other providers. */
  adaptive?: AdaptiveVadConfig
  /** Minimum voiced time before `user_speaking_start`. Default 250 ms. */
  minSpeechDurationMs?: number
  /**
   * Silence duration before internal `SpeechEnd` (intra-utterance gaps).
   * Default 500 ms in preset. Not inter-phrase batch spacing.
   */
  minSilenceDurationMs?: number
  /** Pre-roll ring capacity (ms); fed to STT at `SpeechStart` when `gateStt`. Default 300. */
  speechPadMs?: number
  sampleRate?: VadSampleRate
  bargeIn?: BargeInConfig
  /**
   * When true, STT only receives PCM while the gate is open (speech, hold, closing).
   * `user_speaking_end` timing follows `sttGateHoldMs` — see VOICE-VAD-AND-BARGE-IN.md.
   */
  gateStt?: boolean
  /** When `gateStt` is true, feed STT during VAD pending speech (WebRTC lead-in). Default true. */
  gateSttOpenOnPending?: boolean
  /** After VAD speech end, keep feeding STT (ms). Default 1000. */
  sttGateHoldMs?: number
  /** After `vad_triggered`, emit `user_stt_not_found` when no partial within this window (ms). Default 4000. */
  sttListenTimeoutMs?: number
  /** Grace after last partial or VAD `SpeechEnd` before forcing `user_speech_final` (ms). Default 1500. */
  utteranceFinalizeTimeoutMs?: number
}

export interface EventsConfig {
  mode?: EventDeliveryMode
}

export type SttVendor =
  | 'openai'
  | 'deepgram'
  | 'elevenlabs'
  | 'fishaudio'
  | 'mistral'
  | 'inworld'
  | 'soniox'
  | 'speechify'
  | 'google'
  | 'assemblyai'
  | 'groq'
  | 'azure'
  | 'aws'
  | 'local-sherpa'
  /** @internal cloud runner only */
  | 'cluster-sherpa'
  | 'mock'

export type TtsVendor =
  | 'openai'
  | 'deepgram'
  | 'elevenlabs'
  | 'google'
  | 'cartesia'
  | 'fishaudio'
  | 'mistral'
  | 'gradium'
  | 'groq'
  | 'azure'
  | 'aws'
  | 'local-sherpa'
  /** @internal cloud runner only */
  | 'cluster-sherpa'
  | 'mock'

export interface SttConfig {
  provider: SttVendor
  model?: string
  /** Directory with Sherpa ONNX weights (tokens.txt + encoder/decoder/joiner .onnx). */
  modelPath?: string
  language?: string
  apiKey?: string
  /** @internal gRPC speech-service / pool Service URL (runner only). */
  endpoint?: string
  /**
   * Transport to the vendor API: `'websocket'`, `'http'` (streamed HTTP; HTTP/2 when the vendor
   * negotiates it, else HTTP/1.1) or `'auto'` (default: the vendor default from
   * `@node-webrtc-rust/voice-catalog`, `defaultSttTransport`). A value the vendor does not offer
   * for this leg fails the config; the voice catalog `sttTransports(vendor)` / `ttsTransports(vendor)`
   * list what is allowed.
   */
  transport?: 'auto' | 'websocket' | 'http'
}

export interface TtsConfig {
  provider: TtsVendor
  model?: string
  /** Directory with Sherpa VITS/Piper weights (model.onnx, tokens.txt, espeak-ng-data). */
  modelPath?: string
  /** Speaker id for multi-speaker Piper models (default 0). */
  voice?: string
  apiKey?: string
  /** @internal gRPC speech-service / pool Service URL (runner only). */
  endpoint?: string
  /**
   * Transport to the vendor API: `'websocket'`, `'http'` (streamed HTTP; HTTP/2 when the vendor
   * negotiates it, else HTTP/1.1) or `'auto'` (default: the vendor default from
   * `@node-webrtc-rust/voice-catalog`, `defaultTtsTransport`). A value the vendor does not offer
   * for this leg fails the config; the voice catalog `sttTransports(vendor)` / `ttsTransports(vendor)`
   * list what is allowed.
   */
  transport?: 'auto' | 'websocket' | 'http'
  /**
   * Real-time silence (ms) on outbound audio after each TTS utterance. `0` disables.
   * When unset, derived from VAD gate hold + min silence + 250 ms.
   */
  postUtteranceSilenceMs?: number
  /**
   * `'auto'` (default): the first letter after `. `, `! `, `? ` is uppercased in the text handed
   * to the TTS engine only; the caller's text is unchanged everywhere else (not after a single
   * letter like "I." and not before a fragment of fewer than 2 words). Local Sherpa/Piper
   * does not end a sentence at `. e`, so lowercase STT finals ("Okay. eight one") would be
   * rendered as one sentence with late first audio and no pause.
   * `'off'`: the engine gets the text as given.
   */
  sentenceCase?: 'auto' | 'off'
}

/**
 * Offline spoken-language identification (e.g. Sherpa Whisper tiny).
 *
 * Emits `user_language` only — does **not** call {@link VoiceAgent.updateStt} or
 * {@link VoiceAgent.updateTts}. Wire LID to mid-session swap in your application if desired.
 */
export interface LanguageIdConfig {
  /** Default true when `modelPath` is set. Set `false` to disable. */
  enabled?: boolean
  /** Directory with Whisper encoder/decoder ONNX for spoken language ID. */
  modelPath?: string
  /**
   * Optional ISO 639-1 allowlist. The local Whisper identifier decides among these languages:
   * when its top pick is outside the list but within `allowlistMaxGap` logits of the best
   * listed language, that listed language is reported. Codes still outside the list are
   * ignored (`language_id_skipped` with reason `undetermined`) unless `reportOutOfSet` is `true`, in which case the top language is emitted as `user_language`. With `timing: 'early'`, an
   * early pick outside the list and beyond the gap gets one more identify at end of utterance.
   */
  allowlist?: string[]
  /**
   * Largest Whisper logit gap between the top language and the best `allowlist` language at
   * which the allowlist language is chosen. Finite, >= 0. Default 3.0 (calibrated on
   * Whisper tiny so that clean speech in an allowed language is not lost to a close
   * out-of-list pick, while clearly different languages stay undetermined).
   */
  allowlistMaxGap?: number
  /**
   * With `timing: 'early'` and an `allowlist`: when the early identify's logit margin between
   * the best and the second-best listed language is below this, its pick is not final. One more
   * identify runs at end of utterance and the listed language with the highest summed logit
   * over both clips is reported. Finite, >= 0; `0` turns it off. Default 2.0 (calibrated on
   * Whisper tiny so a close early pick between allowed languages does not leave a Spanish
   * caller in English).
   */
  allowlistMinMargin?: number
  /**
   * With an `allowlist`: when `true`, a language that is still outside the list after the
   * end-of-utterance second pass (beyond `allowlistMaxGap`) is emitted as `user_language`
   * with the top language instead of being ignored (`language_id_skipped` `undetermined`).
   * Use it to announce an unsupported language. Default `false`.
   */
  reportOutOfSet?: boolean
  /**
   * Minimum speech (ms) before the first identify attempt. Counts VAD-voiced audio;
   * pauses between words count, silence after the caller stops speaking does not. Default 1000.
   */
  minSpeechMs?: number
  /**
   * @deprecated Use `timing: 'continuous'`. When `true`, re-run identify during a long
   * utterance after each pass completes. Default (unset/false): once per utterance. Uses extra CPU and can starve Piper TTS,
   * stretching gaps between sentences so short first TTS bursts may be missed.
   */
  continuous?: boolean
  /**
   * When language ID runs. Default `'end_of_utterance'`: one identify at utterance close.
   * `'early'`: exactly one identify as soon as `minSpeechMs` of speech is buffered, never again
   * for that utterance (same CPU cost as `end_of_utterance`, but earlier). `'continuous'`:
   * repeated passes during a long utterance (more CPU). Takes precedence over `continuous`.
   */
  timing?: LanguageIdTiming
  /** Maximum PCM clip (ms) fed to the identifier per pass. Default 5000. */
  lidMaxClipMs?: number
  /** Fault-path max wait (ms) when gating `user_speech_final` on hung LID. Default 3000. */
  lidGateMaxWaitMs?: number
  /**
   * When true, gate final/TTS on in-flight LID (local Sherpa TTS only by default).
   * When false, final and TTS are never delayed; `userLanguage` follows when identify completes.
   */
  ttsExclusion?: boolean
  /**
   * In-cluster detection pod (gRPC URL). When set, identify runs there instead of in this
   * process; `modelPath` is then the model path on the pod. Unset: local detection.
   */
  endpoint?: string
  /** Bearer token for `endpoint`. Never logged. */
  apiKey?: string
  /** Client timeout (ms) around connect plus call of one remote identify. Default 2500. */
  timeoutMs?: number
}

/** Full configuration for {@link VoiceAgent}. */
export interface VoiceAgentConfig {
  vad?: VadConfig
  events?: EventsConfig
  stt?: SttConfig
  tts?: TtsConfig
  languageId?: LanguageIdConfig
  /** `replayLastUtterance()` tuning. */
  replay?: ReplayConfig
  /** Trailing outbound silence after TTS (ms). Deploy JSON may set `tts.postUtteranceSilenceMs`. */
  postUtteranceSilenceMs?: number
  /**
   * Inbound RNNoise before VAD/downsample. Default off (`provider` omitted or `'none'`).
   * Operates on stereo 48 kHz PCM; adds ~10 ms algorithmic delay. Not caller isolation.
   */
  noiseSuppression?: {
    provider?: 'none' | 'rnnoise'
  }
  /**
   * Caller verification. Off by default.
   *
   * The caller's voice is learned from their first utterances (`enrollSpeechMs` of speech) and
   * every later utterance is checked against it (`checkSpeechMs` of speech, about 20 ms of CPU).
   * While the agent speaks and the voice is enrolled, a barge-in waits for the verdict, so it is
   * delayed by up to `checkSpeechMs` plus `verifyTimeoutMs`. A voice that does not match does not
   * barge in; its final carries `speaker: 'other'` (`onMismatch: 'flag'`) or is replaced by a
   * `user_speech_ignored` event (`'drop'`). Utterances shorter than `minCheckSpeechMs`, and any
   * check that fails or times out, are `speaker: 'unknown'` and behave as without the gate.
   *
   * Use it with `vad.provider: 'adaptive'`. With the energy VAD, turns in background noise split
   * into short pieces, which are more often `unknown`.
   *
   * Voice embeddings are biometric data. They stay in process memory: never logged, emitted,
   * stored or sent anywhere. Tell your users when you enable this.
   */
  speakerGate?: {
    enabled?: boolean
    /** Speaker embedding model, e.g. `nemo_en_titanet_small.onnx`. Required when enabled. */
    modelPath?: string
    /** Cosine similarity in (0, 1) at or above which an utterance is the caller. Default 0.459. */
    threshold?: number
    /** Speech (ms) used to learn the caller. Default 3000. */
    enrollSpeechMs?: number
    /** Speech (ms) of an utterance used for one check. Default 1500. */
    checkSpeechMs?: number
    /**
     * Clips with less speech than this (ms) are not scored: `speaker: 'unknown'`, fail open.
     * Default 1500: genuine-caller false rejects were 11.7 % at 1.0 s, 3.1 % at 1.25 s and
     * 0.8 % at 1.5 s (test set). Must not exceed `checkSpeechMs` (rejected at config time). See "Minimum check length" in VOICE-VAD-AND-BARGE-IN.md.
     */
    minCheckSpeechMs?: number
    /**
     * Opt-in, default `false`. An utterance that ended with less speech than `minCheckSpeechMs`
     * normally releases its deferred barge-in at its end. When `true` that barge-in is suppressed
     * (as for `other`), for caller and bystander alike. Other `unknown` verdicts (not enrolled,
     * check failed or timed out) still barge in. See "Minimum check length" in
     * VOICE-VAD-AND-BARGE-IN.md.
     */
    suppressShortBargeIn?: boolean
    /**
     * Default `true`. While an utterance's verdict is `other` and the utterance keeps going, each
     * next `checkSpeechMs` of speech is checked again, up to `recheckMaxWindows` windows. A
     * `caller` window releases the held barge-in (no earlier than n × `checkSpeechMs` of speech
     * for the n-th window, see `speakerRecheckBargeEarliestMs`) and labels the final `caller`
     * with `speakerRechecked: true`. Never runs after a `caller` or `unknown` verdict. `false`
     * keeps one check per utterance, unless `splitOnSpeakerChange` is on: the split implies the
     * re-check, so windows keep being scored and an `other` utterance's barge-in is held (not
     * suppressed) either way. See "Re-check after other" in VOICE-VAD-AND-BARGE-IN.md.
     */
    recheckOnOther?: boolean
    /**
     * Default 12. Windows scored per utterance while the verdict stays `other`, the first check
     * included (12 windows = 18 s of speech with the default `checkSpeechMs`). `2` is the 0.15.0
     * behaviour (one re-check). `0` removes the cap. `1` is rejected (use `recheckOnOther: false`).
     * Ignored when `recheckOnOther` is `false`, unless `splitOnSpeakerChange` is on.
     */
    recheckMaxWindows?: number
    /**
     * Opt-in, default `false`. Keeps scoring windows after the first verdict and splits the
     * utterance at a confirmed voice change, in both directions: caller to someone else (2
     * consecutive windows) and someone else to the caller (1 `caller` window). The first part is
     * re-decoded on its own and final-ed with `reason: 'speaker_split'`, the rest becomes a new
     * utterance. A `user_utterance_split` event marks the split. Each split opens one extra STT
     * stream. Needs `recheckMaxWindows` other than `1`.
     *
     * Since 0.19.0 this also splits someone else followed by the caller. Before, that change
     * upgraded the whole utterance to `caller`, with the other voice's words in it. A project that
     * already sets `true` now gets two utterances there: the first labelled `other`, the second
     * `caller`, but only when one of the `other` windows scored below 0.20. When every `other`
     * window was close to the threshold, the whole utterance is upgraded to `caller` instead, as
     * in 0.18.4, so the caller's own words are not cut.
     *
     * When an other-to-caller split is skipped (`not_speaking`, `replay_overflow`,
     * `replay_not_aligned`, `no_replay_pcm`, `split_out_of_range`, `stt_unavailable`), the
     * utterance falls back to `caller` with the other voice's words in it, and that upgraded
     * utterance is not split again. See "Split on speaker change" in VOICE-VAD-AND-BARGE-IN.md.
     */
    splitOnSpeakerChange?: boolean
    /**
     * Opt-in, default `false`. Only with `splitOnSpeakerChange` (no effect while it is off). Moves
     * the in-memory reference voice toward confident caller windows, so a caller whose channel
     * drifts (EQ, codec, level) is rejected less often. Only an utterance that ended with no split
     * and with every window `caller` contributes; the update is small, and is rejected when it
     * would move the reference too far from the enrolled voice. Nothing is stored or emitted.
     * Trade-off: in a LibriSpeech bench (40 speakers) the false-reject rate under drift fell (13.6% to 2.2%),
     * but bystander accepts rose on every set, which is why it is off by default.
     */
    adaptReference?: boolean
    /** `'flag'` (default) keeps the final with `speaker: 'other'`; `'drop'` emits `user_speech_ignored`. */
    onMismatch?: 'flag' | 'drop'
    /** Bound (ms) on one check and on a final waiting for its verdict. Default 500. */
    verifyTimeoutMs?: number
    /**
     * Whether the verdict can hold a barge-in. `'caller_only'` (default): a bystander (`other`)
     * cannot interrupt the agent, `unknown` verdicts fail open. `'anyone'`: barge-in ignores the
     * verdict; scoring, labels and `onMismatch: 'drop'` still apply.
     */
    bargeIn?: SpeakerGateBargeIn
    /**
     * Bound (ms) on loading the speaker model when the gate is first enabled at runtime with
     * {@link VoiceAgent.setSpeakerGate}. The load runs off the audio path. Default 10000.
     */
    modelLoadTimeoutMs?: number
  }
}

/** `speakerGate.bargeIn`: whether the speaker verdict can hold a barge-in. */
export type SpeakerGateBargeIn = 'caller_only' | 'anyone'

/**
 * Runtime speaker gate change ({@link VoiceAgent.setSpeakerGate}). Omitted fields keep their
 * value. The change applies from the next utterance; enrollment is kept.
 */
export interface SpeakerGateUpdate {
  /**
   * Turn the gate on or off. Turning it on needs `speakerGate.modelPath` in the agent config;
   * the first enable loads the model (finals say `speakerUnknownReason: 'loading'` until it is
   * loaded). Turning it off releases a barge-in held for the live utterance.
   */
  enabled?: boolean
  onMismatch?: 'flag' | 'drop'
  bargeIn?: SpeakerGateBargeIn
}

/**
 * Session-scoped OpenTelemetry attributes and W3C trace propagation for {@link VoiceAgent.start}.
 */
export interface VoiceSessionContext {
  sessionId?: string
  traceId?: string
  projectId?: string
  orgId?: string
  buildId?: string
  /** W3C `traceparent` header value from upstream HTTP/gRPC. */
  traceparent?: string
}

/** Options for {@link VoiceAgent.sendTextToTTS}. */
export interface SendTextToTtsOptions {
  /** When true, resolve as soon as the utterance is queued. Default: wait for synthesis + playback. */
  nonBlocking?: boolean
  /**
   * Default `true`. When `false`, VAD and STT-partial barge-in do not flush or cancel this
   * utterance while it synthesizes or plays (no `barge_in` / `agent_speaking_end` is emitted
   * for the suppressed barge). Jobs queued after it stay interruptible. Explicit `flushTts()`,
   * `stop()` and `updateTts({ cancelInflight: true })` still stop it.
   */
  interruptible?: boolean
  /**
   * Tags this reply's events: `agent_reply_start` / `agent_reply_end`, and `tts_phrase_cache_hit` /
   * `tts_wait` / `agent_speak_failed`. Replies sent without it emit none of the reply events.
   */
  replyId?: string
}

/**
 * Speech lifecycle events from the native pipeline.
 *
 * **Agent events** (`agent_speaking_*`) are emitted only on the VoiceAgent that plays TTS,
 * not on a separate listener peer in a two-agent loopback.
 */
export type SpeechEventType =
  | 'user_speaking_start'
  | 'user_speaking_end'
  | 'user_speech_partial'
  | 'user_speech_final'
  | 'user_language'
  /** No language decision for this utterance (`reason`, `speechMs`); see VOICE-API.md. */
  | 'language_id_skipped'
  /** Speaker model loaded; the gate verifies from now on (`waitMs` = load time). */
  | 'speaker_gate_ready'
  | 'agent_speaking_start'
  | 'agent_speaking_end'
  | 'vad_triggered'
  | 'stt_stream_start'
  | 'stt_stream_end'
  | 'user_stt_start'
  | 'user_stt_end'
  | 'user_stt_not_found'
  | 'barge_in'
  | 'error'
  | 'stt_config_updated'
  | 'tts_config_updated'
  /** {@link VoiceAgent.beginSttHold} accepted (`holdMode`, `bufferedMs`). */
  | 'stt_hold_started'
  /** STT hold finished (`holdOutcome`, `bufferedMs`, `droppedMs`). */
  | 'stt_hold_ended'
  /** A TTS synthesis start was refused and retried (`waitMs`, `attempts`, `reason`). */
  | 'tts_wait'
  /** A reply (or one synthesis job of it) was served from the phrase cache (`chars`). No text. */
  | 'tts_phrase_cache_hit'
  /** One reply could not be synthesized (`reason`); the session keeps running. */
  | 'agent_speak_failed'
  /**
   * First outbound frame of a reply sent with a `replyId` (`replyId`, `firstChunkMs`). Replies
   * queued behind others get their own start. Not emitted for replies without a `replyId`.
   */
  | 'agent_reply_start'
  /**
   * A reply sent with a `replyId` finished playing or was cut off (`replyId`, `playedMs`,
   * `interrupted`, `synthesizedMs`, `synthesisComplete`). Emitted once per reply, also for a reply dropped from the queue (`playedMs: 0`).
   */
  | 'agent_reply_end'
  /**
   * `speakerGate` with `onMismatch: 'drop'`: a final from a voice that is not the enrolled caller
   * was dropped (`utteranceId`, `reason: 'speaker_mismatch'`). No text.
   */
  | 'user_speech_ignored'
  /**
   * `speakerGate.splitOnSpeakerChange`: an utterance was split at a confirmed speaker change.
   * `fromUtteranceId` is the utterance that ends, `toUtteranceId` the one that starts,
   * `splitAtMs` where the voice changed, `from` / `to` the labels, either way: `caller` to `other`, or
   * `other` to `caller` (before 0.19.0 only `caller` to `other` was split). It has no
   * `utteranceId`. Emitted after the new utterance's `user_speaking_start`. No text.
   */
  | 'user_utterance_split'
  /** Host coordinator: switch started (not emitted by native VoiceAgent alone). */
  | 'voice_language_switching'
  /** Host coordinator: switch succeeded. */
  | 'voice_language_changed'
  /** Host coordinator: switch failed (`error` may be set). */
  | 'voice_language_switch_failed'

/**
 * Runtime names for {@link SpeechEventType} — use in tests and E2E harnesses
 * instead of string literals.
 */
export const SPEECH_EVENT_TYPE = {
  userSpeakingStart: 'user_speaking_start',
  userSpeakingEnd: 'user_speaking_end',
  userSpeechPartial: 'user_speech_partial',
  userSpeechFinal: 'user_speech_final',
  userLanguage: 'user_language',
  languageIdSkipped: 'language_id_skipped',
  speakerGateReady: 'speaker_gate_ready',
  agentSpeakingStart: 'agent_speaking_start',
  agentSpeakingEnd: 'agent_speaking_end',
  vadTriggered: 'vad_triggered',
  sttStreamStart: 'stt_stream_start',
  sttStreamEnd: 'stt_stream_end',
  userSttStart: 'user_stt_start',
  userSttEnd: 'user_stt_end',
  userSttNotFound: 'user_stt_not_found',
  bargeIn: 'barge_in',
  error: 'error',
  sttConfigUpdated: 'stt_config_updated',
  ttsConfigUpdated: 'tts_config_updated',
  sttHoldStarted: 'stt_hold_started',
  sttHoldEnded: 'stt_hold_ended',
  ttsWait: 'tts_wait',
  ttsPhraseCacheHit: 'tts_phrase_cache_hit',
  agentSpeakFailed: 'agent_speak_failed',
  agentReplyStart: 'agent_reply_start',
  agentReplyEnd: 'agent_reply_end',
  userSpeechIgnored: 'user_speech_ignored',
  userUtteranceSplit: 'user_utterance_split',
  voiceLanguageSwitching: 'voice_language_switching',
  voiceLanguageChanged: 'voice_language_changed',
  voiceLanguageSwitchFailed: 'voice_language_switch_failed',
} as const satisfies Record<string, SpeechEventType>

/** Payload for callback and `speechEvents()` delivery. */
export interface SpeechEvent {
  type: SpeechEventType
  /** Present on `user_speech_*`, `user_language`, and sometimes on errors. */
  text?: string
  /** ISO 639-1 code on `user_language`. */
  language?: string
  /** Present on `error`. */
  error?: string
  /**
   * Shared across `user_speaking_start` … `user_speech_final` for one utterance. `barge_in`
   * carries the id of the utterance that barged in when a `VoiceAgent` emits it (unset for a
   * manual flush and the standalone VAD).
   */
  utteranceId?: string
  /**
   * True when this final was produced by `replayLastUtterance()` or by
   * `releaseSttHold({ replay: true })` (then `replacesUtteranceId` is set only when an original
   * final existed).
   */
  replay?: boolean
  /** Original utterance id when `replay` is true. */
  replacesUtteranceId?: string
  /** Runner may set when releasing a held final after a failed language switch. */
  languageMismatch?: boolean
  /** TTS voice on `tts_config_updated`. */
  voice?: string
  modelPath?: string
  endpoint?: string
  /** `stt_hold_started`: the hold mode. */
  holdMode?: SttHoldMode
  /** `stt_hold_ended`: how the hold ended (`failed` also rejects the call that ended it). */
  holdOutcome?: SttHoldOutcome
  /** `stt_hold_started`: PCM already seeded from the open utterance; `stt_hold_ended`: PCM held at the end (ms). */
  bufferedMs?: number
  /** `stt_hold_ended`: PCM dropped by the buffer bound (oldest first) or by `first_utterance` (ms). */
  droppedMs?: number
  /**
   * `language_id_skipped`: why no language decision will be made for this utterance.
   * `tts_wait`: the last refusal (gRPC code and message). `agent_speak_failed`: why the reply failed.
   * `stt_stream_end`: why the STT stream closed, one of `listen_timeout` | `finalize_timeout` |
   * `pcm_stall` | `end_of_utterance` | `vendor_final`.
   * `user_stt_not_found`: why the utterance ended with no transcript ({@link SttNotFoundReason}).
   */
  reason?:
    | LanguageIdSkipReason
    | SttNotFoundReason
    | 'speaker_split'
    | 'speaker_split_redecode_timeout'
    | (string & {})
  /** `language_id_skipped`: buffered user speech (ms) at the decision point. */
  speechMs?: number
  /**
   * `agent_speaking_start`: ms from the speak request (`sendTextToTTS` accepting the text) to the
   * first PCM chunk from the TTS vendor. Unset when the reply was queued behind audio that was
   * already playing.
   */
  firstChunkMs?: number
  /**
   * `agent_speaking_start`: ms from the speak request to the first outbound PCM frame of that
   * reply (time to first audio). Unset when the reply was queued behind audio that was already
   * playing.
   */
  firstAudioMs?: number
  /**
   * `agent_speaking_start`: letters capitalized at the TTS engine input for this reply
   * (`sentenceCase`). Unset when the TTS vendor does not apply it (only Sherpa does); `0` when
   * nothing needed a capital or `sentenceCase` is `off`.
   */
  sentenceCaseAdjusted?: number
  /** `tts_wait`: ms the synthesis start waited on refusals before it succeeded. */
  waitMs?: number
  /** `tts_wait`: refused attempts that were retried. */
  attempts?: number
  /** `tts_phrase_cache_hit`: chars (Unicode scalars) of the text served from the phrase cache. */
  chars?: number
  /**
   * The `replyId` passed to `sendTextToTTS` for the reply this event belongs to: set on
   * `agent_reply_start`, `agent_reply_end`, and on `tts_phrase_cache_hit` / `tts_wait` /
   * `agent_speak_failed` of a tagged reply.
   */
  replyId?: string
  /** `agent_reply_end`: ms of this reply's audio written to the outbound track. */
  playedMs?: number
  /** `agent_reply_end`: ms of this reply's audio queued for synthesis so far. */
  synthesizedMs?: number
  /** `agent_reply_end`: true when no more audio would have been queued for the reply. */
  synthesisComplete?: boolean
  /** `agent_reply_end`: true when the reply was cut off (barge-in, flush, stop) before its last frame. */
  interrupted?: boolean
  /** `user_speech_final` with `speakerGate` on: who spoke. */
  speaker?: 'caller' | 'other' | 'unknown'
  /**
   * `user_speech_final` with `speaker: 'unknown'`: why the utterance was not scored. `'short'`: less
   * speech than `minCheckSpeechMs` (too short to check); `'timeout'` / `'error'` / `'no_embedding'`:
   * the check failed; `'not_enrolled'`: no reference voice yet; `'no_check'`: no check was sent.
   * Absent for `caller` / `other`. See "Minimum check length" in VOICE-VAD-AND-BARGE-IN.md.
   */
  speakerUnknownReason?:
    | 'short'
    | 'timeout'
    | 'error'
    | 'not_enrolled'
    | 'no_embedding'
    | 'no_check'
    | 'loading'
  /**
   * `user_speech_final` with `speakerGate` on: `true` when the first check said `other` and a
   * re-check (`recheckOnOther`) was scored before the final; `speaker` is then `caller` if the
   * re-check heard the caller, else `other`. Absent otherwise.
   */
  speakerRechecked?: boolean
  /**
   * `user_speech_final` with `speakerGate` on: check windows scored for the utterance (1 = the
   * first check only). A barge-in released by the n-th window came no earlier than
   * n × `checkSpeechMs` of speech (`speakerRecheckBargeEarliestMs`). Also on
   * `user_utterance_split`: the cut utterance's (`fromUtteranceId`) windows at the cut, the
   * deciding window included; set even when that utterance emits no final (empty re-decode).
   */
  speakerCheckWindows?: number
  /** `user_utterance_split`: id of the utterance that ends at the split. */
  fromUtteranceId?: string
  /** `user_utterance_split`: id of the utterance that starts at the split. */
  toUtteranceId?: string
  /** `user_utterance_split`: ms into the audio of the split utterance (`fromUtteranceId`) where the speaker changed. */
  splitAtMs?: number
  /**
   * `user_utterance_split`: media time of the cut utterance's speech onset frame (VAD speech start)
   * on the agent's inbound media clock (`VoiceAgent.inboundMediaMs()`). `fromStartMs + splitAtMs`
   * is the split point on that clock.
   */
  fromStartMs?: number
  /** `user_utterance_split`: speaker label before the split: `caller` or `other`. */
  from?: 'caller' | 'other'
  /** `user_utterance_split`: speaker label after the split: `other` or `caller` (never equal to `from`). */
  to?: 'caller' | 'other'
}

/** `languageId.timing` values. */
export type LanguageIdTiming = 'end_of_utterance' | 'early' | 'continuous'

/** `reason` on `language_id_skipped`. */
export type LanguageIdSkipReason = 'too_short' | 'deferred_tts' | 'no_audio' | 'undetermined'

/**
 * `reason` on `user_stt_not_found`: `no_partial` (C1 timeout), `no_transcript` (the stream closed
 * with no partial text and no vendor final), `empty_final` (the final text was empty).
 */
export type SttNotFoundReason = 'no_partial' | 'no_transcript' | 'empty_final'

/** What {@link VoiceAgent.beginSttHold} keeps. */
export type SttHoldMode = 'buffer_replay' | 'first_utterance'

/** `holdOutcome` on `stt_hold_ended`. */
export type SttHoldOutcome =
  | 'released_replay'
  | 'released_drop'
  | 'released_empty'
  | 'cancelled'
  | 'failed'

/** Result of {@link VoiceAgent.releaseSttHold}; same values as `stt_hold_ended`. */
export interface SttHoldRelease {
  /**
   * `released_replay`, `released_drop`, or `released_empty` (`replay: true` but nothing was fed
   * and no utterance was open, so no replay final follows: do not report the replay as done).
   */
  holdOutcome: SttHoldOutcome
  /** PCM fed to the new STT (ms). */
  bufferedMs: number
  /** PCM dropped by the buffer bound or `first_utterance` (ms). */
  droppedMs: number
}

/** Options for {@link VoiceAgent.beginSttHold}. */
export interface BeginSttHoldOptions {
  /**
   * `buffer_replay`: keep all user PCM that would have gone to STT, from the start of the
   * utterance that triggered the hold until release. `first_utterance`: keep only that utterance;
   * later speech is dropped (counted in `droppedMs`).
   */
  mode: SttHoldMode
  /** Buffer bound in ms (oldest audio dropped first). Default 45000, capped at 120000. */
  maxBufferMs?: number
}

/** Options for {@link VoiceAgent.releaseSttHold}. */
export interface ReleaseSttHoldOptions {
  /** Decode the held audio through the current (new) STT. `false` drops the buffer. */
  replay: boolean
}

/** `replay` section of {@link VoiceAgentConfig}. */
export interface ReplayConfig {
  /** Max age (ms) of the last finalized utterance for `replayLastUtterance()`. Default 10000, capped at 120000. */
  maxAgeMs?: number
}

/** Options for {@link VoiceAgent.updateTts}. */
export interface UpdateTtsOptions {
  /** When true, cancel in-flight synthesis and flush playback before applying config. */
  cancelInflight?: boolean
}

/** Tracks for one peer connection session. */
export interface VoiceAttachOptions {
  peerConnection?: unknown
  /** User → agent audio (`readSample` loop). */
  inboundTrack: RemoteAudioTrack
  /** Agent → user audio (TTS PCM). */
  outboundTrack: LocalAudioTrack
  /**
   * Run the inbound PCM loop natively (default `true`): Rust reads the remote track, pushes
   * frames into `mixGraph` for `participantId`, notifies the track's read tee and feeds the
   * agent. Falls back to the JS loop when `false`, when `NWR_NATIVE_INBOUND=0`, or when the
   * track's `readSample` was overridden in JS.
   */
  nativeInbound?: boolean | { mixGraph?: AudioMixGraph; participantId?: string }
}

export type SpeechEventListener = (event: SpeechEvent) => void

/** Event name for `on()` / `off()` — specific type or `'speech'` for all. */
export type SpeechEventName = SpeechEventType | 'speech'
