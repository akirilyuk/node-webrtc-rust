use node_webrtc_rust_speech::config::{SttConfig, TtsConfig};
use node_webrtc_rust_speech::error::SpeechResult;
use node_webrtc_rust_speech::pipeline::{SttProvider, TtsProvider, VendorFactory};

use crate::flux::DeepgramFluxStt;
use crate::matrix::{default_listen_model, is_flux_model};
use crate::stt::DeepgramStt;
use crate::tts::DeepgramTts;

pub struct DeepgramFactory;

impl VendorFactory for DeepgramFactory {
    fn create_stt(&self, config: &SttConfig) -> SpeechResult<Box<dyn SttProvider>> {
        let model = config
            .model
            .as_deref()
            .unwrap_or_else(|| default_listen_model());
        if is_flux_model(model) {
            Ok(Box::new(DeepgramFluxStt::new(config)?))
        } else {
            Ok(Box::new(DeepgramStt::new(config)?))
        }
    }

    fn create_tts(&self, config: &TtsConfig) -> SpeechResult<Box<dyn TtsProvider>> {
        Ok(Box::new(DeepgramTts::new(config)?))
    }
}
