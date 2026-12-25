use async_trait::async_trait;
use node_webrtc_rust_speech::config::TtsConfig;
use node_webrtc_rust_speech::error::{SpeechError, SpeechResult};
use node_webrtc_rust_speech::pipeline::{TtsAudioChunk, TtsProgressiveSink, TtsProvider};

use crate::client::GradiumClient;
use crate::matrix::{check_tts_transport, default_tts_model, validate_tts_model};

pub struct GradiumTts {
    client: GradiumClient,
    model: String,
    voice: String,
}

impl GradiumTts {
    /// Config errors (voice, model, transport) are raised here, before any connection.
    pub fn new(config: &TtsConfig) -> SpeechResult<Self> {
        check_tts_transport(config.transport)?;
        let voice = config
            .voice
            .clone()
            .filter(|voice| !voice.is_empty())
            .ok_or_else(|| {
                SpeechError::Config("gradium needs a voice id (GET /api/voices)".into())
            })?;
        let model = config
            .model
            .clone()
            .unwrap_or_else(|| default_tts_model().to_string());
        validate_tts_model(&model).map_err(SpeechError::Config)?;
        Ok(Self {
            client: GradiumClient::with_endpoint(
                config
                    .api_key
                    .clone()
                    .or_else(|| std::env::var("GRADIUM_API_KEY").ok()),
                config.endpoint.clone(),
            ),
            model,
            voice,
        })
    }
}

#[async_trait]
impl TtsProvider for GradiumTts {
    fn vendor_name(&self) -> &'static str {
        "gradium"
    }

    fn last_transport(&self) -> Option<String> {
        self.client.last_transport()
    }

    async fn synthesize(&self, text: &str) -> SpeechResult<Vec<TtsAudioChunk>> {
        self.synthesize_progressive(text, None).await
    }

    async fn synthesize_progressive(
        &self,
        text: &str,
        sink: Option<TtsProgressiveSink>,
    ) -> SpeechResult<Vec<TtsAudioChunk>> {
        self.client
            .synthesize(text, &self.voice, &self.model, sink.as_ref())
            .await
    }
}
