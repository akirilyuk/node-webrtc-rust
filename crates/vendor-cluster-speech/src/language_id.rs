//! Spoken-language identification on the in-cluster detection pod (`IdentifyLanguage`).

use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::Bytes;
use node_webrtc_rust_speech::config::{
    LanguageIdConfig, VoiceSessionContext, DEFAULT_LID_REMOTE_TIMEOUT_MS,
};
use node_webrtc_rust_speech::error::{SpeechError, SpeechResult};
use node_webrtc_rust_speech::pipeline::{LanguageIdProvider, LanguageIdResult};
use node_webrtc_rust_speech_proto::v1::speech_client::SpeechClient;
use node_webrtc_rust_speech_proto::v1::{
    IdentifyLanguageRequest, IdentifyLanguageResponse, ModelRef,
};
use tonic::Request;

use crate::channel::{
    evict_lid_channel, lid_channel, resolve_speech_token, MAX_GRPC_MESSAGE_BYTES,
};
use crate::stt::{auth_metadata, session_context_proto};

const VENDOR: &str = "cluster-sherpa";

/// Language identification through a remote detection pod. One unary call per clip; no retry (the
/// next sentence brings a new clip) and no local fallback.
pub struct ClusterLanguageId {
    endpoint: String,
    token: Option<String>,
    model_path: String,
    allowlist: Vec<String>,
    allowlist_max_gap: Option<f32>,
    timeout: Duration,
    session_ctx: Mutex<Option<VoiceSessionContext>>,
}

impl ClusterLanguageId {
    pub fn new(config: &LanguageIdConfig) -> SpeechResult<Self> {
        let endpoint = config
            .endpoint
            .as_deref()
            .map(str::trim)
            .filter(|e| !e.is_empty())
            .ok_or_else(|| {
                SpeechError::Config("no language ID endpoint for cluster-sherpa".into())
            })?
            .to_string();
        let model_path = config
            .model_path
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .ok_or_else(|| {
                SpeechError::Config(
                    "languageId.modelPath is required with languageId.endpoint".into(),
                )
            })?
            .to_string();
        let timeout_ms = config
            .timeout_ms
            .filter(|ms| *ms > 0)
            .unwrap_or(DEFAULT_LID_REMOTE_TIMEOUT_MS);
        Ok(Self {
            endpoint,
            token: resolve_speech_token(&config.api_key),
            model_path,
            allowlist: config
                .allowlist
                .iter()
                .flatten()
                .map(|c| c.trim().to_ascii_lowercase())
                .filter(|c| !c.is_empty())
                .collect(),
            allowlist_max_gap: config.allowlist_max_gap,
            timeout: Duration::from_millis(u64::from(timeout_ms)),
            session_ctx: Mutex::new(None),
        })
    }

    fn request(&self, pcm: Bytes, sample_rate: u32) -> IdentifyLanguageRequest {
        let ctx = self
            .session_ctx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(session_context_proto);
        IdentifyLanguageRequest {
            model: Some(ModelRef {
                model_path: self.model_path.clone(),
                catalog_id: String::new(),
            }),
            pcm_s16le: pcm,
            sample_rate,
            allowlist: self.allowlist.clone(),
            allowlist_max_gap: self.allowlist_max_gap,
            ctx,
        }
    }

    fn status_error(&self, status: &tonic::Status, deadline: Instant) -> SpeechError {
        // The call deadline is also sent to tonic, which may cancel before the outer timeout
        // fires. "Timed out" is only said once the deadline has passed; any other cancel keeps
        // its status code. Both drop the cached channel.
        let cancelled = matches!(
            status.code(),
            tonic::Code::Cancelled | tonic::Code::DeadlineExceeded
        );
        if cancelled {
            evict_lid_channel(&self.endpoint);
        }
        let timed_out = status.code() == tonic::Code::DeadlineExceeded
            || (cancelled && Instant::now() >= deadline);
        let message = if timed_out {
            format!(
                "identify language timed out after {} ms",
                self.timeout.as_millis()
            )
        } else {
            format!("identify language: {} {}", status.code(), status.message())
        };
        SpeechError::Vendor {
            vendor: VENDOR.into(),
            message,
        }
    }

    async fn call(
        &self,
        request: IdentifyLanguageRequest,
        deadline: Instant,
    ) -> SpeechResult<IdentifyLanguageResponse> {
        let auth = auth_metadata(&self.token)?;
        let channel = lid_channel(&self.endpoint).await?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        let mut client =
            SpeechClient::new(channel).max_decoding_message_size(MAX_GRPC_MESSAGE_BYTES);
        let mut request = Request::new(request);
        request.metadata_mut().insert("authorization", auth);
        // The pod drops a call the client has already given up on.
        request.set_timeout(remaining);
        client
            .identify_language(request)
            .await
            .map(tonic::Response::into_inner)
            .map_err(|status| self.status_error(&status, deadline))
    }
}

fn to_result(response: IdentifyLanguageResponse) -> Option<LanguageIdResult> {
    let language = response.language.map(|l| l.trim().to_ascii_lowercase())?;
    if language.is_empty() {
        return None;
    }
    let raw_language =
        Some(response.raw_language.trim().to_ascii_lowercase()).filter(|r| !r.is_empty());
    let allowed_logits = (!response.allowed_logits.is_empty()).then(|| {
        response
            .allowed_logits
            .into_iter()
            .map(|l| (l.code, l.logit))
            .collect()
    });
    Some(LanguageIdResult {
        language,
        raw_language,
        gap: response.gap,
        allowed_logits,
    })
}

#[async_trait]
impl LanguageIdProvider for ClusterLanguageId {
    fn bind_session_context(&self, ctx: &VoiceSessionContext) {
        *self.session_ctx.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctx.clone());
    }

    async fn identify(
        &self,
        pcm: Bytes,
        sample_rate: u32,
    ) -> SpeechResult<Option<LanguageIdResult>> {
        if pcm.is_empty() {
            return Ok(None);
        }
        let deadline = Instant::now() + self.timeout;
        let request = self.request(pcm, sample_rate);
        match tokio::time::timeout(self.timeout, self.call(request, deadline)).await {
            Ok(result) => result.map(to_result),
            Err(_) => {
                // A hung pod may leave a dead connection behind: dial a fresh one next time.
                evict_lid_channel(&self.endpoint);
                Err(SpeechError::Vendor {
                    vendor: VENDOR.into(),
                    message: format!(
                        "identify language timed out after {} ms",
                        self.timeout.as_millis()
                    ),
                })
            }
        }
    }
}
