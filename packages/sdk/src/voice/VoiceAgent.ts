import {
  JsEventDeliveryMode,
  JsNoiseSuppressionProvider,
  JsSpeechEventType,
  JsSttHoldMode,
  JsSttVendor,
  JsTtsVendor,
  JsVadSampleRate,
  JsVoiceAgent as NativeVoiceAgent,
  type JsSpeechEvent,
  type JsSttConfig,
  type JsTtsConfig,
  type JsUpdateTtsOptions,
  type JsVadConfig,
  type JsVoiceAgent,
  type JsVoiceAgentConfig,
  type JsVoiceSessionContext,
} from '@node-webrtc-rust/bindings'

import { RemoteAudioTrack } from '../RemoteAudioTrack'
import type { AudioMixGraph } from '../mix/AudioMixGraph'
import { debugEvent, debugFn } from '../debug'
import { isVoiceDebugEnabled, voiceDebugLog } from './debug'
import { describeGuardError } from './guard-call'
import type {
  BeginSttHoldOptions,
  ReleaseSttHoldOptions,
  SttHoldMode,
  SttHoldOutcome,
  SttHoldRelease,
  EventDeliveryMode,
  SpeechEvent,
  SpeechEventListener,
  SpeechEventName,
  SpeechEventType,
  SttConfig,
  SttVendor,
  TtsConfig,
  TtsVendor,
  UpdateTtsOptions,
  VadConfig,
  VoiceAgentConfig,
  VoiceAttachOptions,
  VoiceSessionContext,
  SendTextToTtsOptions,
  SpeakerGateUpdate,
} from './types'

const MODULE = 'voice::VoiceAgent'

/** Stereo 48 kHz 20 ms frame (3840 bytes) — matches native TTS drain. */
const INBOUND_SILENCE_FRAME_BYTES = 3840
const INBOUND_FRAME_MS = 20

function isInboundStreamEndError(error: unknown): boolean {
  const message = String(error)
  return (
    message.includes('DataChannel is not opened') ||
    message.includes('ErrClosedPipe') ||
    message.includes('closed pipe')
  )
}

/** @internal Maps the SDK VAD config onto the NAPI object (exported for tests). */
export function toJsVadConfig(vad?: VadConfig): JsVadConfig | undefined {
  if (!vad) return undefined
  return {
    enabled: vad.enabled,
    provider: vad.provider,
    threshold: vad.threshold,
    minSpeechDurationMs: vad.minSpeechDurationMs,
    minSilenceDurationMs: vad.minSilenceDurationMs,
    speechPadMs: vad.speechPadMs,
    sampleRate:
      vad.sampleRate === 8000
        ? JsVadSampleRate.Hz8000
        : vad.sampleRate === 16000
          ? JsVadSampleRate.Hz16000
          : undefined,
    bargeIn: vad.bargeIn
      ? {
          enabled: vad.bargeIn.enabled,
          useVad: vad.bargeIn.useVad,
          flushTts: vad.bargeIn.flushTts,
          requireSttPartial: vad.bargeIn.requireSttPartial,
          minSttPartialTokens: vad.bargeIn.minSttPartialTokens,
          minSttPartialChars: vad.bargeIn.minSttPartialChars,
          agentPlaybackGuardMs: vad.bargeIn.agentPlaybackGuardMs,
        }
      : undefined,
    gateStt: vad.gateStt,
    gateSttOpenOnPending: vad.gateSttOpenOnPending,
    sttGateHoldMs: vad.sttGateHoldMs,
    sttListenTimeoutMs: vad.sttListenTimeoutMs,
    utteranceFinalizeTimeoutMs: vad.utteranceFinalizeTimeoutMs,
    adaptive: vad.adaptive
      ? {
          warmupMs: vad.adaptive.warmupMs,
          noiseWindowMs: vad.adaptive.noiseWindowMs,
          noisePercentile: vad.adaptive.noisePercentile,
          noiseMarginDb: vad.adaptive.noiseMarginDb,
          useSpeechLevel: vad.adaptive.useSpeechLevel,
          hysteresisDb: vad.adaptive.hysteresisDb,
          minThresholdDbfs: vad.adaptive.minThresholdDbfs,
          maxThresholdDbfs: vad.adaptive.maxThresholdDbfs,
          stuckActiveMs: vad.adaptive.stuckActiveMs,
        }
      : undefined,
  }
}

/** @internal Maps the SDK STT config onto the NAPI object (exported for tests). */
export function toJsSttConfig(stt: SttConfig): JsSttConfig {
  return {
    provider: sttVendorToJs(stt.provider),
    model: stt.model,
    modelPath: stt.modelPath,
    language: stt.language,
    apiKey: stt.apiKey,
    endpoint: stt.endpoint,
    transport: stt.transport,
  }
}

/** @internal Maps the SDK TTS config onto the NAPI object (exported for tests). */
export function toJsTtsConfig(tts: TtsConfig): JsTtsConfig {
  return {
    provider: ttsVendorToJs(tts.provider),
    model: tts.model,
    modelPath: tts.modelPath,
    voice: tts.voice,
    apiKey: tts.apiKey,
    endpoint: tts.endpoint,
    postUtteranceSilenceMs: tts.postUtteranceSilenceMs,
    sentenceCase: tts.sentenceCase,
    transport: tts.transport,
  }
}

/** @internal Maps SDK STT vendor strings onto NAPI enums. Unknown runtime values become Mock. */
export function sttVendorToJs(vendor: SttConfig['provider']): JsSttVendor {
  switch (vendor) {
    case 'openai':
      return JsSttVendor.Openai
    case 'deepgram':
      return JsSttVendor.Deepgram
    case 'elevenlabs':
      return JsSttVendor.Elevenlabs
    case 'fishaudio':
      return JsSttVendor.Fishaudio
    case 'mistral':
      return JsSttVendor.Mistral
    case 'inworld':
      return JsSttVendor.Inworld
    case 'soniox':
      return JsSttVendor.Soniox
    case 'speechify':
      return JsSttVendor.Speechify
    case 'google':
      return JsSttVendor.Google
    case 'assemblyai':
      return JsSttVendor.Assemblyai
    case 'groq':
      return JsSttVendor.Groq
    case 'azure':
      return JsSttVendor.Azure
    case 'aws':
      return JsSttVendor.Aws
    case 'local-sherpa':
      return JsSttVendor.LocalSherpa
    case 'cluster-sherpa':
      return JsSttVendor.ClusterSherpa
    default:
      return JsSttVendor.Mock
  }
}

/** @internal Maps SDK TTS vendor strings onto NAPI enums. Unknown runtime values become Mock. */
export function ttsVendorToJs(vendor: TtsConfig['provider']): JsTtsVendor {
  switch (vendor) {
    case 'openai':
      return JsTtsVendor.Openai
    case 'deepgram':
      return JsTtsVendor.Deepgram
    case 'elevenlabs':
      return JsTtsVendor.Elevenlabs
    case 'google':
      return JsTtsVendor.Google
    case 'cartesia':
      return JsTtsVendor.Cartesia
    case 'fishaudio':
      return JsTtsVendor.Fishaudio
    case 'mistral':
      return JsTtsVendor.Mistral
    case 'gradium':
      return JsTtsVendor.Gradium
    case 'groq':
      return JsTtsVendor.Groq
    case 'azure':
      return JsTtsVendor.Azure
    case 'aws':
      return JsTtsVendor.Aws
    case 'local-sherpa':
      return JsTtsVendor.LocalSherpa
    case 'cluster-sherpa':
      return JsTtsVendor.ClusterSherpa
    default:
      return JsTtsVendor.Mock
  }
}

/** @internal Every `SttVendor` string. Typecheck fails if the union grows without this list. */
export const STT_VENDOR_VALUES = [
  'openai',
  'deepgram',
  'elevenlabs',
  'fishaudio',
  'mistral',
  'inworld',
  'soniox',
  'speechify',
  'google',
  'assemblyai',
  'groq',
  'azure',
  'aws',
  'local-sherpa',
  'cluster-sherpa',
  'mock',
] as const satisfies readonly SttVendor[]

/** @internal Every `TtsVendor` string. Typecheck fails if the union grows without this list. */
export const TTS_VENDOR_VALUES = [
  'openai',
  'deepgram',
  'elevenlabs',
  'google',
  'cartesia',
  'fishaudio',
  'mistral',
  'gradium',
  'groq',
  'azure',
  'aws',
  'local-sherpa',
  'cluster-sherpa',
  'mock',
] as const satisfies readonly TtsVendor[]

type _AssertNever<T extends never> = T
type _SttVendorsCovered = _AssertNever<Exclude<SttVendor, (typeof STT_VENDOR_VALUES)[number]>>
type _TtsVendorsCovered = _AssertNever<Exclude<TtsVendor, (typeof TTS_VENDOR_VALUES)[number]>>
export type InternalVendorCoverage = _SttVendorsCovered | _TtsVendorsCovered

function toJsSessionContext(ctx?: VoiceSessionContext): JsVoiceSessionContext | undefined {
  if (!ctx) return undefined
  return {
    sessionId: ctx.sessionId,
    traceId: ctx.traceId,
    projectId: ctx.projectId,
    orgId: ctx.orgId,
    buildId: ctx.buildId,
    traceparent: ctx.traceparent,
  }
}

/** Exported for tests of the config mapping. */
export function toJsConfig(config?: VoiceAgentConfig): JsVoiceAgentConfig | undefined {
  if (!config) return undefined
  const postUtteranceSilenceMs = config.postUtteranceSilenceMs ?? config.tts?.postUtteranceSilenceMs
  return {
    vad: toJsVadConfig(config.vad),
    events: config.events?.mode ? { mode: eventModeToJs(config.events.mode) } : undefined,
    stt: config.stt ? toJsSttConfig(config.stt) : undefined,
    tts: config.tts ? toJsTtsConfig(config.tts) : undefined,
    languageId: config.languageId
      ? {
          enabled: config.languageId.enabled,
          modelPath: config.languageId.modelPath,
          allowlist: config.languageId.allowlist,
          allowlistMaxGap: languageIdAllowlistMaxGap(config.languageId.allowlistMaxGap),
          allowlistMinMargin: languageIdAllowlistMinMargin(config.languageId.allowlistMinMargin),
          reportOutOfSet: config.languageId.reportOutOfSet,
          minSpeechMs: config.languageId.minSpeechMs,
          continuous: config.languageId.continuous,
          timing: config.languageId.timing,
          endpoint: config.languageId.endpoint,
          apiKey: config.languageId.apiKey,
          timeoutMs: config.languageId.timeoutMs,
        }
      : undefined,
    postUtteranceSilenceMs,
    replay: config.replay ? { maxAgeMs: config.replay.maxAgeMs } : undefined,
    speakerGate: config.speakerGate
      ? {
          enabled: config.speakerGate.enabled,
          modelPath: config.speakerGate.modelPath,
          threshold: config.speakerGate.threshold,
          enrollSpeechMs: config.speakerGate.enrollSpeechMs,
          checkSpeechMs: config.speakerGate.checkSpeechMs,
          minCheckSpeechMs: config.speakerGate.minCheckSpeechMs,
          suppressShortBargeIn: config.speakerGate.suppressShortBargeIn,
          recheckOnOther: config.speakerGate.recheckOnOther,
          recheckMaxWindows: config.speakerGate.recheckMaxWindows,
          splitOnSpeakerChange: config.speakerGate.splitOnSpeakerChange,
          adaptReference: config.speakerGate.adaptReference,
          onMismatch: config.speakerGate.onMismatch,
          verifyTimeoutMs: config.speakerGate.verifyTimeoutMs,
          bargeIn: config.speakerGate.bargeIn,
          modelLoadTimeoutMs: config.speakerGate.modelLoadTimeoutMs,
        }
      : undefined,
    noiseSuppression: config.noiseSuppression
      ? {
          provider:
            config.noiseSuppression.provider === 'rnnoise'
              ? JsNoiseSuppressionProvider.Rnnoise
              : config.noiseSuppression.provider === 'none'
                ? JsNoiseSuppressionProvider.None
                : undefined,
        }
      : undefined,
  }
}

function eventModeToJs(mode: EventDeliveryMode): JsEventDeliveryMode {
  switch (mode) {
    case 'callback':
      return JsEventDeliveryMode.Callback
    case 'stream':
      return JsEventDeliveryMode.Stream
    default:
      return JsEventDeliveryMode.Both
  }
}

export function fromJsSpeechEvent(event: JsSpeechEvent): SpeechEvent {
  const rawType =
    event.eventType ?? (event as JsSpeechEvent & { event_type?: JsSpeechEventType }).event_type
  const extended = event as JsSpeechEvent & {
    utterance_id?: string
    replaces_utterance_id?: string
    language_mismatch?: boolean
    model_path?: string
    hold_mode?: string
    hold_outcome?: string
    buffered_ms?: number
    dropped_ms?: number
    speech_ms?: number
    first_chunk_ms?: number
    first_audio_ms?: number
    sentence_case_adjusted?: number
    wait_ms?: number
  }
  return {
    type: jsEventTypeToString(rawType ?? JsSpeechEventType.Error),
    text: event.text ?? undefined,
    language: event.language ?? undefined,
    error: event.error ?? undefined,
    utteranceId: event.utteranceId ?? extended.utterance_id ?? undefined,
    replay: event.replay ?? undefined,
    replacesUtteranceId: event.replacesUtteranceId ?? extended.replaces_utterance_id ?? undefined,
    languageMismatch: event.languageMismatch ?? extended.language_mismatch ?? undefined,
    voice: event.voice ?? undefined,
    modelPath: event.modelPath ?? extended.model_path ?? undefined,
    endpoint: event.endpoint ?? undefined,
    holdMode: (event.holdMode ?? extended.hold_mode ?? undefined) as SttHoldMode | undefined,
    holdOutcome: (event.holdOutcome ?? extended.hold_outcome ?? undefined) as
      | SttHoldOutcome
      | undefined,
    bufferedMs: event.bufferedMs ?? extended.buffered_ms ?? undefined,
    droppedMs: event.droppedMs ?? extended.dropped_ms ?? undefined,
    reason: (event.reason ?? undefined) as SpeechEvent['reason'],
    speechMs: event.speechMs ?? extended.speech_ms ?? undefined,
    firstChunkMs: event.firstChunkMs ?? extended.first_chunk_ms ?? undefined,
    firstAudioMs: event.firstAudioMs ?? extended.first_audio_ms ?? undefined,
    sentenceCaseAdjusted:
      event.sentenceCaseAdjusted ?? extended.sentence_case_adjusted ?? undefined,
    waitMs: event.waitMs ?? extended.wait_ms ?? undefined,
    attempts: event.attempts ?? undefined,
    chars: event.chars ?? undefined,
    replyId: event.replyId ?? undefined,
    playedMs: event.playedMs ?? undefined,
    synthesizedMs: event.synthesizedMs ?? undefined,
    synthesisComplete: event.synthesisComplete ?? undefined,
    interrupted: event.interrupted ?? undefined,
    speaker: (event.speaker as SpeechEvent['speaker']) ?? undefined,
    speakerUnknownReason:
      (event.speakerUnknownReason as SpeechEvent['speakerUnknownReason']) ?? undefined,
    speakerRechecked: event.speakerRechecked ?? undefined,
    speakerCheckWindows: event.speakerCheckWindows ?? undefined,
    fromUtteranceId: event.fromUtteranceId ?? undefined,
    toUtteranceId: event.toUtteranceId ?? undefined,
    splitAtMs: event.splitAtMs ?? undefined,
    fromStartMs: event.fromStartMs ?? undefined,
    from: (event.from as SpeechEvent['from']) ?? undefined,
    to: (event.to as SpeechEvent['to']) ?? undefined,
  }
}

function jsEventTypeToString(eventType: JsSpeechEventType): SpeechEventType {
  switch (eventType) {
    case JsSpeechEventType.UserSpeakingStart:
      return 'user_speaking_start'
    case JsSpeechEventType.UserSpeakingEnd:
      return 'user_speaking_end'
    case JsSpeechEventType.UserSpeechPartial:
      return 'user_speech_partial'
    case JsSpeechEventType.UserSpeechFinal:
      return 'user_speech_final'
    case JsSpeechEventType.UserLanguage:
      return 'user_language'
    case JsSpeechEventType.LanguageIdSkipped:
      return 'language_id_skipped'
    case JsSpeechEventType.SpeakerGateReady:
      return 'speaker_gate_ready'
    case JsSpeechEventType.AgentSpeakingStart:
      return 'agent_speaking_start'
    case JsSpeechEventType.AgentSpeakingEnd:
      return 'agent_speaking_end'
    case JsSpeechEventType.VadTriggered:
      return 'vad_triggered'
    case JsSpeechEventType.SttStreamStart:
      return 'stt_stream_start'
    case JsSpeechEventType.SttStreamEnd:
      return 'stt_stream_end'
    case JsSpeechEventType.UserSttStart:
      return 'user_stt_start'
    case JsSpeechEventType.UserSttEnd:
      return 'user_stt_end'
    case JsSpeechEventType.UserSttNotFound:
      return 'user_stt_not_found'
    case JsSpeechEventType.BargeIn:
      return 'barge_in'
    case JsSpeechEventType.SttConfigUpdated:
      return 'stt_config_updated'
    case JsSpeechEventType.TtsConfigUpdated:
      return 'tts_config_updated'
    case JsSpeechEventType.SttHoldStarted:
      return 'stt_hold_started'
    case JsSpeechEventType.SttHoldEnded:
      return 'stt_hold_ended'
    case JsSpeechEventType.TtsWait:
      return 'tts_wait'
    case JsSpeechEventType.TtsPhraseCacheHit:
      return 'tts_phrase_cache_hit'
    case JsSpeechEventType.AgentSpeakFailed:
      return 'agent_speak_failed'
    case JsSpeechEventType.AgentReplyStart:
      return 'agent_reply_start'
    case JsSpeechEventType.AgentReplyEnd:
      return 'agent_reply_end'
    case JsSpeechEventType.UserUtteranceSplit:
      return 'user_utterance_split'
    case JsSpeechEventType.UserSpeechIgnored:
      return 'user_speech_ignored'
    default:
      return 'error'
  }
}

/** Validates `languageId.allowlistMaxGap` (finite, >= 0); undefined keeps the native default. */
export function languageIdAllowlistMaxGap(value: number | undefined): number | undefined {
  if (value === undefined) return undefined
  if (typeof value !== 'number' || !Number.isFinite(value) || value < 0) {
    throw new TypeError(
      `languageId.allowlistMaxGap must be a finite number >= 0, got ${String(value)}`,
    )
  }
  return value
}

/** Validates `languageId.allowlistMinMargin` (finite, >= 0); undefined keeps the native default. */
export function languageIdAllowlistMinMargin(value: number | undefined): number | undefined {
  if (value === undefined) return undefined
  if (typeof value !== 'number' || !Number.isFinite(value) || value < 0) {
    throw new TypeError(
      `languageId.allowlistMinMargin must be a finite number >= 0, got ${String(value)}`,
    )
  }
  return value
}

/**
 * Voice agent orchestrating VAD, STT, TTS, and barge-in for one WebRTC session.
 *
 * After {@link attach} and {@link start}, a background loop reads
 * `inboundTrack.readSample()` (20 ms frames) and forwards PCM to the native
 * `processInboundPcm` pipeline. TTS from {@link sendTextToTTS} is drained to
 * `outboundTrack` at real-time cadence.
 *
 * @see [VOICE-API.md](../../VOICE-API.md)
 */
export class VoiceAgent {
  private readonly native: JsVoiceAgent
  private readonly eventsMode: EventDeliveryMode
  private inboundTrack?: RemoteAudioTrack
  private nativeInbound: VoiceAttachOptions['nativeInbound'] = true
  private inboundLoop?: Promise<void>
  private speechPullLoop?: Promise<void>
  /** Buffered events for {@link speechEvents} when mode is `'both'` (single pull consumer). */
  private readonly speechStreamQueue: SpeechEvent[] = []
  private readonly speechStreamWaiters: Array<(event: SpeechEvent | null) => void> = []
  private running = false
  private readonly listeners = new Map<SpeechEventName, Set<SpeechEventListener>>()

  /**
   * @param config — optional VAD/STT/TTS/events; omitted fields use Rust defaults.
   */
  constructor(config?: VoiceAgentConfig) {
    debugFn(MODULE, 'constructor')
    this.eventsMode = config?.events?.mode ?? 'both'
    this.native = new NativeVoiceAgent(toJsConfig(config))
  }

  /**
   * Binds inbound (user) and outbound (agent TTS) tracks for one peer connection.
   * Call before {@link start}.
   */
  async attach(options: VoiceAttachOptions): Promise<void> {
    debugFn(MODULE, 'attach')
    this.inboundTrack = options.inboundTrack
    this.nativeInbound = options.nativeInbound ?? true
    await this.native.attach(options.outboundTrack.native)
  }

  /** Starts STT, TTS drain, and the inbound PCM loop. Idempotent error if already running. */
  async start(sessionContext?: VoiceSessionContext): Promise<void> {
    debugFn(MODULE, 'start')
    await this.native.start(toJsSessionContext(sessionContext))
    this.running = true
    voiceDebugLog(MODULE, 'native start() complete — starting inbound PCM loop')
    if (!this.startNativeInboundLoop()) this.startInboundLoop()
    if (this.eventsMode === 'callback' || this.eventsMode === 'both') {
      this.startSpeechEventPullLoop()
    }
  }

  /** Stops STT and the inbound loop. */
  async stop(): Promise<void> {
    debugFn(MODULE, 'stop')
    this.running = false
    // Release pending stream consumers; `waitSpeechStreamEvent` returns null once stopped.
    for (const waiter of this.speechStreamWaiters.splice(0)) waiter(null)
    await this.native.stop()
  }

  /**
   * Synthesizes `text` via the configured TTS vendor and enqueues PCM for outbound playback.
   * Emits `agent_speaking_start` / `agent_speaking_end` around the drain window.
   *
   * By default waits until synthesis and playback for this utterance finish. Pass
   * `{ nonBlocking: true }` to return once the job is queued.
   *
   * Calls are queued and played in call order (FIFO), also when several calls run
   * concurrently without awaiting each other: the queue place is taken synchronously when
   * this method is called. A {@link flushTts} (or barge-in flush / {@link stop}) cancels
   * every call made before it, queued or not, with `TTS cancelled`; later calls are kept.
   */
  async sendTextToTTS(text: string, options?: SendTextToTtsOptions): Promise<void> {
    debugFn(MODULE, 'sendTextToTTS', `chars=${text.length}`)
    await this.native.sendTextToTts(
      text,
      options?.nonBlocking ?? undefined,
      options?.interruptible ?? undefined,
      options?.replyId ?? undefined,
    )
  }

  /**
   * Changes the speaker gate during a call: on/off, `onMismatch` and `bargeIn`. Omitted fields
   * keep their value. The change applies from the next utterance; the live utterance keeps its
   * settings, and enrollment is kept.
   *
   * Turning the gate off releases a barge-in held for the live utterance (it fires if the reply
   * is still playing); that utterance's final keeps the verdict it has, else
   * `speakerUnknownReason: 'no_check'`. The first enable loads `speakerGate.modelPath` off the
   * audio path (bounded by `modelLoadTimeoutMs`); until then finals say `'loading'`, and a failed
   * load emits an `error` event with `reason: 'speaker_model_load_failed'`.
   *
   * @throws when enabling without `speakerGate.modelPath`, or on an invalid value.
   */
  setSpeakerGate(update: SpeakerGateUpdate): void {
    debugFn(MODULE, 'setSpeakerGate')
    this.native.setSpeakerGate({
      enabled: update.enabled,
      onMismatch: update.onMismatch,
      bargeIn: update.bargeIn,
    })
  }

  /**
   * Forgets the enrolled caller voice (`speakerGate`); the next utterances enroll again.
   * No-op when the gate is off.
   */
  resetSpeakerEnrollment(): void {
    debugFn(MODULE, 'resetSpeakerEnrollment')
    this.native.resetSpeakerEnrollment()
  }

  /**
   * Multi-party listener: another agent's reply is (or is no longer) playing to this client.
   * While active, this agent's barge-in gates (VAD barge, STT-partial token rule, playback
   * guard, speaker gate) treat it as this agent speaking, so the listener's `barge_in` is the
   * single interrupt event; the embedder then flushes the speaking agent. A barge clears it.
   *
   * Calls of this method keep their order, also when they are not awaited, and do not wait for
   * other calls.
   */
  async setSharedReplyActive(active: boolean): Promise<void> {
    debugFn(MODULE, 'setSharedReplyActive', String(active))
    await this.native.setSharedReplyActive(active)
  }

  /**
   * Clears pending TTS PCM (manual interrupt).
   * Also used internally when barge-in runs with `bargeIn.flushTts: true`.
   *
   * Cancels every {@link sendTextToTTS} called before this call (their promises reject with
   * `TTS cancelled`); calls made after it are kept.
   */
  async flushTts(): Promise<void> {
    debugFn(MODULE, 'flushTts')
    await this.native.flushTts()
  }

  /**
   * Blocks until outbound TTS queue is drained and `agent_speaking` is false.
   * Can block the Node event loop for long phrases — prefer `agent_speaking_end` events in app code.
   */
  async waitTtsPlaybackIdle(): Promise<void> {
    debugFn(MODULE, 'waitTtsPlaybackIdle')
    await this.native.waitTtsPlaybackIdle()
  }

  /**
   * When `false`, inbound PCM still runs VAD but skips STT and user speech events.
   * TTS playback is unchanged.
   *
   * Calls take effect in call order, also when they are not awaited.
   */
  async setSttEnabled(enabled: boolean): Promise<void> {
    debugFn(MODULE, 'setSttEnabled', String(enabled))
    await this.native.setSttEnabled(enabled)
  }

  /**
   * Switches spoken-language ID on or off from the next utterance. An utterance in progress when
   * language ID is switched emits no LID event, except the result of an identify that was already
   * running (`user_language`, or `language_id_skipped` with `undetermined`). With `timing: 'early'`
   * and an `allowlist`, an early result held for the end of the utterance is still emitted there.
   * Disabling drops the buffered audio. Needs VAD: without it, a switch after the first utterance
   * leaves language ID silent.
   *
   * The promise resolves before the model is loaded and does not report a load failure. Until it
   * is loaded, identifies wait for it; if the load fails, each identified utterance emits
   * `language_id_skipped` (`undetermined`) and the next identify retries. Call
   * `await preloadLanguageId({ modelPath })` first to have the model resident before the switch.
   *
   * Calls take effect in call order, also when they are not awaited.
   *
   * @param update - `enabled`: `true` to turn language ID on, `false` to turn it off.
   * @throws When enabling and `languageId.modelPath` is not set in the agent config.
   */
  async setLanguageId(update: { enabled: boolean }): Promise<void> {
    debugFn(MODULE, 'setLanguageId', String(update.enabled))
    await this.native.setLanguageIdEnabled(update.enabled)
  }

  /** Returns whether STT is enabled for inbound PCM. */
  async sttEnabled(): Promise<boolean> {
    return this.native.sttEnabled()
  }

  /** Inbound media clock: ms of inbound audio processed since attach (concealed frames included); `user_utterance_split.fromStartMs` is on this clock. */
  async inboundMediaMs(): Promise<number> {
    return this.native.inboundMediaMs()
  }

  /**
   * Queue a new STT config for mid-session language or model change without re-attaching tracks.
   *
   * Native applies the config after the current utterance finalizes (gate hold and STT close
   * included), or immediately when no utterance is in progress. Emits `stt_config_updated`
   * with `language`, `modelPath`, and `endpoint` from the applied config.
   *
   * Does not run automatically on `user_language` — your application decides when to call this.
   *
   * Calls take effect in call order, also when they are not awaited. When idle, the promise
   * resolves once the new STT is in use; during an utterance it resolves once the config is
   * queued. Later calls do not wait for the vendor before they start.
   *
   * @see {@link replayLastUtterance} to re-decode the utterance that triggered a switch
   * @see [VOICE-API.md](../../VOICE-API.md#mid-session-stttts-language-and-model-switch)
   */
  async updateStt(config: SttConfig): Promise<void> {
    await this.native.updateStt(toJsSttConfig(config))
  }

  /**
   * Queue a new TTS config; native applies it before the next {@link sendTextToTTS} job.
   *
   * When `cancelInflight` is true, cancels in-flight synthesis and flushes playback before
   * swapping vendors (same flush path as barge-in). Emits `tts_config_updated` with `voice`,
   * `modelPath`, and `endpoint`.
   *
   * Calls take effect in call order, also when they are not awaited. `cancelInflight` cancels
   * the {@link sendTextToTTS} calls made before this call. Sends made after the call stay
   * queued; one whose synthesis has already started when the update runs is still cut off.
   *
   * @see [VOICE-API.md](../../VOICE-API.md#mid-session-stttts-language-and-model-switch)
   */
  async updateTts(config: TtsConfig, options?: UpdateTtsOptions): Promise<void> {
    const jsOptions: JsUpdateTtsOptions | undefined = options
      ? { cancelInflight: options.cancelInflight }
      : undefined
    await this.native.updateTts(toJsTtsConfig(config), jsOptions)
  }

  /**
   * Start a host-controlled STT hold for a switch that takes seconds (cold STT pool).
   *
   * From the moment this resolves, inbound user audio is no longer sent to the current STT and
   * the current STT is no longer polled, so **no `user_speech_partial` / `user_speech_final` from
   * the old model is emitted afterwards**. VAD and `user_speaking_*` events keep flowing, and
   * semantic (STT-partial) barge-in is inactive while held (VAD barge-in still works).
   *
   * - `buffer_replay`: all PCM that would have gone to STT is buffered, starting with the audio of
   *   the utterance in progress (seeded from the 15 s utterance replay ring) until release,
   *   bounded by `maxBufferMs` (default 45000, cap 120000; oldest audio dropped first and counted).
   * - `first_utterance`: only the triggering utterance is kept; later speech is dropped.
   *
   * Emits `stt_hold_started` (`holdMode`, `bufferedMs`). Rejects when a hold is already active.
   * Calls take effect in call order, also when they are not awaited.
   * Pair with {@link releaseSttHold} (after {@link updateStt}) or {@link cancelSttHold}.
   *
   * @see [VOICE-API.md](../../VOICE-API.md#stt-hold-slow-stt-swap)
   */
  async beginSttHold(options: BeginSttHoldOptions): Promise<void> {
    await this.native.beginSttHold({
      mode:
        options.mode === 'first_utterance'
          ? JsSttHoldMode.FirstUtterance
          : JsSttHoldMode.BufferReplay,
      maxBufferMs: options.maxBufferMs,
    })
  }

  /**
   * End the hold after the host swapped the STT with {@link updateStt}.
   *
   * `replay: true` decodes the held audio through the new STT and emits `user_speech_final`
   * with `replay: true` (and `replacesUtteranceId` when an original utterance existed), then
   * resumes live audio. Ordering: held audio first, then live audio, no gap and no duplicate
   * (live audio keeps being buffered until the held buffer is empty). `replay: false` drops the
   * buffer. Emits `stt_hold_ended` (`holdOutcome`, `bufferedMs`, `droppedMs`; no transcript text).
   *
   * With `replay: true` it first waits up to `SPEECH_STT_READY_WAIT_MS` (default 15 s) for the
   * new STT to be ready (its stream open) before replaying. If the wait times out it replays
   * anyway; a final that arrives after the release returned still carries `replay: true`
   * (for up to 15 s).
   *
   * Resolves with how the hold ended. `holdOutcome: 'released_empty'` means `replay: true` fed
   * nothing and no utterance was open, so no replay final will follow (a hold begun after an
   * utterance closed takes over that utterance's audio, so this means there was no audio to
   * replay). Read it from the result, not from the `stt_hold_ended` event, which reaches the
   * host on a separate path.
   *
   * Starts after the earlier calls and holds up none of the later ones: await it before the
   * next {@link beginSttHold} or {@link cancelSttHold}.
   */
  async releaseSttHold(options: ReleaseSttHoldOptions): Promise<SttHoldRelease> {
    const released = await this.native.releaseSttHold({ replay: options.replay })
    return {
      holdOutcome: released.holdOutcome as SttHoldOutcome,
      bufferedMs: released.bufferedMs,
      droppedMs: released.droppedMs,
    }
  }

  /**
   * Abort the hold (switch failed): the old STT resumes and receives the buffered audio in order;
   * a still-queued {@link updateStt} config is discarded. Emits `stt_hold_ended` with
   * `holdOutcome: 'cancelled'`. Calls take effect in call order, also when they are not awaited.
   */
  async cancelSttHold(): Promise<void> {
    await this.native.cancelSttHold()
  }

  /**
   * Re-feed the last finalized utterance's post-RNNoise PCM into the current STT after
   * {@link updateStt}, producing a new `user_speech_final` with `replay: true` and
   * `replacesUtteranceId` set to the original turn.
   *
   * Waits up to `SPEECH_STT_READY_WAIT_MS` (default 15 s) for the new STT to be ready before
   * replaying.
   *
   * Call when idle (after the original final). Rejects when no PCM snapshot exists, an
   * utterance is still open, an STT hold is active, the buffer overflowed, or the snapshot is
   * older than `config.replay.maxAgeMs` (default 10 s, cap 120 s).
   *
   * Headless mock check: `npm run start:replay-last-utterance` in
   * `example-voice-agent-local-sherpa-multi-client`.
   *
   * Starts after the earlier calls and holds up none of the later ones.
   *
   * @see [VOICE-API.md](../../VOICE-API.md#replaylastutterance)
   */
  async replayLastUtterance(): Promise<void> {
    await this.native.replayLastUtterance()
  }

  /** Subscribe to `event` or `'speech'` for all event types. */
  on(event: SpeechEventName, listener: SpeechEventListener): this {
    if (!this.listeners.has(event)) {
      this.listeners.set(event, new Set())
    }
    this.listeners.get(event)!.add(listener)
    return this
  }

  off(event: SpeechEventName, listener: SpeechEventListener): this {
    this.listeners.get(event)?.delete(listener)
    return this
  }

  /**
   * Async iterator over speech events (`events.mode` `'stream'` or `'both'`).
   *
   * Active only while {@link start} has run and before {@link stop}.
   * **`agent_speaking_*` events are emitted only on the agent that plays TTS** — not on a
   * separate listener `VoiceAgent` in a two-peer setup.
   */
  async *speechEvents(): AsyncGenerator<SpeechEvent, void, undefined> {
    if (this.eventsMode === 'callback') {
      return
    }
    if (this.eventsMode === 'both') {
      while (this.running) {
        const event = await this.waitSpeechStreamEvent()
        if (event) {
          yield event
        } else if (!this.running) {
          break
        }
      }
      return
    }
    while (this.running) {
      const event = await this.native.nextSpeechEvent()
      if (event) {
        yield fromJsSpeechEvent(event)
      } else if (!this.running) {
        break
      }
    }
  }

  /** @internal Exposes native handle for tests. */
  getNativeAgent(): JsVoiceAgent {
    return this.native
  }

  private dispatch(event: SpeechEvent): void {
    debugEvent(MODULE, event.type, event.text ?? event.error ?? '')
    this.listeners.get('speech')?.forEach((fn) => fn(event))
    this.listeners.get(event.type)?.forEach((fn) => fn(event))
  }

  /**
   * Native ThreadsafeFunction callbacks are unreliable under Node. Instead this loop awaits
   * `nextSpeechEvent()`, which a native forwarder task feeds from the event bus (no polling,
   * no lagged drops), and dispatches to `on()` listeners (and queues for `both` mode).
   */
  private startSpeechEventPullLoop(): void {
    this.speechPullLoop = (async () => {
      while (this.running) {
        try {
          const raw = await this.native.nextSpeechEvent()
          if (!raw) {
            if (!this.running) break
            continue
          }
          const event = fromJsSpeechEvent(raw)
          this.dispatch(event)
          if (this.eventsMode === 'both') {
            this.enqueueSpeechStreamEvent(event)
          }
        } catch (error: unknown) {
          if (isVoiceDebugEnabled()) {
            voiceDebugLog(MODULE, `speech pull loop error: ${String(error)}`)
          }
          await new Promise((resolve) => setTimeout(resolve, 10))
        }
      }
    })()
  }

  private enqueueSpeechStreamEvent(event: SpeechEvent): void {
    const waiter = this.speechStreamWaiters.shift()
    if (waiter) {
      waiter(event)
    } else {
      this.speechStreamQueue.push(event)
    }
  }

  private waitSpeechStreamEvent(): Promise<SpeechEvent | null> {
    const queued = this.speechStreamQueue.shift()
    if (queued) {
      return Promise.resolve(queued)
    }
    if (!this.running) {
      return Promise.resolve(null)
    }
    return new Promise((resolve) => {
      this.speechStreamWaiters.push(resolve)
    })
  }

  private async injectInboundSilenceTail(totalMs = 1500): Promise<void> {
    const silent = Buffer.alloc(INBOUND_SILENCE_FRAME_BYTES)
    const frameCount = Math.ceil(totalMs / INBOUND_FRAME_MS)
    for (let i = 0; i < frameCount && this.running; i++) {
      await this.native.processInboundPcm(silent, INBOUND_FRAME_MS)
      await new Promise((resolve) => setTimeout(resolve, INBOUND_FRAME_MS))
    }
  }

  /** Starts the Rust inbound loop when eligible; returns `false` to use the JS loop. */
  private startNativeInboundLoop(): boolean {
    const track = this.inboundTrack
    const opt = this.nativeInbound
    if (!track || opt === false) return false
    if (process.env.NWR_NATIVE_INBOUND === '0') return false
    if (!(track instanceof RemoteAudioTrack)) return false
    // A JS wrapper (own property or subclass override) must keep seeing every frame.
    if (track.readSample !== RemoteAudioTrack.prototype.readSample) return false
    if (typeof this.native.startNativeInbound !== 'function') return false
    const cfg: { mixGraph?: AudioMixGraph; participantId?: string } =
      typeof opt === 'object' ? opt : {}
    this.native.startNativeInbound(
      track.native,
      cfg.mixGraph?.getNativeGraph() ?? null,
      cfg.participantId ?? null,
    )
    voiceDebugLog(MODULE, 'native inbound loop started')
    return true
  }

  private startInboundLoop(): void {
    const track = this.inboundTrack
    if (!track) return

    this.inboundLoop = (async () => {
      let frameCount = 0
      /** True after stream-end until the next successful readSample (multi-turn sessions). */
      let awaitingNextRtpBurst = false
      while (this.running) {
        try {
          const pcm = await track.readSample()
          awaitingNextRtpBurst = false
          frameCount += 1
          if (isVoiceDebugEnabled() && (frameCount === 1 || frameCount % 50 === 0)) {
            voiceDebugLog(MODULE, `inbound pcm frame=${frameCount} bytes=${pcm.length}`)
          }
          await this.native.processInboundPcm(pcm, 20)
        } catch (error: unknown) {
          if (isInboundStreamEndError(error)) {
            voiceDebugLog(MODULE, 'inbound RTP stream ended (receiver stopped)')
            if (this.running && !awaitingNextRtpBurst) {
              awaitingNextRtpBurst = true
              try {
                await this.injectInboundSilenceTail()
              } catch (tailError: unknown) {
                console.error(`[sdk] inbound silence tail failed: ${describeGuardError(tailError)}`)
              }
            }
            // Keep looping — server echo TTS on later turns resumes RTP on the same track.
            await new Promise((resolve) => setTimeout(resolve, 50))
            continue
          }
          if (isVoiceDebugEnabled()) {
            voiceDebugLog(MODULE, `readSample/processInboundPcm error: ${String(error)}`)
          }
          await new Promise((resolve) => setTimeout(resolve, 20))
        }
      }
    })()
    // Nothing awaits the loop: report any other failure instead of an unhandled rejection.
    this.inboundLoop.catch((error: unknown) => {
      console.error(`[sdk] inbound loop failed: ${describeGuardError(error)}`)
    })
  }
}
