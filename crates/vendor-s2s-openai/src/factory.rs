use std::sync::Arc;

use node_webrtc_rust_speech::error::{SpeechError, SpeechResult};
use node_webrtc_rust_speech::s2s::{S2sFactory, S2sProvider, S2sSessionConfig, S2sVendor};

use crate::live::LiveSession;
use crate::realtime::{openai_profile, RealtimeGaSession};

/// Builds the OpenAI speech-to-speech provider. `gpt-realtime*` models use the Realtime GA
/// protocol; `gpt-live-*` models use the Live protocol.
pub struct OpenAiS2sFactory;

impl S2sFactory for OpenAiS2sFactory {
    fn create(&self, cfg: &S2sSessionConfig) -> SpeechResult<Arc<dyn S2sProvider>> {
        if cfg.vendor != S2sVendor::Openai {
            return Err(SpeechError::Config(
                "OpenAiS2sFactory only serves vendor openai".into(),
            ));
        }
        let model = match cfg.model.as_deref() {
            Some(m) => m.to_string(),
            None => node_webrtc_rust_voice_catalog::default_s2s_model("openai")
                .ok_or_else(|| SpeechError::Config("openai has no default s2s model".into()))?
                .to_string(),
        };
        if !node_webrtc_rust_voice_catalog::s2s_models("openai").contains(&model.as_str()) {
            return Err(SpeechError::Config(format!(
                "unknown openai s2s model: {model}"
            )));
        }
        let live = model.starts_with("gpt-live-");
        if !live && !model.starts_with("gpt-realtime") {
            return Err(SpeechError::Config(format!(
                "unsupported openai s2s model: {model}"
            )));
        }
        if let Some(v) = cfg.voice.as_deref().filter(|v| !v.is_empty()) {
            if let Some(list) =
                node_webrtc_rust_voice_catalog::s2s_voices_for_model("openai", &model)
            {
                if !list.contains(&v) {
                    return Err(SpeechError::Config(format!(
                        "unknown openai s2s voice {v} for model {model}"
                    )));
                }
            }
        }
        let key = match cfg.api_key.as_deref().filter(|k| !k.is_empty()) {
            Some(k) => k.to_string(),
            None => std::env::var("OPENAI_API_KEY")
                .ok()
                .filter(|k| !k.is_empty())
                .ok_or_else(|| SpeechError::Config("missing OPENAI_API_KEY".into()))?,
        };
        if live {
            let delegate = match cfg.delegate_model.as_deref().filter(|m| !m.is_empty()) {
                Some(m) => m.to_string(),
                None => node_webrtc_rust_voice_catalog::default_s2s_delegate_model("openai")
                    .ok_or_else(|| {
                        SpeechError::Config("openai has no default s2s delegate model".into())
                    })?
                    .to_string(),
            };
            return Ok(Arc::new(LiveSession::new(
                &model,
                &delegate,
                cfg.endpoint.as_deref(),
                key,
            )));
        }
        let profile = openai_profile(&model, cfg.endpoint.as_deref());
        Ok(Arc::new(RealtimeGaSession::new(profile, key)))
    }
}
