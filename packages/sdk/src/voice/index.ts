/**
 * @packageDocumentation
 * Voice agent API for VAD, STT/TTS vendors, barge-in, and speech events.
 *
 * Import from `@node-webrtc-rust/sdk/voice` to build conversational loops without
 * reimplementing PCM timing or vendor HTTP/WebSocket plumbing.
 *
 * **Docs:** [VOICE-API.md](../../VOICE-API.md) (exports + events) ·
 * [VOICE-VAD-AND-BARGE-IN.md](../../VOICE-VAD-AND-BARGE-IN.md) (tuning)
 *
 * @module
 */

/** Main session type — one instance per WebRTC conversation. */
export { VoiceAgent } from './VoiceAgent.js'

/** Speech-to-speech session (one model listens and answers in audio). */
export { RealtimeVoiceAgent } from './RealtimeVoiceAgent.js'
export type {
  AgentConversationItem,
  ConversationItem,
  ConversationTextSource,
  RealtimeAttachOptions,
  RealtimeEvent,
  RealtimeEventListener,
  RealtimeEventType,
  RealtimeProvider,
  RealtimeResumeOptions,
  RealtimeStartOptions,
  RealtimeTool,
  RealtimeToolContext,
  RealtimeVoiceAgentConfig,
  ToolCallConversationItem,
  UserConversationItem,
} from './realtime-types.js'

/** Load the shared spoken-language-ID model once per process (host boot). */
export { preloadLanguageId } from './preload.js'
export { ttsEngineText } from './tts-engine-text.js'
export type { TtsEngineText } from './tts-engine-text.js'
export { synthesizeTts, SynthesizeTtsError } from './synthesize-tts.js'
export type { SynthesizeTtsErrorCode, TtsSynthesis } from './synthesize-tts.js'
export { transcribePcm, TranscribePcmError } from './transcribe-pcm.js'
export type {
  PcmTranscription,
  TranscribePcmErrorCode,
  TranscribePcmOptions,
} from './transcribe-pcm.js'
export { encodeOggOpus, EncodeOggOpusError } from './encode-ogg-opus.js'
export type { EncodeOggOpusErrorCode, EncodeOggOpusOptions } from './encode-ogg-opus.js'
export { decodeOggOpus, DecodeOggOpusError } from './decode-ogg-opus.js'
export type {
  DecodeOggOpusErrorCode,
  DecodeOggOpusOptions,
  OggOpusDecoded,
} from './decode-ogg-opus.js'

/** Stable event name constants for tests and harnesses. */
export { SPEECH_EVENT_TYPE } from './types.js'

/** VAD presets — prefer {@link VOICE_AGENT_VAD_PRESET} for production bots. */
export {
  DEFAULT_VOICE_AGENT_VAD,
  SEMANTIC_BARGE_IN_WORST_CASE_LATENCY_MS,
  VOICE_AGENT_VAD_PRESET,
} from './defaults.js'
/** Speaker gate re-check timing (see `speakerGate.recheckOnOther`). */
export {
  SPEAKER_GATE_ADAPT_REFERENCE,
  SPEAKER_GATE_RECHECK_MAX_WINDOWS,
  SPEAKER_GATE_RECHECK_WINDOWS,
  speakerRecheckBargeEarliestMs,
} from './defaults.js'

/** `VOICE_DEBUG` helpers for TypeScript-side logging. */
export { isVoiceDebugEnabled, voiceDebugLog } from './debug.js'
/** Browser ↔ Node control channel helpers (`voice-control` label). */
export {
  VOICE_CONTROL_CHANNEL_LABEL,
  VOICE_SYNC_CHANNEL_LABEL,
  agentSpeakToControlMessage,
  forwardVoiceAgentSpeechToDataChannel,
  parseVoiceControlClientMessage,
  speechEventToControlMessage,
  wireVoiceAgentToDataChannel,
  wireVoiceControlSpeakHandler,
} from './speech-event-bridge.js'
export type {
  VoiceControlAgentSpeakMessage,
  VoiceControlClientMessage,
  VoiceControlServerMessage,
  VoiceControlSpeakMessage,
  VoiceControlSpeechEventMessage,
  WireVoiceAgentToDataChannelOptions,
} from './speech-event-bridge.js'
export type {
  BargeInConfig,
  EventDeliveryMode,
  EventsConfig,
  SpeechEvent,
  SpeechEventListener,
  SpeechEventName,
  SpeechEventType,
  SendTextToTtsOptions,
  SpeakerGateBargeIn,
  SpeakerGateUpdate,
  BeginSttHoldOptions,
  ReleaseSttHoldOptions,
  ReplayConfig,
  SttHoldMode,
  SttHoldOutcome,
  SttHoldRelease,
  SttConfig,
  SttVendor,
  TtsConfig,
  TtsVendor,
  VadConfig,
  VadSampleRate,
  VoiceAgentConfig,
  VoiceAttachOptions,
  VoiceSessionContext,
} from './types.js'

/** Native binding version string. */
export { version } from '@node-webrtc-rust/bindings'
