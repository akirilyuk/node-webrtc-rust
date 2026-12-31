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
        let remote = config
            .endpoint
            .as_deref()
            .is_some_and(|e| !e.trim().is_empty());
        if remote {
            let factory = self.stt.get(&SttVendor::ClusterSherpa).ok_or_else(|| {
                SpeechError::Config(
                    "remote spoken language ID requires cluster-sherpa vendor registration".into(),
                )
            })?;
            return factory.create_language_id(config);
        }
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

#[cfg(test)]
mod language_id_routing_tests {
    use super::*;
    use crate::config::{LanguageIdConfig, SttConfig, TtsConfig};
    use crate::pipeline::{LanguageIdResult, TtsProvider};
    use async_trait::async_trait;
    use bytes::Bytes;

    struct Tagged(&'static str);

    #[async_trait]
    impl LanguageIdProvider for Tagged {
        async fn identify(&self, _: Bytes, _: u32) -> SpeechResult<Option<LanguageIdResult>> {
            Ok(Some(LanguageIdResult::new(self.0)))
        }
    }

    struct TaggedFactory(&'static str);

    impl VendorFactory for TaggedFactory {
        fn create_stt(&self, _: &SttConfig) -> SpeechResult<Box<dyn SttProvider>> {
            Err(SpeechError::Config("unused".into()))
        }
        fn create_tts(&self, _: &TtsConfig) -> SpeechResult<Box<dyn TtsProvider>> {
            Err(SpeechError::Config("unused".into()))
        }
        fn create_language_id(
            &self,
            _: &LanguageIdConfig,
        ) -> SpeechResult<Option<Box<dyn LanguageIdProvider>>> {
            Ok(Some(Box::new(Tagged(self.0))))
        }
    }

    fn cfg(endpoint: Option<&str>) -> LanguageIdConfig {
        LanguageIdConfig {
            enabled: Some(true),
            model_path: Some("/m".into()),
            allowlist: None,
            allowlist_max_gap: None,
            allowlist_min_margin: None,
            report_out_of_set: None,
            min_speech_ms: None,
            continuous: None,
            timing: None,
            lid_max_clip_ms: None,
            lid_gate_max_wait_ms: None,
            tts_exclusion: None,
            endpoint: endpoint.map(str::to_string),
            api_key: None,
            timeout_ms: None,
        }
    }

    async fn tag(registry: &VendorRegistry, cfg: &LanguageIdConfig) -> String {
        let lid = registry.create_language_id(cfg).unwrap().unwrap();
        lid.identify(Bytes::from_static(&[0, 0]), 16_000)
            .await
            .unwrap()
            .unwrap()
            .language
    }

    #[tokio::test]
    async fn endpoint_picks_cluster_factory_else_local() {
        let mut r = VendorRegistry::new();
        r.register_stt(SttVendor::LocalSherpa, Arc::new(TaggedFactory("local")));
        r.register_stt(SttVendor::ClusterSherpa, Arc::new(TaggedFactory("cluster")));
        assert_eq!(tag(&r, &cfg(None)).await, "local");
        assert_eq!(tag(&r, &cfg(Some("  "))).await, "local");
        assert_eq!(tag(&r, &cfg(Some("http://pod:50051"))).await, "cluster");
    }

    #[test]
    fn endpoint_without_cluster_registration_is_a_config_error() {
        let mut r = VendorRegistry::new();
        r.register_stt(SttVendor::LocalSherpa, Arc::new(TaggedFactory("local")));
        assert!(r
            .create_language_id(&cfg(Some("http://pod:50051")))
            .is_err());
    }
}
