//! One-shot STT: transcribe a whole PCM clip with a vendor and return the text.
//!
//! Uses the same vendor registry and `TryFrom<JsSttConfig>` conversion as `VoiceAgent`, so a
//! project's STT settings run the same vendor code as a live session. The clip is resampled to
//! the 16 kHz mono format every STT provider takes (the voice agent's own path: any rate to
//! 48 kHz with [`MonoToStereo48k`], then [`stereo_48k_to_mono_16k`]), pushed without pacing, and
//! ended with the provider's own finalize, so a chunked recognizer decodes every sample (the
//! Sherpa finalize pads from the model's probed chunk grid).
//!
//! Only vendors whose nwr client sends a whole clip at once, or is our own recognizer, are
//! supported. Vendors that nwr reaches only through a realtime streaming socket return
//! `unsupported_vendor`: pacing a 10-minute note at real time is not acceptable, and sending
//! faster than real time is not something their published docs promise.

use std::time::{Duration, Instant};

use bytes::Bytes;
use napi::bindgen_prelude::Buffer;
use napi::{Error, Status};
use napi_derive::napi;
use node_webrtc_rust_speech::config::{SttConfig, SttVendor};
use node_webrtc_rust_speech::error::SpeechError;
use node_webrtc_rust_speech::pcm::{stereo_48k_to_mono_16k, MonoToStereo48k, STT_PCM_SAMPLE_RATE};
use node_webrtc_rust_speech::pipeline::{FinalizeMode, SttOutput, SttProvider, SttTranscript};
use node_webrtc_rust_vendor_openai::{stt_default_transport, SttDefaultTransport};

use super::registry::default_vendor_registry;
use super::synthesize::{classify_vendor_message, redact, SynthesizeCode};
use super::types::JsSttConfig;

/// Longest clip accepted, in milliseconds of audio (10 minutes).
pub const TRANSCRIBE_MAX_AUDIO_MS: u64 = 600_000;
/// Default bound on the whole call.
pub const TRANSCRIBE_DEFAULT_TIMEOUT_MS: u32 = 60_000;
/// Azure "Speech to text REST API for short audio" (learn.microsoft.com, page
/// `azure/ai-services/speech-service/rest-speech-to-text-short`, limitations list at the top):
/// "Requests that use the REST API for short audio and transmit audio directly can contain no
/// more than 60 seconds of audio."
pub const AZURE_SHORT_AUDIO_MAX_MS: u64 = 60_000;
/// Bytes per push: 100 ms of 16 kHz mono s16le.
const PUSH_BYTES: usize = 3_200;
/// Sleep between empty polls of a Deferred provider waiting for its `FinalizeDone`.
const DEFERRED_POLL_MS: u64 = 10;

/// Error `code` seen by JS callers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscribeCode {
    InvalidInput,
    VendorRateLimited,
    VendorKeyInvalid,
    VendorTimeout,
    VendorError,
    UnsupportedVendor,
}

impl AsRef<str> for TranscribeCode {
    fn as_ref(&self) -> &str {
        match self {
            Self::InvalidInput => "invalid_input",
            Self::VendorRateLimited => "vendor_rate_limited",
            Self::VendorKeyInvalid => "vendor_key_invalid",
            Self::VendorTimeout => "vendor_timeout",
            Self::VendorError => "vendor_error",
            Self::UnsupportedVendor => "unsupported_vendor",
        }
    }
}

impl From<SynthesizeCode> for TranscribeCode {
    fn from(value: SynthesizeCode) -> Self {
        match value {
            SynthesizeCode::InvalidInput => Self::InvalidInput,
            SynthesizeCode::VendorRateLimited => Self::VendorRateLimited,
            SynthesizeCode::VendorKeyInvalid => Self::VendorKeyInvalid,
            SynthesizeCode::VendorTimeout => Self::VendorTimeout,
            SynthesizeCode::VendorError => Self::VendorError,
        }
    }
}

/// Options of [`transcribe_pcm`].
#[napi(object)]
pub struct JsTranscribeOptions {
    /// Bound on the whole call in ms (default 60000).
    pub timeout_ms: Option<u32>,
    /// Overrides `config.language` for this call.
    pub language: Option<String>,
}

/// Result of [`transcribe_pcm`].
#[napi(object)]
pub struct JsTranscription {
    /// Final segments joined with single spaces; empty when nothing was recognized.
    pub text: String,
    /// The language the recognizer was configured with, when one was set.
    pub language: Option<String>,
    /// Duration of the input clip in ms.
    pub duration_ms: u32,
}

#[derive(Debug)]
pub struct TranscribeError {
    pub code: TranscribeCode,
    pub message: String,
}

/// The code leads the message (`vendor_timeout: …`); the SDK wrapper lifts it into `error.code`.
impl From<TranscribeError> for Error {
    fn from(value: TranscribeError) -> Self {
        Error::new(
            Status::GenericFailure,
            format!("{}: {}", value.code.as_ref(), value.message),
        )
    }
}

fn err(code: TranscribeCode, message: impl Into<String>) -> TranscribeError {
    TranscribeError {
        code,
        message: message.into(),
    }
}

/// Duration in ms of `samples` mono samples at `sample_rate`.
fn duration_ms(samples: usize, sample_rate: u32) -> u64 {
    samples as u64 * 1000 / u64::from(sample_rate)
}

/// Whether `config`'s vendor can take a whole clip from nwr, and within which length.
pub(crate) fn check_vendor(config: &SttConfig, audio_ms: u64) -> Result<(), TranscribeError> {
    let unsupported = |why: &str| {
        Err(err(
            TranscribeCode::UnsupportedVendor,
            format!("{} {why}", config.provider.as_str()),
        ))
    };
    match config.provider {
        SttVendor::LocalSherpa | SttVendor::ClusterSherpa | SttVendor::Mock | SttVendor::Groq => {
            Ok(())
        }
        SttVendor::Openai => {
            let model = config.model.as_deref().unwrap_or("whisper-1");
            match stt_default_transport(model) {
                Ok(SttDefaultTransport::FileJson | SttDefaultTransport::FileSse) => Ok(()),
                Ok(SttDefaultTransport::RealtimeLive) => unsupported(
                    "realtime transcription models stream at real time; use a file transcription model",
                ),
                // An unknown model fails in the vendor factory with its own message.
                Err(_) => Ok(()),
            }
        }
        SttVendor::Azure => {
            if audio_ms > AZURE_SHORT_AUDIO_MAX_MS {
                Err(err(
                    TranscribeCode::InvalidInput,
                    format!(
                        "azure short-audio transcription takes at most {} s of audio",
                        AZURE_SHORT_AUDIO_MAX_MS / 1000
                    ),
                ))
            } else {
                Ok(())
            }
        }
        SttVendor::Deepgram
        | SttVendor::Elevenlabs
        | SttVendor::Fishaudio
        | SttVendor::Mistral
        | SttVendor::Inworld
        | SttVendor::Soniox
        | SttVendor::Speechify
        | SttVendor::Google
        | SttVendor::Assemblyai
        | SttVendor::Aws => unsupported("is only reachable through a realtime streaming socket"),
    }
}

/// Mono s16le at `sample_rate` to mono 16 kHz samples, through the voice agent's resamplers.
pub(crate) fn to_mono_16k(pcm: &[u8], sample_rate: u32) -> Result<Vec<u8>, TranscribeError> {
    if sample_rate == STT_PCM_SAMPLE_RATE {
        return Ok(pcm.to_vec());
    }
    let mut up = MonoToStereo48k::new(sample_rate).map_err(|_| {
        err(
            TranscribeCode::InvalidInput,
            "sample rate must be 8000..=48000 Hz",
        )
    })?;
    let mut stereo = up.push(pcm);
    stereo.extend_from_slice(&up.finish());
    let mono = stereo_48k_to_mono_16k(&stereo);
    let mut out = Vec::with_capacity(mono.len() * 2);
    for s in mono {
        out.extend_from_slice(&s.to_le_bytes());
    }
    Ok(out)
}

fn vendor_err(error: SpeechError, api_key: Option<&str>) -> TranscribeError {
    let code = match &error {
        SpeechError::Vendor { message, .. } => classify_vendor_message(message).into(),
        // A config the provider rejects when it opens (e.g. a missing Sherpa model directory).
        SpeechError::Config(_) => TranscribeCode::InvalidInput,
        _ => TranscribeCode::VendorError,
    };
    err(code, redact(&error.to_string(), api_key))
}

fn push_final(out: &mut Vec<String>, t: SttTranscript) {
    if let SttTranscript::Final(text) = t {
        let text = text.trim();
        if !text.is_empty() {
            out.push(text.to_string());
        }
    }
}

/// Feeds the whole 16 kHz clip, finalizes once and collects every final in order.
async fn drive(
    provider: &mut dyn SttProvider,
    pcm16k: &[u8],
    ready_wait: Duration,
    api_key: Option<&str>,
) -> Result<String, TranscribeError> {
    provider.start().await.map_err(|e| vendor_err(e, api_key))?;
    if !provider
        .wait_ready(ready_wait)
        .await
        .map_err(|e| vendor_err(e, api_key))?
    {
        return Err(err(
            TranscribeCode::VendorTimeout,
            "the recognizer stream did not open in time",
        ));
    }
    let mut seen = Vec::new();
    for chunk in pcm16k.chunks(PUSH_BYTES) {
        provider
            .push_and_poll(Bytes::copy_from_slice(chunk), &mut seen)
            .await
            .map_err(|e| vendor_err(e, api_key))?;
    }
    let mut finals = Vec::new();
    for t in seen {
        push_final(&mut finals, t);
    }
    match provider.finalize_mode() {
        FinalizeMode::Inline => {
            provider
                .finalize_utterance()
                .await
                .map_err(|e| vendor_err(e, api_key))?;
            while let Some(t) = provider
                .poll_transcript()
                .await
                .map_err(|e| vendor_err(e, api_key))?
            {
                push_final(&mut finals, t);
            }
        }
        FinalizeMode::Deferred => {
            provider
                .request_finalize()
                .await
                .map_err(|e| vendor_err(e, api_key))?;
            loop {
                match provider
                    .poll_output()
                    .await
                    .map_err(|e| vendor_err(e, api_key))?
                {
                    Some(SttOutput::FinalizeDone) => break,
                    Some(SttOutput::Transcript(t)) => push_final(&mut finals, t),
                    None => tokio::time::sleep(Duration::from_millis(DEFERRED_POLL_MS)).await,
                }
            }
        }
    }
    let _ = provider.stop().await;
    Ok(finals.join(" "))
}

/// Validates the clip, resamples it and runs one transcription on `provider` within `timeout`.
pub(crate) async fn run_transcription(
    provider: &mut dyn SttProvider,
    pcm: &[u8],
    sample_rate: u32,
    timeout: Duration,
    api_key: Option<&str>,
) -> Result<String, TranscribeError> {
    let started = Instant::now();
    let pcm16k = to_mono_16k(pcm, sample_rate)?;
    let remaining = timeout.saturating_sub(started.elapsed());
    match tokio::time::timeout(remaining, drive(provider, &pcm16k, remaining, api_key)).await {
        Err(_) => Err(err(
            TranscribeCode::VendorTimeout,
            format!(
                "transcription did not finish within {} ms",
                timeout.as_millis()
            ),
        )),
        Ok(result) => result,
    }
}

/// Checks a clip before any vendor work: non-empty, whole samples, a supported rate, at most
/// [`TRANSCRIBE_MAX_AUDIO_MS`]. Returns its duration in ms.
pub(crate) fn validate_clip(pcm: &[u8], sample_rate: u32) -> Result<u64, TranscribeError> {
    if !(8_000..=48_000).contains(&sample_rate) {
        return Err(err(
            TranscribeCode::InvalidInput,
            format!("sample rate {sample_rate} Hz is not within 8000..=48000"),
        ));
    }
    if pcm.len() < 2 {
        return Err(err(TranscribeCode::InvalidInput, "audio is empty"));
    }
    if pcm.len() % 2 == 1 {
        return Err(err(
            TranscribeCode::InvalidInput,
            "audio must be whole 16-bit samples (even byte length)",
        ));
    }
    let ms = duration_ms(pcm.len() / 2, sample_rate);
    if ms > TRANSCRIBE_MAX_AUDIO_MS {
        return Err(err(
            TranscribeCode::InvalidInput,
            format!(
                "audio is longer than {} minutes",
                TRANSCRIBE_MAX_AUDIO_MS / 60_000
            ),
        ));
    }
    Ok(ms)
}

/// Builds the provider for `config` and transcribes `pcm` (mono s16le at `sample_rate`).
pub(crate) async fn transcribe(
    mut config: SttConfig,
    pcm: &[u8],
    sample_rate: u32,
    language: Option<String>,
    timeout: Duration,
) -> Result<(String, Option<String>, u64), TranscribeError> {
    let api_key = config.api_key.clone();
    let ms = validate_clip(pcm, sample_rate)?;
    if let Some(lang) = language.filter(|l| !l.trim().is_empty()) {
        config.language = Some(lang);
    }
    check_vendor(&config, ms)?;
    let mut provider = default_vendor_registry().create_stt(&config).map_err(|e| {
        err(
            TranscribeCode::InvalidInput,
            redact(&e.to_string(), api_key.as_deref()),
        )
    })?;
    let text = run_transcription(
        provider.as_mut(),
        pcm,
        sample_rate,
        timeout,
        api_key.as_deref(),
    )
    .await?;
    Ok((text, config.language.clone(), ms))
}

/// Transcribes a whole mono s16le clip once and returns the text.
///
/// Rejects with an error whose message starts with `<code>: `, code one of `invalid_input`,
/// `vendor_rate_limited`, `vendor_key_invalid`, `vendor_timeout`, `vendor_error`,
/// `unsupported_vendor`. Supported vendors: `local-sherpa`, `openai` (file transcription models),
/// `groq`, `azure` (clips up to 60 s), `mock`. Vendors reached only through a realtime streaming
/// socket (`deepgram`, `elevenlabs`, `fishaudio`, `mistral`, `inworld`, `soniox`, `speechify`, `google`, `assemblyai`, `aws`, and
/// OpenAI realtime models) are `unsupported_vendor`. The clip is at most 10 minutes;
/// `options.timeoutMs` bounds the whole call (default 60000). Messages never contain the api key.
#[napi]
pub async fn transcribe_pcm(
    config: JsSttConfig,
    pcm: Buffer,
    sample_rate: u32,
    options: Option<JsTranscribeOptions>,
) -> napi::Result<JsTranscription> {
    let pcm: Vec<u8> = pcm.to_vec();
    let api_key = config.api_key.clone();
    let stt_config = SttConfig::try_from(config).map_err(|e| TranscribeError {
        code: TranscribeCode::InvalidInput,
        message: redact(&e.reason, api_key.as_deref()),
    })?;
    let (timeout_ms, language) = match options {
        Some(o) => (o.timeout_ms, o.language),
        None => (None, None),
    };
    let timeout = Duration::from_millis(u64::from(
        timeout_ms.unwrap_or(TRANSCRIBE_DEFAULT_TIMEOUT_MS),
    ));
    let (text, language, ms) = transcribe(stt_config, &pcm, sample_rate, language, timeout).await?;
    Ok(JsTranscription {
        text,
        language,
        duration_ms: u32::try_from(ms).unwrap_or(u32::MAX),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use node_webrtc_rust_speech::error::SpeechResult;

    fn config(provider: SttVendor) -> SttConfig {
        SttConfig {
            provider,
            model: None,
            model_path: None,
            language: None,
            api_key: None,
            endpoint: None,
            transport: None,
        }
    }

    /// Records pushed bytes; emits one final per push and one more on finalize.
    #[derive(Default)]
    struct Echo {
        pushed: usize,
        queued: Vec<SttTranscript>,
        deferred: bool,
        done_pending: bool,
    }
    #[async_trait]
    impl SttProvider for Echo {
        fn vendor_name(&self) -> &'static str {
            "echo"
        }
        async fn start(&mut self) -> SpeechResult<()> {
            Ok(())
        }
        async fn stop(&mut self) -> SpeechResult<()> {
            Ok(())
        }
        async fn push_audio(&mut self, pcm: Bytes) -> SpeechResult<()> {
            self.pushed += pcm.len();
            if self.pushed == pcm.len() {
                self.queued.push(SttTranscript::Final("first".into()));
                self.queued.push(SttTranscript::Partial("ignored".into()));
            }
            Ok(())
        }
        async fn poll_transcript(&mut self) -> SpeechResult<Option<SttTranscript>> {
            Ok((!self.queued.is_empty()).then(|| self.queued.remove(0)))
        }
        async fn finalize_utterance(&mut self) -> SpeechResult<()> {
            self.queued
                .push(SttTranscript::Final(format!(" last {} ", self.pushed)));
            Ok(())
        }
        fn finalize_mode(&self) -> FinalizeMode {
            if self.deferred {
                FinalizeMode::Deferred
            } else {
                FinalizeMode::Inline
            }
        }
        async fn request_finalize(&mut self) -> SpeechResult<()> {
            self.queued.push(SttTranscript::Final("deferred".into()));
            self.done_pending = true;
            Ok(())
        }
        async fn poll_output(&mut self) -> SpeechResult<Option<SttOutput>> {
            if let Some(t) = self.poll_transcript().await? {
                return Ok(Some(SttOutput::Transcript(t)));
            }
            if std::mem::take(&mut self.done_pending) {
                return Ok(Some(SttOutput::FinalizeDone));
            }
            Ok(None)
        }
    }

    struct Hang;
    #[async_trait]
    impl SttProvider for Hang {
        fn vendor_name(&self) -> &'static str {
            "hang"
        }
        async fn start(&mut self) -> SpeechResult<()> {
            Ok(())
        }
        async fn stop(&mut self) -> SpeechResult<()> {
            Ok(())
        }
        async fn push_audio(&mut self, _pcm: Bytes) -> SpeechResult<()> {
            Ok(())
        }
        async fn poll_transcript(&mut self) -> SpeechResult<Option<SttTranscript>> {
            Ok(None)
        }
        async fn finalize_utterance(&mut self) -> SpeechResult<()> {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok(())
        }
    }

    struct Failing(String);
    #[async_trait]
    impl SttProvider for Failing {
        fn vendor_name(&self) -> &'static str {
            "failing"
        }
        async fn start(&mut self) -> SpeechResult<()> {
            Ok(())
        }
        async fn stop(&mut self) -> SpeechResult<()> {
            Ok(())
        }
        async fn push_audio(&mut self, _pcm: Bytes) -> SpeechResult<()> {
            Err(SpeechError::Vendor {
                vendor: "failing".into(),
                message: self.0.clone(),
            })
        }
        async fn poll_transcript(&mut self) -> SpeechResult<Option<SttTranscript>> {
            Ok(None)
        }
    }

    #[tokio::test]
    async fn inline_provider_gets_every_byte_and_finals_are_joined() {
        let mut p = Echo::default();
        // 1 s at 16 kHz: no resampling, all 32000 bytes reach the provider.
        let pcm = vec![0u8; 32_000];
        let text = run_transcription(&mut p, &pcm, 16_000, Duration::from_secs(5), None)
            .await
            .unwrap();
        assert_eq!(text, "first last 32000");
    }

    #[tokio::test]
    async fn deferred_provider_waits_for_finalize_done() {
        let mut p = Echo {
            deferred: true,
            ..Default::default()
        };
        let text = run_transcription(&mut p, &[0u8; 6_400], 16_000, Duration::from_secs(5), None)
            .await
            .unwrap();
        assert_eq!(text, "first deferred");
    }

    #[tokio::test]
    async fn other_rates_are_resampled_to_16k() {
        for (rate, ms) in [
            (8_000u32, 1_000usize),
            (24_000, 1_000),
            (44_100, 1_000),
            (48_000, 1_000),
        ] {
            let mut p = Echo::default();
            let pcm = vec![0u8; rate as usize * ms / 1000 * 2];
            run_transcription(&mut p, &pcm, rate, Duration::from_secs(5), None)
                .await
                .unwrap();
            // 1 s at 16 kHz mono s16le is 32000 bytes, within a few samples.
            assert!(
                (p.pushed as i64 - 32_000).abs() <= 8,
                "{rate} Hz pushed {} bytes",
                p.pushed
            );
        }
    }

    #[tokio::test]
    async fn hung_finalize_is_vendor_timeout() {
        let e = run_transcription(
            &mut Hang,
            &[0u8; 3_200],
            16_000,
            Duration::from_millis(50),
            None,
        )
        .await
        .err()
        .unwrap();
        assert_eq!(e.code, TranscribeCode::VendorTimeout);
    }

    #[tokio::test]
    async fn vendor_status_maps_to_codes_and_key_is_redacted() {
        let key = "sk-test-SECRET-123";
        let cases = [
            (
                format!("speech HTTP 429 Too Many Requests {key}"),
                TranscribeCode::VendorRateLimited,
            ),
            (
                format!("speech HTTP 401 Unauthorized: Bearer {key}"),
                TranscribeCode::VendorKeyInvalid,
            ),
            (
                "speech HTTP 500 oops".to_string(),
                TranscribeCode::VendorError,
            ),
        ];
        for (message, want) in cases {
            let e = run_transcription(
                &mut Failing(message.clone()),
                &[0u8; 3_200],
                16_000,
                Duration::from_secs(5),
                Some(key),
            )
            .await
            .err()
            .unwrap();
            assert_eq!(e.code, want, "{message}");
            assert!(!e.message.contains(key), "{}", e.message);
        }
    }

    #[test]
    fn empty_odd_bad_rate_and_over_limit_input_are_invalid() {
        for (pcm_len, rate) in [
            (0usize, 16_000u32),
            (1, 16_000),
            (3, 16_000),
            (320, 4_000),
            (320, 96_000),
        ] {
            let e = validate_clip(&vec![0u8; pcm_len], rate).err().unwrap();
            assert_eq!(
                e.code,
                TranscribeCode::InvalidInput,
                "{pcm_len} bytes at {rate}"
            );
        }
        // Exactly 10 minutes at 8 kHz is accepted; one more sample is not.
        let ten_min = 8_000 * 600 * 2;
        assert_eq!(validate_clip(&vec![0u8; ten_min], 8_000).unwrap(), 600_000);
        let e = validate_clip(&vec![0u8; ten_min + 16], 8_000)
            .err()
            .unwrap();
        assert_eq!(e.code, TranscribeCode::InvalidInput);
    }

    #[tokio::test]
    async fn bad_config_is_invalid_input() {
        // local-sherpa without a model directory fails in the vendor factory.
        let mut cfg = config(SttVendor::LocalSherpa);
        cfg.model_path = Some("/nonexistent/sherpa-model-dir".into());
        let e = transcribe(cfg, &[0u8; 3_200], 16_000, None, Duration::from_secs(5))
            .await
            .err()
            .unwrap();
        assert_eq!(e.code, TranscribeCode::InvalidInput, "{}", e.message);
    }

    #[test]
    fn streaming_only_vendors_are_unsupported() {
        for v in [
            SttVendor::Deepgram,
            SttVendor::Elevenlabs,
            SttVendor::Fishaudio,
            SttVendor::Mistral,
            SttVendor::Inworld,
            SttVendor::Soniox,
            SttVendor::Speechify,
            SttVendor::Google,
            SttVendor::Assemblyai,
            SttVendor::Aws,
        ] {
            let e = check_vendor(&config(v), 1_000).err().unwrap();
            assert_eq!(e.code, TranscribeCode::UnsupportedVendor, "{v:?}");
        }
        let mut realtime = config(SttVendor::Openai);
        realtime.model = Some("gpt-live-transcribe".into());
        if matches!(
            stt_default_transport("gpt-live-transcribe"),
            Ok(SttDefaultTransport::RealtimeLive)
        ) {
            assert_eq!(
                check_vendor(&realtime, 1_000).err().unwrap().code,
                TranscribeCode::UnsupportedVendor
            );
        }
        for v in [
            SttVendor::LocalSherpa,
            SttVendor::Openai,
            SttVendor::Groq,
            SttVendor::Mock,
        ] {
            assert!(check_vendor(&config(v), 600_000).is_ok(), "{v:?}");
        }
        assert!(check_vendor(&config(SttVendor::Azure), 60_000).is_ok());
        assert_eq!(
            check_vendor(&config(SttVendor::Azure), 60_001)
                .err()
                .unwrap()
                .code,
            TranscribeCode::InvalidInput
        );
    }

    #[tokio::test]
    async fn mock_vendor_transcribes() {
        let (text, _, ms) = transcribe(
            config(SttVendor::Mock),
            &vec![0u8; 32_000],
            16_000,
            None,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert_eq!(ms, 1_000);
        let _ = text;
    }

    // --- Sherpa with a real model (skips without SHERPA_STT_MODEL_PATH) ---

    /// 2.68 s, 16 kHz mono s16le: "four five six" then ~1.3 s of near silence. Its last word was
    /// lost when finalize did not decode the tail (`rt.stt-finalize-tail-undecoded`).
    const FOUR_FIVE_SIX: &[u8] = include_bytes!(
        "../../../../crates/vendor-sherpa-onnx/tests/fixtures/four-five-six-last-word-16k-mono.pcm"
    );

    fn words(text: &str) -> Vec<String> {
        text.to_lowercase()
            .split(|c: char| !(c.is_alphanumeric() || c == '\''))
            .filter(|w| !w.is_empty())
            .map(str::to_string)
            .collect()
    }

    fn upsample_16k_to_48k_mono(pcm: &[u8]) -> Vec<u8> {
        let mut up = MonoToStereo48k::new(16_000).unwrap();
        let mut stereo = up.push(pcm);
        stereo.extend_from_slice(&up.finish());
        stereo
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|f| [f[0], f[1]])
            .collect()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sherpa_keeps_every_word_at_every_cut_after_speech_end() {
        // Locally the test skips without a model; in CI a skip would pass without proof.
        let in_ci = std::env::var("CI").is_ok_and(|v| v == "true");
        let model_path = std::env::var("SHERPA_STT_MODEL_PATH").ok();
        let missing = match &model_path {
            None => Some("SHERPA_STT_MODEL_PATH is not set".to_string()),
            Some(p) if !std::path::Path::new(p).is_dir() => {
                Some(format!("SHERPA_STT_MODEL_PATH is not a directory: {p}"))
            }
            Some(_) => None,
        };
        if let Some(why) = missing {
            assert!(!in_ci, "CI=true needs the Sherpa STT model: {why}");
            eprintln!("skip: {why}");
            return;
        }
        let model_path = model_path.unwrap();
        assert_eq!(FOUR_FIVE_SIX.len(), 85_760, "unexpected fixture size");
        let mut cfg = config(SttVendor::LocalSherpa);
        cfg.model_path = Some(model_path);
        cfg.language = Some("en".into());

        // Cuts after the speech end (16 kHz samples): the clip ends 0..1 s earlier than the last word,
        // landing on different points of the recognizer's chunk grid; plus lead trims that shift
        // the whole utterance on the grid.
        let total = FOUR_FIVE_SIX.len() / 2;
        let mut lost = Vec::new();
        for lead_ms in [0usize, 70, 150, 230] {
            for tail_cut_ms in [0usize, 130, 290, 470, 650, 830, 1_010] {
                let start = lead_ms * 16;
                let end = total - tail_cut_ms * 16;
                let clip = &FOUR_FIVE_SIX[start * 2..end * 2];
                for rate in [16_000u32, 48_000] {
                    let input = if rate == 16_000 {
                        clip.to_vec()
                    } else {
                        upsample_16k_to_48k_mono(clip)
                    };
                    let (text, _, _) =
                        transcribe(cfg.clone(), &input, rate, None, Duration::from_secs(30))
                            .await
                            .expect("transcribe");
                    eprintln!("lead {lead_ms} ms, tail cut {tail_cut_ms} ms, {rate} Hz: {text:?}");
                    if words(&text) != ["four", "five", "six"] {
                        lost.push((lead_ms, tail_cut_ms, rate, text));
                    }
                }
            }
        }
        assert!(lost.is_empty(), "words lost: {lost:?}");
    }
}
