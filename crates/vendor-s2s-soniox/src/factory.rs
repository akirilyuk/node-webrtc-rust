use std::sync::Arc;

use node_webrtc_rust_speech::error::{SpeechError, SpeechResult};
use node_webrtc_rust_speech::s2s::{S2sFactory, S2sProvider, S2sSessionConfig, S2sVendor};

use crate::session::SonioxSession;

/// Builds the Soniox Omnio speech-to-speech provider.
pub struct SonioxS2sFactory;

impl S2sFactory for SonioxS2sFactory {
    fn create(&self, cfg: &S2sSessionConfig) -> SpeechResult<Arc<dyn S2sProvider>> {
        if cfg.vendor != S2sVendor::Soniox {
            return Err(SpeechError::Config(
                "SonioxS2sFactory only serves vendor soniox".into(),
            ));
        }
        let model = match cfg.model.as_deref().filter(|m| !m.is_empty()) {
            Some(m) => m.to_string(),
            None => node_webrtc_rust_voice_catalog::default_s2s_model("soniox")
                .or_else(|| {
                    node_webrtc_rust_voice_catalog::s2s_models("soniox")
                        .first()
                        .copied()
                })
                .ok_or_else(|| SpeechError::Config("soniox has no s2s model".into()))?
                .to_string(),
        };
        if !node_webrtc_rust_voice_catalog::s2s_models("soniox").contains(&model.as_str()) {
            return Err(SpeechError::Config(format!(
                "unknown soniox s2s model: {model}"
            )));
        }
        crate::protocol::voice_or_default(cfg)?;
        let key = match cfg.api_key.as_deref().filter(|k| !k.is_empty()) {
            Some(k) => k.to_string(),
            None => std::env::var("SONIOX_API_KEY")
                .ok()
                .filter(|k| !k.is_empty())
                .ok_or_else(|| SpeechError::Config("missing SONIOX_API_KEY".into()))?,
        };
        Ok(Arc::new(SonioxSession::new(
            model,
            cfg.endpoint.clone(),
            key,
        )))
    }
}
