//! `begin_stt_hold` / `release_stt_hold` / `cancel_stt_hold` and `replay.maxAgeMs`.
//!
//! The recording STT keeps every PCM byte per model tag so tests can assert order (by sample
//! level), counts, and which model produced a final. Speech phases use distinct amplitudes.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bytes::Bytes;
use node_webrtc_rust_speech::config::{
    SttConfig, SttVendor, TtsConfig, TtsVendor, VadConfig, VoiceAgentConfig,
};
use node_webrtc_rust_speech::events::{SpeechEvent, SpeechEventKind};
use node_webrtc_rust_speech::pipeline::{
    FinalizeMode, SttOutput, SttProvider, SttTranscript, TtsProvider, VendorFactory,
};
use node_webrtc_rust_speech::stt_hold::{
    BeginSttHoldOptions, ReleaseSttHoldOptions, ReplayConfig, SttHoldMode,
};
use node_webrtc_rust_speech::{VendorRegistry, VoiceAgent};
use node_webrtc_rust_vendor_mock::MockFactory;
use tokio::sync::broadcast::Receiver;
use tokio::time::{sleep, Duration};

type Pcm = Arc<Mutex<Vec<u8>>>;

const LEVEL_A: i16 = i16::MAX / 3; // 10922
const LEVEL_B: i16 = i16::MAX / 2; // 16383
const SILENCE_FRAMES: usize = 16;
const LEVEL_C: i16 = i16::MAX / 4; // 8191

fn stereo_frame(level: i16) -> Vec<u8> {
    let mut pcm = Vec::with_capacity(3840);
    for _ in 0..960 {
        pcm.extend_from_slice(&level.to_le_bytes());
        pcm.extend_from_slice(&level.to_le_bytes());
    }
    pcm
}

struct RecordingStt {
    tag: String,
    pcm: Pcm,
    pending_final: bool,
    partial_sent: bool,
}

#[async_trait]
impl SttProvider for RecordingStt {
    fn vendor_name(&self) -> &'static str {
        "recording"
    }
    async fn start(&mut self) -> node_webrtc_rust_speech::SpeechResult<()> {
        self.partial_sent = false;
        Ok(())
    }
    async fn stop(&mut self) -> node_webrtc_rust_speech::SpeechResult<()> {
        Ok(())
    }
    async fn push_audio(&mut self, pcm: Bytes) -> node_webrtc_rust_speech::SpeechResult<()> {
        self.pcm.lock().unwrap().extend_from_slice(&pcm);
        Ok(())
    }
    async fn poll_transcript(
        &mut self,
    ) -> node_webrtc_rust_speech::SpeechResult<Option<SttTranscript>> {
        if self.pending_final {
            self.pending_final = false;
            return Ok(Some(SttTranscript::Final(format!("final-{}", self.tag))));
        }
        if !self.partial_sent && self.pcm.lock().unwrap().len() >= 1600 {
            self.partial_sent = true;
            return Ok(Some(SttTranscript::Partial(format!(
                "partial-{}",
                self.tag
            ))));
        }
        Ok(None)
    }
    async fn finalize_utterance(&mut self) -> node_webrtc_rust_speech::SpeechResult<()> {
        self.pending_final = true;
        Ok(())
    }
}

/// Emits one partial and never a vendor final.
struct NoFinalStt {
    sent: bool,
}

#[async_trait]
impl SttProvider for NoFinalStt {
    fn vendor_name(&self) -> &'static str {
        "nofinal"
    }
    async fn start(&mut self) -> node_webrtc_rust_speech::SpeechResult<()> {
        self.sent = false;
        Ok(())
    }
    async fn stop(&mut self) -> node_webrtc_rust_speech::SpeechResult<()> {
        Ok(())
    }
    async fn push_audio(&mut self, _pcm: Bytes) -> node_webrtc_rust_speech::SpeechResult<()> {
        Ok(())
    }
    async fn poll_transcript(
        &mut self,
    ) -> node_webrtc_rust_speech::SpeechResult<Option<SttTranscript>> {
        if self.sent {
            return Ok(None);
        }
        self.sent = true;
        Ok(Some(SttTranscript::Partial("hola buenos días".into())))
    }
    async fn finalize_utterance(&mut self) -> node_webrtc_rust_speech::SpeechResult<()> {
        Ok(())
    }
}

/// Test-controlled state shared by [`GatedStt`] and [`LateStt`].
struct Ctl {
    ready: tokio::sync::watch::Sender<bool>,
    log: Mutex<Vec<String>>,
    deliver_final: std::sync::atomic::AtomicBool,
    /// `DeferredStt::request_finalize` calls reached the backend.
    finalize_requests: std::sync::atomic::AtomicU32,
}

impl Default for Ctl {
    fn default() -> Self {
        Self {
            ready: tokio::sync::watch::channel(false).0,
            log: Mutex::new(Vec::new()),
            deliver_final: std::sync::atomic::AtomicBool::new(false),
            finalize_requests: std::sync::atomic::AtomicU32::new(0),
        }
    }
}

impl Ctl {
    fn note(&self, what: &str) {
        self.log.lock().unwrap().push(what.to_string());
    }
    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
}

/// `wait_ready` resolves only after the test flips `ctl.ready`; records call order.
struct GatedStt {
    ctl: Arc<Ctl>,
    pending_final: bool,
}

#[async_trait]
impl SttProvider for GatedStt {
    fn vendor_name(&self) -> &'static str {
        "gated"
    }
    async fn wait_ready(
        &mut self,
        timeout: Duration,
    ) -> node_webrtc_rust_speech::SpeechResult<bool> {
        self.ctl.note("wait_ready");
        let mut rx = self.ctl.ready.subscribe();
        let ready = matches!(
            tokio::time::timeout(timeout, rx.wait_for(|r| *r)).await,
            Ok(Ok(_))
        );
        self.ctl.note(if ready { "ready" } else { "timeout" });
        Ok(ready)
    }
    async fn start(&mut self) -> node_webrtc_rust_speech::SpeechResult<()> {
        Ok(())
    }
    async fn stop(&mut self) -> node_webrtc_rust_speech::SpeechResult<()> {
        Ok(())
    }
    async fn push_audio(&mut self, _pcm: Bytes) -> node_webrtc_rust_speech::SpeechResult<()> {
        self.ctl.note("push");
        Ok(())
    }
    async fn poll_transcript(
        &mut self,
    ) -> node_webrtc_rust_speech::SpeechResult<Option<SttTranscript>> {
        if self.pending_final {
            self.pending_final = false;
            return Ok(Some(SttTranscript::Final("final-gated".into())));
        }
        Ok(None)
    }
    async fn finalize_utterance(&mut self) -> node_webrtc_rust_speech::SpeechResult<()> {
        self.pending_final = true;
        Ok(())
    }
}

/// `finalize_utterance` returns at once; the final shows up only after the test sets
/// `ctl.deliver_final` (a slow backend whose final arrives after the release returned).
struct LateStt {
    ctl: Arc<Ctl>,
}

#[async_trait]
impl SttProvider for LateStt {
    fn vendor_name(&self) -> &'static str {
        "late"
    }
    async fn start(&mut self) -> node_webrtc_rust_speech::SpeechResult<()> {
        Ok(())
    }
    async fn stop(&mut self) -> node_webrtc_rust_speech::SpeechResult<()> {
        Ok(())
    }
    async fn push_audio(&mut self, _pcm: Bytes) -> node_webrtc_rust_speech::SpeechResult<()> {
        Ok(())
    }
    async fn poll_transcript(
        &mut self,
    ) -> node_webrtc_rust_speech::SpeechResult<Option<SttTranscript>> {
        if self
            .ctl
            .deliver_final
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Ok(Some(SttTranscript::Final("hola".into())));
        }
        Ok(None)
    }
    async fn finalize_utterance(&mut self) -> node_webrtc_rust_speech::SpeechResult<()> {
        Ok(())
    }
}

/// Deferred-finalize backend: after `request_finalize` the final (`"hola"`) and the finalize
/// marker only arrive once the test sets `ctl.deliver_final` (one final per request); until then the closing utterance
/// stays open on the vendor side (the vendor final is "still in flight").
struct DeferredStt {
    ctl: Arc<Ctl>,
    /// `request_finalize` calls not answered yet.
    pending: u32,
    final_sent: bool,
}

#[async_trait]
impl SttProvider for DeferredStt {
    fn vendor_name(&self) -> &'static str {
        "deferred"
    }
    async fn start(&mut self) -> node_webrtc_rust_speech::SpeechResult<()> {
        Ok(())
    }
    async fn stop(&mut self) -> node_webrtc_rust_speech::SpeechResult<()> {
        Ok(())
    }
    async fn push_audio(&mut self, _pcm: Bytes) -> node_webrtc_rust_speech::SpeechResult<()> {
        Ok(())
    }
    async fn poll_transcript(
        &mut self,
    ) -> node_webrtc_rust_speech::SpeechResult<Option<SttTranscript>> {
        Ok(None)
    }
    fn finalize_mode(&self) -> FinalizeMode {
        FinalizeMode::Deferred
    }
    async fn request_finalize(&mut self) -> node_webrtc_rust_speech::SpeechResult<()> {
        self.pending += 1;
        self.ctl
            .finalize_requests
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
    async fn poll_output(&mut self) -> node_webrtc_rust_speech::SpeechResult<Option<SttOutput>> {
        if self.pending == 0
            || !self
                .ctl
                .deliver_final
                .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Ok(None);
        }
        if !self.final_sent {
            self.final_sent = true;
            return Ok(Some(SttOutput::Transcript(SttTranscript::Final(
                "hola".into(),
            ))));
        }
        self.final_sent = false;
        self.pending -= 1;
        Ok(Some(SttOutput::FinalizeDone))
    }
}

#[derive(Default)]
struct RecordingFactory {
    by_tag: Mutex<HashMap<String, Pcm>>,
    ctl: Arc<Ctl>,
}

impl RecordingFactory {
    fn pcm(&self, tag: &str) -> Vec<u8> {
        self.by_tag
            .lock()
            .unwrap()
            .get(tag)
            .map(|p| p.lock().unwrap().clone())
            .unwrap_or_default()
    }
}

struct SharedFactory(Arc<RecordingFactory>);

impl VendorFactory for SharedFactory {
    fn create_stt(
        &self,
        config: &SttConfig,
    ) -> node_webrtc_rust_speech::SpeechResult<Box<dyn SttProvider>> {
        let tag = config.model.clone().unwrap_or_else(|| "default".into());
        if tag == "gated" {
            return Ok(Box::new(GatedStt {
                ctl: Arc::clone(&self.0.ctl),
                pending_final: false,
            }));
        }
        if tag == "late" {
            return Ok(Box::new(LateStt {
                ctl: Arc::clone(&self.0.ctl),
            }));
        }
        if tag == "deferred" {
            return Ok(Box::new(DeferredStt {
                ctl: Arc::clone(&self.0.ctl),
                pending: 0,
                final_sent: false,
            }));
        }
        if tag == "nofinal" {
            return Ok(Box::new(NoFinalStt { sent: false }));
        }
        let pcm = self
            .0
            .by_tag
            .lock()
            .unwrap()
            .entry(tag.clone())
            .or_default()
            .clone();
        Ok(Box::new(RecordingStt {
            tag,
            pcm,
            pending_final: false,
            partial_sent: false,
        }))
    }
    fn create_tts(
        &self,
        config: &TtsConfig,
    ) -> node_webrtc_rust_speech::SpeechResult<Box<dyn TtsProvider>> {
        MockFactory.create_tts(config)
    }
}

fn stt_config(model: &str, lang: &str) -> SttConfig {
    SttConfig {
        provider: SttVendor::Mock,
        model: Some(model.into()),
        model_path: None,
        language: Some(lang.into()),
        api_key: None,
        endpoint: None,
        transport: None,
    }
}

fn agent_config(
    replay: ReplayConfig,
    finalize_timeout_ms: Option<u32>,
    gate_stt: bool,
) -> VoiceAgentConfig {
    let mut vad = VadConfig::default();
    if let Some(ms) = finalize_timeout_ms {
        vad.utterance_finalize_timeout_ms = ms;
    }
    vad.enabled = true;
    vad.gate_stt = gate_stt;
    vad.min_silence_duration_ms = 200;
    vad.stt_gate_hold_ms = 100;
    VoiceAgentConfig {
        stt: Some(stt_config("a", "en")),
        tts: Some(TtsConfig {
            provider: TtsVendor::Mock,
            model: None,
            model_path: None,
            voice: None,
            api_key: None,
            endpoint: None,
            sentence_case: Default::default(),
            transport: None,
        }),
        vad,
        replay,
        ..Default::default()
    }
}

async fn start_agent(factory: &Arc<RecordingFactory>, replay: ReplayConfig) -> Arc<VoiceAgent> {
    start_agent_with(factory, replay, None, true).await
}

async fn start_agent_with(
    factory: &Arc<RecordingFactory>,
    replay: ReplayConfig,
    finalize_timeout_ms: Option<u32>,
    gate_stt: bool,
) -> Arc<VoiceAgent> {
    let mut registry = VendorRegistry::new();
    registry.register_stt(
        SttVendor::Mock,
        Arc::new(SharedFactory(Arc::clone(factory))),
    );
    registry.register_tts(TtsVendor::Mock, Arc::new(MockFactory));
    let agent = VoiceAgent::new(
        agent_config(replay, finalize_timeout_ms, gate_stt),
        Arc::new(registry),
    )
    .unwrap();
    let writer: node_webrtc_rust_speech::PcmWriter = Arc::new(|_p, _m| Ok(()));
    let reader: node_webrtc_rust_speech::PcmReader = Arc::new(|| Ok(None));
    agent.attach(reader, writer).await.unwrap();
    agent.start(None).await.unwrap();
    agent
}

async fn speech(agent: &Arc<VoiceAgent>, level: i16, frames: usize) {
    for _ in 0..frames {
        agent
            .process_inbound_pcm(Bytes::from(stereo_frame(level)), 20)
            .await
            .unwrap();
    }
    idle(agent).await;
}

/// Waits until the STT actor processed every command sent so far and the result pump emitted
/// the results (`process_inbound_pcm` no longer emits STT results inline).
async fn idle(agent: &Arc<VoiceAgent>) {
    assert!(
        agent.wait_stt_idle(Duration::from_secs(10)).await,
        "STT actor did not go idle"
    );
}

/// Silence long enough to close the utterance (VAD end, gate hold, endpoint tail, finalize).
async fn close_utterance(agent: &Arc<VoiceAgent>) {
    sleep(Duration::from_millis(50)).await;
    for _ in 0..80 {
        agent
            .process_inbound_pcm(Bytes::from(vec![0_u8; 3840]), 20)
            .await
            .unwrap();
    }
    sleep(Duration::from_millis(400)).await;
    idle(agent).await;
}

fn drain(rx: &mut Receiver<SpeechEvent>) -> Vec<SpeechEvent> {
    let mut out = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        out.push(ev);
    }
    out
}

/// Sample level (mean |s|) of each 20 ms (640 byte) segment.
fn levels(pcm: &[u8]) -> Vec<u32> {
    pcm.chunks(640)
        .map(|c| {
            let n = (c.len() / 2).max(1);
            let sum: u64 = c
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| i16::from_le_bytes([b[0], b[1]]).unsigned_abs() as u64)
                .sum();
            (sum / n as u64) as u32
        })
        .collect()
}

fn near(level: u32, target: i16) -> bool {
    let t = target as i64;
    (level as i64 - t).abs() < t / 5
}

fn finals(events: &[SpeechEvent]) -> Vec<&SpeechEvent> {
    events
        .iter()
        .filter(|e| e.kind == SpeechEventKind::UserSpeechFinal)
        .collect()
}

#[tokio::test]
async fn hold_open_utterance_blocks_old_stt_and_release_replays_in_order() {
    let factory = Arc::new(RecordingFactory::default());
    let agent = start_agent(&factory, ReplayConfig::default()).await;
    let mut rx = agent.subscribe_events();

    speech(&agent, LEVEL_A, 25).await;
    let a_pcm_at_hold = factory.pcm("a");
    let a_at_hold = a_pcm_at_hold.len();
    assert!(a_at_hold > 0, "old STT must have been fed before the hold");
    let utterance_id = drain(&mut rx)
        .iter()
        .find(|e| e.kind == SpeechEventKind::UserSpeakingStart)
        .and_then(|e| e.utterance_id.clone())
        .expect("speaking start");

    agent
        .begin_stt_hold(BeginSttHoldOptions::default())
        .await
        .unwrap();
    let started = drain(&mut rx);
    let hold_started = started
        .iter()
        .find(|e| e.kind == SpeechEventKind::SttHoldStarted)
        .expect("stt_hold_started");
    assert_eq!(hold_started.hold_mode.as_deref(), Some("buffer_replay"));
    assert!(
        hold_started.buffered_ms.unwrap_or(0) > 0,
        "open utterance seeded"
    );

    // Speech continues during the hold, then the utterance closes.
    speech(&agent, LEVEL_B, 30).await;
    close_utterance(&agent).await;
    let during = drain(&mut rx);
    assert!(
        finals(&during).is_empty(),
        "no old-STT final may be emitted while held: {during:?}"
    );
    assert!(
        during
            .iter()
            .all(|e| e.kind != SpeechEventKind::UserSpeechPartial),
        "no old-STT partial while held"
    );
    assert_eq!(
        factory.pcm("a").len(),
        a_at_hold,
        "old STT receives nothing after the hold started"
    );
    assert!(
        during
            .iter()
            .any(|e| e.kind == SpeechEventKind::UserSpeakingEnd),
        "VAD/user_speaking events keep flowing"
    );

    agent
        .update_stt_config(stt_config("b", "de"))
        .await
        .unwrap();
    agent
        .release_stt_hold(ReleaseSttHoldOptions { replay: true })
        .await
        .unwrap();

    let released = drain(&mut rx);
    let replay_finals: Vec<_> = finals(&released);
    assert_eq!(replay_finals.len(), 1, "{released:?}");
    assert_eq!(replay_finals[0].text.as_deref(), Some("final-b"));
    assert_eq!(replay_finals[0].replay, Some(true));
    assert_eq!(
        replay_finals[0].replaces_utterance_id.as_deref(),
        Some(utterance_id.as_str())
    );
    let ended = released
        .iter()
        .find(|e| e.kind == SpeechEventKind::SttHoldEnded)
        .expect("stt_hold_ended");
    assert_eq!(ended.hold_outcome.as_deref(), Some("released_replay"));
    assert_eq!(ended.dropped_ms, Some(0));
    assert!(ended.buffered_ms.unwrap() >= 600);

    // New STT got the open utterance + the speech that continued, in order, no gap.
    let b = levels(&factory.pcm("b"));
    let first_b = b.iter().position(|l| near(*l, LEVEL_B)).expect("B audio");
    assert!(
        b[..first_b].iter().filter(|l| near(**l, LEVEL_A)).count() + 2
            >= levels(&a_pcm_at_hold)
                .iter()
                .filter(|l| near(**l, LEVEL_A))
                .count(),
        "open-utterance audio replayed first: {b:?}"
    );
    assert!(
        b[first_b..].iter().filter(|l| near(**l, LEVEL_A)).count() == 0,
        "A audio must not reappear after B (no duplicate/reorder)"
    );
    assert!(
        b.iter().filter(|l| near(**l, LEVEL_B)).count() >= 28,
        "all held continuing speech replayed"
    );

    // Live audio after release follows the held audio on the same STT.
    let before_live = factory.pcm("b").len();
    speech(&agent, LEVEL_C, 30).await;
    close_utterance(&agent).await;
    let live = drain(&mut rx);
    let live_finals = finals(&live);
    assert_eq!(live_finals.len(), 1, "{live:?}");
    assert_eq!(live_finals[0].text.as_deref(), Some("final-b"));
    assert_ne!(live_finals[0].replay, Some(true));
    let b_after = factory.pcm("b");
    assert!(b_after.len() > before_live);
    let tail = levels(&b_after[before_live..]);
    assert!(tail.iter().any(|l| near(*l, LEVEL_C)));
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn first_utterance_mode_keeps_triggering_utterance_only() {
    let factory = Arc::new(RecordingFactory::default());
    let agent = start_agent(&factory, ReplayConfig::default()).await;
    let mut rx = agent.subscribe_events();

    agent
        .begin_stt_hold(BeginSttHoldOptions {
            mode: SttHoldMode::FirstUtterance,
            max_buffer_ms: None,
        })
        .await
        .unwrap();
    speech(&agent, LEVEL_A, 40).await;
    close_utterance(&agent).await;
    speech(&agent, LEVEL_B, 40).await;
    close_utterance(&agent).await;
    assert!(finals(&drain(&mut rx)).is_empty());
    assert_eq!(factory.pcm("a").len(), 0);

    agent
        .update_stt_config(stt_config("b", "de"))
        .await
        .unwrap();
    agent
        .release_stt_hold(ReleaseSttHoldOptions { replay: true })
        .await
        .unwrap();
    let released = drain(&mut rx);
    let ended = released
        .iter()
        .find(|e| e.kind == SpeechEventKind::SttHoldEnded)
        .unwrap();
    assert!(
        ended.dropped_ms.unwrap() >= 600,
        "later speech dropped: {ended:?}"
    );
    let b = levels(&factory.pcm("b"));
    assert!(b.iter().any(|l| near(*l, LEVEL_A)));
    assert!(
        b.iter().all(|l| !near(*l, LEVEL_B)),
        "second utterance must not be replayed in first_utterance mode"
    );
    assert_eq!(finals(&released).len(), 1);
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn buffer_cap_drops_oldest_and_reports() {
    let factory = Arc::new(RecordingFactory::default());
    let agent = start_agent(&factory, ReplayConfig::default()).await;
    let mut rx = agent.subscribe_events();

    agent
        .begin_stt_hold(BeginSttHoldOptions {
            mode: SttHoldMode::BufferReplay,
            max_buffer_ms: Some(200),
        })
        .await
        .unwrap();
    speech(&agent, LEVEL_A, 40).await;
    close_utterance(&agent).await;
    agent
        .update_stt_config(stt_config("b", "de"))
        .await
        .unwrap();
    agent
        .release_stt_hold(ReleaseSttHoldOptions { replay: true })
        .await
        .unwrap();
    let ev = drain(&mut rx);
    let ended = ev
        .iter()
        .find(|e| e.kind == SpeechEventKind::SttHoldEnded)
        .unwrap();
    assert!(ended.dropped_ms.unwrap() >= 500, "{ended:?}");
    assert!(ended.buffered_ms.unwrap() <= 200, "{ended:?}");
    assert!(factory.pcm("b").len() <= 200 * 32);
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn release_without_replay_drops_buffer() {
    let factory = Arc::new(RecordingFactory::default());
    let agent = start_agent(&factory, ReplayConfig::default()).await;
    let mut rx = agent.subscribe_events();
    agent
        .begin_stt_hold(BeginSttHoldOptions::default())
        .await
        .unwrap();
    speech(&agent, LEVEL_A, 40).await;
    close_utterance(&agent).await;
    agent
        .update_stt_config(stt_config("b", "de"))
        .await
        .unwrap();
    agent
        .release_stt_hold(ReleaseSttHoldOptions { replay: false })
        .await
        .unwrap();
    let ev = drain(&mut rx);
    assert!(finals(&ev).is_empty());
    assert_eq!(factory.pcm("b").len(), 0, "dropped buffer is not decoded");
    let ended = ev
        .iter()
        .find(|e| e.kind == SpeechEventKind::SttHoldEnded)
        .unwrap();
    assert_eq!(ended.hold_outcome.as_deref(), Some("released_drop"));
    assert!(agent
        .release_stt_hold(ReleaseSttHoldOptions { replay: false })
        .await
        .is_err());
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn cancel_feeds_buffered_audio_to_old_stt() {
    let factory = Arc::new(RecordingFactory::default());
    let agent = start_agent(&factory, ReplayConfig::default()).await;
    let mut rx = agent.subscribe_events();

    speech(&agent, LEVEL_A, 25).await;
    let a_at_hold = factory.pcm("a").len();
    agent
        .begin_stt_hold(BeginSttHoldOptions::default())
        .await
        .unwrap();
    speech(&agent, LEVEL_B, 30).await;
    close_utterance(&agent).await;
    drain(&mut rx);
    assert_eq!(factory.pcm("a").len(), a_at_hold);

    agent.cancel_stt_hold().await.unwrap();
    idle(&agent).await;
    let ev = drain(&mut rx);
    let a = levels(&factory.pcm("a"));
    assert!(
        factory.pcm("a").len() >= a_at_hold + 30 * 640,
        "old STT receives the held audio"
    );
    let first_b = a.iter().position(|l| near(*l, LEVEL_B)).unwrap();
    assert!(
        a[first_b..].iter().all(|l| !near(*l, LEVEL_A)),
        "order kept"
    );
    let f = finals(&ev);
    assert_eq!(f.len(), 1, "{ev:?}");
    assert_eq!(f[0].text.as_deref(), Some("final-a"));
    assert_ne!(f[0].replay, Some(true));
    let ended = ev
        .iter()
        .find(|e| e.kind == SpeechEventKind::SttHoldEnded)
        .unwrap();
    assert_eq!(ended.hold_outcome.as_deref(), Some("cancelled"));
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn hold_rejects_double_begin_and_replay_last() {
    let factory = Arc::new(RecordingFactory::default());
    let agent = start_agent(&factory, ReplayConfig::default()).await;
    agent
        .begin_stt_hold(BeginSttHoldOptions::default())
        .await
        .unwrap();
    assert!(agent
        .begin_stt_hold(BeginSttHoldOptions::default())
        .await
        .is_err());
    assert!(agent.replay_last_utterance().await.is_err());
    agent.cancel_stt_hold().await.unwrap();
    assert!(agent.cancel_stt_hold().await.is_err());
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn replay_max_age_is_configurable() {
    let factory = Arc::new(RecordingFactory::default());
    let agent = start_agent(
        &factory,
        ReplayConfig {
            max_age_ms: Some(100),
        },
    )
    .await;
    speech(&agent, LEVEL_A, 40).await;
    close_utterance(&agent).await;
    sleep(Duration::from_millis(300)).await;
    agent
        .update_stt_config(stt_config("b", "de"))
        .await
        .unwrap();
    let err = agent.replay_last_utterance().await.unwrap_err();
    assert!(err.to_string().contains("too old"), "{err}");
    agent.stop().await.unwrap();

    // Default (10 s) still replays a utterance that is 700 ms old.
    let factory = Arc::new(RecordingFactory::default());
    let agent = start_agent(&factory, ReplayConfig::default()).await;
    speech(&agent, LEVEL_A, 40).await;
    close_utterance(&agent).await;
    sleep(Duration::from_millis(300)).await;
    agent
        .update_stt_config(stt_config("b", "de"))
        .await
        .unwrap();
    agent.replay_last_utterance().await.unwrap();
    agent.stop().await.unwrap();
}

/// Hold begins while an utterance is open; the swapped-to STT never yields a vendor `Final`
/// (only a partial), so the final is produced by the fallback at `path`.
async fn held_replay_without_vendor_final(finalize_fast: bool) -> Vec<SpeechEvent> {
    let factory = Arc::new(RecordingFactory::default());
    let agent = start_agent_with(&factory, ReplayConfig::default(), Some(300), finalize_fast).await;
    let mut rx = agent.subscribe_events();

    speech(&agent, LEVEL_A, 25).await;
    agent
        .begin_stt_hold(BeginSttHoldOptions::default())
        .await
        .unwrap();
    speech(&agent, LEVEL_B, 5).await;
    agent
        .update_stt_config(stt_config("nofinal", "es"))
        .await
        .unwrap();
    drain(&mut rx);
    agent
        .release_stt_hold(ReleaseSttHoldOptions { replay: true })
        .await
        .unwrap();
    if finalize_fast {
        close_utterance(&agent).await;
    } else {
        // Ungated STT: ending VAD speech arms the finalize timer directly (no gate hold), and
        // once PCM stops only the wall-clock finalize timeout can close the utterance.
        speech(&agent, LEVEL_B, 3).await;
        for _ in 0..SILENCE_FRAMES {
            agent
                .process_inbound_pcm(Bytes::from(vec![0_u8; 3840]), 20)
                .await
                .unwrap();
        }
        // The wall-clock C2 timeout (1500 ms after PCM stopped) closes the utterance, and its
        // fallback final is emitted by the STT result task one hop later. Wait for that final
        // (bounded) instead of reading after a fixed sleep, which was a race under CPU load.
        let mut events = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while finals(&events).is_empty() && tokio::time::Instant::now() < deadline {
            sleep(Duration::from_millis(20)).await;
            events.extend(drain(&mut rx));
        }
        events.extend(drain(&mut rx));
        agent.stop().await.unwrap();
        return events;
    }
    let events = drain(&mut rx);
    agent.stop().await.unwrap();
    events
}

#[tokio::test]
async fn held_replay_final_via_last_partial_fallback_is_flagged_replay() {
    let events = held_replay_without_vendor_final(true).await;
    let all = finals(&events);
    assert_eq!(all.len(), 1, "{events:?}");
    assert_eq!(all[0].replay, Some(true), "{events:?}");
    assert_eq!(all[0].text.as_deref(), Some("hola buenos días"));
}

#[tokio::test]
async fn held_replay_final_via_forced_close_is_flagged_replay() {
    let events = held_replay_without_vendor_final(false).await;
    let all = finals(&events);
    assert_eq!(all.len(), 1, "{events:?}");
    assert_eq!(all[0].replay, Some(true), "{events:?}");
    assert_eq!(all[0].text.as_deref(), Some("hola buenos días"));
}

#[tokio::test]
async fn release_replay_after_original_final_keeps_replaces_id() {
    let factory = Arc::new(RecordingFactory::default());
    let agent = start_agent(&factory, ReplayConfig::default()).await;
    let mut rx = agent.subscribe_events();

    speech(&agent, LEVEL_A, 25).await;
    let utterance_id = drain(&mut rx)
        .iter()
        .find(|e| e.kind == SpeechEventKind::UserSpeakingStart)
        .and_then(|e| e.utterance_id.clone())
        .expect("speaking start");
    agent
        .begin_stt_hold(BeginSttHoldOptions::default())
        .await
        .unwrap();
    agent
        .update_stt_config(stt_config("b", "de"))
        .await
        .unwrap();
    agent
        .release_stt_hold(ReleaseSttHoldOptions { replay: true })
        .await
        .unwrap();
    speech(&agent, LEVEL_A, 5).await;
    close_utterance(&agent).await;

    let events = drain(&mut rx);
    let all = finals(&events);
    assert_eq!(all.len(), 1, "{events:?}");
    assert_eq!(all[0].replay, Some(true));
    assert_eq!(
        all[0].replaces_utterance_id.as_deref(),
        Some(utterance_id.as_str())
    );
    agent.stop().await.unwrap();
}

/// Hold over a whole utterance, then swap to the STT tagged `model` (not yet released).
async fn held_agent_with_new_stt(
    factory: &Arc<RecordingFactory>,
    model: &str,
    gate_stt: bool,
) -> (Arc<VoiceAgent>, Receiver<SpeechEvent>) {
    let agent = start_agent_with(factory, ReplayConfig::default(), None, gate_stt).await;
    let mut rx = agent.subscribe_events();
    speech(&agent, LEVEL_A, 25).await;
    agent
        .begin_stt_hold(BeginSttHoldOptions::default())
        .await
        .unwrap();
    speech(&agent, LEVEL_B, 30).await;
    close_utterance(&agent).await;
    agent
        .update_stt_config(stt_config(model, "es"))
        .await
        .unwrap();
    drain(&mut rx);
    (agent, rx)
}

#[tokio::test]
async fn held_replay_waits_for_stt_ready() {
    let factory = Arc::new(RecordingFactory::default());
    let (agent, mut rx) = held_agent_with_new_stt(&factory, "gated", true).await;
    let releasing = {
        let agent = Arc::clone(&agent);
        tokio::spawn(async move {
            agent
                .release_stt_hold(ReleaseSttHoldOptions { replay: true })
                .await
        })
    };
    sleep(Duration::from_millis(150)).await;
    assert_eq!(factory.ctl.log(), vec!["wait_ready"], "no PCM before ready");
    assert!(!releasing.is_finished(), "release must wait for readiness");

    factory.ctl.ready.send(true).unwrap();
    releasing.await.unwrap().unwrap();

    let log = factory.ctl.log();
    assert_eq!(&log[..3], ["wait_ready", "ready", "push"], "{log:?}");
    let events = drain(&mut rx);
    let all = finals(&events);
    assert_eq!(all.len(), 1, "{events:?}");
    assert_eq!(all[0].replay, Some(true), "{events:?}");
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn replay_ready_wait_times_out_and_continues() {
    let factory = Arc::new(RecordingFactory::default());
    let (agent, mut rx) = held_agent_with_new_stt(&factory, "gated", true).await;
    agent.set_stt_ready_wait_ms(200);
    agent
        .release_stt_hold(ReleaseSttHoldOptions { replay: true })
        .await
        .unwrap();

    let log = factory.ctl.log();
    assert_eq!(&log[..3], ["wait_ready", "timeout", "push"], "{log:?}");
    let events = drain(&mut rx);
    let all = finals(&events);
    assert_eq!(all.len(), 1, "{events:?}");
    assert_eq!(all[0].replay, Some(true), "{events:?}");
    agent.stop().await.unwrap();
}

/// Release with a backend that yields no final in time, then deliver `Final("hola")` through the
/// live path after `delay`. Returns the events seen after the delivery.
async fn late_final_events(delay: Duration) -> Vec<SpeechEvent> {
    let factory = Arc::new(RecordingFactory::default());
    let (agent, mut rx) = held_agent_with_new_stt(&factory, "late", false).await;
    agent
        .release_stt_hold(ReleaseSttHoldOptions { replay: true })
        .await
        .unwrap();
    let released = drain(&mut rx);
    assert!(finals(&released).is_empty(), "{released:?}");

    tokio::time::advance(delay).await;
    factory
        .ctl
        .deliver_final
        .store(true, std::sync::atomic::Ordering::SeqCst);
    for _ in 0..5 {
        agent
            .process_inbound_pcm(Bytes::from(vec![0_u8; 3840]), 20)
            .await
            .unwrap();
    }
    idle(&agent).await;
    let events = drain(&mut rx);
    agent.stop().await.unwrap();
    events
}

#[tokio::test(start_paused = true)]
async fn late_final_after_held_replay_is_flagged_replay() {
    let events = late_final_events(Duration::from_secs(1)).await;
    let all = finals(&events);
    assert_eq!(all.len(), 1, "{events:?}");
    assert_eq!(all[0].text.as_deref(), Some("hola"));
    assert_eq!(all[0].replay, Some(true), "{events:?}");
}

#[tokio::test(start_paused = true)]
async fn stale_replay_context_does_not_flag_later_utterance() {
    let events = late_final_events(Duration::from_secs(16)).await;
    let all = finals(&events);
    assert_eq!(all.len(), 1, "{events:?}");
    assert_eq!(all[0].text.as_deref(), Some("hola"));
    assert_eq!(all[0].replay, None, "{events:?}");
}

/// Old STT is the `deferred` backend (its final only arrives when the test sets
/// `ctl.deliver_final`). One utterance is spoken and closed; the vendor final is still pending.
/// Returns the agent, its event receiver and the closed utterance's id.
/// Waits until the old STT backend received `n` finalize requests (the close reached it).
async fn wait_finalize_requests(factory: &Arc<RecordingFactory>, n: u32) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while factory
        .ctl
        .finalize_requests
        .load(std::sync::atomic::Ordering::SeqCst)
        < n
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "finalize request {n} did not reach the STT"
        );
        sleep(Duration::from_millis(10)).await;
    }
}

/// `begin_stt_hold` on a closed utterance awaiting its final; asserts the hold took the seed
/// (so a late close cannot silently move a test onto the open-utterance path).
async fn begin_hold_with_seed(agent: &Arc<VoiceAgent>, rx: &mut Receiver<SpeechEvent>) {
    agent
        .begin_stt_hold(BeginSttHoldOptions::default())
        .await
        .unwrap();
    let events = drain(rx);
    let started = events
        .iter()
        .find(|e| e.kind == SpeechEventKind::SttHoldStarted)
        .expect("stt_hold_started");
    assert!(
        started.buffered_ms.unwrap_or(0) > 0,
        "hold must be seeded from the closed utterance: {events:?}"
    );
}

async fn closed_utterance_awaiting_final(
    factory: &Arc<RecordingFactory>,
) -> (Arc<VoiceAgent>, Receiver<SpeechEvent>, String) {
    // A long finalize timeout keeps the forced close from ending the utterance on its own.
    let agent = start_agent_with(factory, ReplayConfig::default(), Some(60_000), true).await;
    agent
        .update_stt_config(stt_config("deferred", "en"))
        .await
        .unwrap();
    let mut rx = agent.subscribe_events();
    speech(&agent, LEVEL_A, 25).await;
    // Like `close_utterance` without `idle`: the STT actor's barrier would wait for the
    // outstanding finalize, which is exactly what stays pending here.
    sleep(Duration::from_millis(50)).await;
    for _ in 0..80 {
        agent
            .process_inbound_pcm(Bytes::from(vec![0_u8; 3840]), 20)
            .await
            .unwrap();
    }
    wait_finalize_requests(factory, 1).await;
    let events = drain(&mut rx);
    let utterance_id = events
        .iter()
        .find(|e| e.kind == SpeechEventKind::UserSpeakingStart)
        .and_then(|e| e.utterance_id.clone())
        .expect("speaking start");
    assert!(
        finals(&events).is_empty(),
        "vendor final must still be pending: {events:?}"
    );
    (agent, rx, utterance_id)
}

#[tokio::test]
async fn hold_after_close_before_final_replays_closed_utterance() {
    let factory = Arc::new(RecordingFactory::default());
    let (agent, mut rx, utterance_id) = closed_utterance_awaiting_final(&factory).await;

    agent
        .begin_stt_hold(BeginSttHoldOptions::default())
        .await
        .unwrap();
    let started = drain(&mut rx);
    let hold_started = started
        .iter()
        .find(|e| e.kind == SpeechEventKind::SttHoldStarted)
        .expect("stt_hold_started");
    assert!(
        hold_started.buffered_ms.unwrap_or(0) > 0,
        "hold must take over the closing utterance's audio: {started:?}"
    );
    // The old model's final lands while held: it must be ignored.
    factory
        .ctl
        .deliver_final
        .store(true, std::sync::atomic::Ordering::SeqCst);
    idle(&agent).await;

    agent
        .update_stt_config(stt_config("b", "es"))
        .await
        .unwrap();
    agent
        .release_stt_hold(ReleaseSttHoldOptions { replay: true })
        .await
        .unwrap();
    idle(&agent).await;

    let events = drain(&mut rx);
    let all = finals(&events);
    assert_eq!(all.len(), 1, "{events:?}");
    assert_eq!(all[0].replay, Some(true), "{events:?}");
    assert_eq!(
        all[0].replaces_utterance_id.as_deref(),
        Some(utterance_id.as_str())
    );
    assert_eq!(all[0].text.as_deref(), Some("final-b"), "{events:?}");
    assert!(
        !events
            .iter()
            .any(|e| e.kind == SpeechEventKind::UserSttNotFound
                && e.utterance_id.as_deref() == Some(utterance_id.as_str())),
        "no user_stt_not_found for the closed utterance: {events:?}"
    );
    let fed = levels(&factory.pcm("b"));
    let spoken = fed.iter().filter(|l| near(**l, LEVEL_A)).count();
    assert!(spoken >= 20, "new STT receives the spoken frames: {fed:?}");
    assert!(
        fed.iter().all(|l| !near(*l, LEVEL_B) && !near(*l, LEVEL_C)),
        "only the closed utterance's audio: {fed:?}"
    );
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn hold_after_closed_final_seeds_nothing() {
    let factory = Arc::new(RecordingFactory::default());
    let (agent, mut rx, _utterance_id) = closed_utterance_awaiting_final(&factory).await;
    factory
        .ctl
        .deliver_final
        .store(true, std::sync::atomic::Ordering::SeqCst);
    for _ in 0..5 {
        agent
            .process_inbound_pcm(Bytes::from(vec![0_u8; 3840]), 20)
            .await
            .unwrap();
    }
    idle(&agent).await;
    let before = drain(&mut rx);
    assert_eq!(finals(&before).len(), 1, "{before:?}");

    agent
        .begin_stt_hold(BeginSttHoldOptions::default())
        .await
        .unwrap();
    agent
        .update_stt_config(stt_config("b", "es"))
        .await
        .unwrap();
    agent
        .release_stt_hold(ReleaseSttHoldOptions { replay: true })
        .await
        .unwrap();
    idle(&agent).await;
    let events = drain(&mut rx);
    let hold_started = events
        .iter()
        .find(|e| e.kind == SpeechEventKind::SttHoldStarted)
        .expect("stt_hold_started");
    assert_eq!(hold_started.buffered_ms, Some(0), "{events:?}");
    assert!(finals(&events).is_empty(), "{events:?}");
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn cancel_after_close_before_final_finalizes_on_old_stt() {
    let factory = Arc::new(RecordingFactory::default());
    let (agent, mut rx, utterance_id) = closed_utterance_awaiting_final(&factory).await;
    begin_hold_with_seed(&agent, &mut rx).await;
    // The old STT answers the original finalize while held (ignored), then answers the
    // finalize of the re-fed audio after the cancel.
    factory
        .ctl
        .deliver_final
        .store(true, std::sync::atomic::Ordering::SeqCst);
    // The barrier returns once the old STT answered the original finalize (ignored while held).
    idle(&agent).await;
    agent.cancel_stt_hold().await.unwrap();
    idle(&agent).await;

    let events = drain(&mut rx);
    let all = finals(&events);
    assert_eq!(all.len(), 1, "{events:?}");
    assert_eq!(all[0].text.as_deref(), Some("hola"));
    // The original's final was ignored while held, so the seed is re-fed to the old STT under a
    // Replay record of the closed utterance: its final is flagged `replay: true`.
    assert_eq!(all[0].replay, Some(true), "{events:?}");
    assert_eq!(
        all[0].replaces_utterance_id.as_deref(),
        Some(utterance_id.as_str()),
        "{events:?}"
    );
    assert_eq!(
        factory
            .ctl
            .finalize_requests
            .load(std::sync::atomic::Ordering::SeqCst),
        2,
        "original finalize plus the re-fed seed's"
    );
    let ended = events
        .iter()
        .find(|e| e.kind == SpeechEventKind::SttHoldEnded)
        .expect("stt_hold_ended");
    assert_eq!(ended.hold_outcome.as_deref(), Some("cancelled"));
    assert!(ended.buffered_ms.unwrap_or(0) > 0, "{events:?}");
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn cancel_with_original_final_still_pending_emits_one_final() {
    let factory = Arc::new(RecordingFactory::default());
    let (agent, mut rx, utterance_id) = closed_utterance_awaiting_final(&factory).await;
    begin_hold_with_seed(&agent, &mut rx).await;
    // The original final has not come yet: after the cancel the old STT still delivers it, so
    // the seed must not be re-fed and finalized a second time.
    agent.cancel_stt_hold().await.unwrap();
    factory
        .ctl
        .deliver_final
        .store(true, std::sync::atomic::Ordering::SeqCst);
    idle(&agent).await;

    let events = drain(&mut rx);
    let all = finals(&events);
    assert_eq!(all.len(), 1, "{events:?}");
    assert_eq!(all[0].text.as_deref(), Some("hola"));
    assert_ne!(
        all[0].replay,
        Some(true),
        "the original's own final: {events:?}"
    );
    assert_eq!(
        all[0].utterance_id.as_deref(),
        Some(utterance_id.as_str()),
        "{events:?}"
    );
    assert_eq!(
        factory
            .ctl
            .finalize_requests
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "no second finalize with the seed audio"
    );
    let ended = events
        .iter()
        .find(|e| e.kind == SpeechEventKind::SttHoldEnded)
        .expect("stt_hold_ended");
    assert_eq!(ended.hold_outcome.as_deref(), Some("cancelled"));
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn release_without_swap_with_original_final_pending_emits_one_final() {
    let factory = Arc::new(RecordingFactory::default());
    let (agent, mut rx, utterance_id) = closed_utterance_awaiting_final(&factory).await;
    begin_hold_with_seed(&agent, &mut rx).await;
    // No swap: the old STT stays in place and still owes the original final.
    agent
        .release_stt_hold(ReleaseSttHoldOptions { replay: true })
        .await
        .unwrap();
    factory
        .ctl
        .deliver_final
        .store(true, std::sync::atomic::Ordering::SeqCst);
    idle(&agent).await;

    let events = drain(&mut rx);
    let all = finals(&events);
    assert_eq!(all.len(), 1, "{events:?}");
    assert_eq!(all[0].text.as_deref(), Some("hola"));
    assert_ne!(
        all[0].replay,
        Some(true),
        "the original's own final: {events:?}"
    );
    assert_eq!(
        all[0].utterance_id.as_deref(),
        Some(utterance_id.as_str()),
        "{events:?}"
    );
    assert_eq!(
        factory
            .ctl
            .finalize_requests
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "no second finalize with the seed audio"
    );
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn release_without_swap_seed_left_out_later_audio_replaces_nothing() {
    let factory = Arc::new(RecordingFactory::default());
    let (agent, mut rx, utterance_id) = closed_utterance_awaiting_final(&factory).await;
    begin_hold_with_seed(&agent, &mut rx).await;
    // A second utterance is spoken and closed while held (no `idle`: the original finalize is
    // still outstanding and would hold the barrier).
    for _ in 0..30 {
        agent
            .process_inbound_pcm(Bytes::from(stereo_frame(LEVEL_B)), 20)
            .await
            .unwrap();
    }
    sleep(Duration::from_millis(50)).await;
    for _ in 0..80 {
        agent
            .process_inbound_pcm(Bytes::from(vec![0_u8; 3840]), 20)
            .await
            .unwrap();
    }
    // The second close must happen while held, before the release: wait for its speaking end.
    let mut seen = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        seen.extend(drain(&mut rx));
        if seen.iter().any(|e| {
            e.kind == SpeechEventKind::UserSpeakingEnd
                && e.utterance_id.as_deref() != Some(utterance_id.as_str())
        }) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "second utterance did not end while held: {seen:?}"
        );
        sleep(Duration::from_millis(10)).await;
    }
    let releasing = {
        let agent = Arc::clone(&agent);
        tokio::spawn(async move {
            agent
                .release_stt_hold(ReleaseSttHoldOptions { replay: true })
                .await
        })
    };
    // The release feeds only the later audio and ends it: second finalize request.
    wait_finalize_requests(&factory, 2).await;
    factory
        .ctl
        .deliver_final
        .store(true, std::sync::atomic::Ordering::SeqCst);
    releasing.await.unwrap().unwrap();
    idle(&agent).await;

    seen.extend(drain(&mut rx));
    let events = seen;
    let all = finals(&events);
    assert_eq!(all.len(), 2, "{events:?}");
    let original = all
        .iter()
        .find(|e| e.utterance_id.as_deref() == Some(utterance_id.as_str()))
        .expect("the original's final");
    assert_ne!(original.replay, Some(true), "{events:?}");
    let replayed = all
        .iter()
        .find(|e| e.replay == Some(true))
        .expect("the replay final");
    assert_eq!(replayed.replaces_utterance_id, None, "{events:?}");
    agent.stop().await.unwrap();
}

fn ended_outcome(events: &[SpeechEvent]) -> Option<String> {
    events
        .iter()
        .find(|e| e.kind == SpeechEventKind::SttHoldEnded)
        .and_then(|e| e.hold_outcome.clone())
}

#[tokio::test]
async fn release_with_nothing_held_reports_empty() {
    let factory = Arc::new(RecordingFactory::default());
    let agent = start_agent(&factory, ReplayConfig::default()).await;
    let mut rx = agent.subscribe_events();
    agent
        .begin_stt_hold(BeginSttHoldOptions::default())
        .await
        .unwrap();
    agent
        .update_stt_config(stt_config("b", "es"))
        .await
        .unwrap();
    drain(&mut rx);
    let released = agent
        .release_stt_hold(ReleaseSttHoldOptions { replay: true })
        .await
        .unwrap();
    assert_eq!(released.outcome, "released_empty");
    assert_eq!(released.buffered_ms, 0);
    idle(&agent).await;
    let events = drain(&mut rx);
    assert!(finals(&events).is_empty(), "{events:?}");
    assert_eq!(ended_outcome(&events).as_deref(), Some("released_empty"));
    assert_eq!(factory.pcm("b").len(), 0);
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn hold_begun_in_silence_then_speech_reports_replay() {
    let factory = Arc::new(RecordingFactory::default());
    let agent = start_agent(&factory, ReplayConfig::default()).await;
    let mut rx = agent.subscribe_events();
    agent
        .begin_stt_hold(BeginSttHoldOptions::default())
        .await
        .unwrap();
    speech(&agent, LEVEL_A, 30).await;
    close_utterance(&agent).await;
    agent
        .update_stt_config(stt_config("b", "es"))
        .await
        .unwrap();
    drain(&mut rx);
    let released = agent
        .release_stt_hold(ReleaseSttHoldOptions { replay: true })
        .await
        .unwrap();
    assert_eq!(released.outcome, "released_replay");
    assert!(released.buffered_ms > 0);
    idle(&agent).await;
    let events = drain(&mut rx);
    let all = finals(&events);
    assert_eq!(all.len(), 1, "{events:?}");
    assert_eq!(all[0].replay, Some(true), "{events:?}");
    assert_eq!(ended_outcome(&events).as_deref(), Some("released_replay"));
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn release_without_replay_reports_drop() {
    let factory = Arc::new(RecordingFactory::default());
    let agent = start_agent(&factory, ReplayConfig::default()).await;
    agent
        .begin_stt_hold(BeginSttHoldOptions::default())
        .await
        .unwrap();
    let released = agent
        .release_stt_hold(ReleaseSttHoldOptions { replay: false })
        .await
        .unwrap();
    assert_eq!(released.outcome, "released_drop");
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn release_with_only_a_left_out_seed_reports_empty() {
    let factory = Arc::new(RecordingFactory::default());
    let (agent, mut rx, _utterance_id) = closed_utterance_awaiting_final(&factory).await;
    begin_hold_with_seed(&agent, &mut rx).await;
    // No swap, nothing new spoken: the seed is left out (the original final is still owed), so
    // nothing is replayed.
    let released = agent
        .release_stt_hold(ReleaseSttHoldOptions { replay: true })
        .await
        .unwrap();
    assert_eq!(released.outcome, "released_empty");
    assert_eq!(released.buffered_ms, 0);
    let events = drain(&mut rx);
    assert_eq!(ended_outcome(&events).as_deref(), Some("released_empty"));
    factory
        .ctl
        .deliver_final
        .store(true, std::sync::atomic::Ordering::SeqCst);
    idle(&agent).await;
    let events = drain(&mut rx);
    let all = finals(&events);
    assert_eq!(all.len(), 1, "the original's own final: {events:?}");
    assert_ne!(all[0].replay, Some(true), "{events:?}");
    agent.stop().await.unwrap();
}
