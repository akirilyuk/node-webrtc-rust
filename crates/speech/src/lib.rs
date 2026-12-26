//! # node-webrtc-rust-speech
//!
//! Voice agent orchestration: VAD, STT/TTS vendor adapters, barge-in, and speech events
//! for one WebRTC peer connection.
//!
//! ## TypeScript SDK
//!
//! Application code should use [`@node-webrtc-rust/sdk/voice`](../../packages/sdk/VOICE-API.md)
//! (`VoiceAgent`, presets, `speechEvents()`). NAPI bindings mirror the config types in
//! [`config`] and drive [`agent::VoiceAgent`].
//!
//! ## Core flow
//!
//! 1. **Inbound** — WebRTC stereo 48 kHz PCM → optional RNNoise → mono 16 kHz → optional VAD → optional STT gate → STT.
//! 2. **Outbound** — TTS synthesize → buffer → 20 ms frames to PCM writer → `agent_speaking_*` events.
//!    Progressive chunk streaming is **on by default** (`VOICE_TTS_STREAM_CHUNKS`); set to `0` for
//!    the legacy fully-buffered path (synthesize all PCM, then drain).
//! 3. **Barge-in** — During agent TTS the inbound track is always processed (VAD every frame).
//!    STT is fed only when VAD opens the gate (pending/speaking/hold). Semantic barge (`require_stt_partial`)
//!    flushes TTS on a qualifying STT partial; VAD-only barge applies when STT is disabled.
//!
//! ## `gate_stt` utterance close
//!
//! When [`VadConfig::gate_stt`] is true (recommended preset in TS: `VOICE_AGENT_VAD_PRESET`):
//!
//! - STT receives audio only while the gate is open (speech, pending, hold, or closing).
//! - After VAD `SpeechEnd`, [`VadConfig::stt_gate_hold_ms`] keeps the gate open for word gaps.
//! - When hold expires, an endpoint tail (400–600 ms) is pushed to STT, then `finalize_utterance`.
//! - `user_speaking_end` is emitted **with** `user_speech_final`, not on the first short pause.
//!
//! See [VOICE-VAD-AND-BARGE-IN.md](../../packages/sdk/VOICE-VAD-AND-BARGE-IN.md) for tuning.
//!
//! ## Modules
//!
//! | Module | Role |
//! | ------ | ---- |
//! | [`agent`] | [`VoiceAgent`] session: attach, start, `process_inbound_pcm`, TTS/STT |
//! | [`config`] | `VadConfig`, `BargeInConfig`, `VoiceAgentConfig`, vendor enums |
//! | [`events`] | [`SpeechEvent`], [`SpeechEventBus`] |
//! | [`vad`] | [`VadEngine`], [`VadTransition`], barge-in handler |
//! | [`stt_pre_roll`] | Pre-roll ring when `gate_stt` is enabled |
//! | [`pipeline`] | `SttProvider` / `TtsProvider` traits and vendor factory |
//! | [`pcm`] | Resample and duration helpers |
//! | [`realtime_agent`] | [`RealtimeVoiceAgent`]: speech-to-speech session over an `S2sProvider` |
//! | [`tts_buffer`] | Outbound TTS PCM queue |
//! | [`tts_cache`] | Runner-side TTS phrase cache (`CachingTtsProvider`) |
//! | [`tts_text`] | Engine input text (sentence-start capitalization) and its letter count |
//!
//! Debug: set env `VOICE_DEBUG=1` for stderr `[voice-debug]` lines.

pub mod agent;
pub mod audio_tap;
pub mod config;
pub mod error;
pub mod events;
pub mod inbound_pump;
pub mod ogg_opus;
#[cfg(any(feature = "silero-vad", feature = "ort-shared-backend"))]
pub mod ort_backend;
pub mod otel;
pub mod pcm;
pub mod pipeline;
pub mod realtime_agent;
pub mod realtime_conversation;
pub mod realtime_events;
pub mod registry;
pub mod s2s;
mod s2s_sender;
pub mod session_recorder;
#[doc(hidden)]
pub mod speaker_gate;
#[doc(hidden)]
pub mod stt_actor;
#[doc(hidden)]
pub mod stt_deferred;
pub mod stt_hold;
pub mod stt_pre_roll;
pub mod transport;
pub mod tts_buffer;
pub mod tts_cache;
pub mod tts_send_order;
pub mod tts_text;
pub(crate) mod turn_latency;
pub mod utterance_replay;
pub mod vad;

pub use agent::{PcmReader, PcmWriter, VoiceAgent};
pub use config::{
    effective_stt_listen_hard_timeout_ms, language_id_allowlist_accepts, language_id_enabled,
    resolve_min_stt_partial_tokens, resolved_language_id_min_speech_ms,
    resolved_post_utterance_silence_ms, stt_partial_token_count, BargeInConfig, EventDeliveryMode,
    EventsConfig, LanguageIdConfig, NoiseSuppressionConfig, NoiseSuppressionProvider,
    SendTextToTtsOptions, SentenceCase, SpeakerGateBargeIn, SpeakerGateConfig, SpeakerGateUpdate,
    SpeakerMismatchAction, SpeechTransport, SttConfig, SttVendor, TtsConfig, TtsVendor,
    UpdateTtsConfigOptions, VadConfig, VadSampleRate, VoiceAgentConfig, VoiceSessionContext,
};
pub use error::{SpeechError, SpeechResult};
pub use events::{SpeechEvent, SpeechEventBus, SpeechEventKind};
pub use node_webrtc_rust_denoise::Stereo48kRnnoise;
pub use ogg_opus::{
    decode_ogg_opus, encode_ogg_opus, OggOpusDecodeError, OggOpusDecoded, OggOpusEncodeError,
    OggOpusEncodeOptions, OGG_OPUS_DEFAULT_BITRATE_BPS, OGG_OPUS_DEFAULT_CHANNELS,
    OGG_OPUS_DEFAULT_DECODE_RATE, OGG_OPUS_FRAME_MS, OGG_OPUS_MAX_DURATION_SECS,
    OGG_OPUS_MAX_INPUT_BYTES,
};
pub use pcm::{pcm_rms_i16, stereo_48k_to_mono_16k, Stereo48kToMono};
pub use pipeline::{
    tts_stream_chunks_enabled, FinalizeMode, LanguageIdProvider, LanguageIdResult, SpeakerEmbedder,
    SttOutput, SttProvider, SttTranscript, TtsAudioChunk, TtsOpenWait, TtsProgressiveSink,
    TtsProvider, TtsSynthesis, VendorFactory, DEFAULT_STT_FINALIZE_WAIT_MS,
};
pub use realtime_agent::{
    BoxFuture, RealtimeVoiceAgent, RealtimeVoiceAgentConfig, ToolCallAnswer, ToolCallRequest,
    ToolHandler, ToolResultSource,
};
pub use realtime_conversation::{ConversationItem, TextSource};
pub use realtime_events::{RealtimeEvent, RealtimeEventBus, RealtimeEventKind};
pub use registry::VendorRegistry;
pub use s2s::{
    s2s_debug, PlaybackReport, S2sAudioFormat, S2sFactory, S2sOutput, S2sProvider,
    S2sSessionConfig, S2sSpeaker, S2sTool, S2sVendor,
};
pub use session_recorder::{
    encode_pcm16le_wav, is_nearly_silent_mono, mix_stereo_timeline, pcm_to_mono_s16,
    resolve_media_clock_offset_ms, serialize_speech_turns_by_wall_time, MediaClockState,
    ResolveMediaClockParams, ResolveMediaClockResult, SessionAudioBuild, SessionAudioFormat,
    SessionFinalizeResult, SessionRecorder, SessionRecorderError, SESSION_AUDIO_CHANNELS,
    SESSION_AUDIO_SAMPLE_RATE, SESSION_RECORDER_DEFAULT_OPUS_BITRATE_BPS,
};
pub use transport::resolve_transport;
pub use tts_buffer::TtsBuffer;
pub use tts_send_order::{TtsFlushCut, TtsSendTicket};
pub use utterance_replay::SPEECH_REPLAY_MAX_MS;
pub use vad::{handle_barge_in, VadEngine, VadTransition, VoiceActivityDetector};

/// Library version string (also exposed via NAPI / SDK `version`).
pub fn version() -> &'static str {
    agent::version()
}
