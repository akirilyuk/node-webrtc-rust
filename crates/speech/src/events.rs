//! Speech event bus and event types.
//!
//! Events are emitted by [`crate::agent::VoiceAgent`] and broadcast on [`SpeechEventBus`].
//! TypeScript maps these to `SpeechEventType` strings in `@node-webrtc-rust/sdk/voice`.
//!
//! ## Event semantics (summary)
//!
//! | Kind | Typical trigger |
//! | ---- | ----------------- |
//! | `UserSpeakingStart` | VAD `SpeechStart` |
//! | `UserSpeakingEnd` | With `gate_stt` + STT: paired with final; else after hold or VAD end |
//! | `UserSpeechPartial` | STT streaming |
//! | `UserSpeechFinal` | STT `finalize_utterance` — primary turn boundary for LLM |
//! | `UserUtteranceSplit` | Speaker gate (`split_on_speaker_change`) split an utterance at a confirmed speaker change; after the new utterance's `user_speaking_start` |
//! | `UserLanguage` | Offline spoken-language ID on buffered user PCM |
//! | `LanguageIdSkipped` | Utterance closed (or LID deferred for TTS) without an identify running; no `user_language` will follow unless a deferred identify later runs |
//! | `SpeakerGateReady` | The speaker model finished loading and the gate verifies from now on (`wait_ms` = load time; also emitted on start when the gate is built enabled, `wait_ms` = constructor load time); not emitted when the load fails (`error` with `reason: speaker_model_load_failed`) |
//! | `AgentSpeakingStart` | First TTS PCM frame queued to outbound; carries `first_chunk_ms` / `first_audio_ms` when timed, and `sentence_case_adjusted` for Sherpa TTS |
//! | `AgentSpeakingEnd` | TTS queue drained — **only on the agent that plays TTS** |
//! | `VadTriggered` | VAD `SpeechStart` when `vad.enabled` — opens STT listen for this utterance |
//! | `SttStreamStart` / `SttStreamEnd` | STT vendor PCM feed opened / closed for an utterance |
//! | `UserSttStart` / `UserSttEnd` | STT recognition session for one user utterance |
//! | `UserSttNotFound` | Utterance ended with no transcript (`reason`: `no_partial` C1 timeout, `no_transcript`, `empty_final`) |
//! | `BargeIn` | Barge-in path (semantic STT partial and/or VAD during agent TTS) |
//! | `TtsWait` | A TTS synthesis start was refused and retried (`wait_ms`, `attempts`, `reason`) |
//! | `TtsPhraseCacheHit` | A reply (or one synthesis job of it) was served from the phrase cache (`chars`); no text |
//! | `AgentSpeakFailed` | One reply could not be synthesized (`reason`); the session keeps running |
//! | `AgentReplyStart` | First outbound frame of one reply sent with a `replyId` (`reply_id`, `first_chunk_ms`); never emitted for replies without a reply id |
//! | `AgentReplyEnd` | One reply sent with a `replyId` finished playing or was cut off (`reply_id`, `played_ms`, `interrupted`, `synthesized_ms`, `synthesis_complete`) |
//! | `Error` | Vendor or internal failure |
//!
//! ## Event order contract
//!
//! STT results (partials, finals, `user_stt_not_found` and the closing events of an utterance) are
//! applied by the agent's STT result pump, not inline in `process_inbound_pcm`, so a slow vendor
//! final never stalls VAD or the events of the next utterance. Hosts see this order:
//!
//! 1. Within one `utteranceId` the relative order of the events is unchanged for every close path
//!    (`utterance_terminal_event_test.rs` asserts it).
//! 2. Utterance N+1's events (`vad_triggered`, `user_stt_start`, `stt_stream_start`,
//!    `user_speaking_start`, ...) may be emitted before utterance N's `user_speaking_end` /
//!    terminal event.
//! 3. Terminal events (`user_speech_final` / `user_stt_not_found`) are emitted in utterance order.
//! 4. `vad_triggered` and VAD `barge_in` are emitted while the frame that triggers them is
//!    processed, never delayed by STT.
//! 5. Replay finals (`replay: true`, `replacesUtteranceId`) may follow later utterances' events.
//! 6. `utteranceId` is also set on `user_stt_start`, `stt_stream_start`, `stt_stream_end` and
//!    `user_stt_end` (builder `with_utterance_id`), and `user_speaking_end` always carries the id
//!    of the utterance it closes.
//! 7. `barge_in` from a `VoiceAgent` carries the `utteranceId` of the utterance that barged in;
//!    the standalone VAD path and a manual flush leave it unset.

use crate::config::{SttConfig, TtsConfig};

use tokio::sync::broadcast;

/// Speech lifecycle events emitted by the voice agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpeechEventKind {
    UserSpeakingStart,
    UserSpeakingEnd,
    UserSpeechPartial,
    UserSpeechFinal,
    /// A final dropped by the speaker gate (`reason: "speaker_mismatch"`). No transcript text.
    UserSpeechIgnored,
    /// The speaker gate split one utterance at a confirmed speaker change (`from_utterance_id`,
    /// `to_utterance_id`, `split_at_ms`, `split_from`, `split_to`). No text.
    UserUtteranceSplit,
    UserLanguage,
    /// No language decision for this utterance (`reason`, `speech_ms`). No transcript text.
    LanguageIdSkipped,
    /// The speaker model finished loading and the gate verifies from now on (`wait_ms`).
    SpeakerGateReady,
    AgentSpeakingStart,
    AgentSpeakingEnd,
    VadTriggered,
    SttStreamStart,
    SttStreamEnd,
    UserSttStart,
    UserSttEnd,
    UserSttNotFound,
    BargeIn,
    Error,
    SttConfigUpdated,
    TtsConfigUpdated,
    /// `begin_stt_hold` accepted (`hold_mode`, `buffered_ms` seeded from the open utterance).
    SttHoldStarted,
    /// Hold finished (`hold_outcome`, `buffered_ms`, `dropped_ms`). No transcript text.
    SttHoldEnded,
    /// TTS synthesis start waited on a transient refusal (`wait_ms`, `attempts`, `reason`).
    TtsWait,
    /// A reply (or one synthesis job of it) was served from the phrase cache (`chars`). No text.
    TtsPhraseCacheHit,
    /// One reply failed to synthesize (`reason`); the agent keeps listening.
    AgentSpeakFailed,
    /// First outbound frame of a reply that carries a reply id (`reply_id`, `first_chunk_ms`).
    AgentReplyStart,
    /// A reply that carries a reply id ended (`reply_id`, `played_ms`, `interrupted`).
    AgentReplyEnd,
}

/// A speech event with optional payload text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpeechEvent {
    pub kind: SpeechEventKind,
    pub text: Option<String>,
    /// ISO 639-1 code on `user_language` events.
    pub language: Option<String>,
    pub error: Option<String>,
    /// Shared id for `user_speaking_start` … `user_speech_final` / `user_language` on one utterance.
    pub utterance_id: Option<String>,
    /// True when this `user_speech_final` was produced by `replay_last_utterance`.
    pub replay: Option<bool>,
    /// Original utterance id when `replay` is true.
    pub replaces_utterance_id: Option<String>,
    /// Runner may set on held finals released after a failed switch.
    pub language_mismatch: Option<bool>,
    /// TTS voice id on `tts_config_updated`.
    pub voice: Option<String>,
    pub model_path: Option<String>,
    pub endpoint: Option<String>,
    /// `stt_hold_started`: `buffer_replay` | `first_utterance`.
    pub hold_mode: Option<String>,
    /// `stt_hold_ended`: `released_replay` | `released_drop` | `released_empty` | `cancelled` | `failed`.
    pub hold_outcome: Option<String>,
    /// Held PCM duration (ms) on `stt_hold_*`.
    pub buffered_ms: Option<u32>,
    /// PCM duration (ms) dropped by the buffer bound or `first_utterance` on `stt_hold_ended`.
    pub dropped_ms: Option<u32>,
    /// `language_id_skipped`: `too_short` | `deferred_tts` | `no_audio` | `undetermined`.
    /// `stt_stream_end`: `listen_timeout` | `finalize_timeout` | `pcm_stall` | `end_of_utterance` | `vendor_final` / `user_stt_not_found`: `no_partial` | `no_transcript` | `empty_final`.
    pub reason: Option<String>,
    /// `language_id_skipped`: buffered user speech (ms) at the decision point.
    pub speech_ms: Option<u32>,
    /// `agent_speaking_start`: ms from the speak request to the first PCM chunk from the TTS vendor.
    pub first_chunk_ms: Option<u32>,
    /// `agent_speaking_start`: ms from the speak request to the first outbound PCM frame of that reply.
    pub first_audio_ms: Option<u32>,
    /// `agent_speaking_start`: letters capitalized at the TTS engine input for this reply
    /// (sentenceCase); None when the TTS vendor does not apply it.
    pub sentence_case_adjusted: Option<u32>,
    /// `tts_wait`: ms the synthesis start waited on refusals.
    pub wait_ms: Option<u32>,
    /// `tts_wait`: refused attempts that were retried.
    pub attempts: Option<u32>,
    /// `tts_phrase_cache_hit`: Unicode scalar count of the text served from the cache.
    pub chars: Option<u32>,
    /// `agent_reply_start` / `agent_reply_end`, and `tts_phrase_cache_hit` / `tts_wait` /
    /// `agent_speak_failed` of a job sent with a reply id.
    pub reply_id: Option<String>,
    /// `agent_reply_end`: ms of this reply's audio that reached the outbound track.
    pub played_ms: Option<u32>,
    /// Reply audio queued for synthesis so far, in ms; set on `AgentReplyEnd`.
    pub synthesized_ms: Option<u32>,
    /// No more audio would have been queued for the reply; set on `AgentReplyEnd`.
    pub synthesis_complete: Option<bool>,
    /// `agent_reply_end`: true when the reply was cut off (barge-in, flush, stop) before its
    /// last frame was written.
    pub interrupted: Option<bool>,
    /// `user_speech_final` with the speaker gate on: `caller` | `other` | `unknown`.
    pub speaker: Option<String>,
    /// `user_speech_final` with `speaker: "unknown"`: why (`short` | `timeout` | `error` |
    /// `not_enrolled` | `no_embedding` | `no_check`). Absent for `caller` / `other` and without
    /// the gate.
    pub speaker_unknown_reason: Option<String>,
    /// `user_speech_final` with the speaker gate on: `true` when the utterance's first check said
    /// `other` and a second check (re-check) was scored before the final. `speaker` then carries
    /// the combined verdict (`caller` only when the re-check said caller). Absent otherwise.
    pub speaker_rechecked: Option<bool>,
    /// `user_speech_final` with the speaker gate on: windows the speaker gate scored before this
    /// final (1 = first check only). Absent without the gate or when no window settled. Also on
    /// `user_utterance_split`: the cut utterance's (U1's) windows at the cut, the deciding window
    /// included (the count U1's final reports; a U1 whose re-decode yields no text has no final).
    pub speaker_check_windows: Option<u32>,
    /// `user_utterance_split`: id of the utterance that ends at the split.
    pub from_utterance_id: Option<String>,
    /// `user_utterance_split`: id of the utterance that starts at the split.
    pub to_utterance_id: Option<String>,
    /// `user_utterance_split`: ms into the split utterance's audio where the speaker changed.
    pub split_at_ms: Option<u32>,
    /// `user_utterance_split`: media time of the cut utterance's speech onset frame (VAD speech
    /// start; pre-roll excluded) on the agent's inbound media clock (ms of inbound audio processed
    /// since attach, concealed frames included). `from_start_ms + split_at_ms` is the split point
    /// on that clock.
    pub from_start_ms: Option<u32>,
    /// `user_utterance_split`: speaker label before the split (`caller` | `other`).
    pub split_from: Option<String>,
    /// `user_utterance_split`: speaker label after the split (`caller` | `other`).
    pub split_to: Option<String>,
}

impl SpeechEvent {
    fn base(kind: SpeechEventKind) -> Self {
        Self {
            kind,
            text: None,
            language: None,
            error: None,
            utterance_id: None,
            replay: None,
            replaces_utterance_id: None,
            language_mismatch: None,
            voice: None,
            model_path: None,
            endpoint: None,
            hold_mode: None,
            hold_outcome: None,
            buffered_ms: None,
            dropped_ms: None,
            reason: None,
            speech_ms: None,
            first_chunk_ms: None,
            first_audio_ms: None,
            sentence_case_adjusted: None,
            wait_ms: None,
            attempts: None,
            chars: None,
            reply_id: None,
            played_ms: None,
            synthesized_ms: None,
            synthesis_complete: None,
            interrupted: None,
            speaker: None,
            speaker_unknown_reason: None,
            speaker_rechecked: None,
            speaker_check_windows: None,
            from_utterance_id: None,
            to_utterance_id: None,
            split_at_ms: None,
            from_start_ms: None,
            split_from: None,
            split_to: None,
        }
    }

    /// First outbound frame of reply `reply_id`; `first_chunk_ms` is the speak request to the
    /// first PCM chunk from the TTS vendor.
    pub fn agent_reply_start(reply_id: &str, first_chunk_ms: Option<u32>) -> Self {
        let mut ev = Self::base(SpeechEventKind::AgentReplyStart);
        ev.reply_id = Some(reply_id.to_string());
        ev.first_chunk_ms = first_chunk_ms;
        ev
    }

    /// Reply `reply_id` is over: `played_ms` of its audio was written, `interrupted` when cut off.
    pub fn agent_reply_end(
        reply_id: &str,
        played_ms: u32,
        interrupted: bool,
        synthesized_ms: u32,
        synthesis_complete: bool,
    ) -> Self {
        let mut ev = Self::base(SpeechEventKind::AgentReplyEnd);
        ev.reply_id = Some(reply_id.to_string());
        ev.played_ms = Some(played_ms);
        ev.interrupted = Some(interrupted);
        ev.synthesized_ms = Some(synthesized_ms);
        ev.synthesis_complete = Some(synthesis_complete);
        ev
    }

    /// Tag the event with the reply id of the job that caused it.
    pub fn with_reply_id(mut self, reply_id: Option<&str>) -> Self {
        self.reply_id = reply_id.map(str::to_string);
        self
    }

    /// A TTS synthesis start was refused and retried (`reason`: gRPC code + message).
    pub fn tts_wait(wait_ms: u32, attempts: u32, reason: impl Into<String>) -> Self {
        let mut ev = Self::base(SpeechEventKind::TtsWait);
        ev.wait_ms = Some(wait_ms);
        ev.attempts = Some(attempts);
        ev.reason = Some(reason.into());
        ev
    }

    /// A synthesis was served from the phrase cache; `chars` is the text length in chars.
    pub fn tts_phrase_cache_hit(chars: u32) -> Self {
        let mut ev = Self::base(SpeechEventKind::TtsPhraseCacheHit);
        ev.chars = Some(chars);
        ev
    }

    /// One reply failed to synthesize; the session stays up.
    pub fn agent_speak_failed(reason: impl Into<String>) -> Self {
        let mut ev = Self::base(SpeechEventKind::AgentSpeakFailed);
        ev.reason = Some(reason.into());
        ev
    }

    pub fn stt_hold_started(mode: &str, buffered_ms: u32) -> Self {
        let mut ev = Self::base(SpeechEventKind::SttHoldStarted);
        ev.hold_mode = Some(mode.to_string());
        ev.buffered_ms = Some(buffered_ms);
        ev
    }

    pub fn stt_hold_ended(outcome: &str, buffered_ms: u32, dropped_ms: u32) -> Self {
        let mut ev = Self::base(SpeechEventKind::SttHoldEnded);
        ev.hold_outcome = Some(outcome.to_string());
        ev.buffered_ms = Some(buffered_ms);
        ev.dropped_ms = Some(dropped_ms);
        ev
    }

    /// The speaker gate split utterance `from_id` at `split_at_ms`; `to_id` is the new utterance.
    pub fn user_utterance_split(
        from_id: impl Into<String>,
        to_id: impl Into<String>,
        split_at_ms: u32,
        from: &str,
        to: &str,
        from_start_ms: Option<u32>,
    ) -> Self {
        let mut ev = Self::base(SpeechEventKind::UserUtteranceSplit);
        ev.from_start_ms = from_start_ms;
        ev.from_utterance_id = Some(from_id.into());
        ev.to_utterance_id = Some(to_id.into());
        ev.split_at_ms = Some(split_at_ms);
        ev.split_from = Some(from.to_string());
        ev.split_to = Some(to.to_string());
        ev
    }

    pub fn with_utterance_id(mut self, utterance_id: Option<String>) -> Self {
        self.utterance_id = utterance_id;
        self
    }

    pub fn user_speaking_start(utterance_id: impl Into<String>) -> Self {
        Self::base(SpeechEventKind::UserSpeakingStart).with_utterance_id(Some(utterance_id.into()))
    }

    pub fn user_speaking_end(utterance_id: Option<String>) -> Self {
        Self::base(SpeechEventKind::UserSpeakingEnd).with_utterance_id(utterance_id)
    }

    pub fn user_speech_partial(text: impl Into<String>, utterance_id: Option<String>) -> Self {
        Self::base(SpeechEventKind::UserSpeechPartial)
            .with_utterance_id(utterance_id)
            .with_text(text)
    }

    /// Marks a final whose speaker verdict includes a re-check (`speaker_rechecked: true`).
    pub fn with_speaker_rechecked(mut self) -> Self {
        self.speaker_rechecked = Some(true);
        self
    }

    /// Windows the speaker gate scored before this final (1 = first check only).
    pub fn with_speaker_check_windows(mut self, n: u32) -> Self {
        self.speaker_check_windows = Some(n);
        self
    }

    /// Sets `speaker_unknown_reason` on a final whose speaker is `unknown` (see `speaker_gate::UNKNOWN_*`).
    pub fn with_speaker_unknown_reason(mut self, reason: &str) -> Self {
        self.speaker_unknown_reason = Some(reason.to_string());
        self
    }

    /// Tags a final with the speaker-gate verdict (`caller` | `other` | `unknown`).
    pub fn with_speaker(mut self, speaker: &str) -> Self {
        self.speaker = Some(speaker.to_string());
        self
    }

    /// The speaker gate dropped this utterance's final (`on_mismatch: drop`).
    pub fn user_speech_ignored(utterance_id: Option<String>) -> Self {
        let mut ev = Self::base(SpeechEventKind::UserSpeechIgnored).with_utterance_id(utterance_id);
        ev.reason = Some("speaker_mismatch".into());
        ev.speaker = Some("other".into());
        ev
    }

    pub fn user_speech_final(text: impl Into<String>, utterance_id: Option<String>) -> Self {
        Self::base(SpeechEventKind::UserSpeechFinal)
            .with_utterance_id(utterance_id)
            .with_text(text)
    }

    pub fn user_speech_final_replay(
        text: impl Into<String>,
        utterance_id: Option<String>,
        replaces_utterance_id: impl Into<String>,
    ) -> Self {
        Self::user_speech_final(text, utterance_id)
            .with_replay(true)
            .with_replaces_utterance_id(Some(replaces_utterance_id.into()))
    }

    /// Final produced by `release_stt_hold({ replay: true })`; `replaces` is set when an original existed.
    pub fn user_speech_final_held_replay(
        text: impl Into<String>,
        utterance_id: Option<String>,
        replaces_utterance_id: Option<String>,
    ) -> Self {
        Self::user_speech_final(text, utterance_id)
            .with_replay(true)
            .with_replaces_utterance_id(replaces_utterance_id)
    }

    pub fn user_language(lang: impl Into<String>, utterance_id: Option<String>) -> Self {
        let code = lang.into();
        Self::base(SpeechEventKind::UserLanguage)
            .with_utterance_id(utterance_id)
            .with_language(Some(code.clone()))
            .with_text(code)
    }

    pub fn language_id_skipped(reason: &str, speech_ms: u32, utterance_id: Option<String>) -> Self {
        let mut ev = Self::base(SpeechEventKind::LanguageIdSkipped).with_utterance_id(utterance_id);
        ev.reason = Some(reason.to_string());
        ev.speech_ms = Some(speech_ms);
        ev
    }

    /// The speaker model loaded; the gate is active (`wait_ms` = load time).
    pub fn speaker_gate_ready(wait_ms: u32) -> Self {
        let mut ev = Self::base(SpeechEventKind::SpeakerGateReady);
        ev.wait_ms = Some(wait_ms);
        ev
    }

    pub fn agent_speaking_start() -> Self {
        Self::base(SpeechEventKind::AgentSpeakingStart)
    }

    /// `agent_speaking_start` carrying time-to-first-audio timing and the engine-input
    /// capitalization count for the reply that started playback.
    pub fn agent_speaking_start_with_timing(
        first_audio_ms: Option<u32>,
        first_chunk_ms: Option<u32>,
        sentence_case_adjusted: Option<u32>,
    ) -> Self {
        let mut ev = Self::base(SpeechEventKind::AgentSpeakingStart);
        ev.first_audio_ms = first_audio_ms;
        ev.first_chunk_ms = first_chunk_ms;
        ev.sentence_case_adjusted = sentence_case_adjusted;
        ev
    }

    pub fn agent_speaking_end() -> Self {
        Self::base(SpeechEventKind::AgentSpeakingEnd)
    }

    pub fn vad_triggered() -> Self {
        Self::base(SpeechEventKind::VadTriggered)
    }

    pub fn stt_stream_start() -> Self {
        Self::base(SpeechEventKind::SttStreamStart)
    }

    pub fn stt_stream_end() -> Self {
        Self::base(SpeechEventKind::SttStreamEnd)
    }

    /// `stt_stream_end` with the reason the STT stream closed: `listen_timeout` (no partial in
    /// time), `finalize_timeout` (end-of-turn finalize timed out), `pcm_stall` (inbound PCM
    /// stalled), `end_of_utterance` (gate finalize at the end of the turn) or `vendor_final`.
    pub fn stt_stream_end_with_reason(reason: impl Into<String>) -> Self {
        let mut ev = Self::base(SpeechEventKind::SttStreamEnd);
        ev.reason = Some(reason.into());
        ev
    }

    pub fn user_stt_start() -> Self {
        Self::base(SpeechEventKind::UserSttStart)
    }

    pub fn user_stt_end() -> Self {
        Self::base(SpeechEventKind::UserSttEnd)
    }

    pub fn user_stt_not_found() -> Self {
        Self::base(SpeechEventKind::UserSttNotFound)
    }

    /// Terminal outcome of an utterance with no transcript. `reason`: `no_partial` (C1) |
    /// `no_transcript` (stream closed with no partial text and no vendor final) | `empty_final`.
    pub fn user_stt_not_found_with_reason(reason: &str, utterance_id: Option<String>) -> Self {
        let mut ev = Self::base(SpeechEventKind::UserSttNotFound).with_utterance_id(utterance_id);
        ev.reason = Some(reason.to_string());
        ev
    }

    pub fn barge_in() -> Self {
        Self::base(SpeechEventKind::BargeIn)
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self::base(SpeechEventKind::Error).with_error(message)
    }

    pub fn stt_config_updated(config: &SttConfig) -> Self {
        Self::base(SpeechEventKind::SttConfigUpdated)
            .with_language(config.language.clone())
            .with_model_path(config.model_path.clone())
            .with_endpoint(config.endpoint.clone())
    }

    pub fn tts_config_updated(config: &TtsConfig) -> Self {
        Self::base(SpeechEventKind::TtsConfigUpdated)
            .with_voice(config.voice.clone())
            .with_model_path(config.model_path.clone())
            .with_endpoint(config.endpoint.clone())
    }

    fn with_text(mut self, text: impl Into<String>) -> Self {
        self.text = Some(text.into());
        self
    }

    fn with_language(mut self, language: Option<String>) -> Self {
        self.language = language;
        self
    }

    fn with_error(mut self, error: impl Into<String>) -> Self {
        self.error = Some(error.into());
        self
    }

    fn with_replay(mut self, replay: bool) -> Self {
        self.replay = Some(replay);
        self
    }

    fn with_replaces_utterance_id(mut self, id: Option<String>) -> Self {
        self.replaces_utterance_id = id;
        self
    }

    fn with_voice(mut self, voice: Option<String>) -> Self {
        self.voice = voice;
        self
    }

    fn with_model_path(mut self, model_path: Option<String>) -> Self {
        self.model_path = model_path;
        self
    }

    fn with_endpoint(mut self, endpoint: Option<String>) -> Self {
        self.endpoint = endpoint;
        self
    }
}

/// Broadcast bus for speech events (callback + `pull_speech_event` / stream subscribers).
///
/// Capacity 256; lagging receivers may drop events under load.
#[derive(Clone)]
pub struct SpeechEventBus {
    tx: broadcast::Sender<SpeechEvent>,
    order: std::sync::Arc<std::sync::Mutex<EmitOrder>>,
}

/// Emission order while finals wait for their speaker verdict (`contract.event-order`).
///
/// A final whose verdict is still pending takes a slot; every event emitted after it (by any
/// emitter on this bus) queues behind the slot and is delivered, in order, once the slot is
/// filled. With no slot open (gate off or no pending final) events are delivered at once.
/// Nothing here awaits.
#[derive(Default)]
struct EmitOrder {
    next_slot: u64,
    /// `(slot, event)`: slot 0 = an ordinary event (always `Some`); a reserved slot is `None`
    /// until its final is filled in.
    queue: std::collections::VecDeque<(u64, Option<SpeechEvent>)>,
    /// While set, events are inserted before this open slot instead of behind it (a barge-in
    /// that belongs before its own final).
    before_slot: Option<u64>,
}

impl SpeechEventBus {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(256);
        Self {
            tx,
            order: std::sync::Arc::new(std::sync::Mutex::new(EmitOrder::default())),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<SpeechEvent> {
        self.tx.subscribe()
    }

    /// Emits in production order: behind any open final slot, else at once.
    pub fn emit(&self, event: SpeechEvent) {
        let mut order = self.order.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = order.before_slot {
            if let Some(pos) = order.queue.iter().position(|(s, _)| *s == slot) {
                order.queue.insert(pos, (0, Some(event)));
                self.deliver_ready(&mut order);
                return;
            }
        }
        if order.queue.is_empty() {
            let _ = self.tx.send(event);
        } else {
            order.queue.push_back((0, Some(event)));
        }
    }

    /// Events emitted while `slot` is set land before that open slot (`None` restores normal
    /// order). Used for a barge-in that must precede the final holding the slot.
    pub(crate) fn set_before_slot(&self, slot: Option<u64>) {
        let mut order = self.order.lock().unwrap_or_else(|e| e.into_inner());
        order.before_slot = slot;
    }

    fn deliver_ready(&self, order: &mut EmitOrder) {
        while order.queue.front().is_some_and(|(_, e)| e.is_some()) {
            if let Some((_, Some(event))) = order.queue.pop_front() {
                let _ = self.tx.send(event);
            }
        }
    }

    /// Reserves the emission slot of a final that waits for its speaker verdict.
    pub(crate) fn reserve_slot(&self) -> u64 {
        let mut order = self.order.lock().unwrap_or_else(|e| e.into_inner());
        order.next_slot += 1;
        let slot = order.next_slot;
        order.queue.push_back((slot, None));
        slot
    }

    /// Fills a reserved slot and delivers everything that is ready, in order.
    pub(crate) fn fill_slot(&self, slot: u64, event: SpeechEvent) {
        let mut order = self.order.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = order.queue.iter_mut().find(|(s, _)| *s == slot) {
            entry.1 = Some(event);
        }
        self.deliver_ready(&mut order);
    }
}

impl Default for SpeechEventBus {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod user_language_event_tests {
    use super::*;

    /// Step 0 (`contract.event-order`): events emitted through any clone of the bus queue behind
    /// an open final slot and come out after the final, in production order.
    #[test]
    fn bus_emit_from_clone_queues_behind_open_final_slot() {
        let bus = SpeechEventBus::new();
        let mut rx = bus.subscribe();
        let drain = bus.clone();
        let slot = bus.reserve_slot();
        drain.emit(SpeechEvent::agent_reply_end("r1", 900, true, 1500, false));
        drain.emit(SpeechEvent::agent_speaking_end());
        assert!(
            rx.try_recv().is_err(),
            "nothing may overtake the open final slot"
        );
        bus.fill_slot(
            slot,
            SpeechEvent::user_speech_final("hi", Some("u1".into())),
        );
        let kinds: Vec<SpeechEventKind> = std::iter::from_fn(|| rx.try_recv().ok())
            .map(|e| e.kind)
            .collect();
        assert_eq!(
            kinds,
            vec![
                SpeechEventKind::UserSpeechFinal,
                SpeechEventKind::AgentReplyEnd,
                SpeechEventKind::AgentSpeakingEnd,
            ]
        );
        drain.emit(SpeechEvent::agent_speaking_start());
        assert_eq!(
            rx.try_recv().map(|e| e.kind).ok(),
            Some(SpeechEventKind::AgentSpeakingStart),
            "with no open slot an emit is delivered at once"
        );
    }

    #[test]
    fn user_language_sets_text_and_language() {
        let event = SpeechEvent::user_language("de", Some("utt-1".into()));
        assert_eq!(event.kind, SpeechEventKind::UserLanguage);
        assert_eq!(event.language.as_deref(), Some("de"));
        assert_eq!(event.text.as_deref(), Some("de"));
        assert_eq!(event.utterance_id.as_deref(), Some("utt-1"));
    }

    #[test]
    fn language_id_skipped_sets_reason_and_speech_ms() {
        let event = SpeechEvent::language_id_skipped("too_short", 120, Some("utt-1".into()));
        assert_eq!(event.kind, SpeechEventKind::LanguageIdSkipped);
        assert_eq!(event.reason.as_deref(), Some("too_short"));
        assert_eq!(event.speech_ms, Some(120));
        assert_eq!(event.utterance_id.as_deref(), Some("utt-1"));
        assert!(event.text.is_none());
    }

    #[test]
    fn speaker_gate_ready_sets_wait_ms() {
        let event = SpeechEvent::speaker_gate_ready(340);
        assert_eq!(event.kind, SpeechEventKind::SpeakerGateReady);
        assert_eq!(event.wait_ms, Some(340));
        assert!(event.text.is_none());
    }

    #[test]
    fn stt_stream_end_with_reason_sets_reason() {
        let event = SpeechEvent::stt_stream_end_with_reason("listen_timeout");
        assert_eq!(event.kind, SpeechEventKind::SttStreamEnd);
        assert_eq!(event.reason.as_deref(), Some("listen_timeout"));
        assert!(SpeechEvent::stt_stream_end().reason.is_none());
    }

    #[test]
    fn reply_events_carry_reply_id_and_playback() {
        let start = SpeechEvent::agent_reply_start("r1", Some(120));
        assert_eq!(start.kind, SpeechEventKind::AgentReplyStart);
        assert_eq!(start.reply_id.as_deref(), Some("r1"));
        assert_eq!(start.first_chunk_ms, Some(120));

        let end = SpeechEvent::agent_reply_end("r1", 900, true, 1500, false);
        assert_eq!(end.kind, SpeechEventKind::AgentReplyEnd);
        assert_eq!(end.played_ms, Some(900));
        assert_eq!(end.interrupted, Some(true));
        assert_eq!(end.synthesized_ms, Some(1500));
        assert_eq!(end.synthesis_complete, Some(false));

        let tagged = SpeechEvent::tts_phrase_cache_hit(4).with_reply_id(Some("r2"));
        assert_eq!(tagged.reply_id.as_deref(), Some("r2"));
        assert!(SpeechEvent::tts_phrase_cache_hit(4).reply_id.is_none());
    }

    #[test]
    fn agent_speaking_start_timing_defaults_to_none() {
        let plain = SpeechEvent::agent_speaking_start();
        assert_eq!(plain.kind, SpeechEventKind::AgentSpeakingStart);
        assert_eq!(plain.first_audio_ms, None);
        assert_eq!(plain.first_chunk_ms, None);
        assert_eq!(plain.sentence_case_adjusted, None);

        let timed = SpeechEvent::agent_speaking_start_with_timing(Some(240), Some(180), Some(2));
        assert_eq!(timed.sentence_case_adjusted, Some(2));
        assert_eq!(timed.kind, SpeechEventKind::AgentSpeakingStart);
        assert_eq!(timed.first_audio_ms, Some(240));
        assert_eq!(timed.first_chunk_ms, Some(180));
    }
}
