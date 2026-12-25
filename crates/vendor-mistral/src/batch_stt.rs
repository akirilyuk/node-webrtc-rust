//! Mistral Voxtral batch transcription: one `POST /v1/audio/transcriptions` multipart upload
//! per utterance, answered with JSON whose `text` is the transcript.
//!
//! Docs: <https://docs.mistral.ai/studio/audio/speech-to-text/transcribe-files>. Only the
//! documented fields `model`, `file` and `language` are sent. The docs do not list accepted
//! audio formats; the upload is a 16 kHz mono 16-bit WAV and the live test is the proof.
//!
//! Finalize is [`FinalizeMode::Inline`]: [`SttProvider::finalize_utterance`] runs the one
//! request (bounded by the crate's connect and total HTTP timeouts) and queues the final.

use std::collections::VecDeque;

use async_trait::async_trait;
use bytes::Bytes;
use node_webrtc_rust_speech::config::SttConfig;
use node_webrtc_rust_speech::error::{SpeechError, SpeechResult};
use node_webrtc_rust_speech::pcm::{mono16_le_to_wav, STT_MIN_BATCH_BYTES};
use node_webrtc_rust_speech::pipeline::{FinalizeMode, SttProvider, SttTranscript};
use serde_json::Value;

use crate::error::vendor_error;
use crate::matrix::{CONNECT_TIMEOUT, HTTP_TOTAL_TIMEOUT, POOL_IDLE_TIMEOUT, TCP_KEEPALIVE};
use crate::stt_matrix::{resolve_stt_path, session_language, transcriptions_url, SttPath};

/// Longest slice of an error body that goes into an error message.
const ERROR_BODY_CHARS: usize = 300;

pub struct MistralBatchStt {
    api_key: Option<String>,
    url: String,
    model: String,
    language: Option<String>,
    http: reqwest::Client,
    running: bool,
    buffered: Vec<u8>,
    queued: VecDeque<SttTranscript>,
    last_transport: Option<String>,
}

impl MistralBatchStt {
    pub fn new(config: &SttConfig) -> SpeechResult<Self> {
        let model = config.model.clone().ok_or_else(|| {
            SpeechError::Config("mistral batch stt needs an explicit model".into())
        })?;
        if resolve_stt_path(&model, config.transport)? != SttPath::Batch {
            return Err(SpeechError::Config(format!(
                "`{model}` is a realtime model; MistralStt serves it"
            )));
        }
        let base = crate::matrix::resolve_base_url_from_env(config.endpoint.as_deref());
        Ok(Self {
            api_key: config.api_key.clone(),
            url: transcriptions_url(Some(&base)),
            model,
            language: session_language(config.language.as_deref()),
            http: reqwest::Client::builder()
                .connect_timeout(CONNECT_TIMEOUT)
                .timeout(HTTP_TOTAL_TIMEOUT)
                .pool_idle_timeout(POOL_IDLE_TIMEOUT)
                .tcp_keepalive(TCP_KEEPALIVE)
                .build()
                .map_err(|err| vendor_error(format!("mistral http client build failed: {err}")))?,
            running: false,
            buffered: Vec::new(),
            queued: VecDeque::new(),
            last_transport: None,
        })
    }

    fn api_key(&self) -> SpeechResult<String> {
        self.api_key
            .clone()
            .filter(|key| !key.is_empty())
            .or_else(|| std::env::var("MISTRAL_API_KEY").ok())
            .filter(|key| !key.is_empty())
            .ok_or_else(|| SpeechError::Config("missing MISTRAL_API_KEY".into()))
    }

    async fn transcribe(&mut self, pcm: &[u8]) -> SpeechResult<Option<String>> {
        let api_key = self.api_key()?;
        let part = reqwest::multipart::Part::bytes(mono16_le_to_wav(pcm))
            .file_name("audio.wav")
            .mime_str("audio/wav")
            .map_err(|err| vendor_error(err.to_string()))?;
        let mut form = reqwest::multipart::Form::new()
            .text("model", self.model.clone())
            .part("file", part);
        if let Some(language) = &self.language {
            form = form.text("language", language.clone());
        }
        let response = self
            .http
            .post(&self.url)
            .bearer_auth(api_key)
            .multipart(form)
            .send()
            .await
            .map_err(|err| {
                vendor_error(format!(
                    "transcription request failed: {}",
                    err.without_url()
                ))
            })?;
        self.last_transport = Some(
            match response.version() {
                reqwest::Version::HTTP_2 => "h2",
                _ => "http/1.1",
            }
            .to_string(),
        );
        let status = response.status();
        let body = response.text().await.map_err(|err| {
            vendor_error(format!(
                "transcription body unreadable: {}",
                err.without_url()
            ))
        })?;
        if !status.is_success() {
            return Err(vendor_error(format!(
                "transcription failed with status {}: {}",
                status.as_u16(),
                body.chars().take(ERROR_BODY_CHARS).collect::<String>()
            )));
        }
        let text = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|v| v.get("text").and_then(Value::as_str).map(str::to_string))
            .ok_or_else(|| {
                vendor_error(format!(
                    "transcription response has no `text` field ({} bytes)",
                    body.len()
                ))
            })?;
        let text = text.trim();
        Ok((!text.is_empty()).then(|| text.to_string()))
    }
}

#[async_trait]
impl SttProvider for MistralBatchStt {
    fn vendor_name(&self) -> &'static str {
        "mistral"
    }

    fn emits_partials(&self) -> bool {
        false
    }

    fn finalize_mode(&self) -> FinalizeMode {
        FinalizeMode::Inline
    }

    fn last_transport(&self) -> Option<String> {
        self.last_transport.clone()
    }

    async fn start(&mut self) -> SpeechResult<()> {
        self.running = true;
        self.buffered.clear();
        self.queued.clear();
        Ok(())
    }

    async fn stop(&mut self) -> SpeechResult<()> {
        self.running = false;
        self.buffered.clear();
        self.queued.clear();
        Ok(())
    }

    async fn push_audio(&mut self, pcm: Bytes) -> SpeechResult<()> {
        if self.running {
            self.buffered.extend_from_slice(&pcm);
        }
        Ok(())
    }

    async fn poll_transcript(&mut self) -> SpeechResult<Option<SttTranscript>> {
        Ok(self.queued.pop_front())
    }

    async fn finalize_utterance(&mut self) -> SpeechResult<()> {
        if !self.running {
            return Ok(());
        }
        let pcm = std::mem::take(&mut self.buffered);
        if pcm.len() < STT_MIN_BATCH_BYTES {
            return Ok(());
        }
        if let Some(text) = self.transcribe(&pcm).await? {
            self.queued.push_back(SttTranscript::Final(text));
        }
        Ok(())
    }

    fn discard_queued_transcripts(&mut self) -> usize {
        let dropped = self.queued.len();
        self.queued.clear();
        dropped
    }

    async fn abandon_utterance(&mut self) -> SpeechResult<bool> {
        self.buffered.clear();
        self.queued.clear();
        Ok(true)
    }
}
