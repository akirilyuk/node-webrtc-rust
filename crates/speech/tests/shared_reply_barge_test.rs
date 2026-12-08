//! Multi-party listener: `set_shared_reply_active` makes the barge-in gates treat another
//! agent's reply as this agent speaking, with the same policy (VAD barge, STT-partial token
//! rule); the barge clears the flag, so one interrupt per shared reply.

use std::sync::{Arc, Mutex};

use bytes::Bytes;
use node_webrtc_rust_speech::config::{
    SttConfig, SttVendor, TtsConfig, TtsVendor, VadConfig, VoiceAgentConfig,
};
use node_webrtc_rust_speech::events::SpeechEventKind;
use node_webrtc_rust_speech::pipeline::{SttProvider, SttTranscript, VendorFactory};
use node_webrtc_rust_speech::{PcmWriter, VendorRegistry, VoiceAgent};
use node_webrtc_rust_vendor_mock::MockFactory;
use tokio::time::{sleep, timeout, Duration};

fn loud_stereo_frame() -> Vec<u8> {
    let mut pcm = Vec::with_capacity(3840);
    for _ in 0..960 {
        pcm.extend_from_slice(&(i16::MAX / 3).to_le_bytes());
        pcm.extend_from_slice(&(i16::MAX / 3).to_le_bytes());
    }
    pcm
}

/// Emits one qualifying partial after the first pushed audio.
struct PartialOnPollStt {
    saw_push: Mutex<bool>,
    partial_emitted: Mutex<bool>,
}

#[async_trait::async_trait]
impl SttProvider for PartialOnPollStt {
    fn vendor_name(&self) -> &'static str {
        "partial-on-poll"
    }

    async fn start(&mut self) -> node_webrtc_rust_speech::SpeechResult<()> {
        Ok(())
    }

    async fn push_audio(&mut self, _pcm: Bytes) -> node_webrtc_rust_speech::SpeechResult<()> {
        *self.saw_push.lock().unwrap() = true;
        Ok(())
    }

    async fn poll_transcript(
        &mut self,
    ) -> node_webrtc_rust_speech::SpeechResult<Option<SttTranscript>> {
        if !*self.saw_push.lock().unwrap() {
            return Ok(None);
        }
        let mut emitted = self.partial_emitted.lock().unwrap();
        if *emitted {
            return Ok(None);
        }
        *emitted = true;
        Ok(Some(SttTranscript::Partial("stop now".into())))
    }

    async fn stop(&mut self) -> node_webrtc_rust_speech::SpeechResult<()> {
        Ok(())
    }
}

struct PartialOnPollFactory;

impl VendorFactory for PartialOnPollFactory {
    fn create_stt(
        &self,
        _config: &SttConfig,
    ) -> node_webrtc_rust_speech::SpeechResult<Box<dyn SttProvider>> {
        Ok(Box::new(PartialOnPollStt {
            saw_push: Mutex::new(false),
            partial_emitted: Mutex::new(false),
        }))
    }

    fn create_tts(
        &self,
        config: &TtsConfig,
    ) -> node_webrtc_rust_speech::SpeechResult<Box<dyn node_webrtc_rust_speech::TtsProvider>> {
        MockFactory.create_tts(config)
    }
}

fn mock_tts() -> TtsConfig {
    TtsConfig {
        provider: TtsVendor::Mock,
        model: None,
        model_path: None,
        voice: None,
        api_key: None,
        endpoint: None,
        sentence_case: Default::default(),
        transport: None,
    }
}

#[allow(dead_code)]
fn vad_config(gate_stt: bool, use_vad: bool, require_stt_partial: bool) -> VadConfig {
    let mut vad = VadConfig {
        enabled: true,
        threshold: 0.05,
        min_speech_duration_ms: 40,
        min_silence_duration_ms: 40,
        gate_stt,
        ..VadConfig::default()
    };
    vad.barge_in.enabled = true;
    vad.barge_in.use_vad = use_vad;
    vad.barge_in.flush_tts = true;
    vad.barge_in.agent_playback_guard_ms = 0;
    vad.barge_in.require_stt_partial = require_stt_partial;
    vad
}

fn listener_config(stt_gated: bool, min_tokens: u32) -> VoiceAgentConfig {
    let mut vad = vad_config(stt_gated, true, stt_gated);
    vad.barge_in.min_stt_partial_tokens = min_tokens;
    VoiceAgentConfig {
        stt: stt_gated.then(|| SttConfig {
            provider: SttVendor::Mock,
            model: None,
            model_path: None,
            language: Some("en".into()),
            api_key: None,
            endpoint: None,
            transport: None,
        }),
        tts: Some(mock_tts()),
        vad,
        ..Default::default()
    }
}

/// A listener agent that never speaks itself. `shared` sets the shared-reply flag before the
/// user talks; returns the number of `barge_in` events after two separate loud bursts.
async fn listener_barges(config: VoiceAgentConfig, shared: bool) -> usize {
    listener_barges_after(config, shared, Duration::ZERO).await
}

/// Like [`listener_barges`], but the user starts talking `delay` after the flag is set.
async fn listener_barges_after(config: VoiceAgentConfig, shared: bool, delay: Duration) -> usize {
    let mut registry = VendorRegistry::new();
    registry.register_stt(SttVendor::Mock, Arc::new(PartialOnPollFactory));
    registry.register_tts(TtsVendor::Mock, Arc::new(MockFactory));
    let agent = VoiceAgent::new(config, Arc::new(registry)).unwrap();
    let mut events = agent.subscribe_events();
    let seen: Arc<Mutex<Vec<SpeechEventKind>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_collector = Arc::clone(&seen);
    let collector = tokio::spawn(async move {
        while let Ok(event) = events.recv().await {
            seen_collector.lock().unwrap().push(event.kind);
        }
    });
    let writer: PcmWriter = Arc::new(move |_pcm, _ms| Ok(()));
    agent.attach(Arc::new(|| Ok(None)), writer).await.unwrap();
    agent.start(None).await.unwrap();
    agent.set_shared_reply_active(shared).await;
    sleep(delay).await;

    let loud = loud_stereo_frame();
    let silent = vec![0u8; loud.len()];
    for _burst in 0..2 {
        for _ in 0..8 {
            agent
                .process_inbound_pcm(Bytes::from(loud.clone()), 20)
                .await
                .unwrap();
            sleep(Duration::from_millis(5)).await;
        }
        for _ in 0..10 {
            agent
                .process_inbound_pcm(Bytes::from(silent.clone()), 20)
                .await
                .unwrap();
        }
        sleep(Duration::from_millis(150)).await;
    }
    sleep(Duration::from_millis(300)).await;
    timeout(Duration::from_secs(5), agent.stop())
        .await
        .expect("agent.stop() did not finish within 5 s")
        .unwrap();
    collector.abort();
    let kinds = seen.lock().unwrap().clone();
    kinds
        .iter()
        .filter(|k| **k == SpeechEventKind::BargeIn)
        .count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shared_reply_on_vad_barge_fires_once_and_clears() {
    assert_eq!(listener_barges(listener_config(false, 1), true).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shared_reply_off_no_barge() {
    assert_eq!(listener_barges(listener_config(false, 1), false).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shared_reply_stt_gated_barge_keeps_the_token_rule() {
    // The mock partial is "stop now" (2 tokens).
    assert_eq!(listener_barges(listener_config(true, 2), true).await, 1);
    assert_eq!(listener_barges(listener_config(true, 3), true).await, 0);
    assert_eq!(listener_barges(listener_config(true, 2), false).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shared_reply_playback_guard_holds_early_vad_barge() {
    let guarded = || {
        let mut config = listener_config(false, 1);
        config.vad.barge_in.agent_playback_guard_ms = 600;
        config
    };
    // Bursts start right after the flag is set (both bursts end inside the 600 ms guard).
    assert_eq!(
        listener_barges_after(guarded(), true, Duration::ZERO).await,
        0,
        "a burst within the playback guard of the shared reply must not barge"
    );
    assert_eq!(
        listener_barges_after(guarded(), true, Duration::from_millis(800)).await,
        1,
        "the same burst after the guard barges once"
    );
}
