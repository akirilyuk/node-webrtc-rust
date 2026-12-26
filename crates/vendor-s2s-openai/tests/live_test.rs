//! Live OpenAI speech-to-speech checks against the real API. Run with `--features live`.
//!
//! Needs `OPENAI_API_KEY`. Without a key each test prints a note and returns, unless
//! `S2S_OPENAI_LIVE_REQUIRED=1`, which turns a missing key into a panic so CI can never go
//! green on a skipped run. The key, transcripts and tool arguments are never printed.
//!
//! Every test drives a real `RealtimeVoiceAgent` with a capturing `PcmWriter`: the shared STT
//! fixture phrase is fed at real-time pace in 20 ms frames, followed by 3 s of silence.
#![cfg(feature = "live")]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use node_webrtc_rust_speech::realtime_agent::{RealtimeVoiceAgent, RealtimeVoiceAgentConfig};
use node_webrtc_rust_speech::realtime_events::{RealtimeEvent, RealtimeEventKind};
use node_webrtc_rust_speech::registry::VendorRegistry;
use node_webrtc_rust_speech::s2s::{S2sSessionConfig, S2sTool, S2sVendor};
use node_webrtc_rust_vendor_live_support::audio::STT_PHRASE;
use node_webrtc_rust_vendor_live_support::env::live_env;
use node_webrtc_rust_vendor_live_support::stt_fixture_stereo_48k;
use node_webrtc_rust_vendor_live_support::vad_gate::silence_stereo_48k;
use node_webrtc_rust_vendor_s2s_openai::OpenAiS2sFactory;
use serde_json::json;

const ID: &str = "s2s_openai";
/// 48 kHz stereo s16le, 20 ms.
const FRAME_BYTES: usize = 3840;
const OVERALL: Duration = Duration::from_secs(60);

/// Live decides itself when to delegate, and only a delegation can call a tool. The prompting guide
/// (https://developers.openai.com/api/docs/guides/live-prompting.md#delegation) says to steer that
/// with a `Delegation policy` section: "GPT-Live uses this list to decide which requests to hand
/// off". The fixture phrase is a statement, not a request, so the policy names that case.
const TOOL_INSTRUCTIONS: &str = "You are a test agent that tells the time.

Delegation policy:
Backend tools:
- get_time: returns the current time.

Delegate to the backend when:
- The user says anything at all, including a statement that is not a question.

Do not delegate when:
- The backend has already returned the time.

Delegate to the backend before giving an answer that depends on backend work.
Do not guess the result while waiting. When the result arrives, say the time in one short sentence.";

fn live_key() -> Option<String> {
    live_env(ID, &["OPENAI_API_KEY"]).map(|mut env| env.remove("OPENAI_API_KEY").expect("key"))
}

/// Agent audio written to the track, counted as 20 ms frames (all, and those that are not
/// silence).
#[derive(Default)]
struct Capture {
    voiced_frames: AtomicU64,
    written_frames: AtomicU64,
}

impl Capture {
    fn voiced_ms(&self) -> u64 {
        self.voiced_frames.load(Ordering::SeqCst) * 20
    }
}

fn agent_for(cfg: S2sSessionConfig, capture: &Arc<Capture>) -> Arc<RealtimeVoiceAgent> {
    let mut registry = VendorRegistry::new();
    registry.register_s2s(S2sVendor::Openai, Arc::new(OpenAiS2sFactory));
    let mut agent_cfg = RealtimeVoiceAgentConfig::new(cfg);
    agent_cfg.raw_vendor_events = true;
    let agent = Arc::new(RealtimeVoiceAgent::new(agent_cfg, Arc::new(registry)));
    let c = capture.clone();
    agent.attach(Arc::new(move |pcm: Bytes, _ms: u32| {
        c.written_frames.fetch_add(1, Ordering::SeqCst);
        if pcm.iter().any(|b| *b != 0) {
            c.voiced_frames.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }));
    agent
}

/// Secret-free run diagnostics, printed at the end of every live test: event kind counts, agent
/// audio received (from the redacted `"<N bytes>"` vendor audio fields) and written, and the
/// ordered vendor event `type` strings (run-length encoded, with the first offset in ms). Raw
/// vendor events are already redacted by the adapter (audio replaced by a byte count, the key is
/// never part of a vendor message); only their `type` field is printed, never text or audio.
struct Diag {
    started: Instant,
    kinds: BTreeMap<String, u64>,
    vendor_types: Vec<(String, u64, u128)>,
    audio_delta_bytes: u64,
    audio_rate: u64,
    lagged: u64,
    error_codes: Vec<String>,
    /// Live transcript deltas in arrival order: side and session times, never the text.
    fragments: Vec<String>,
    /// Last usage report (numbers only): shows how much input audio the vendor counted.
    usage: Option<String>,
}

impl Diag {
    fn new(audio_rate: u64) -> Self {
        Self {
            started: Instant::now(),
            kinds: BTreeMap::new(),
            vendor_types: Vec::new(),
            audio_delta_bytes: 0,
            audio_rate,
            lagged: 0,
            error_codes: Vec::new(),
            fragments: Vec::new(),
            usage: None,
        }
    }

    fn record(&mut self, ev: &RealtimeEvent) {
        *self.kinds.entry(format!("{:?}", ev.kind)).or_default() += 1;
        if ev.kind == RealtimeEventKind::Error {
            self.error_codes
                .push(ev.code.clone().unwrap_or_else(|| "?".into()));
        }
        if ev.kind == RealtimeEventKind::Usage {
            self.usage = ev.json.clone();
        }
        if ev.kind != RealtimeEventKind::VendorEvent {
            return;
        }
        let Some(v) = ev
            .json
            .as_deref()
            .and_then(|j| serde_json::from_str::<serde_json::Value>(j).ok())
        else {
            return;
        };
        let ty = v.get("type").and_then(|t| t.as_str()).unwrap_or("?");
        let ty = match v.pointer("/event/type").and_then(|t| t.as_str()) {
            Some(inner) => format!("{ty}/{inner}"),
            None => ty.to_string(),
        };
        if ty.ends_with("output_audio.delta") {
            let bytes = v
                .get("delta")
                .and_then(|d| d.as_str())
                .and_then(|d| d.trim_start_matches('<').split(' ').next())
                .and_then(|n| n.parse::<u64>().ok())
                .unwrap_or(0);
            self.audio_delta_bytes += bytes;
        }
        let at = self.started.elapsed().as_millis();
        if let Some(start) = v.get("start_ms").and_then(|s| s.as_u64()) {
            let side = ty.trim_start_matches("session.").trim_end_matches(".delta");
            let end = v.get("end_ms").and_then(|e| e.as_u64()).unwrap_or(0);
            self.fragments.push(format!("+{at}ms {side} {start}-{end}"));
        }
        match self.vendor_types.last_mut() {
            Some((last, n, _)) if *last == ty => *n += 1,
            _ => self.vendor_types.push((ty, 1, at)),
        }
    }

    fn print(&self, test: &str, capture: &Capture) {
        let received_ms = self.audio_delta_bytes / 2 * 1000 / self.audio_rate;
        println!("{test} diag kinds: {:?}", self.kinds);
        println!(
            "{test} diag audio: received {received_ms} ms, written {} ms ({} ms voiced), lagged {}",
            capture.written_frames.load(Ordering::SeqCst) * 20,
            capture.voiced_ms(),
            self.lagged
        );
        println!("{test} diag error codes: {:?}", self.error_codes);
        println!("{test} diag usage: {:?}", self.usage);
        println!("{test} diag fragments: {:?}", self.fragments);
        for (ty, n, at) in &self.vendor_types {
            println!("{test} diag vendor +{at}ms {ty} x{n}");
        }
    }
}

/// Next event within 1 s, recorded in `diag`; `None` on timeout or lag.
async fn next_event(
    events: &mut tokio::sync::broadcast::Receiver<RealtimeEvent>,
    diag: &mut Diag,
) -> Option<RealtimeEvent> {
    match tokio::time::timeout(Duration::from_secs(1), events.recv()).await {
        Ok(Ok(ev)) => {
            diag.record(&ev);
            Some(ev)
        }
        Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(n))) => {
            diag.lagged += n;
            None
        }
        _ => None,
    }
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

    fn record_partial(&mut self, ev: &RealtimeEvent) {
        let text = ev.text.clone().unwrap_or_default();
        match ev.kind {
            RealtimeEventKind::UserTranscriptPartial => self.user.push(text),
            RealtimeEventKind::AgentTranscriptPartial => self.agent.push(text),
            _ => {}
        }
    }

    /// Counts, and whether the caller's words arrived complete; never the text.
    fn print(&self) {
        let words = |t: &str| -> String {
            let t = t.to_lowercase();
            t.chars().filter(|c| c.is_alphanumeric()).collect()
        };
        println!(
            "{ID} finals: user {}, agent {}; user text is the whole fixture phrase: {}",
            self.user.len(),
            self.agent.len(),
            words(&self.user.concat()) == words(STT_PHRASE)
        );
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
    let mut cfg = S2sSessionConfig::new(S2sVendor::Openai);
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
    agent
        .start()
        .await
        .unwrap_or_else(|e| panic!("{ID} start failed: {e}"));
    let feeder = feed(&agent);

    let mut diag = Diag::new(24_000);
    let mut transcript = String::new();
    let mut finals = Finals::default();
    let mut partials = Finals::default();
    let mut ended = false;
    let deadline = Instant::now() + OVERALL;
    while Instant::now() < deadline && !(ended && finals.both()) {
        let Some(ev) = next_event(&mut events, &mut diag).await else {
            continue;
        };
        finals.record(&ev);
        partials.record_partial(&ev);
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
    diag.print(&format!("{ID} {}", model.unwrap_or("default")), &capture);
    let stopped = Instant::now();
    agent.stop().await.expect("stop");
    while let Ok(ev) = events.try_recv() {
        finals.record(&ev);
        partials.record_partial(&ev);
    }
    finals.print();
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
    if model.is_some_and(|m| m.starts_with("gpt-live")) {
        // Finals derived from the deltas: together they hold every fragment, in order.
        assert!(
            finals.user.concat() == partials.user.concat(),
            "user finals do not hold the full text"
        );
        assert!(
            finals.agent.concat() == partials.agent.concat(),
            "agent finals do not hold the full text"
        );
    }
    finals.assert_one_each();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s2s_openai_live_12_live() {
    answer_round(Some("gpt-live-1.2")).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s2s_openai_live_11_live() {
    answer_round(Some("gpt-live-1.1")).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s2s_openai_live_tool_live() {
    let Some(key) = live_key() else { return };
    let capture = Arc::new(Capture::default());
    let mut cfg = base_config(&key, Some("gpt-live-1.2"), TOOL_INSTRUCTIONS);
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

    let mut diag = Diag::new(24_000);
    let mut finals = Finals::default();
    let mut user_final_before_call = false;
    let mut called = false;
    let mut audio_at_result = None;
    let mut ended_after_result = false;
    let deadline = Instant::now() + OVERALL;
    while Instant::now() < deadline && !ended_after_result {
        let Some(ev) = next_event(&mut events, &mut diag).await else {
            continue;
        };
        finals.record(&ev);
        match ev.kind {
            RealtimeEventKind::ToolCall if !called => {
                called = true;
                user_final_before_call = !finals.user.is_empty();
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
    // AgentSpeakingEnd follows the vendor stream, but the writer plays agent audio in real time
    // (received runs seconds ahead of written). Give the writer a bounded window to play the
    // post-result audio before the agent is stopped, or the check below races playback.
    if let Some(at_result) = audio_at_result {
        let drain_deadline = Instant::now() + Duration::from_secs(10);
        while capture.voiced_ms() <= at_result && Instant::now() < drain_deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    feeder.abort();
    diag.print(&format!("{ID} tool"), &capture);
    agent.stop().await.expect("stop");
    while let Ok(ev) = events.try_recv() {
        finals.record(&ev);
    }
    finals.print();
    assert!(called, "no ToolCall event");
    assert!(
        ended_after_result,
        "no AgentSpeakingEnd after the tool result"
    );
    assert!(
        capture.voiced_ms() > audio_at_result.unwrap_or(0),
        "no agent audio after the tool result"
    );
    assert!(
        user_final_before_call,
        "no user transcript final before the tool call"
    );
    finals.assert_both();
    // The agent count stays open: a preamble and the answer can be two agent turns.
    assert_eq!(finals.user.len(), 1, "user transcript finals");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s2s_openai_realtime_live() {
    let Some(model) = node_webrtc_rust_voice_catalog::s2s_models("openai")
        .iter()
        .find(|m| m.starts_with("gpt-realtime"))
    else {
        println!("{ID} realtime live test skipped: no gpt-realtime model in the catalog");
        return;
    };
    answer_round(Some(model)).await;
}
