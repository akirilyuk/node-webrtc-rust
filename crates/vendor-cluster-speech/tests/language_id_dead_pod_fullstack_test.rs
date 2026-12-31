//! Full stack: a VoiceAgent whose language detection pod is down keeps the call going.

mod mock_server;

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use mock_server::{spawn_mock_speech, MockSpeechState};
use node_webrtc_rust_speech::config::{
    LanguageIdConfig, LanguageIdTiming, SttVendor, TtsConfig, TtsVendor, VadConfig,
    VoiceAgentConfig,
};
use node_webrtc_rust_speech::events::SpeechEventKind;
use node_webrtc_rust_speech::{PcmWriter, VendorRegistry, VoiceAgent};
use node_webrtc_rust_vendor_cluster_speech::ClusterSherpaFactory;
use tokio::time::sleep;

fn frame(loud: bool) -> Bytes {
    let mut pcm = Vec::with_capacity(3840);
    for _ in 0..960 {
        let v = if loud { i16::MAX / 3 } else { 0 };
        pcm.extend_from_slice(&v.to_le_bytes());
        pcm.extend_from_slice(&v.to_le_bytes());
    }
    Bytes::from(pcm)
}

/// Endpoint of a port nothing listens on.
fn dead_endpoint() -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://127.0.0.1:{}", l.local_addr().unwrap().port())
}

#[tokio::test]
async fn dead_detection_pod_emits_language_id_skipped_and_the_final_still_arrives() {
    let (url, shutdown) = spawn_mock_speech(MockSpeechState::default()).await.unwrap();
    let mut registry = VendorRegistry::new();
    let factory = Arc::new(ClusterSherpaFactory);
    registry.register_stt(SttVendor::ClusterSherpa, factory.clone());
    registry.register_tts(TtsVendor::ClusterSherpa, factory);

    let mut vad = VadConfig {
        enabled: true,
        threshold: 0.05,
        min_speech_duration_ms: 40,
        min_silence_duration_ms: 40,
        gate_stt: true,
        stt_gate_hold_ms: 80,
        ..VadConfig::default()
    };
    vad.barge_in.enabled = false;

    let config = VoiceAgentConfig {
        stt: Some(node_webrtc_rust_speech::SttConfig {
            provider: SttVendor::ClusterSherpa,
            model: None,
            model_path: Some("/models/sherpa/stt/en".into()),
            language: Some("en".into()),
            api_key: Some("test-token".into()),
            endpoint: Some(url.clone()),
            transport: None,
        }),
        tts: Some(TtsConfig {
            provider: TtsVendor::ClusterSherpa,
            model: None,
            model_path: Some("/models/sherpa/tts/en".into()),
            voice: Some("amy".into()),
            api_key: Some("test-token".into()),
            endpoint: Some(url.clone()),
            sentence_case: Default::default(),
            transport: None,
        }),
        language_id: Some(LanguageIdConfig {
            enabled: Some(true),
            model_path: Some("/models/sherpa/lid/whisper-tiny".into()),
            allowlist: None,
            allowlist_max_gap: None,
            allowlist_min_margin: None,
            report_out_of_set: None,
            min_speech_ms: Some(200),
            continuous: None,
            timing: Some(LanguageIdTiming::EndOfUtterance),
            lid_max_clip_ms: None,
            lid_gate_max_wait_ms: None,
            tts_exclusion: None,
            endpoint: Some(dead_endpoint()),
            api_key: Some("test-token".into()),
            timeout_ms: None,
        }),
        vad,
        ..Default::default()
    };

    let agent = VoiceAgent::new(config, Arc::new(registry)).unwrap();
    let mut events = agent.subscribe_events();
    let writer: PcmWriter = Arc::new(|_pcm, _ms| Ok(()));
    agent.attach(Arc::new(|| Ok(None)), writer).await.unwrap();
    agent.start(None).await.unwrap();
    sleep(Duration::from_millis(80)).await;

    for _ in 0..40 {
        agent.process_inbound_pcm(frame(true), 20).await.unwrap();
        sleep(Duration::from_millis(5)).await;
    }
    for _ in 0..60 {
        agent.process_inbound_pcm(frame(false), 20).await.unwrap();
        sleep(Duration::from_millis(10)).await;
    }

    agent.stop().await.unwrap();
    let _ = shutdown.send(());

    let mut kinds = Vec::new();
    while let Ok(event) = events.try_recv() {
        kinds.push(event.kind);
    }
    assert!(
        kinds.contains(&SpeechEventKind::LanguageIdSkipped),
        "dead detection pod must surface language_id_skipped, got {kinds:?}"
    );
    assert!(
        !kinds.contains(&SpeechEventKind::UserLanguage),
        "no language can be reported without the pod"
    );
    assert!(
        kinds.contains(&SpeechEventKind::UserSpeechFinal),
        "the call must go on: user_speech_final missing, got {kinds:?}"
    );
}
