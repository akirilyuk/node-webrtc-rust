use std::sync::Arc;

use node_webrtc_rust_speech::error::{SpeechError, SpeechResult};
use node_webrtc_rust_speech::s2s::{S2sFactory, S2sProvider, S2sSessionConfig, S2sVendor};

use crate::bidi::Bidi;
use crate::interactions::Interactions;
use crate::session::{GeminiSession, Protocol};

/// Builds the Gemini speech-to-speech provider: `gemini-live-1` over BidiGenerateContent,
/// `gemini-live-duplex-1` over Live Interactions.
pub struct GeminiS2sFactory;

impl S2sFactory for GeminiS2sFactory {
    fn create(&self, cfg: &S2sSessionConfig) -> SpeechResult<Arc<dyn S2sProvider>> {
        if cfg.vendor != S2sVendor::Gemini {
            return Err(SpeechError::Config(
                "GeminiS2sFactory only serves vendor gemini".into(),
            ));
        }
        let model = match cfg.model.as_deref().filter(|m| !m.is_empty()) {
            Some(m) => m.to_string(),
            None => node_webrtc_rust_voice_catalog::default_s2s_model("gemini")
                .ok_or_else(|| SpeechError::Config("gemini has no default s2s model".into()))?
                .to_string(),
        };
        if !node_webrtc_rust_voice_catalog::s2s_models("gemini").contains(&model.as_str()) {
            return Err(SpeechError::Config(format!(
                "unknown gemini s2s model: {model}"
            )));
        }
        let key = match cfg.api_key.as_deref().filter(|k| !k.is_empty()) {
            Some(k) => k.to_string(),
            None => std::env::var("GEMINI_API_KEY")
                .ok()
                .filter(|k| !k.is_empty())
                .ok_or_else(|| SpeechError::Config("missing GEMINI_API_KEY".into()))?,
        };
        let endpoint = cfg.endpoint.as_deref();
        let proto: Box<dyn Protocol> = if model == "gemini-live-duplex-1" {
            Box::new(Interactions::new(&model, endpoint, key.clone()))
        } else {
            Box::new(Bidi::new(&model, endpoint, key.clone()))
        };
        Ok(Arc::new(GeminiSession::new(proto, key)))
    }
}
