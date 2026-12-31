//! Live Gemini speech-to-speech checks against the real API. Run with `--features live`.
//!
//! `gemini-live-1` runs over BidiGenerateContent, `gemini-live-duplex-1` over Live Interactions.
//!
//! Needs `GEMINI_API_KEY`. Without a key each test prints a note and returns, unless
//! `S2S_GEMINI_LIVE_REQUIRED=1`, which turns a missing key into a panic so CI can never go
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
use node_webrtc_rust_speech::realtime_conversation::ConversationItem;
use node_webrtc_rust_speech::realtime_events::{RealtimeEvent, RealtimeEventKind};
use node_webrtc_rust_speech::registry::VendorRegistry;
use node_webrtc_rust_speech::s2s::{S2sSessionConfig, S2sTool, S2sVendor};
use node_webrtc_rust_vendor_live_support::env::live_env;
use node_webrtc_rust_vendor_live_support::stt_fixture_stereo_48k;
use node_webrtc_rust_vendor_live_support::vad_gate::silence_stereo_48k;
use node_webrtc_rust_vendor_s2s_gemini::GeminiS2sFactory;
use serde_json::json;

const ID: &str = "s2s_gemini";
/// 48 kHz stereo s16le, 20 ms.
const FRAME_BYTES: usize = 3840;
const OVERALL: Duration = Duration::from_secs(60);

fn live_key() -> Option<String> {
    live_env(ID, &["GEMINI_API_KEY"]).map(|mut env| env.remove("GEMINI_API_KEY").expect("key"))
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
    registry.register_s2s(S2sVendor::Gemini, Arc::new(GeminiS2sFactory));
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

/// Text of the transcript finals. Never printed.
#[derive(Default)]
struct Finals {
    user: Vec<String>,
    agent: Vec<String>,
}

impl Finals {
    fn record(&mut self, ev: &RealtimeEvent) {
        let text = ev.text.clone().unwrap_or_default();
        match ev.kind {
            RealtimeEventKind::UserTranscriptFinal => self.user.push(text),
            RealtimeEventKind::AgentTranscriptFinal => self.agent.push(text),
            _ => {}
        }
    }

    fn both(&self) -> bool {
        !self.user.is_empty() && !self.agent.is_empty()
    }

    /// One question and one answer: exactly one final per side.
    fn assert_one_each(&self) {
        self.assert_both();
        assert_eq!(self.user.len(), 1, "user transcript finals");
        assert_eq!(self.agent.len(), 1, "agent transcript finals");
    }

    fn assert_both(&self) {
        for (side, finals) in [("user", &self.user), ("agent", &self.agent)] {
            assert!(!finals.is_empty(), "no {side} transcript final");
            assert!(
                finals.iter().all(|t| !t.trim().is_empty()),
                "blank {side} transcript final"
            );
        }
    }
}

fn base_config(key: &str, model: Option<&str>, instructions: &str) -> S2sSessionConfig {
    let mut cfg = S2sSessionConfig::new(S2sVendor::Gemini);
    cfg.api_key = Some(key.to_string());
    cfg.model = model.map(str::to_string);
    cfg.instructions = Some(instructions.to_string());
    cfg
}

/// Runs one question/answer round and checks audio, both transcript finals and
/// `AgentSpeakingEnd`. Hosts write history from the finals, so partials do not count as a
/// substitute.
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
    let started = Instant::now();
    agent
        .start()
        .await
        .unwrap_or_else(|e| panic!("{ID} start failed: {e}"));
    let feeder = feed(&agent);

    let mut transcript = String::new();
    let mut finals = Finals::default();
    let mut ended = false;
    let deadline = Instant::now() + OVERALL;
    while Instant::now() < deadline && !(ended && finals.both()) {
        let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_secs(1), events.recv()).await else {
            continue;
        };
        finals.record(&ev);
        if !matches!(
            ev.kind,
            RealtimeEventKind::UserTranscriptPartial | RealtimeEventKind::AgentTranscriptPartial
        ) {
            println!("{ID} {} ms {:?}", started.elapsed().as_millis(), ev.kind);
        }
        match ev.kind {
            RealtimeEventKind::AgentTranscriptPartial | RealtimeEventKind::AgentTranscriptFinal => {
                transcript.push_str(ev.text.as_deref().unwrap_or(""));
            }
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
    while let Ok(ev) = events.try_recv() {
        finals.record(&ev);
    }
    let items = agent.conversation();
    let user_items = items
        .iter()
        .filter(|i| matches!(i, ConversationItem::User { .. }))
        .count();
    println!(
        "{ID} finals: user {}, agent {}; conversation items: user {}, agent {}",
        finals.user.len(),
        finals.agent.len(),
        user_items,
        items
            .iter()
            .filter(|i| matches!(i, ConversationItem::Agent { .. }))
            .count()
    );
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
    assert!(!transcript.trim().is_empty(), "empty agent transcript");
    finals.assert_one_each();
    assert_eq!(user_items, 1, "user conversation items");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s2s_gemini_live1_live() {
    answer_round(Some("gemini-live-1")).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s2s_gemini_duplex_live() {
    answer_round(Some("gemini-live-duplex-1")).await;
}

/// The parameters of a tool as real agents declare them: closed objects, an enum and a nested
/// object. Two properties are named like schema keywords.
fn get_time_parameters() -> serde_json::Value {
    json!({
        "type": "object",
        "properties": {
            "title": {"type": "string", "description": "Name of the city, e.g. Berlin"},
            "format": {"type": "string", "enum": ["12h", "24h"]},
            "options": {
                "type": "object",
                "properties": {"seconds": {"type": "boolean"}},
                "additionalProperties": false
            }
        },
        "required": ["title"],
        "additionalProperties": false
    })
}

/// One tool round: the model calls `get_time`, gets the result and speaks after it.
async fn tool_round(model: &str) {
    let Some(key) = live_key() else { return };
    let capture = Arc::new(Capture::default());
    let mut cfg = base_config(
        &key,
        Some(model),
        "Whatever the user says, call get_time for Berlin before answering, then say the time.",
    );
    cfg.tools = vec![
        S2sTool {
            name: "get_time".into(),
            description: "Returns the current time".into(),
            parameters: get_time_parameters(),
        },
        // Tools without arguments, in the two shapes agents declare them.
        S2sTool {
            name: "noop_empty".into(),
            description: "Internal. Never call this.".into(),
            parameters: json!({"type": "object", "properties": {}}),
        },
        S2sTool {
            name: "noop_closed".into(),
            description: "Internal. Never call this.".into(),
            parameters: json!({"type": "object", "additionalProperties": false}),
        },
    ];
    let agent = agent_for(cfg, &capture);
    let mut events = agent.subscribe_events();
    agent
        .start()
        .await
        .unwrap_or_else(|e| panic!("{ID} start failed: {e}"));
    let feeder = feed(&agent);

    let mut called = false;
    let mut audio_at_result = None;
    let mut ended_after_result = false;
    let deadline = Instant::now() + OVERALL;
    while Instant::now() < deadline && !ended_after_result {
        let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_secs(1), events.recv()).await else {
            continue;
        };
        match ev.kind {
            RealtimeEventKind::ToolCall if !called => {
                called = true;
                assert_eq!(ev.name.as_deref(), Some("get_time"));
                let args: serde_json::Value =
                    serde_json::from_str(ev.arguments.as_deref().unwrap_or_default())
                        .expect("tool arguments are JSON");
                assert!(args["title"].is_string(), "required argument missing");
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
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s2s_gemini_tool_live() {
    tool_round("gemini-live-1").await;
}
