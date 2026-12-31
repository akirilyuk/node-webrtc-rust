//! STT/TTS pipeline traits.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::mpsc::{Sender, UnboundedSender};

use crate::config::{
    LanguageIdConfig, SpeakerGateConfig, SttConfig, TtsConfig, VoiceSessionContext,
};
use crate::error::SpeechResult;

/// Chunk of synthesized PCM ready for outbound injection.
#[derive(Debug, Clone)]
pub struct TtsAudioChunk {
    pub pcm: Bytes,
    pub duration_ms: u32,
}

/// Sender half of a [`TtsProgressiveSink`].
#[derive(Clone)]
enum SinkSender {
    Unbounded(UnboundedSender<TtsAudioChunk>),
    Bounded(Sender<TtsAudioChunk>),
}

/// Progressive PCM sink for vendors that can emit audio during generation.
///
/// `cancel` is set by barge-in / flush so native generators can stop early.
///
/// A bounded sink (see [`TtsProgressiveSink::bounded`]) never blocks the generator: when the
/// channel is full it sets `overflowed` and `cancel` and the send returns `false`.
#[derive(Clone)]
pub struct TtsProgressiveSink {
    tx: SinkSender,
    pub cancel: Arc<AtomicBool>,
    overflowed: Arc<AtomicBool>,
}

impl TtsProgressiveSink {
    /// Unbounded sink (never overflows).
    pub fn new(tx: UnboundedSender<TtsAudioChunk>, cancel: Arc<AtomicBool>) -> Self {
        Self {
            tx: SinkSender::Unbounded(tx),
            cancel,
            overflowed: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Bounded sink: a full channel stops synthesis (`overflowed()` and cancel set).
    pub fn bounded(tx: Sender<TtsAudioChunk>, cancel: Arc<AtomicBool>) -> Self {
        Self {
            tx: SinkSender::Bounded(tx),
            cancel,
            overflowed: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// True when a bounded sink was full and stopped synthesis.
    pub fn overflowed(&self) -> bool {
        self.overflowed.load(Ordering::SeqCst)
    }

    pub fn send(&self, chunk: TtsAudioChunk) -> bool {
        if self.is_cancelled() {
            return false;
        }
        match &self.tx {
            SinkSender::Unbounded(tx) => tx.send(chunk).is_ok(),
            SinkSender::Bounded(tx) => match tx.try_send(chunk) {
                Ok(()) => true,
                Err(TrySendError::Full(_)) => {
                    self.overflowed.store(true, Ordering::SeqCst);
                    self.cancel.store(true, Ordering::SeqCst);
                    false
                }
                Err(TrySendError::Closed(_)) => {
                    self.cancel.store(true, Ordering::SeqCst);
                    false
                }
            },
        }
    }
}

/// Whether the agent should stream TTS chunks during synthesis (default **on**).
///
/// Set `VOICE_TTS_STREAM_CHUNKS=0` (also `false` / `off` / `no`) to keep the legacy
/// buffered path: fully synthesize, then enqueue, then drain.
pub fn tts_stream_chunks_enabled() -> bool {
    !matches!(
        std::env::var("VOICE_TTS_STREAM_CHUNKS")
            .ok()
            .as_deref()
            .map(str::trim),
        Some("0") | Some("false") | Some("no") | Some("off")
    )
}

/// Streaming STT transcript update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SttTranscript {
    Partial(String),
    Final(String),
}

/// One item of an STT provider's output stream ([`SttProvider::poll_output`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SttOutput {
    Transcript(SttTranscript),
    /// Answers one [`SttProvider::request_finalize`], in request order. Every transcript of the
    /// audio pushed before that request was delivered before this marker, and no transcript of
    /// audio pushed after it is delivered before it.
    FinalizeDone,
}

/// How a provider ends an utterance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinalizeMode {
    /// [`SttProvider::finalize_utterance`] returns once the final is queued (a bounded local
    /// decode or one bounded request). The caller polls the final afterwards.
    Inline,
    /// [`SttProvider::request_finalize`] returns at once and the provider delivers
    /// [`SttOutput::FinalizeDone`] later through [`SttProvider::poll_output`].
    Deferred,
}

/// Default for [`SttProvider::finalize_wait_ms`].
pub const DEFAULT_STT_FINALIZE_WAIT_MS: u64 = 10_000;

/// Speech-to-text provider trait.
#[allow(clippy::double_must_use)] // async_trait expansion re-adds must_use on boxed futures
#[async_trait]
pub trait SttProvider: Send + Sync {
    fn vendor_name(&self) -> &'static str;

    async fn start(&mut self) -> SpeechResult<()>;

    async fn stop(&mut self) -> SpeechResult<()>;

    /// Feed mono PCM at the configured sample rate.
    async fn push_audio(&mut self, pcm: Bytes) -> SpeechResult<()>;

    /// Poll for the next transcript update, if any.
    async fn poll_transcript(&mut self) -> SpeechResult<Option<SttTranscript>>;

    /// Push audio and collect every transcript that is ready, in order. Default: push_audio, then
    /// poll_transcript until None. Vendors that can do both in one blocking hop override it.
    async fn push_and_poll(
        &mut self,
        pcm: Bytes,
        out: &mut Vec<SttTranscript>,
    ) -> SpeechResult<()> {
        self.push_audio(pcm).await?;
        while let Some(t) = self.poll_transcript().await? {
            out.push(t);
        }
        Ok(())
    }

    /// Wait until the provider can transcribe (its stream is open and ready). Returns false on timeout.
    /// Default: always ready.
    async fn wait_ready(&mut self, _timeout: std::time::Duration) -> SpeechResult<bool> {
        Ok(true)
    }

    /// Signal end-of-utterance to streaming STT vendors (e.g. Sherpa `input_finished`).
    async fn finalize_utterance(&mut self) -> SpeechResult<()> {
        Ok(())
    }

    /// Optional session labels for remote STT (cluster-sherpa gRPC metadata).
    fn bind_session_context(&self, _ctx: &VoiceSessionContext) {}

    /// Milliseconds of audio accepted by [`Self::push_audio`] and not yet processed by
    /// [`Self::poll_transcript`] (including time blocked on a shared decode limiter). Used to
    /// defer C1 `user_stt_not_found` when the decoder is behind.
    fn decode_backlog_ms(&self) -> u32 {
        0
    }

    /// `false` when this provider never emits `SttTranscript::Partial` for its configured model
    /// (finals only after `finalize`). The agent then skips the C1 no-partial listen timeout and
    /// treats `bargeIn.requireSttPartial` as false. Default `true`.
    fn emits_partials(&self) -> bool {
        true
    }

    /// `true` from the start of a stream open until the server answers Ready, including while a
    /// refused open is retried (e.g. a speech pod at its stream cap). Audio stays queued;
    /// VoiceAgent waits instead of ending the turn (C1).
    fn stream_open_pending(&self) -> bool {
        false
    }

    /// `false` when the vendor closed the stream after [`Self::start`] and nothing is in flight
    /// on it: an idle close (measured 2026-10-19: ElevenLabs after about 15 s without audio,
    /// close code 1000; Deepgram before 20 s). Audio pushed now would go nowhere, so the STT
    /// actor calls [`Self::start`] again before the next audio, with the open marked pending for
    /// the C1 window (see [`Self::stream_open_pending`]). Providers that keep their stream alive
    /// themselves, or reconnect inside `push_audio`, keep the default `true`.
    fn stream_alive(&self) -> bool {
        true
    }

    /// How the last request reached the vendor: `h2`, `http/1.1`, `ws`, `grpc`; for logs and the
    /// latency bench. `None` before the first request or when the provider does not report it.
    fn last_transport(&self) -> Option<String> {
        None
    }

    /// Drop transcripts already queued inside the provider (results of audio pushed before this
    /// call). VoiceAgent calls it when a new utterance starts, so a late result of the previous
    /// utterance can never be emitted as the new one. Returns how many were dropped.
    fn discard_queued_transcripts(&mut self) -> usize {
        0
    }

    /// Drop the current stream without decoding it (its audio and any queued transcript).
    /// `Ok(true)` when done; `Ok(false)` (default) when not supported: the caller then ends
    /// the utterance with a normal finalize. Used for a stream whose text is discarded anyway
    /// (speaker split). Inline providers only.
    async fn abandon_utterance(&mut self) -> SpeechResult<bool> {
        Ok(false)
    }

    /// How this provider ends an utterance. Default: [`FinalizeMode::Inline`].
    fn finalize_mode(&self) -> FinalizeMode {
        FinalizeMode::Inline
    }

    /// [`FinalizeMode::Deferred`] providers: queue end-of-utterance and return without waiting
    /// for the vendor's answer. The answer arrives as [`SttOutput::FinalizeDone`] from
    /// [`Self::poll_output`]. Default: [`Self::finalize_utterance`] (only meaningful for Inline).
    async fn request_finalize(&mut self) -> SpeechResult<()> {
        self.finalize_utterance().await
    }

    /// Next output in order, including [`SttOutput::FinalizeDone`] markers (Deferred providers
    /// emit exactly one per [`Self::request_finalize`]). Default: [`Self::poll_transcript`] mapped
    /// to [`SttOutput::Transcript`].
    async fn poll_output(&mut self) -> SpeechResult<Option<SttOutput>> {
        Ok(self.poll_transcript().await?.map(SttOutput::Transcript))
    }

    /// Longest wait for the answer to one finalize: the [`SttOutput::FinalizeDone`] of a Deferred
    /// provider, or [`Self::finalize_utterance`] of an Inline one. Default
    /// [`DEFAULT_STT_FINALIZE_WAIT_MS`].
    fn finalize_wait_ms(&self) -> u64 {
        DEFAULT_STT_FINALIZE_WAIT_MS
    }
}

/// A synthesis plus whether it ran to the end (not cancelled, not cut short).
#[derive(Debug, Clone, Default)]
pub struct TtsSynthesis {
    pub chunks: Vec<TtsAudioChunk>,
    pub complete: bool,
}

/// A synthesis start that was refused and retried before it succeeded or gave up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TtsOpenWait {
    /// Milliseconds spent waiting on refusals.
    pub wait_ms: u32,
    /// Number of refused attempts that were retried.
    pub attempts: u32,
    /// Last refusal, e.g. `UNAVAILABLE: speech models are still loading`.
    pub reason: String,
}

/// Text-to-speech provider trait.
#[allow(clippy::double_must_use)] // async_trait expansion re-adds must_use on boxed futures
#[async_trait]
pub trait TtsProvider: Send + Sync {
    fn vendor_name(&self) -> &'static str;

    /// Optional hook when a voice session starts (e.g. Sherpa phrase-cache project scope).
    fn bind_session_context(&self, _ctx: &VoiceSessionContext) {}

    /// How the last request reached the vendor: `h2`, `http/1.1`, `ws`, `grpc`; for logs and the
    /// latency bench. `None` before the first request or when the provider does not report it.
    fn last_transport(&self) -> Option<String> {
        None
    }

    /// Audio (ms) the agent buffers before it starts playing a reply, for vendors that stream in
    /// bursts with idle gaps: playing the first small chunk would run dry before the next burst.
    /// Vendor-declared from measurements. Playback starts once this much audio is buffered or the
    /// synthesis call has ended, whichever comes first. `0` plays on the first chunk.
    fn playout_prebuffer_ms(&self) -> u32 {
        0
    }

    /// Takes the open-wait record of the last synthesis if its start was refused and retried
    /// (see [`TtsOpenWait`]). Default: vendors that never wait return `None`.
    fn take_open_wait(&self) -> Option<TtsOpenWait> {
        None
    }

    /// Chars served from the phrase cache by the last synthesis call; taken once.
    fn take_cache_hit(&self) -> Option<u32> {
        None
    }

    /// The text this provider actually synthesizes for `normalized`, used as the phrase-cache key
    /// text.
    fn phrase_cache_text<'a>(&self, normalized: &'a str) -> std::borrow::Cow<'a, str> {
        std::borrow::Cow::Borrowed(normalized)
    }

    /// Fully synthesize `text` and return all PCM chunks (legacy / cache-friendly path).
    async fn synthesize(&self, text: &str) -> SpeechResult<Vec<TtsAudioChunk>>;

    /// Synthesize with optional progressive delivery.
    ///
    /// Default: call [`Self::synthesize`] then send each returned chunk on `sink` (if any).
    /// Streaming vendors (e.g. Sherpa) override to emit deltas during ONNX generate.
    /// Always returns the full utterance chunks when generation completes successfully.
    async fn synthesize_progressive(
        &self,
        text: &str,
        sink: Option<TtsProgressiveSink>,
    ) -> SpeechResult<Vec<TtsAudioChunk>> {
        let chunks = self.synthesize(text).await?;
        if let Some(sink) = sink {
            for chunk in &chunks {
                if !sink.send(chunk.clone()) {
                    break;
                }
            }
        }
        Ok(chunks)
    }

    /// Like [`Self::synthesize_progressive`] and reports completeness. Only complete
    /// syntheses may be cached. Default: complete unless the sink was cancelled.
    async fn synthesize_progressive_with_status(
        &self,
        text: &str,
        sink: Option<TtsProgressiveSink>,
    ) -> SpeechResult<TtsSynthesis> {
        let cancelled = sink.clone();
        let chunks = self.synthesize_progressive(text, sink).await?;
        let complete = !cancelled
            .as_ref()
            .is_some_and(TtsProgressiveSink::is_cancelled);
        Ok(TtsSynthesis { chunks, complete })
    }
}

/// Result from offline spoken-language identification.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LanguageIdResult {
    /// Decided language (ISO 639-1). May be outside the allowlist; the agent then skips it.
    pub language: String,
    /// The identifier's unrestricted top language, when it decided among an allowlist.
    pub raw_language: Option<String>,
    /// Logit gap between `raw_language` and the best allowlisted language (0 when the top was
    /// allowed), when the identifier exposes scores.
    pub gap: Option<f32>,
    /// Logit of every allowlisted language the model knows (lowercase code, logit), when the
    /// identifier decided among an allowlist. Used for the early-timing margin check and to sum
    /// the early and end-of-utterance passes.
    pub allowed_logits: Option<Vec<(String, f32)>>,
}

impl LanguageIdResult {
    /// A plain decision without scores.
    pub fn new(language: impl Into<String>) -> Self {
        Self {
            language: language.into(),
            ..Self::default()
        }
    }

    /// Logit margin between the best and the second-best allowlisted language. `None` without
    /// scores or with fewer than two allowlisted languages (no choice to be close about).
    pub fn allowed_margin(&self) -> Option<f32> {
        let logits = self.allowed_logits.as_ref()?;
        if logits.len() < 2 {
            return None;
        }
        let mut sorted: Vec<f32> = logits.iter().map(|(_, l)| *l).collect();
        sorted.sort_by(|a, b| b.total_cmp(a));
        Some(sorted[0] - sorted[1])
    }
}

/// Offline spoken-language identification (e.g. Sherpa Whisper tiny).
#[allow(clippy::double_must_use)] // async_trait expansion re-adds must_use on boxed futures
#[async_trait]
pub trait LanguageIdProvider: Send + Sync {
    /// Attach the session identity (logs, tracing on a remote detection pod). Default: ignored.
    fn bind_session_context(&self, _ctx: &VoiceSessionContext) {}

    /// Identify language from mono PCM at `sample_rate` Hz (typically 16_000).
    async fn identify(
        &self,
        pcm: Bytes,
        sample_rate: u32,
    ) -> SpeechResult<Option<LanguageIdResult>>;
}

/// Speaker embedding for the speaker gate.
#[allow(clippy::double_must_use)] // async_trait expansion re-adds must_use on boxed futures
#[async_trait]
pub trait SpeakerEmbedder: Send + Sync {
    /// Mono s16le 16 kHz in. `Ok(None)` when the clip is too short for the model.
    async fn embed(&self, pcm: Bytes, sample_rate: u32) -> SpeechResult<Option<Vec<f32>>>;
}

/// Factory for constructing vendor providers from config.
pub trait VendorFactory: Send + Sync {
    fn create_stt(&self, config: &SttConfig) -> SpeechResult<Box<dyn SttProvider>>;
    fn create_tts(&self, config: &TtsConfig) -> SpeechResult<Box<dyn TtsProvider>>;
    fn create_language_id(
        &self,
        _config: &LanguageIdConfig,
    ) -> SpeechResult<Option<Box<dyn LanguageIdProvider>>> {
        Ok(None)
    }
    fn create_speaker_embedder(
        &self,
        _config: &SpeakerGateConfig,
    ) -> SpeechResult<Option<Box<dyn SpeakerEmbedder>>> {
        Ok(None)
    }
}
