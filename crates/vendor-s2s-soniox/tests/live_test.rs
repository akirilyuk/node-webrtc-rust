//! Live Soniox Omnio speech-to-speech checks against the real API. Run with `--features live`.
//!
//! `omnio-v1` over `wss://interactions-rt.soniox.com/v1/interactions-websocket`. No voice is
//! set, as in a project without a voice setting, so the catalog default is what gets tested. It must
//! also be one of the `voices[].id` of `omnio-v1` in
//! `GET https://api.soniox.com/v1/interaction-models`.
//!
//! Needs `SONIOX_API_KEY`. Without a key each test prints a note and returns, unless
//! `S2S_SONIOX_LIVE_REQUIRED=1`, which turns a missing key into a panic so CI can never go
//! green on a skipped run. The key, transcripts and tool arguments are never printed.
//!
//! Every test drives a real `RealtimeVoiceAgent` with a capturing `PcmWriter`: the shared STT
//! fixture phrase is fed at real-time pace in 20 ms frames, followed by 3 s of silence.
#![cfg(feature = "live")]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use node_webrtc_rust_speech::realtime_agent::{RealtimeVoiceAgent, RealtimeVoiceAgentConfig};
use node_webrtc_rust_speech::realtime_events::{RealtimeEvent, RealtimeEventKind};
use node_webrtc_rust_speech::registry::VendorRegistry;
use node_webrtc_rust_speech::s2s::{S2sSessionConfig, S2sTool, S2sVendor};
use node_webrtc_rust_vendor_live_support::env::live_env;
use node_webrtc_rust_vendor_live_support::stt_fixture_stereo_48k;
use node_webrtc_rust_vendor_live_support::vad_gate::silence_stereo_48k;
use node_webrtc_rust_vendor_s2s_soniox::SonioxS2sFactory;
use serde_json::json;

const ID: &str = "s2s_soniox";
/// 48 kHz stereo s16le, 20 ms.
const FRAME_BYTES: usize = 3840;
const OVERALL: Duration = Duration::from_secs(60);

fn live_key() -> Option<String> {
    live_env(ID, &["SONIOX_API_KEY"]).map(|mut env| env.remove("SONIOX_API_KEY").expect("key"))
}

/// Agent audio written to the track, counted as 20 ms frames that are not silence.
#[derive(Default)]
struct Capture {
    voiced_frames: AtomicU64,
}

impl Capture {
    fn voiced_ms(&self) -> u64 {
        self.voiced_frames.load(Ordering::SeqCst) * 20
    }
}

fn agent_for(cfg: S2sSessionConfig, capture: &Arc<Capture>) -> Arc<RealtimeVoiceAgent> {
    let mut registry = VendorRegistry::new();
    registry.register_s2s(S2sVendor::Soniox, Arc::new(SonioxS2sFactory));
    let agent = Arc::new(RealtimeVoiceAgent::new(
        RealtimeVoiceAgentConfig::new(cfg),
        Arc::new(registry),
    ));
    let c = capture.clone();
    agent.attach(Arc::new(move |pcm: Bytes, _ms: u32| {
        if pcm.iter().any(|b| *b != 0) {
            c.voiced_frames.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }));
    agent
}

/// Feeds the fixture and 3 s of silence at real-time pace in the background.
fn feed(agent: &Arc<RealtimeVoiceAgent>) -> tokio::task::JoinHandle<()> {
    let agent = agent.clone();
    tokio::spawn(async move {
        let pcm = [stt_fixture_stereo_48k(), silence_stereo_48k(3000)].concat();
        let mut tick = tokio::time::interval(Duration::from_millis(20));
        for frame in pcm.chunks(FRAME_BYTES) {
            tick.tick().await;
            if agent
                .process_inbound_pcm(Bytes::copy_from_slice(frame), 20)
                .await
                .is_err()
            {
                return;
            }
        }
    })
}

/// The catalog default voice is in the model's own list (documented: `models[].voices[].id`).
#[tokio::test]
async fn s2s_soniox_default_voice_is_listed_live() {
    let Some(key) = live_key() else { return };
    let body: serde_json::Value = reqwest::Client::new()
        .get("https://api.soniox.com/v1/interaction-models")
        .bearer_auth(key)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .unwrap_or_else(|e| panic!("{ID} model list failed: {}", e.without_url()))
        .json()
        .await
        .expect("model list json");
    let voices: Vec<&str> = body["models"]
        .as_array()
        .and_then(|m| m.iter().find(|m| m["id"] == "omnio-v1"))
        .and_then(|m| m["voices"].as_array())
        .unwrap_or_else(|| panic!("{ID}: no voices for omnio-v1"))
        .iter()
        .filter_map(|v| v["id"].as_str())
        .collect();
    let default = node_webrtc_rust_voice_catalog::default_s2s_voice("soniox").expect("default");
    assert!(voices.contains(&default), "{default} not in {voices:?}");
}

/// Which non-empty final transcripts arrived.
#[derive(Default)]
struct Finals {
    user: bool,
    agent: bool,
}

impl Finals {
    fn note(&mut self, ev: &RealtimeEvent) {
        if ev.text.as_deref().unwrap_or("").trim().is_empty() {
            return;
        }
        match ev.kind {
            RealtimeEventKind::UserTranscriptFinal => self.user = true,
            RealtimeEventKind::AgentTranscriptFinal => self.agent = true,
            _ => {}
        }
    }

    fn both(&self) -> bool {
        self.user && self.agent
    }

    fn check(&self) {
        assert!(self.user, "no UserTranscriptFinal with text");
        assert!(self.agent, "no AgentTranscriptFinal with text");
    }
}

fn base_config(key: &str, model: Option<&str>, instructions: &str) -> S2sSessionConfig {
    let mut cfg = S2sSessionConfig::new(S2sVendor::Soniox);
    cfg.api_key = Some(key.to_string());
    cfg.model = model.map(str::to_string);
    cfg.instructions = Some(instructions.to_string());
    cfg
}

/// Runs one question/answer round and checks audio, both final transcripts and `AgentSpeakingEnd`.
async fn answer_round(model: Option<&str>) {
    let Some(key) = live_key() else { return };
    let capture = Arc::new(Capture::default());
    let agent = agent_for(
        base_config(
            &key,
            model,
            "You are a test agent. Answer every question in one short sentence.",
        ),
        &capture,
    );
    let mut events = agent.subscribe_events();
    agent
        .start()
        .await
        .unwrap_or_else(|e| panic!("{ID} start failed: {e}"));
    let feeder = feed(&agent);

    let mut finals = Finals::default();
    let mut ended = false;
    let deadline = Instant::now() + OVERALL;
    while Instant::now() < deadline && !(ended && finals.both()) {
        let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_secs(1), events.recv()).await else {
            continue;
        };
        finals.note(&ev);
        match ev.kind {
            RealtimeEventKind::AgentSpeakingEnd => ended = true,
            RealtimeEventKind::Error if ev.fatal => {
                panic!("{ID} fatal error: {:?}", ev.error)
            }
            _ => {}
        }
    }
    feeder.abort();
    let stopped = Instant::now();
    agent.stop().await.expect("stop");
    assert!(
        stopped.elapsed() < Duration::from_millis(2500),
        "stop took {:?}",
        stopped.elapsed()
    );
    assert!(ended, "no AgentSpeakingEnd within {OVERALL:?}");
    assert!(
        capture.voiced_ms() >= 500,
        "agent audio {} ms",
        capture.voiced_ms()
    );
    finals.check();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s2s_soniox_muse_live() {
    answer_round(Some("omnio-v1")).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s2s_soniox_tool_live() {
    let Some(key) = live_key() else { return };
    let capture = Arc::new(Capture::default());
    let mut cfg = base_config(
        &key,
        Some("omnio-v1"),
        "Always call get_time before answering, then say the time.",
    );
    cfg.tools = vec![S2sTool {
        name: "get_time".into(),
        description: "Returns the current time".into(),
        parameters: json!({"type": "object", "properties": {}}),
    }];
    let agent = agent_for(cfg, &capture);
    let mut events = agent.subscribe_events();
    agent
        .start()
        .await
        .unwrap_or_else(|e| panic!("{ID} start failed: {e}"));
    let feeder = feed(&agent);

    let mut finals = Finals::default();
    let mut called = false;
    let mut audio_at_result = None;
    let mut ended_after_result = false;
    let deadline = Instant::now() + OVERALL;
    while Instant::now() < deadline && !(ended_after_result && finals.both()) {
        let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_secs(1), events.recv()).await else {
            continue;
        };
        finals.note(&ev);
        match ev.kind {
            RealtimeEventKind::ToolCall if !called => {
                called = true;
                assert_eq!(ev.name.as_deref(), Some("get_time"));
                let call_id = ev.call_id.clone().expect("call id");
                audio_at_result = Some(capture.voiced_ms());
                agent
                    .submit_tool_result(&call_id, "{\"time\":\"12:00\"}", false)
                    .await
                    .unwrap_or_else(|e| panic!("{ID} submit failed: {e}"));
            }
            RealtimeEventKind::AgentSpeakingEnd if audio_at_result.is_some() => {
                ended_after_result = true;
            }
            RealtimeEventKind::Error if ev.fatal => {
                panic!("{ID} fatal error: {:?}", ev.error)
            }
            _ => {}
        }
    }
    feeder.abort();
    agent.stop().await.expect("stop");
    assert!(called, "no ToolCall event");
    assert!(
        ended_after_result,
        "no AgentSpeakingEnd after the tool result"
    );
    assert!(
        capture.voiced_ms() > audio_at_result.unwrap_or(0),
        "no agent audio after the tool result"
    );
    finals.check();
}
