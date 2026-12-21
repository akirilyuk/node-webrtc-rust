//! Vendor registry for STT/TTS provider construction.

use std::collections::HashMap;
use std::sync::Arc;

use crate::config::{
    LanguageIdConfig, SpeakerGateConfig, SttConfig, SttVendor, TtsConfig, TtsVendor,
};
use crate::error::{SpeechError, SpeechResult};
use crate::pipeline::{
    LanguageIdProvider, SpeakerEmbedder, SttProvider, TtsProvider, VendorFactory,
};
use crate::s2s::{S2sFactory, S2sVendor};

/// Registry mapping vendor ids to factory implementations.
pub struct VendorRegistry {
    stt: HashMap<SttVendor, Arc<dyn VendorFactory>>,
    tts: HashMap<TtsVendor, Arc<dyn VendorFactory>>,
    s2s: HashMap<S2sVendor, Arc<dyn S2sFactory>>,
}

impl VendorRegistry {
    pub fn new() -> Self {
        Self {
            stt: HashMap::new(),
            tts: HashMap::new(),
            s2s: HashMap::new(),
        }
    }

    pub fn register_stt(&mut self, vendor: SttVendor, factory: Arc<dyn VendorFactory>) {
        self.stt.insert(vendor, factory);
    }

    pub fn register_tts(&mut self, vendor: TtsVendor, factory: Arc<dyn VendorFactory>) {
        self.tts.insert(vendor, factory);
    }

    pub fn register_s2s(&mut self, vendor: S2sVendor, factory: Arc<dyn S2sFactory>) {
        self.s2s.insert(vendor, factory);
    }

    /// Factory registered for a speech-to-speech vendor.
    pub fn s2s(&self, vendor: S2sVendor) -> SpeechResult<Arc<dyn S2sFactory>> {
        self.s2s.get(&vendor).cloned().ok_or_else(|| {
            SpeechError::Config(format!("unsupported S2S vendor: {}", vendor.as_str()))
        })
    }

    pub fn create_stt(&self, config: &SttConfig) -> SpeechResult<Box<dyn SttProvider>> {
        let factory = self.stt.get(&config.provider).ok_or_else(|| {
            SpeechError::Config(format!("unsupported STT vendor: {:?}", config.provider))
        })?;
        factory.create_stt(config)
    }

    pub fn create_tts(&self, config: &TtsConfig) -> SpeechResult<Box<dyn TtsProvider>> {
        let factory = self.tts.get(&config.provider).ok_or_else(|| {
            SpeechError::Config(format!("unsupported TTS vendor: {:?}", config.provider))
        })?;
        factory.create_tts(config)
    }

    pub fn create_language_id(
        &self,
        config: &LanguageIdConfig,
    ) -> SpeechResult<Option<Box<dyn LanguageIdProvider>>> {
        let factory = self.stt.get(&SttVendor::LocalSherpa).ok_or_else(|| {
            SpeechError::Config(
                "spoken language ID requires local-sherpa vendor registration".into(),
            )
        })?;
        factory.create_language_id(config)
    }

    pub fn create_speaker_embedder(
        &self,
        config: &SpeakerGateConfig,
    ) -> SpeechResult<Option<Box<dyn SpeakerEmbedder>>> {
        let factory = self.stt.get(&SttVendor::LocalSherpa).ok_or_else(|| {
            SpeechError::Config("speaker gate requires local-sherpa vendor registration".into())
        })?;
        factory.create_speaker_embedder(config)
    }
}

impl Default for VendorRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod s2s_tests {
    use super::*;
    use crate::s2s::{S2sProvider, S2sSessionConfig};

    struct NoFactory;
    impl S2sFactory for NoFactory {
        fn create(&self, _cfg: &S2sSessionConfig) -> SpeechResult<Arc<dyn S2sProvider>> {
            Err(SpeechError::Config("none".into()))
        }
    }

    #[test]
    fn s2s_lookup_registered_and_missing() {
        let mut r = VendorRegistry::new();
        assert!(r.s2s(S2sVendor::Gemini).is_err());
        r.register_s2s(S2sVendor::Gemini, Arc::new(NoFactory));
        assert!(r.s2s(S2sVendor::Gemini).is_ok());
        assert!(r.s2s(S2sVendor::Meta).is_err());
    }
}
