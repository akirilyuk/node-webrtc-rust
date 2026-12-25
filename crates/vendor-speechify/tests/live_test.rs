//! Live Speechify Homer dictation STT check against the real API. Run with `--features live`.
//!
//! Needs `SPEECHIFY_API_KEY`. Without a key the test prints a note and returns, unless
//! `SPEECHIFY_LIVE_REQUIRED=1`, which turns a missing key into a panic so CI can never go green on
//! a skipped run. The key and transcripts are never printed.
//!
//! Speechify has no TTS here, so the audio is the committed Sherpa fixture of the shared phrase
//! (`vendor_live_support::stt_fixture_stereo_48k`).
#![cfg(feature = "live")]

use node_webrtc_rust_speech::config::{SttConfig, SttVendor};
use node_webrtc_rust_speech::pipeline::VendorFactory;
use node_webrtc_rust_vendor_live_support::audio::STT_WORDS;
use node_webrtc_rust_vendor_live_support::env::live_env;
use node_webrtc_rust_vendor_live_support::stt::{assert_stt_contract, measure_stt};
use node_webrtc_rust_vendor_live_support::stt_fixture_stereo_48k;
use node_webrtc_rust_vendor_speechify::SpeechifyFactory;

const ID: &str = "speechify";

fn live_key() -> Option<String> {
    live_env(ID, &["SPEECHIFY_API_KEY"])
        .map(|mut env| env.remove("SPEECHIFY_API_KEY").expect("key"))
}

/// Streams the fixture phrase (VAD-gated, paced at real time), ends the utterance and checks the words.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn speechify_homer_live() {
    let Some(key) = live_key() else { return };
    let mut provider = SpeechifyFactory
        .create_stt(&SttConfig {
            provider: SttVendor::Speechify,
            model: Some("homer-1.0".to_string()),
            model_path: None,
            language: None,
            api_key: Some(key),
            endpoint: None,
            transport: None,
        })
        .unwrap_or_else(|err| panic!("stt config: {err}"));
    let sample = measure_stt(provider.as_mut(), &stt_fixture_stereo_48k(), &STT_WORDS)
        .await
        .unwrap_or_else(|err| panic!("{ID} stt failed: {err}"));
    let emits_partials = provider.emits_partials();
    let used = provider.last_transport();
    let _ = provider.stop().await;
    assert_eq!(used.as_deref(), Some("ws"));
    assert_stt_contract(ID, emits_partials, &sample);
}
