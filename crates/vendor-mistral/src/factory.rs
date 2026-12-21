use node_webrtc_rust_speech::config::{SttConfig, TtsConfig};
use node_webrtc_rust_speech::error::SpeechResult;
use node_webrtc_rust_speech::pipeline::{SttProvider, TtsProvider, VendorFactory};

use crate::batch_stt::MistralBatchStt;
use crate::stt::MistralStt;
use crate::stt_matrix::{resolve_stt_path, SttPath, DEFAULT_STT_MODEL};
use crate::tts::MistralTts;

pub struct MistralFactory;

impl VendorFactory for MistralFactory {
    fn create_stt(&self, config: &SttConfig) -> SpeechResult<Box<dyn SttProvider>> {
        let model = config.model.as_deref().unwrap_or(*DEFAULT_STT_MODEL);
        match resolve_stt_path(model, config.transport)? {
            SttPath::Realtime => Ok(Box::new(MistralStt::new(config)?)),
            SttPath::Batch => Ok(Box::new(MistralBatchStt::new(config)?)),
        }
    }

    fn create_tts(&self, config: &TtsConfig) -> SpeechResult<Box<dyn TtsProvider>> {
        Ok(Box::new(MistralTts::new(config)?))
    }
}
