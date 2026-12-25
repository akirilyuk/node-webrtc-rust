//! Live Gradium streaming TTS check against the real API. Run with `--features live`.
//!
//! Needs `GRADIUM_API_KEY`. Without a key the test prints a note and returns, unless
//! `GRADIUM_LIVE_REQUIRED=1`, which turns a missing key into a panic so CI can never go green on
//! a skipped run. The key is never printed.
//!
//! Gradium has no default voice, so the test lists the voices (`GET /api/voices/`, documented,
//! read-only) and uses the first English one.
#![cfg(feature = "live")]

use node_webrtc_rust_speech::config::{TtsConfig, TtsVendor};
use node_webrtc_rust_speech::pipeline::VendorFactory;
use node_webrtc_rust_vendor_gradium::GradiumFactory;
use node_webrtc_rust_vendor_live_support::env::live_env;
use node_webrtc_rust_vendor_live_support::tts::{assert_tts_contract, measure_tts};

const ID: &str = "gradium";
const TEXT: &str = "Hello from the live check. This reply should stream as it is generated.";

fn live_key() -> Option<String> {
    live_env(ID, &["GRADIUM_API_KEY"]).map(|mut env| env.remove("GRADIUM_API_KEY").expect("key"))
}

async fn first_english_voice(key: &str) -> String {
    let voices: serde_json::Value = reqwest::Client::new()
        .get("https://api.gradium.ai/api/voices/?include_catalog=true&language=en")
        .header("x-api-key", key)
        .send()
        .await
        .unwrap_or_else(|err| panic!("voices request failed: {err}"))
        .error_for_status()
        .unwrap_or_else(|err| panic!("voices request failed: {err}"))
        .json()
        .await
        .unwrap_or_else(|err| panic!("voices body: {err}"));
    voices
        .as_array()
        .and_then(|list| list.first())
        .and_then(|voice| voice.get("uid"))
        .and_then(|uid| uid.as_str())
        .expect("the voice list has an entry with a uid")
        .to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gradium_tts_live() {
    let Some(key) = live_key() else { return };
    let voice = first_english_voice(&key).await;
    let provider = GradiumFactory
        .create_tts(&TtsConfig {
            provider: TtsVendor::Gradium,
            model: None,
            model_path: None,
            voice: Some(voice),
            api_key: Some(key),
            endpoint: None,
            sentence_case: Default::default(),
            transport: None,
        })
        .unwrap_or_else(|err| panic!("tts config: {err}"));
    let sample = measure_tts(provider.as_ref(), TEXT)
        .await
        .unwrap_or_else(|err| panic!("{ID} synthesis failed: {err}"));
    assert_tts_contract(ID, &sample);
    assert!(
        sample.audio_ms >= 500,
        "{ID}: only {} ms of audio",
        sample.audio_ms
    );
    assert_eq!(provider.last_transport().as_deref(), Some("ws"));
}
