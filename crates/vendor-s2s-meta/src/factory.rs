use std::sync::Arc;

use node_webrtc_rust_speech::error::{SpeechError, SpeechResult};
use node_webrtc_rust_speech::s2s::{S2sFactory, S2sProvider, S2sSessionConfig, S2sVendor};

use crate::session::MetaSession;

/// Builds the Meta Muse Realtime Voice speech-to-speech provider.
pub struct MetaS2sFactory;

impl S2sFactory for MetaS2sFactory {
    fn create(&self, cfg: &S2sSessionConfig) -> SpeechResult<Arc<dyn S2sProvider>> {
        if cfg.vendor != S2sVendor::Meta {
            return Err(SpeechError::Config(
                "MetaS2sFactory only serves vendor meta".into(),
            ));
        }
        let model = match cfg.model.as_deref().filter(|m| !m.is_empty()) {
            Some(m) => m.to_string(),
            None => node_webrtc_rust_voice_catalog::default_s2s_model("meta")
                .ok_or_else(|| SpeechError::Config("meta has no default s2s model".into()))?
                .to_string(),
        };
        if !node_webrtc_rust_voice_catalog::s2s_models("meta").contains(&model.as_str()) {
            return Err(SpeechError::Config(format!(
                "unknown meta s2s model: {model}"
            )));
        }
        let key = match cfg.api_key.as_deref().filter(|k| !k.is_empty()) {
            Some(k) => k.to_string(),
            None => std::env::var("META_MODEL_API_KEY")
                .ok()
                .filter(|k| !k.is_empty())
                .ok_or_else(|| SpeechError::Config("missing META_MODEL_API_KEY".into()))?,
        };
        Ok(Arc::new(MetaSession::new(model, cfg.endpoint.clone(), key)))
    }
}
