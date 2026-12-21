//! Speaker gate: enrollment, verdict-gated barge-in, tagged finals, fail-open bounds.
//!
//! A fake `SpeakerEmbedder` returns scripted vectors (cosine decides caller / other), so the tests
//! cover the agent wiring, not the model. The Sherpa model has its own gated tests.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use bytes::Bytes;
use node_webrtc_rust_speech::config::{
    SpeakerGateBargeIn, SpeakerGateConfig, SpeakerGateUpdate, SpeakerMismatchAction, SttVendor,
    TtsConfig, TtsVendor, VadConfig, VoiceAgentConfig,
};
use node_webrtc_rust_speech::events::{SpeechEvent, SpeechEventKind};
use node_webrtc_rust_speech::pipeline::{
    SpeakerEmbedder, SttProvider, SttTranscript, VendorFactory,
};
use node_webrtc_rust_speech::speaker_gate::{
    recheck_barge_earliest_ms, Outcome, SpeakerGate, Verdict, DEFAULT_RECHECK_MAX_WINDOWS,
};
use node_webrtc_rust_speech::stt_hold::{BeginSttHoldOptions, ReleaseSttHoldOptions};
use node_webrtc_rust_speech::{PcmWriter, SpeechResult, VendorRegistry, VoiceAgent};
use node_webrtc_rust_vendor_mock::MockFactory;
use tokio::sync::{broadcast, Notify};
use tokio::time::{sleep, Duration};

const REF: [f32; 4] = [0.9, 0.1, 0.2, 0.3];
const OTHER: [f32; 4] = [-0.2, 0.9, -0.3, 0.1];

fn loud_stereo_frame() -> Vec<u8> {
    let mut pcm = Vec::with_capacity(3840);
    for _ in 0..960 {
        pcm.extend_from_slice(&(i16::MAX / 3).to_le_bytes());
        pcm.extend_from_slice(&(i16::MAX / 3).to_le_bytes());
    }
    pcm
}

fn silent_stereo_frame() -> Vec<u8> {
    vec![0_u8; 3840]
}

// ---- fake embedder -------------------------------------------------------------------------

#[derive(Clone)]
enum Behavior {
    Vector(Vec<f32>),
    /// `embed` never settles.
    Pending,
    /// `embed` fails.
    Fail,
    /// `embed` returns no embedding.
    Empty,
    /// `embed` settles with the vector once the notify fires. Release it with `notify_one`, which
    /// keeps a permit when `embed` has not started waiting yet (a `notify_waiters` sent before the
    /// verifier reaches `embed` is lost, and the check then times out).
    WaitFor(Arc<Notify>, Vec<f32>),
    /// Like `WaitFor`, but settles with no embedding (an enrollment that does not enroll).
    WaitForEmpty(Arc<Notify>),
}

struct FakeEmbedder {
    default: Arc<Mutex<Behavior>>,
    queue: Arc<Mutex<VecDeque<Behavior>>>,
    /// Byte length of every clip passed to `embed`, in call order.
    lens: Arc<Mutex<Vec<usize>>>,
}

#[async_trait]
impl SpeakerEmbedder for FakeEmbedder {
    async fn embed(&self, pcm: Bytes, _rate: u32) -> SpeechResult<Option<Vec<f32>>> {
        self.lens.lock().unwrap().push(pcm.len());
        let next = self.queue.lock().unwrap().pop_front();
        let behavior = next.unwrap_or_else(|| self.default.lock().unwrap().clone());
        match behavior {
            Behavior::Vector(v) => Ok(Some(v)),
            Behavior::Pending => std::future::pending().await,
            Behavior::Fail => Err(node_webrtc_rust_speech::error::SpeechError::Config(
                "fake embed failure".into(),
            )),
            Behavior::Empty => Ok(None),
            Behavior::WaitFor(n, v) => {
                n.notified().await;
                Ok(Some(v))
            }
            Behavior::WaitForEmpty(n) => {
                n.notified().await;
                Ok(None)
            }
        }
    }
}

#[derive(Default)]
struct Script {
    final_on_finalize: Option<String>,
    /// Handed out once by the next `poll_transcript` as a partial.
    partial_next: Option<String>,
    /// With `partial_next`: hand it out only after audio was pushed since it was scripted, so it
    /// belongs to the stream that receives the current speech (not a closing earlier one).
    partial_after_audio: bool,
    /// Number of `finalize_utterance` calls so far. A test that changes `final_on_finalize`
    /// for the next utterance waits on this first: the fake reads the text when the agent
    /// finalizes, which can be after the earlier utterance's last frame was fed.
    finalize_calls: usize,
}

struct ScriptedStt {
    script: Arc<Mutex<Script>>,
    queue: VecDeque<SttTranscript>,
}

#[async_trait]
impl SttProvider for ScriptedStt {
    fn vendor_name(&self) -> &'static str {
        "scripted-speaker-gate"
    }
    async fn start(&mut self) -> SpeechResult<()> {
        Ok(())
    }
    async fn stop(&mut self) -> SpeechResult<()> {
        Ok(())
    }
    async fn push_audio(&mut self, _pcm: Bytes) -> SpeechResult<()> {
        self.script.lock().unwrap().partial_after_audio = false;
        Ok(())
    }
    async fn poll_transcript(&mut self) -> SpeechResult<Option<SttTranscript>> {
        {
            let mut script = self.script.lock().unwrap();
            if !script.partial_after_audio {
                if let Some(text) = script.partial_next.take() {
                    return Ok(Some(SttTranscript::Partial(text)));
                }
            }
        }
        Ok(self.queue.pop_front())
    }
    async fn finalize_utterance(&mut self) -> SpeechResult<()> {
        let text = {
            let mut script = self.script.lock().unwrap();
            script.finalize_calls += 1;
            script.final_on_finalize.clone()
        };
        if let Some(text) = text {
            self.queue.push_back(SttTranscript::Final(text));
        }
        Ok(())
    }
}

/// Test hook for the runtime model load: while a receiver is set, the next
/// `create_speaker_embedder` takes it and blocks until a message arrives or the sender drops.
type LoadBlock = Arc<Mutex<Option<std::sync::mpsc::Receiver<()>>>>;

struct GateFactory {
    load_block: LoadBlock,
    load_calls: Arc<Mutex<usize>>,
    script: Arc<Mutex<Script>>,
    default: Arc<Mutex<Behavior>>,
    queue: Arc<Mutex<VecDeque<Behavior>>>,
    lens: Arc<Mutex<Vec<usize>>>,
}

impl VendorFactory for GateFactory {
    fn create_stt(
        &self,
        _config: &node_webrtc_rust_speech::SttConfig,
    ) -> SpeechResult<Box<dyn SttProvider>> {
        Ok(Box::new(ScriptedStt {
            script: Arc::clone(&self.script),
            queue: VecDeque::new(),
        }))
    }
    fn create_tts(
        &self,
        config: &TtsConfig,
    ) -> SpeechResult<Box<dyn node_webrtc_rust_speech::TtsProvider>> {
        MockFactory.create_tts(config)
    }
    fn create_speaker_embedder(
        &self,
        _config: &SpeakerGateConfig,
    ) -> SpeechResult<Option<Box<dyn SpeakerEmbedder>>> {
        *self.load_calls.lock().unwrap() += 1;
        let block = self.load_block.lock().unwrap().take();
        if let Some(rx) = block {
            let _ = rx.recv();
        }
        Ok(Some(Box::new(FakeEmbedder {
            default: Arc::clone(&self.default),
            queue: Arc::clone(&self.queue),
            lens: Arc::clone(&self.lens),
        })))
    }
}

struct Rig {
    agent: Arc<VoiceAgent>,
    load_block: LoadBlock,
    /// `create_speaker_embedder` calls (model load threads started).
    load_calls: Arc<Mutex<usize>>,
    script: Arc<Mutex<Script>>,
    default: Arc<Mutex<Behavior>>,
    queue: Arc<Mutex<VecDeque<Behavior>>>,
    lens: Arc<Mutex<Vec<usize>>>,
    events: broadcast::Receiver<SpeechEvent>,
    log: Vec<SpeechEvent>,
}

fn gate_cfg(on_mismatch: SpeakerMismatchAction) -> SpeakerGateConfig {
    SpeakerGateConfig {
        enabled: true,
        model_path: Some("fake.onnx".into()),
        threshold: 0.459,
        enroll_speech_ms: 400,
        check_speech_ms: 200,
        min_check_speech_ms: 100,
        suppress_short_barge_in: false,
        recheck_on_other: true,
        recheck_max_windows: 2,
        on_mismatch,
        verify_timeout_ms: 300,
        ..SpeakerGateConfig::default()
    }
}

fn agent_config(gate: SpeakerGateConfig) -> VoiceAgentConfig {
    let mut vad = VadConfig {
        enabled: true,
        threshold: 0.05,
        min_speech_duration_ms: 40,
        min_silence_duration_ms: 40,
        gate_stt: true,
        stt_gate_hold_ms: 80,
        ..VadConfig::default()
    };
    vad.barge_in.enabled = true;
    vad.barge_in.use_vad = true;
    vad.barge_in.flush_tts = true;
    vad.barge_in.agent_playback_guard_ms = 0;
    vad.barge_in.require_stt_partial = false;
    VoiceAgentConfig {
        stt: Some(node_webrtc_rust_speech::SttConfig {
            provider: SttVendor::LocalSherpa,
            model: None,
            model_path: None,
            language: Some("en".into()),
            api_key: None,
            endpoint: None,
            transport: None,
        }),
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
        speaker_gate: gate,
        ..Default::default()
    }
}

async fn rig_with(config: VoiceAgentConfig) -> Rig {
    let script = Arc::new(Mutex::new(Script::default()));
    let default = Arc::new(Mutex::new(Behavior::Vector(REF.to_vec())));
    let queue = Arc::new(Mutex::new(VecDeque::new()));
    let lens = Arc::new(Mutex::new(Vec::new()));
    let load_block: LoadBlock = Arc::new(Mutex::new(None));
    let load_calls = Arc::new(Mutex::new(0_usize));
    let mut registry = VendorRegistry::new();
    registry.register_stt(
        SttVendor::LocalSherpa,
        Arc::new(GateFactory {
            load_block: Arc::clone(&load_block),
            load_calls: Arc::clone(&load_calls),
            script: Arc::clone(&script),
            default: Arc::clone(&default),
            queue: Arc::clone(&queue),
            lens: Arc::clone(&lens),
        }),
    );
    registry.register_tts(TtsVendor::Mock, Arc::new(MockFactory));
    let agent = VoiceAgent::new(config, Arc::new(registry)).unwrap();
    let events = agent.subscribe_events();
    let writer: PcmWriter = Arc::new(|_pcm, _ms| {
        tokio::task::block_in_place(|| std::thread::sleep(Duration::from_millis(4)));
        Ok(())
    });
    agent.attach(Arc::new(|| Ok(None)), writer).await.unwrap();
    agent.start(None).await.unwrap();
    Rig {
        agent,
        load_block,
        load_calls,
        script,
        default,
        queue,
        lens,
        events,
        log: Vec::new(),
    }
}

impl Rig {
    fn drain(&mut self) {
        while let Ok(e) = self.events.try_recv() {
            self.log.push(e);
        }
    }

    async fn feed(&self, frame: &[u8], n: usize) {
        for _ in 0..n {
            self.agent
                .process_inbound_pcm(Bytes::from(frame.to_vec()), 20)
                .await
                .unwrap();
        }
    }

    /// One utterance: `loud` frames of speech then silence long enough to close it.
    async fn utterance(&self, text: &str, loud: usize) {
        self.script.lock().unwrap().final_on_finalize = Some(text.into());
        self.feed(&loud_stereo_frame(), loud).await;
        self.feed(&silent_stereo_frame(), 30).await;
        assert!(self.agent.wait_stt_idle(Duration::from_secs(10)).await);
    }

    async fn wait_event(&mut self, kind: SpeechEventKind, ms: u64) -> bool {
        let deadline = Instant::now() + Duration::from_millis(ms);
        loop {
            self.drain();
            if self.log.iter().any(|e| e.kind == kind) {
                return true;
            }
            if Instant::now() > deadline {
                return false;
            }
            sleep(Duration::from_millis(10)).await;
        }
    }

    fn finals(&self) -> Vec<&SpeechEvent> {
        self.log
            .iter()
            .filter(|e| e.kind == SpeechEventKind::UserSpeechFinal)
            .collect()
    }

    fn count(&self, kind: SpeechEventKind) -> usize {
        self.log.iter().filter(|e| e.kind == kind).count()
    }

    /// Two 400 ms utterances enroll the caller (fake embedder returns `REF`).
    async fn enroll(&mut self) {
        self.utterance("one two three", 20).await;
        self.utterance("four five six", 20).await;
        for _ in 0..200 {
            if self.agent.speaker_gate_enrolled() {
                self.drain();
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
        panic!("caller not enrolled");
    }

    /// Sends a reply without waiting for its playback: while a final waits for its speaker
    /// verdict the reply's first TTS frame does not go out, so there is no start to wait for.
    async fn queue_reply_for(&self, repeat: usize) {
        let agent = Arc::clone(&self.agent);
        let text = "interrupt this mock playback please ".repeat(repeat);
        tokio::spawn(async move {
            let _ = agent.send_text_to_tts(&text).await;
        });
        sleep(Duration::from_millis(200)).await;
    }

    async fn start_speaking(&mut self) {
        self.start_speaking_for(8).await;
    }

    /// Playback long enough for tests that feed many windows of speech. Returns once playback
    /// has started (a new `agent_speaking_start`): a barge-in is attempted only at the caller's
    /// VAD SpeechStart while the agent speaks, so caller audio fed before the first TTS frame
    /// never barges. A fixed sleep alone let a loaded host start playback after that audio.
    async fn start_speaking_for(&mut self, repeat: usize) {
        self.drain();
        let started_before = self.count(SpeechEventKind::AgentSpeakingStart);
        let agent = Arc::clone(&self.agent);
        let text = "interrupt this mock playback please ".repeat(repeat);
        tokio::spawn(async move {
            let _ = agent.send_text_to_tts(&text).await;
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            self.drain();
            if self.count(SpeechEventKind::AgentSpeakingStart) > started_before {
                break;
            }
            assert!(Instant::now() < deadline, "agent playback never started");
            sleep(Duration::from_millis(5)).await;
        }
        sleep(Duration::from_millis(200)).await;
    }
}

fn looks_like_float_list(s: &str) -> bool {
    // Two floats separated by ", " inside brackets, e.g. "[0.12, -0.3".
    let b = s.as_bytes();
    for i in 0..b.len() {
        if b[i] == b'[' {
            let rest = &s[i + 1..];
            let first: String = rest
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '.' || *c == '-')
                .collect();
            if first.contains('.') && rest[first.len()..].starts_with(", ") {
                let after = rest[first.len() + 2..].trim_start_matches('-');
                if after.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                    return true;
                }
            }
        }
    }
    false
}

// ---- tests -----------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gate_off_unchanged() {
    let mut rig = rig_with(agent_config(SpeakerGateConfig::default())).await;
    rig.utterance("hello there", 20).await;
    rig.start_speaking().await;
    rig.feed(&loud_stereo_frame(), 10).await;
    assert!(rig.wait_event(SpeechEventKind::BargeIn, 2000).await);
    rig.drain();
    assert!(rig.finals().iter().all(|f| f.speaker.is_none()));
    assert_eq!(rig.finals().len(), 1);
    rig.agent.stop().await.unwrap();
}

/// Gate config with the product defaults for the check window (`checkSpeechMs` 1500,
/// `minCheckSpeechMs` 1500); only enrollment is shortened for the test.
fn default_check_cfg() -> SpeakerGateConfig {
    SpeakerGateConfig {
        enroll_speech_ms: 400,
        verify_timeout_ms: 2000,
        ..gate_cfg(SpeakerMismatchAction::Flag)
    }
}

/// With the default `minCheckSpeechMs` (1500), an utterance with about 1.2 s of speech is not
/// checked: even though the voice differs (the embedder returns OTHER), the verdict is `unknown`
/// and the barge-in goes through.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn default_min_check_skips_1200ms_utterance_and_barge_in_proceeds() {
    let mut cfg = default_check_cfg();
    cfg.check_speech_ms = SpeakerGateConfig::default().check_speech_ms;
    cfg.min_check_speech_ms = SpeakerGateConfig::default().min_check_speech_ms;
    let mut rig = rig_with(agent_config(cfg)).await;
    rig.enroll().await;
    *rig.default.lock().unwrap() = Behavior::Vector(OTHER.to_vec());
    rig.start_speaking().await;
    rig.script.lock().unwrap().final_on_finalize = Some("stop".into());
    // 60 frames x 20 ms = 1.2 s of speech.
    rig.feed(&loud_stereo_frame(), 60).await;
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(
        rig.wait_event(SpeechEventKind::BargeIn, 3000).await,
        "unchecked short utterance fails open: barge-in proceeds"
    );
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    assert_eq!(
        rig.finals().last().unwrap().speaker.as_deref(),
        Some("unknown")
    );
    assert_eq!(
        rig.finals()
            .last()
            .unwrap()
            .speaker_unknown_reason
            .as_deref(),
        Some("short")
    );
    rig.agent.stop().await.unwrap();
}

/// With the default config, an utterance with at least 1.5 s of speech is checked: a different
/// voice is labelled `other` and does not barge in.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn default_min_check_checks_1800ms_utterance() {
    let mut cfg = default_check_cfg();
    cfg.check_speech_ms = SpeakerGateConfig::default().check_speech_ms;
    cfg.min_check_speech_ms = SpeakerGateConfig::default().min_check_speech_ms;
    let mut rig = rig_with(agent_config(cfg)).await;
    rig.enroll().await;
    *rig.default.lock().unwrap() = Behavior::Vector(OTHER.to_vec());
    rig.start_speaking().await;
    rig.script.lock().unwrap().final_on_finalize = Some("buy a car".into());
    // 90 frames x 20 ms = 1.8 s of speech.
    rig.feed(&loud_stereo_frame(), 90).await;
    rig.feed(&silent_stereo_frame(), 30).await;
    rig.agent.flush_tts().await.unwrap();
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    assert_eq!(rig.count(SpeechEventKind::BargeIn), 0);
    assert_eq!(
        rig.finals().last().unwrap().speaker.as_deref(),
        Some("other")
    );
    rig.agent.stop().await.unwrap();
}

/// Default check window with the opt-in `suppress_short_barge_in`.
fn suppress_short_cfg() -> SpeakerGateConfig {
    let mut cfg = default_check_cfg();
    cfg.check_speech_ms = SpeakerGateConfig::default().check_speech_ms;
    cfg.min_check_speech_ms = SpeakerGateConfig::default().min_check_speech_ms;
    cfg.suppress_short_barge_in = true;
    cfg
}

/// Opt-in on: an utterance with about 1.0 s of speech is below `minCheckSpeechMs`, so its
/// verdict is `unknown` and the deferred barge-in is suppressed (like `other`). The final still
/// says `unknown`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn suppress_short_barge_in_suppresses_1000ms_utterance() {
    let mut rig = rig_with(agent_config(suppress_short_cfg())).await;
    rig.enroll().await;
    *rig.default.lock().unwrap() = Behavior::Vector(REF.to_vec());
    rig.start_speaking().await;
    rig.script.lock().unwrap().final_on_finalize = Some("stop".into());
    // 50 frames x 20 ms = 1.0 s of speech.
    rig.feed(&loud_stereo_frame(), 50).await;
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    assert_eq!(
        rig.count(SpeechEventKind::BargeIn),
        0,
        "short utterance: barge-in suppressed"
    );
    assert_eq!(
        rig.finals().last().unwrap().speaker.as_deref(),
        Some("unknown")
    );
    assert_eq!(
        rig.finals()
            .last()
            .unwrap()
            .speaker_unknown_reason
            .as_deref(),
        Some("short")
    );
    rig.agent.stop().await.unwrap();
}

/// Opt-in on: an utterance of about 1.8 s with the caller's voice is checked; the caller
/// barges in as usual.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn suppress_short_barge_in_lets_checked_caller_barge_in() {
    let mut rig = rig_with(agent_config(suppress_short_cfg())).await;
    rig.enroll().await;
    *rig.default.lock().unwrap() = Behavior::Vector(REF.to_vec());
    rig.start_speaking().await;
    rig.script.lock().unwrap().final_on_finalize = Some("let me interrupt".into());
    // 90 frames x 20 ms = 1.8 s of speech.
    rig.feed(&loud_stereo_frame(), 90).await;
    assert!(
        rig.wait_event(SpeechEventKind::BargeIn, 3000).await,
        "checked caller utterance barges in"
    );
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    assert_eq!(
        rig.finals().last().unwrap().speaker.as_deref(),
        Some("caller")
    );
    rig.agent.stop().await.unwrap();
}

/// Opt-in on: an embedder that never settles (check timeout) is an `unknown` that is NOT short,
/// so it still fails open and the barge-in proceeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn suppress_short_barge_in_still_fails_open_on_embed_timeout() {
    let mut cfg = suppress_short_cfg();
    cfg.verify_timeout_ms = 300;
    let mut rig = rig_with(agent_config(cfg)).await;
    rig.enroll().await;
    *rig.default.lock().unwrap() = Behavior::Pending;
    rig.start_speaking().await;
    rig.script.lock().unwrap().final_on_finalize = Some("slow verifier".into());
    // 90 frames x 20 ms = 1.8 s of speech: long enough to be checked.
    rig.feed(&loud_stereo_frame(), 90).await;
    assert!(
        rig.wait_event(SpeechEventKind::BargeIn, 3000).await,
        "embed timeout is unknown but not short: barge-in proceeds"
    );
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    assert_eq!(
        rig.finals().last().unwrap().speaker.as_deref(),
        Some("unknown")
    );
    assert_eq!(
        rig.finals()
            .last()
            .unwrap()
            .speaker_unknown_reason
            .as_deref(),
        Some("timeout")
    );
    rig.agent.stop().await.unwrap();
}

/// Opt-in on, gate not enrolled: `unknown` is not short (no reference), barge-in proceeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn suppress_short_barge_in_not_enrolled_barges_in() {
    let mut cfg = suppress_short_cfg();
    cfg.enroll_speech_ms = 400;
    let mut rig = rig_with(agent_config(cfg)).await;
    rig.start_speaking().await;
    rig.feed(&loud_stereo_frame(), 3).await;
    assert!(
        rig.wait_event(SpeechEventKind::BargeIn, 2000).await,
        "no reference yet: barge-in is not suppressed"
    );
    rig.agent.stop().await.unwrap();
}

/// `speakerUnknownReason` is `error` / `no_embedding` when the check itself fails (fail open), and
/// absent for `caller`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_reason_error_and_no_embedding() {
    for (behavior, want) in [(Behavior::Fail, "error"), (Behavior::Empty, "no_embedding")] {
        let mut rig = rig_with(agent_config(suppress_short_cfg())).await;
        rig.enroll().await;
        *rig.default.lock().unwrap() = behavior;
        rig.start_speaking().await;
        rig.script.lock().unwrap().final_on_finalize = Some("check fails".into());
        rig.feed(&loud_stereo_frame(), 90).await;
        assert!(rig.wait_event(SpeechEventKind::BargeIn, 3000).await);
        rig.feed(&silent_stereo_frame(), 30).await;
        assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
        rig.drain();
        let last = rig.finals().last().copied().unwrap().clone();
        assert_eq!(last.speaker.as_deref(), Some("unknown"));
        assert_eq!(last.speaker_unknown_reason.as_deref(), Some(want));
        rig.agent.stop().await.unwrap();
    }
}

/// Before enrollment the final is `unknown` with `not_enrolled`; a checked caller carries no reason.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_reason_not_enrolled_and_absent_for_caller() {
    let mut rig = rig_with(agent_config(gate_cfg(SpeakerMismatchAction::Flag))).await;
    rig.enroll().await;
    let first = rig.finals()[0].clone();
    assert_eq!(first.speaker.as_deref(), Some("unknown"));
    assert_eq!(
        first.speaker_unknown_reason.as_deref(),
        Some("not_enrolled")
    );
    rig.start_speaking().await;
    rig.utterance("hello again", 15).await;
    rig.drain();
    let last = rig.finals().last().copied().unwrap().clone();
    assert_eq!(last.speaker.as_deref(), Some("caller"));
    assert_eq!(last.speaker_unknown_reason, None);
    rig.agent.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn not_enrolled_is_unknown_and_barge_in_as_today() {
    let mut rig = rig_with(agent_config(gate_cfg(SpeakerMismatchAction::Flag))).await;
    rig.start_speaking().await;
    rig.feed(&loud_stereo_frame(), 3).await;
    assert!(
        rig.wait_event(SpeechEventKind::BargeIn, 2000).await,
        "no reference yet: barge-in is not deferred"
    );
    rig.script.lock().unwrap().final_on_finalize = Some("hello".into());
    rig.feed(&loud_stereo_frame(), 12).await;
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    assert_eq!(rig.finals()[0].speaker.as_deref(), Some("unknown"));
    rig.agent.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enrolled_caller_barges_in_after_verdict() {
    let mut rig = rig_with(agent_config(gate_cfg(SpeakerMismatchAction::Flag))).await;
    rig.enroll().await;
    assert_eq!(
        rig.finals()[0].speaker.as_deref(),
        Some("unknown"),
        "before enrollment the verdict is unknown"
    );
    rig.start_speaking().await;
    // Fewer frames than checkSpeechMs: the verdict has not been requested yet, so no barge-in.
    rig.feed(&loud_stereo_frame(), 3).await;
    sleep(Duration::from_millis(100)).await;
    rig.drain();
    assert_eq!(
        rig.count(SpeechEventKind::BargeIn),
        0,
        "barge-in waits for the verdict"
    );
    rig.script.lock().unwrap().final_on_finalize = Some("let me interrupt".into());
    rig.feed(&loud_stereo_frame(), 12).await;
    assert!(rig.wait_event(SpeechEventKind::BargeIn, 3000).await);
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    let last = rig.finals().last().copied().unwrap().clone();
    assert_eq!(last.speaker.as_deref(), Some("caller"));
    rig.agent.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bystander_is_suppressed_and_flagged() {
    let mut rig = rig_with(agent_config(gate_cfg(SpeakerMismatchAction::Flag))).await;
    rig.enroll().await;
    *rig.default.lock().unwrap() = Behavior::Vector(OTHER.to_vec());
    rig.start_speaking().await;
    rig.script.lock().unwrap().final_on_finalize = Some("buy a car".into());
    rig.feed(&loud_stereo_frame(), 15).await;
    sleep(Duration::from_millis(300)).await;
    rig.feed(&silent_stereo_frame(), 30).await;
    // Without a barge-in the utterance finalizes after playback; end playback now.
    rig.agent.flush_tts().await.unwrap();
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    assert_eq!(
        rig.count(SpeechEventKind::BargeIn),
        0,
        "bystander must not barge in"
    );
    let last = rig.finals().last().copied().unwrap().clone();
    assert_eq!(last.speaker.as_deref(), Some("other"));
    assert_eq!(last.text.as_deref(), Some("buy a car"));
    rig.agent.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bystander_with_drop_emits_ignored_and_no_final() {
    let mut rig = rig_with(agent_config(gate_cfg(SpeakerMismatchAction::Drop))).await;
    rig.enroll().await;
    let finals_before = rig.finals().len();
    *rig.default.lock().unwrap() = Behavior::Vector(OTHER.to_vec());
    rig.start_speaking().await;
    rig.script.lock().unwrap().final_on_finalize = Some("buy a car".into());
    rig.feed(&loud_stereo_frame(), 15).await;
    sleep(Duration::from_millis(300)).await;
    rig.feed(&silent_stereo_frame(), 30).await;
    // Without a barge-in the utterance finalizes after playback; end playback now.
    rig.agent.flush_tts().await.unwrap();
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    assert_eq!(rig.count(SpeechEventKind::BargeIn), 0);
    assert_eq!(
        rig.finals().len(),
        finals_before,
        "no final for the bystander"
    );
    let ignored: Vec<_> = rig
        .log
        .iter()
        .filter(|e| e.kind == SpeechEventKind::UserSpeechIgnored)
        .collect();
    assert_eq!(ignored.len(), 1);
    assert_eq!(ignored[0].reason.as_deref(), Some("speaker_mismatch"));
    assert!(ignored[0].text.is_none());
    rig.agent.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verifier_never_settles_fails_open_and_does_not_block_next() {
    let mut rig = rig_with(agent_config(gate_cfg(SpeakerMismatchAction::Flag))).await;
    rig.enroll().await;
    *rig.default.lock().unwrap() = Behavior::Pending;
    rig.start_speaking().await;
    rig.script.lock().unwrap().final_on_finalize = Some("slow verifier".into());
    rig.feed(&loud_stereo_frame(), 15).await;
    assert!(
        rig.wait_event(SpeechEventKind::BargeIn, 3000).await,
        "after verifyTimeoutMs the verdict is unknown and barge-in fires"
    );
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    assert_eq!(
        rig.finals().last().unwrap().speaker.as_deref(),
        Some("unknown")
    );
    assert!(
        rig.agent
            .speaker_gate_warnings()
            .iter()
            .any(|w| w.contains("speaker gate verify timeout key=")),
        "warn line expected, got {:?}",
        rig.agent.speaker_gate_warnings()
    );
    // The next utterance is not blocked by the stuck one.
    *rig.default.lock().unwrap() = Behavior::Vector(REF.to_vec());
    rig.utterance("next one", 15).await;
    rig.drain();
    assert_eq!(
        rig.finals().last().unwrap().speaker.as_deref(),
        Some("caller")
    );
    rig.agent.stop().await.unwrap();
}

/// A short enrolled-caller interruption ("stop") whose verdict settles only after the utterance
/// has ended (VAD end): the verdict still fires the barge-in while playback is active. During
/// playback the vendor finalize waits for playback, so the record is still `live` here.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enrolled_short_caller_utterance_barges_in() {
    let mut cfg = gate_cfg(SpeakerMismatchAction::Flag);
    // Wall-clock test: the held verdict must outlast the wait for the vendor final.
    cfg.verify_timeout_ms = 2000;
    let mut rig = rig_with(agent_config(cfg)).await;
    rig.enroll().await;
    rig.start_speaking().await;
    let release = Arc::new(Notify::new());
    rig.queue
        .lock()
        .unwrap()
        .push_back(Behavior::WaitFor(Arc::clone(&release), REF.to_vec()));
    rig.script.lock().unwrap().final_on_finalize = Some("stop".into());
    rig.feed(&loud_stereo_frame(), 5).await;
    rig.feed(&silent_stereo_frame(), 30).await;
    rig.drain();
    assert_eq!(
        rig.count(SpeechEventKind::BargeIn),
        0,
        "no barge-in before the verdict"
    );
    release.notify_one();
    assert!(
        rig.wait_event(SpeechEventKind::BargeIn, 3000).await,
        "the held verdict fires the barge-in"
    );
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    assert_eq!(
        rig.finals().last().unwrap().speaker.as_deref(),
        Some("caller")
    );
    rig.agent.stop().await.unwrap();
}

/// A short enrolled-caller utterance A whose verdict settles only after the next utterance B has
/// started (so the live record is B's): A's verdict still fires the barge-in while playback is
/// active, attributed by A's key. B's check returns `other`, so no barge-in can come from B.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn short_caller_verdict_fires_after_next_utterance_started() {
    let mut cfg = gate_cfg(SpeakerMismatchAction::Flag);
    // Wall-clock test: A's held verdict must outlast A's vendor final and B's start.
    cfg.verify_timeout_ms = 3000;
    let mut rig = rig_with(agent_config(cfg)).await;
    rig.enroll().await;
    let base = rig.log.len();
    // Every check after A's (B's included) says `other`.
    *rig.default.lock().unwrap() = Behavior::Vector(OTHER.to_vec());
    rig.start_speaking().await;
    let release = Arc::new(Notify::new());
    rig.queue
        .lock()
        .unwrap()
        .push_back(Behavior::WaitFor(Arc::clone(&release), REF.to_vec()));
    // Utterance A: short, then silence until its vendor final arrives.
    rig.script.lock().unwrap().final_on_finalize = Some("stop".into());
    rig.feed(&loud_stereo_frame(), 5).await;
    rig.feed(&silent_stereo_frame(), 30).await;
    // Utterance B starts and stays live: the live record is now B's.
    rig.script.lock().unwrap().final_on_finalize = Some("bravo".into());
    rig.feed(&loud_stereo_frame(), 15).await;
    rig.drain();
    assert_eq!(
        rig.count(SpeechEventKind::BargeIn),
        0,
        "no barge-in before A's verdict"
    );
    release.notify_one();
    assert!(
        rig.wait_event(SpeechEventKind::BargeIn, 3000).await,
        "A's verdict fires the barge-in after B started"
    );
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    let finals: Vec<&SpeechEvent> = rig.log[base..]
        .iter()
        .filter(|e| e.kind == SpeechEventKind::UserSpeechFinal)
        .collect();
    // Production order (the FIFO keeps it): A's final, then B's.
    assert_eq!(finals.len(), 2, "exactly A's and B's finals");
    assert_eq!(finals[0].speaker.as_deref(), Some("caller"), "A's final");
    assert_eq!(
        finals[1].speaker.as_deref(),
        Some("other"),
        "B keeps its own verdict"
    );
    assert_eq!(rig.count(SpeechEventKind::BargeIn), 1);
    // Production order: B's start (fed before the release) precedes the barge-in.
    let pos = |pred: &dyn Fn(&SpeechEvent) -> bool| rig.log[base..].iter().position(pred);
    let starts: Vec<usize> = rig.log[base..]
        .iter()
        .enumerate()
        .filter(|(_, e)| e.kind == SpeechEventKind::UserSpeakingStart)
        .map(|(i, _)| i)
        .collect();
    assert_eq!(starts.len(), 2, "A and B each started once");
    let barge = pos(&|e| e.kind == SpeechEventKind::BargeIn).unwrap();
    assert!(starts[1] < barge, "B started before A's verdict fired");
    // Exactly one barge-in, A's, and it precedes A's own final.
    let barges: Vec<&SpeechEvent> = rig.log[base..]
        .iter()
        .filter(|e| e.kind == SpeechEventKind::BargeIn)
        .collect();
    assert_eq!(barges.len(), 1);
    assert_eq!(
        barges[0].utterance_id, finals[0].utterance_id,
        "A's barge-in"
    );
    let final_a = pos(&|e| e.kind == SpeechEventKind::UserSpeechFinal).unwrap();
    assert!(barge < final_a, "barge_in precedes A's final");
    rig.agent.stop().await.unwrap();
}

/// Runs utterance A (short, enrolled caller, verdict held by `release`) and starts utterance B so
/// A's final is produced and waits for A's verdict while B is live. Every later check says `other`.
async fn short_a_then_live_b(rig: &mut Rig, release: &Arc<Notify>) {
    *rig.default.lock().unwrap() = Behavior::Vector(OTHER.to_vec());
    rig.start_speaking().await;
    rig.queue
        .lock()
        .unwrap()
        .push_back(Behavior::WaitFor(Arc::clone(release), REF.to_vec()));
    rig.script.lock().unwrap().final_on_finalize = Some("stop".into());
    rig.feed(&loud_stereo_frame(), 5).await;
    rig.feed(&silent_stereo_frame(), 30).await;
    rig.script.lock().unwrap().final_on_finalize = Some("bravo".into());
    rig.feed(&loud_stereo_frame(), 15).await;
    rig.drain();
    assert_eq!(
        rig.count(SpeechEventKind::BargeIn),
        0,
        "no barge-in before A's verdict"
    );
}

/// Ends B and asserts exactly one barge-in, carrying A's id, before A's final.
async fn assert_one_barge_for_a_before_its_final(rig: &mut Rig, base: usize) {
    assert!(
        rig.wait_event(SpeechEventKind::BargeIn, 3000).await,
        "A's verdict fires the barge-in"
    );
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    let log = &rig.log[base..];
    let finals: Vec<(usize, &SpeechEvent)> = log
        .iter()
        .enumerate()
        .filter(|(_, e)| e.kind == SpeechEventKind::UserSpeechFinal)
        .collect();
    assert_eq!(finals.len(), 2, "exactly A's and B's finals");
    assert_eq!(finals[0].1.speaker.as_deref(), Some("caller"), "A's final");
    let barges: Vec<(usize, &SpeechEvent)> = log
        .iter()
        .enumerate()
        .filter(|(_, e)| e.kind == SpeechEventKind::BargeIn)
        .collect();
    assert_eq!(barges.len(), 1, "exactly one barge-in");
    assert_eq!(
        barges[0].1.utterance_id, finals[0].1.utterance_id,
        "the barge-in carries A's id"
    );
    assert!(barges[0].0 < finals[0].0, "barge_in precedes A's final");
}

/// Forced ordering: A's final has read its verdict but is parked, so A's verdict handler runs
/// first. The handler must leave the held barge-in to the final (one route per state); the final
/// fires it with A's id before itself (`contract.event-order`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_barge_handler_first_leaves_it_to_the_final() {
    let mut cfg = gate_cfg(SpeakerMismatchAction::Flag);
    cfg.verify_timeout_ms = 3000;
    let mut rig = rig_with(agent_config(cfg)).await;
    rig.enroll().await;
    let base = rig.log.len();
    let release = Arc::new(Notify::new());
    short_a_then_live_b(&mut rig, &release).await;
    rig.agent.speaker_gate_park_finals(true);
    let applied = rig.agent.speaker_gate_verdicts_applied();
    release.notify_one();
    // A's and B's verdict handlers both finish while A's final is parked.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while rig.agent.speaker_gate_verdicts_applied() < applied + 2 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "verdict handlers ran"
        );
        sleep(Duration::from_millis(5)).await;
    }
    rig.agent.speaker_gate_park_finals(false);
    assert_one_barge_for_a_before_its_final(&mut rig, base).await;
    rig.agent.stop().await.unwrap();
}

/// A's first check never settles (`Pending`, short bound) and A's verdict handler is parked, so
/// A's final owns the held barge-in with a first-check timeout `unknown`. That fails open: exactly
/// one barge-in with A's id, before A's final, and the final's speaker is `unknown`. A's final is
/// produced while the agent speaks because B's start completes A (the product finalizes only with
/// an idle agent otherwise); B's check says `other`, so B cannot barge.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_check_timeout_unknown_owned_by_the_final_fires_before_it() {
    let mut cfg = gate_cfg(SpeakerMismatchAction::Flag);
    cfg.verify_timeout_ms = 300;
    let mut rig = rig_with(agent_config(cfg)).await;
    rig.enroll().await;
    let base = rig.log.len();
    *rig.default.lock().unwrap() = Behavior::Vector(OTHER.to_vec());
    rig.start_speaking().await;
    rig.queue.lock().unwrap().push_back(Behavior::Pending);
    rig.agent.speaker_gate_park_verdicts(true);
    rig.script.lock().unwrap().final_on_finalize = Some("stop".into());
    rig.feed(&loud_stereo_frame(), 5).await;
    rig.feed(&silent_stereo_frame(), 30).await;
    rig.script.lock().unwrap().final_on_finalize = Some("bravo".into());
    rig.feed(&loud_stereo_frame(), 15).await;
    // A's final reads the timed-out `unknown` while the handler is parked.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        rig.drain();
        if rig.log[base..]
            .iter()
            .any(|e| e.kind == SpeechEventKind::UserSpeechFinal)
        {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "A's final emitted");
        sleep(Duration::from_millis(5)).await;
    }
    rig.agent.speaker_gate_park_verdicts(false);
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    let log = &rig.log[base..];
    let finals: Vec<(usize, &SpeechEvent)> = log
        .iter()
        .enumerate()
        .filter(|(_, e)| e.kind == SpeechEventKind::UserSpeechFinal)
        .collect();
    assert_eq!(finals.len(), 2, "exactly A's and B's finals");
    assert_eq!(finals[0].1.speaker.as_deref(), Some("unknown"), "A's final");
    let barges: Vec<(usize, &SpeechEvent)> = log
        .iter()
        .enumerate()
        .filter(|(_, e)| e.kind == SpeechEventKind::BargeIn)
        .collect();
    assert_eq!(barges.len(), 1, "exactly one barge-in");
    assert_eq!(barges[0].1.utterance_id, finals[0].1.utterance_id, "A's id");
    assert!(barges[0].0 < finals[0].0, "barge_in precedes A's final");
    rig.agent.stop().await.unwrap();
}

/// Mirror: A's verdict handler is parked, so A's final reads the verdict first and settles the
/// held barge-in itself: one barge-in with A's id, before A's final. The late handler finds none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_barge_final_first_fires_it_before_itself() {
    let mut cfg = gate_cfg(SpeakerMismatchAction::Flag);
    cfg.verify_timeout_ms = 3000;
    let mut rig = rig_with(agent_config(cfg)).await;
    rig.enroll().await;
    let base = rig.log.len();
    let release = Arc::new(Notify::new());
    short_a_then_live_b(&mut rig, &release).await;
    rig.agent.speaker_gate_park_verdicts(true);
    release.notify_one();
    // A's final is emitted (with its barge-in before it) while the handler is parked.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        rig.drain();
        if rig.log[base..]
            .iter()
            .any(|e| e.kind == SpeechEventKind::UserSpeechFinal)
        {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "A's final emitted");
        sleep(Duration::from_millis(5)).await;
    }
    rig.agent.speaker_gate_park_verdicts(false);
    assert_one_barge_for_a_before_its_final(&mut rig, base).await;
    rig.agent.stop().await.unwrap();
}

/// A barge-in that fires while a final waits for its verdict keeps the documented barge order
/// `agent_reply_end{interrupted}` -> `barge_in` -> `agent_speaking_end` (`contract.event-order`);
/// the reply and speaking events no longer bypass the ordered queue.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupted_reply_order_holds_while_a_final_waits() {
    let mut cfg = gate_cfg(SpeakerMismatchAction::Flag);
    cfg.verify_timeout_ms = 3000;
    let mut rig = rig_with(agent_config(cfg)).await;
    rig.enroll().await;
    let base = rig.log.len();
    let agent = Arc::clone(&rig.agent);
    let text = "interrupt this mock playback please ".repeat(8);
    tokio::spawn(async move {
        let _ = agent
            .send_text_to_tts_with_options(
                &text,
                node_webrtc_rust_speech::config::SendTextToTtsOptions {
                    non_blocking: true,
                    reply_id: Some("r1".into()),
                    ..Default::default()
                },
            )
            .await;
    });
    sleep(Duration::from_millis(200)).await;
    let release = Arc::new(Notify::new());
    rig.queue
        .lock()
        .unwrap()
        .push_back(Behavior::WaitFor(Arc::clone(&release), REF.to_vec()));
    // Short caller utterance: its final waits for the held verdict (a slot is open).
    rig.script.lock().unwrap().final_on_finalize = Some("stop".into());
    rig.feed(&loud_stereo_frame(), 5).await;
    rig.feed(&silent_stereo_frame(), 30).await;
    rig.drain();
    assert_eq!(rig.count(SpeechEventKind::BargeIn), 0, "verdict still held");
    release.notify_one();
    assert!(rig.wait_event(SpeechEventKind::BargeIn, 3000).await);
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    sleep(Duration::from_millis(200)).await;
    rig.drain();
    let pos = |pred: &dyn Fn(&SpeechEvent) -> bool| rig.log[base..].iter().position(pred);
    let barge = pos(&|e| e.kind == SpeechEventKind::BargeIn).expect("barge_in");
    let reply_end =
        pos(&|e| e.kind == SpeechEventKind::AgentReplyEnd && e.reply_id.as_deref() == Some("r1"))
            .expect("agent_reply_end for r1");
    assert!(
        reply_end < barge,
        "agent_reply_end ({reply_end}) before barge_in ({barge})"
    );
    if let Some(end) = pos(&|e| e.kind == SpeechEventKind::AgentSpeakingEnd) {
        assert!(
            barge < end,
            "barge_in ({barge}) before agent_speaking_end ({end})"
        );
    }
    rig.agent.stop().await.unwrap();
}

/// Events keep production order while a final waits for its verdict (`contract.event-order`):
/// A's final (verdict pending, then `unknown` after verifyTimeoutMs) comes before every event of
/// the next utterance B, and frames never wait.
#[tokio::test(start_paused = true)]
async fn events_keep_production_order_while_a_final_waits() {
    let mut cfg = agent_config(gate_cfg(SpeakerMismatchAction::Flag));
    cfg.tts = None;
    let mut rig = rig_with(cfg).await;
    rig.enroll().await;
    let base = rig.log.len();
    // A's check pends (bounded at 300 ms); B's check, queued behind it, returns the caller.
    rig.queue.lock().unwrap().push_back(Behavior::Pending);
    let loud = loud_stereo_frame();
    let silent = silent_stereo_frame();
    let agent = Arc::clone(&rig.agent);
    let mut worst = Duration::ZERO;
    let feed = async |frame: &[u8], n: usize, worst: &mut Duration| {
        for _ in 0..n {
            let t = tokio::time::Instant::now();
            agent
                .process_inbound_pcm(Bytes::from(frame.to_vec()), 20)
                .await
                .unwrap();
            *worst = (*worst).max(t.elapsed());
        }
    };
    rig.script.lock().unwrap().final_on_finalize = Some("alpha".into());
    feed(&loud, 15, &mut worst).await;
    feed(&silent, 30, &mut worst).await;
    sleep(Duration::from_millis(100)).await;
    rig.drain();
    let a_end = rig.log[base..]
        .iter()
        .position(|e| {
            e.kind == SpeechEventKind::SttStreamEnd && e.reason.as_deref() == Some("vendor_final")
        })
        .expect("A's vendor final arrived")
        + base;
    assert_eq!(
        rig.finals()
            .iter()
            .filter(|e| e.text.as_deref() == Some("alpha"))
            .count(),
        0
    );
    rig.script.lock().unwrap().final_on_finalize = Some("bravo".into());
    feed(&loud, 15, &mut worst).await;
    feed(&silent, 30, &mut worst).await;
    sleep(Duration::from_millis(100)).await;
    rig.drain();
    assert!(
        rig.log[a_end + 1..]
            .iter()
            .all(|e| e.kind != SpeechEventKind::UserSpeakingStart),
        "B's events wait behind A's final"
    );
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    let pos = |pred: &dyn Fn(&SpeechEvent) -> bool| {
        rig.log[a_end + 1..]
            .iter()
            .position(pred)
            .map(|p| p + a_end + 1)
    };
    let a_final =
        pos(&|e| e.kind == SpeechEventKind::UserSpeechFinal && e.text.as_deref() == Some("alpha"))
            .expect("A final");
    let b_start = pos(&|e| e.kind == SpeechEventKind::UserSpeakingStart).expect("B start");
    let b_final =
        pos(&|e| e.kind == SpeechEventKind::UserSpeechFinal && e.text.as_deref() == Some("bravo"))
            .expect("B final");
    assert!(
        a_final < b_start && b_start < b_final,
        "{a_final} {b_start} {b_final}"
    );
    assert_eq!(rig.log[a_final].speaker.as_deref(), Some("unknown"));
    assert_eq!(rig.log[b_final].speaker.as_deref(), Some("caller"));
    assert!(worst < Duration::from_millis(5), "a frame waited {worst:?}");
    rig.agent.stop().await.unwrap();
}

/// A verdict that arrives after its utterance is gone is dropped and counted
/// (`rt.stale-event-by-key`): A's pending check holds the serial verifier for its 300 ms bound,
/// B's check queues behind it, B's final hits its own bound and is emitted `unknown`, and B's
/// late verdict then finds no record.
#[tokio::test(start_paused = true)]
async fn verdict_for_finished_utterance_is_counted_stale() {
    let mut cfg = agent_config(gate_cfg(SpeakerMismatchAction::Flag));
    cfg.tts = None;
    let mut rig = rig_with(cfg).await;
    rig.enroll().await;
    {
        let mut q = rig.queue.lock().unwrap();
        q.push_back(Behavior::Pending); // A
        q.push_back(Behavior::Pending); // B: its verdict comes after B's final bound
    }
    rig.script.lock().unwrap().final_on_finalize = Some("alpha".into());
    rig.feed(&loud_stereo_frame(), 15).await;
    rig.feed(&silent_stereo_frame(), 30).await;
    sleep(Duration::from_millis(100)).await;
    rig.script.lock().unwrap().final_on_finalize = Some("bravo".into());
    rig.feed(&loud_stereo_frame(), 15).await;
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    // Past B's verdict (A's bound + B's bound) and a little more.
    sleep(Duration::from_millis(1000)).await;
    rig.drain();
    let bravo = rig
        .finals()
        .into_iter()
        .find(|e| e.text.as_deref() == Some("bravo"))
        .expect("B final");
    assert_eq!(bravo.speaker.as_deref(), Some("unknown"));
    // Both verdicts land after their utterance's record is gone: B's after B's final bound,
    // and A's after A's final (released by that very verdict) retired A's record. Neither is
    // applied; both are counted.
    assert_eq!(rig.agent.speaker_gate_stale_verdicts(), 2);
    assert_eq!(rig.count(SpeechEventKind::BargeIn), 0);
    rig.agent.stop().await.unwrap();
}

/// A's check times out (`unknown`, fail open) while B is live: A's own deferred barge-in fires
/// once on A's verdict. B's later verdict does not fire a second one, and B's final keeps B's
/// own speaker.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_unknown_verdict_fires_only_its_own_barge() {
    let mut rig = rig_with(agent_config(gate_cfg(SpeakerMismatchAction::Flag))).await;
    rig.enroll().await;
    let base = rig.log.len();
    rig.start_speaking().await;
    let release = Arc::new(Notify::new());
    {
        let mut q = rig.queue.lock().unwrap();
        q.push_back(Behavior::Pending); // utterance A: times out -> late `unknown` verdict
        q.push_back(Behavior::WaitFor(Arc::clone(&release), REF.to_vec())); // utterance B
    }
    rig.script.lock().unwrap().final_on_finalize = Some("words".into());
    // A: barge-in deferred for A. Then B starts before A's verdict exists.
    rig.feed(&loud_stereo_frame(), 12).await;
    rig.feed(&silent_stereo_frame(), 30).await;
    rig.feed(&loud_stereo_frame(), 12).await;
    assert!(
        rig.wait_event(SpeechEventKind::BargeIn, 3000).await,
        "A's own unknown verdict fires A's deferred barge-in"
    );
    assert!(rig
        .agent
        .speaker_gate_warnings()
        .iter()
        .any(|w| w.contains("verify timeout")));
    release.notify_one();
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    assert_eq!(
        rig.count(SpeechEventKind::BargeIn),
        1,
        "B's verdict does not fire a second barge-in"
    );
    let finals: Vec<&SpeechEvent> = rig.log[base..]
        .iter()
        .filter(|e| e.kind == SpeechEventKind::UserSpeechFinal)
        .collect();
    assert_eq!(
        finals.last().unwrap().speaker.as_deref(),
        Some("caller"),
        "B's final keeps B's own verdict"
    );
    rig.agent.stop().await.unwrap();
}

/// Wrong-key guard: an `other` verdict for A neither suppresses nor fires B's pending barge-in;
/// B's barge-in is decided by B's verdict alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn other_verdict_for_old_key_leaves_next_barge_to_its_own_verdict() {
    let mut cfg = gate_cfg(SpeakerMismatchAction::Flag);
    cfg.verify_timeout_ms = 3000;
    let mut rig = rig_with(agent_config(cfg)).await;
    rig.enroll().await;
    rig.start_speaking().await;
    let release_a = Arc::new(Notify::new());
    let release_b = Arc::new(Notify::new());
    {
        let mut q = rig.queue.lock().unwrap();
        q.push_back(Behavior::WaitFor(Arc::clone(&release_a), OTHER.to_vec()));
        q.push_back(Behavior::WaitFor(Arc::clone(&release_b), REF.to_vec()));
    }
    rig.script.lock().unwrap().final_on_finalize = Some("words".into());
    rig.feed(&loud_stereo_frame(), 12).await;
    rig.feed(&silent_stereo_frame(), 30).await;
    rig.feed(&loud_stereo_frame(), 12).await;
    release_a.notify_one();
    // A's `other` verdict has been applied once A's final carries it (B's check is still held).
    let mut a_applied = false;
    for _ in 0..300 {
        rig.drain();
        if rig
            .finals()
            .iter()
            .any(|e| e.speaker.as_deref() == Some("other"))
        {
            a_applied = true;
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }
    assert!(a_applied, "A's final carries A's other verdict");
    assert_eq!(
        rig.count(SpeechEventKind::BargeIn),
        0,
        "A's other verdict does not fire B's barge-in"
    );
    release_b.notify_one();
    assert!(
        rig.wait_event(SpeechEventKind::BargeIn, 3000).await,
        "B's own verdict still fires B's barge-in (not suppressed by A's)"
    );
    rig.agent.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn frame_path_never_awaits_the_embedder() {
    let mut cfg = agent_config(gate_cfg(SpeakerMismatchAction::Flag));
    cfg.tts = None;
    let mut rig = rig_with(cfg).await;
    // Enrolled first: before enrollment a check is `unknown` without calling the embedder.
    rig.enroll().await;
    *rig.default.lock().unwrap() = Behavior::Pending;
    let loud = loud_stereo_frame();
    let silent = silent_stereo_frame();
    let mut worst = Duration::ZERO;
    for i in 0..1000 {
        let frame = if (i / 25) % 2 == 0 { &loud } else { &silent };
        let t = tokio::time::Instant::now();
        rig.agent
            .process_inbound_pcm(Bytes::from(frame.clone()), 20)
            .await
            .unwrap();
        worst = worst.max(t.elapsed());
    }
    assert!(
        worst < Duration::from_millis(5),
        "a frame waited {worst:?} on the embedder"
    );
    // The checks did reach the pending embedder (each timed out off the frame path).
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    assert!(rig
        .agent
        .speaker_gate_warnings()
        .iter()
        .any(|w| w.contains("speaker gate verify timeout key=")));
    rig.agent.stop().await.unwrap();
}

/// A final that arrives before its verdict waits off the step lock: inbound frames keep
/// returning at once, and the final is emitted later with `unknown` once `verifyTimeoutMs`
/// passes (`rt.serial-queue-head-of-line`).
#[tokio::test(start_paused = true)]
async fn final_waiting_for_verdict_does_not_stall_frames() {
    let mut cfg = agent_config(gate_cfg(SpeakerMismatchAction::Flag));
    cfg.tts = None;
    let mut rig = rig_with(cfg).await;
    rig.enroll().await;
    let finals_before = rig.finals().len();
    *rig.default.lock().unwrap() = Behavior::Pending;
    rig.script.lock().unwrap().final_on_finalize = Some("final before verdict".into());
    let loud = loud_stereo_frame();
    let silent = silent_stereo_frame();
    let mut worst = Duration::ZERO;
    let agent = Arc::clone(&rig.agent);
    let timed = |frame: &[u8]| {
        let agent = Arc::clone(&agent);
        let frame = Bytes::from(frame.to_vec());
        async move {
            let t = tokio::time::Instant::now();
            agent.process_inbound_pcm(frame, 20).await.unwrap();
            t.elapsed()
        }
    };
    for i in 0..45 {
        let frame = if i < 15 { &loud } else { &silent };
        worst = worst.max(timed(frame).await);
    }
    // Let the STT gate hold run out so the vendor final arrives; the check (sent after 200 ms
    // of speech) is still pending: its 300 ms bound has not passed.
    sleep(Duration::from_millis(100)).await;
    rig.drain();
    assert!(
        rig.log
            .iter()
            .any(|e| e.kind == SpeechEventKind::SttStreamEnd
                && e.reason.as_deref() == Some("vendor_final")),
        "the vendor final must have arrived"
    );
    assert_eq!(
        rig.finals().len(),
        finals_before,
        "the final waits for its verdict"
    );
    for _ in 0..1000 {
        worst = worst.max(timed(&silent).await);
    }
    assert!(
        worst < Duration::from_millis(5),
        "a frame waited {worst:?} behind a final waiting for its verdict"
    );
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    assert_eq!(rig.finals().len(), finals_before + 1);
    assert_eq!(
        rig.finals().last().unwrap().speaker.as_deref(),
        Some("unknown")
    );
    assert!(rig
        .agent
        .speaker_gate_warnings()
        .iter()
        .any(|w| w.contains("speaker gate verify timeout key=")));
    rig.agent.stop().await.unwrap();
}

/// Three callers in one session each run their own gate (runner multi-client, staging run
/// 48198252695): all three finals arrive while their checks are still pending, in `Drop` mode
/// (the runner's `auto`). Every agent still emits its final, with `unknown`, once its own
/// `verifyTimeoutMs` passes; one agent's timeout never swallows another's final.
#[tokio::test(start_paused = true)]
async fn three_agents_each_emit_their_final_after_a_verify_timeout() {
    let mut rigs = Vec::new();
    for _ in 0..3 {
        let mut cfg = agent_config(gate_cfg(SpeakerMismatchAction::Drop));
        cfg.tts = None;
        let mut rig = rig_with(cfg).await;
        rig.enroll().await;
        *rig.default.lock().unwrap() = Behavior::Pending;
        rig.script.lock().unwrap().final_on_finalize = Some("final before verdict".into());
        rigs.push(rig);
    }
    let before: Vec<usize> = rigs.iter().map(|r| r.finals().len()).collect();
    let loud = loud_stereo_frame();
    let silent = silent_stereo_frame();
    // Interleave the three callers frame by frame: they talk at the same moment.
    for i in 0..45 {
        let frame = if i < 15 { &loud } else { &silent };
        for rig in &rigs {
            rig.agent
                .process_inbound_pcm(Bytes::from(frame.clone()), 20)
                .await
                .unwrap();
        }
    }
    for rig in &rigs {
        assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    }
    for (n, rig) in rigs.iter_mut().enumerate() {
        rig.drain();
        assert_eq!(
            rig.finals().len(),
            before[n] + 1,
            "agent {n} emitted no final"
        );
        assert_eq!(
            rig.finals().last().unwrap().speaker.as_deref(),
            Some("unknown"),
            "agent {n}"
        );
        assert!(
            !rig.log
                .iter()
                .any(|e| e.kind == SpeechEventKind::UserSpeechIgnored),
            "agent {n}: an unknown verdict is never dropped"
        );
    }
    for rig in rigs {
        rig.agent.stop().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn embeddings_are_never_logged() {
    let mut rig = rig_with(agent_config(gate_cfg(SpeakerMismatchAction::Flag))).await;
    rig.enroll().await;
    *rig.default.lock().unwrap() = Behavior::Pending;
    rig.start_speaking().await;
    rig.feed(&loud_stereo_frame(), 15).await;
    rig.feed(&silent_stereo_frame(), 30).await;
    sleep(Duration::from_millis(500)).await;
    rig.drain();
    for w in rig.agent.speaker_gate_warnings() {
        assert!(!looks_like_float_list(&w), "float list in warn line: {w}");
    }
    for e in &rig.log {
        assert!(
            !looks_like_float_list(&format!("{e:?}")),
            "float list in event"
        );
    }
    assert!(looks_like_float_list("[0.12, -0.3]"), "detector self-check");
    rig.agent.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reset_re_enrolls() {
    let mut rig = rig_with(agent_config(gate_cfg(SpeakerMismatchAction::Flag))).await;
    rig.enroll().await;
    assert!(rig.agent.speaker_gate_enrolled());
    rig.agent.reset_speaker_enrollment();
    assert!(!rig.agent.speaker_gate_enrolled());
    rig.utterance("after reset", 20).await;
    rig.drain();
    assert_eq!(
        rig.finals().last().unwrap().speaker.as_deref(),
        Some("unknown")
    );
    rig.agent.stop().await.unwrap();
}

#[test]
fn config_errors() {
    let missing = SpeakerGateConfig {
        enabled: true,
        model_path: None,
        ..SpeakerGateConfig::default()
    };
    assert!(missing.validate().unwrap_err().contains("modelPath"));
    for bad in [1.5_f32, 0.0, -0.1, 1.0] {
        let cfg = SpeakerGateConfig {
            enabled: true,
            model_path: Some("m.onnx".into()),
            threshold: bad,
            ..SpeakerGateConfig::default()
        };
        assert!(cfg.validate().unwrap_err().contains("threshold"), "{bad}");
    }
    assert!(SpeakerGateConfig::default().validate().is_ok());
    for (check, min, ok) in [(1000, 1500, false), (1500, 1500, true), (3000, 1500, true)] {
        let cfg = SpeakerGateConfig {
            enabled: true,
            model_path: Some("m.onnx".into()),
            check_speech_ms: check,
            min_check_speech_ms: min,
            ..SpeakerGateConfig::default()
        };
        match (cfg.validate(), ok) {
            (Ok(()), true) => {}
            (Err(e), false) => assert!(
                e.contains("checkSpeechMs (1000)") && e.contains("minCheckSpeechMs (1500)"),
                "{e}"
            ),
            (r, _) => panic!("check {check} / min {min}: unexpected {r:?}"),
        }
    }
    let d = SpeakerGateConfig::default();
    assert_eq!(
        (
            d.threshold,
            d.check_speech_ms,
            d.min_check_speech_ms,
            d.enroll_speech_ms,
            d.verify_timeout_ms
        ),
        (0.459, 1500, 1500, 3000, 500)
    );
    assert!(!d.enabled);
    assert!(
        !d.suppress_short_barge_in,
        "opt-in option is off by default"
    );
}

#[tokio::test]
async fn agent_new_rejects_bad_gate_config() {
    let registry = Arc::new(VendorRegistry::new());
    let mut cfg = agent_config(gate_cfg(SpeakerMismatchAction::Flag));
    cfg.speaker_gate.model_path = None;
    assert!(VoiceAgent::new(cfg, Arc::clone(&registry)).is_err());
    let mut cfg = agent_config(gate_cfg(SpeakerMismatchAction::Flag));
    cfg.speaker_gate.threshold = 1.5;
    assert!(VoiceAgent::new(cfg, registry).is_err());
}

/// `barge_in` names the utterance that barged in, on the immediate path (no reference yet) and
/// on the verdict path (enrolled caller), so consumers pair it by id, not by time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn barge_in_carries_utterance_id_on_immediate_and_verdict_paths() {
    fn ids(rig: &Rig) -> (Option<String>, Option<String>, Option<String>) {
        let barge = rig
            .log
            .iter()
            .rev()
            .find(|e| e.kind == SpeechEventKind::BargeIn)
            .and_then(|e| e.utterance_id.clone());
        let start = rig
            .log
            .iter()
            .rev()
            .find(|e| e.kind == SpeechEventKind::UserSpeakingStart)
            .and_then(|e| e.utterance_id.clone());
        let final_id = rig.finals().last().and_then(|e| e.utterance_id.clone());
        (barge, start, final_id)
    }

    // Immediate path: nothing enrolled, the barge fires on the first frames.
    let mut rig = rig_with(agent_config(gate_cfg(SpeakerMismatchAction::Flag))).await;
    rig.start_speaking().await;
    rig.script.lock().unwrap().final_on_finalize = Some("hello".into());
    rig.feed(&loud_stereo_frame(), 3).await;
    assert!(rig.wait_event(SpeechEventKind::BargeIn, 2000).await);
    rig.feed(&loud_stereo_frame(), 12).await;
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    let (barge, start, final_id) = ids(&rig);
    assert!(barge.is_some(), "immediate barge_in has an utterance id");
    assert_eq!(barge, start);
    assert_eq!(barge, final_id);
    rig.agent.stop().await.unwrap();

    // Verdict path: enrolled caller, the barge fires on the verdict.
    let mut rig = rig_with(agent_config(gate_cfg(SpeakerMismatchAction::Flag))).await;
    rig.enroll().await;
    rig.start_speaking().await;
    rig.script.lock().unwrap().final_on_finalize = Some("let me interrupt".into());
    rig.feed(&loud_stereo_frame(), 15).await;
    assert!(rig.wait_event(SpeechEventKind::BargeIn, 3000).await);
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    let (barge, start, final_id) = ids(&rig);
    assert!(barge.is_some(), "verdict barge_in has an utterance id");
    assert_eq!(barge, start);
    assert_eq!(barge, final_id);
    rig.agent.stop().await.unwrap();
}

/// One verdict per utterance key: a second speech segment that joins the same utterance during
/// the gate hold (brief gap, same stream) neither starts a new check nor relabels the final.
/// `queued_other` stays queued when no second check runs.
async fn second_segment_on_same_key(on_mismatch: SpeakerMismatchAction) -> (Rig, usize, usize) {
    let mut rig = rig_with(agent_config(gate_cfg(on_mismatch))).await;
    rig.enroll().await;
    let finals_before = rig.finals().len();
    rig.script.lock().unwrap().final_on_finalize = Some("caller then bystander".into());
    // Caller segment: 300 ms of speech, the 200 ms check scores REF (caller).
    rig.feed(&loud_stereo_frame(), 15).await;
    sleep(Duration::from_millis(150)).await;
    // A mismatching embedding for any further check of this utterance.
    rig.queue
        .lock()
        .unwrap()
        .push_back(Behavior::Vector(OTHER.to_vec()));
    // Brief gap (SpeechEnd, then SpeechStart in the first half of the 80 ms hold): same key.
    rig.feed(&silent_stereo_frame(), 2).await;
    rig.feed(&loud_stereo_frame(), 15).await;
    sleep(Duration::from_millis(150)).await;
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    let queued = rig.queue.lock().unwrap().len();
    (rig, finals_before, queued)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_verdict_is_final_for_a_merged_utterance() {
    let (mut rig, finals_before, queued) =
        second_segment_on_same_key(SpeakerMismatchAction::Flag).await;
    assert_eq!(
        queued, 1,
        "the joined segment must not start a second check"
    );
    let finals = rig.finals();
    assert_eq!(
        finals.len(),
        finals_before + 1,
        "one final for the merged utterance"
    );
    let last = finals.last().copied().unwrap().clone();
    assert_eq!(last.text.as_deref(), Some("caller then bystander"));
    assert_eq!(last.speaker.as_deref(), Some("caller"));
    assert_eq!(rig.count(SpeechEventKind::UserSpeechIgnored), 0);
    rig.drain();
    rig.agent.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_verdict_is_final_with_drop() {
    let (mut rig, finals_before, queued) =
        second_segment_on_same_key(SpeakerMismatchAction::Drop).await;
    assert_eq!(
        queued, 1,
        "the joined segment must not start a second check"
    );
    let finals = rig.finals();
    assert_eq!(
        finals.len(),
        finals_before + 1,
        "a caller-labelled final is not dropped"
    );
    let last = finals.last().copied().unwrap().clone();
    assert_eq!(last.speaker.as_deref(), Some("caller"));
    assert_eq!(rig.count(SpeechEventKind::UserSpeechIgnored), 0);
    rig.drain();
    rig.agent.stop().await.unwrap();
}

// ---- re-check after a first `other` verdict (recheck_on_other) -------------------------------

/// `gate_cfg` checks 200 ms, so the re-check window ends at 400 ms of speech (20 frames).
fn recheck_bound_frames() -> usize {
    (recheck_barge_earliest_ms(gate_cfg(SpeakerMismatchAction::Flag).check_speech_ms, 2) / 20)
        as usize
}

fn queue_checks(rig: &Rig, behaviors: Vec<Behavior>) {
    rig.queue.lock().unwrap().extend(behaviors);
}

/// Ends the live utterance; without a barge-in the final waits for playback, so end it.
async fn finish_utterance(rig: &mut Rig) {
    rig.feed(&silent_stereo_frame(), 30).await;
    rig.agent.flush_tts().await.unwrap();
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
}

fn last_final(rig: &Rig, base: usize) -> SpeechEvent {
    rig.log[base..]
        .iter()
        .rev()
        .find(|e| e.kind == SpeechEventKind::UserSpeechFinal)
        .cloned()
        .expect("final")
}

fn barges_since(rig: &Rig, base: usize) -> Vec<SpeechEvent> {
    rig.log[base..]
        .iter()
        .filter(|e| e.kind == SpeechEventKind::BargeIn)
        .cloned()
        .collect()
}

/// Babble opens the VAD and runs into the caller: the first window scores `other`, the second
/// `caller`. The held barge-in fires once, with the utterance's id, no earlier than the re-check
/// bound, and before the final, which says `caller` with `speaker_rechecked`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recheck_upgrades_a_merged_utterance_to_caller() {
    let mut rig = rig_with(agent_config(gate_cfg(SpeakerMismatchAction::Flag))).await;
    rig.enroll().await;
    let base = rig.log.len();
    rig.start_speaking().await;
    queue_checks(
        &rig,
        vec![
            Behavior::Vector(OTHER.to_vec()),
            Behavior::Vector(REF.to_vec()),
        ],
    );
    rig.script.lock().unwrap().final_on_finalize = Some("babble then caller".into());
    rig.feed(&loud_stereo_frame(), recheck_bound_frames() - 1)
        .await;
    sleep(Duration::from_millis(200)).await;
    rig.drain();
    assert!(
        barges_since(&rig, base).is_empty(),
        "first window said other: the barge-in is held until the re-check bound"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while !rig.queue.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "re-check never went out");
        rig.feed(&loud_stereo_frame(), 1).await;
        sleep(Duration::from_millis(5)).await;
    }
    assert!(rig.wait_event(SpeechEventKind::BargeIn, 3000).await);
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    let barges = barges_since(&rig, base);
    assert_eq!(barges.len(), 1, "one barge-in");
    let fin = last_final(&rig, base);
    assert_eq!(fin.text.as_deref(), Some("babble then caller"));
    assert_eq!(fin.speaker.as_deref(), Some("caller"));
    assert_eq!(fin.speaker_rechecked, Some(true));
    assert!(fin.utterance_id.is_some());
    assert_eq!(barges[0].utterance_id, fin.utterance_id, "same utterance");
    let pos = |pred: &dyn Fn(&SpeechEvent) -> bool| rig.log[base..].iter().position(pred).unwrap();
    assert!(
        pos(&|e| e.kind == SpeechEventKind::BargeIn)
            < pos(&|e| e.kind == SpeechEventKind::UserSpeechFinal
                && e.text.as_deref() == Some("babble then caller")),
        "barge_in precedes the final"
    );
    assert!(rig.queue.lock().unwrap().is_empty(), "exactly two checks");
    rig.agent.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recheck_other_then_other_stays_other_without_barge() {
    let mut rig = rig_with(agent_config(gate_cfg(SpeakerMismatchAction::Flag))).await;
    rig.enroll().await;
    let base = rig.log.len();
    rig.start_speaking().await;
    queue_checks(
        &rig,
        vec![
            Behavior::Vector(OTHER.to_vec()),
            Behavior::Vector(OTHER.to_vec()),
            Behavior::Vector(REF.to_vec()),
        ],
    );
    rig.script.lock().unwrap().final_on_finalize = Some("long bystander".into());
    rig.feed(&loud_stereo_frame(), recheck_bound_frames() - 1)
        .await;
    // Keep the utterance going until the second check (the re-check) has been taken; the third
    // queued behavior stays as the proof that there is no third check.
    let deadline = Instant::now() + Duration::from_secs(5);
    while rig.queue.lock().unwrap().len() > 1 {
        assert!(Instant::now() < deadline, "re-check never went out");
        rig.feed(&loud_stereo_frame(), 1).await;
        sleep(Duration::from_millis(5)).await;
    }
    finish_utterance(&mut rig).await;
    assert!(barges_since(&rig, base).is_empty(), "no barge-in");
    let fin = last_final(&rig, base);
    assert_eq!(fin.speaker.as_deref(), Some("other"));
    assert_eq!(fin.speaker_rechecked, Some(true));
    assert_eq!(rig.queue.lock().unwrap().len(), 1, "exactly two checks");
    rig.agent.stop().await.unwrap();
}

/// `caller` first: one check, never re-checked, even when later audio is a bystander.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recheck_never_runs_after_a_caller_verdict() {
    let mut rig = rig_with(agent_config(gate_cfg(SpeakerMismatchAction::Flag))).await;
    rig.enroll().await;
    let base = rig.log.len();
    rig.start_speaking().await;
    queue_checks(
        &rig,
        vec![
            Behavior::Vector(REF.to_vec()),
            Behavior::Vector(OTHER.to_vec()),
        ],
    );
    rig.script.lock().unwrap().final_on_finalize = Some("caller then tv".into());
    rig.feed(&loud_stereo_frame(), recheck_bound_frames() + 5)
        .await;
    assert!(rig.wait_event(SpeechEventKind::BargeIn, 3000).await);
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    assert_eq!(barges_since(&rig, base).len(), 1);
    let fin = last_final(&rig, base);
    assert_eq!(fin.speaker.as_deref(), Some("caller"));
    assert_eq!(fin.speaker_rechecked, None);
    assert_eq!(rig.queue.lock().unwrap().len(), 1, "exactly one check");
    rig.agent.stop().await.unwrap();
}

/// `unknown` first (failed check, fail open): no re-check, barge-in as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recheck_never_runs_after_an_unknown_verdict() {
    let mut rig = rig_with(agent_config(gate_cfg(SpeakerMismatchAction::Flag))).await;
    rig.enroll().await;
    let base = rig.log.len();
    rig.start_speaking().await;
    queue_checks(&rig, vec![Behavior::Fail, Behavior::Vector(OTHER.to_vec())]);
    rig.script.lock().unwrap().final_on_finalize = Some("failed check".into());
    rig.feed(&loud_stereo_frame(), recheck_bound_frames() + 5)
        .await;
    assert!(rig.wait_event(SpeechEventKind::BargeIn, 3000).await);
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    let fin = last_final(&rig, base);
    assert_eq!(fin.speaker.as_deref(), Some("unknown"));
    assert_eq!(fin.speaker_unknown_reason.as_deref(), Some("error"));
    assert_eq!(fin.speaker_rechecked, None);
    assert_eq!(rig.queue.lock().unwrap().len(), 1, "exactly one check");
    rig.agent.stop().await.unwrap();
}

/// The utterance ends before the second window fills: no re-check, `other`, no barge-in.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recheck_skipped_when_the_utterance_ends_before_the_window() {
    let mut rig = rig_with(agent_config(gate_cfg(SpeakerMismatchAction::Flag))).await;
    rig.enroll().await;
    let base = rig.log.len();
    rig.start_speaking().await;
    queue_checks(
        &rig,
        vec![
            Behavior::Vector(OTHER.to_vec()),
            Behavior::Vector(REF.to_vec()),
        ],
    );
    rig.script.lock().unwrap().final_on_finalize = Some("short bystander".into());
    rig.feed(&loud_stereo_frame(), recheck_bound_frames() - 5)
        .await;
    sleep(Duration::from_millis(300)).await;
    finish_utterance(&mut rig).await;
    assert!(barges_since(&rig, base).is_empty(), "no barge-in");
    let fin = last_final(&rig, base);
    assert_eq!(fin.speaker.as_deref(), Some("other"));
    assert_eq!(fin.speaker_rechecked, None);
    assert_eq!(rig.queue.lock().unwrap().len(), 1, "exactly one check");
    rig.agent.stop().await.unwrap();
}

/// `recheck_on_other: false` is the one-check behaviour of 0.14.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recheck_off_keeps_one_check() {
    let mut cfg = gate_cfg(SpeakerMismatchAction::Flag);
    cfg.recheck_on_other = false;
    let mut rig = rig_with(agent_config(cfg)).await;
    rig.enroll().await;
    let base = rig.log.len();
    rig.start_speaking().await;
    queue_checks(
        &rig,
        vec![
            Behavior::Vector(OTHER.to_vec()),
            Behavior::Vector(REF.to_vec()),
        ],
    );
    rig.script.lock().unwrap().final_on_finalize = Some("babble then caller".into());
    rig.feed(&loud_stereo_frame(), recheck_bound_frames() + 5)
        .await;
    sleep(Duration::from_millis(300)).await;
    finish_utterance(&mut rig).await;
    assert!(barges_since(&rig, base).is_empty(), "no barge-in");
    let fin = last_final(&rig, base);
    assert_eq!(fin.speaker.as_deref(), Some("other"));
    assert_eq!(fin.speaker_rechecked, None);
    assert_eq!(rig.queue.lock().unwrap().len(), 1, "exactly one check");
    rig.agent.stop().await.unwrap();
}

/// Flake reproduction (`flaky-tests-root-cause.md`): a `WaitFor` released before the verifier
/// reaches `embed` must not be lost. With `notify_waiters` the release is dropped, the check runs
/// into `verify_timeout_ms` (3 s) and the final is `unknown`; `notify_one` keeps a permit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waitfor_release_sent_before_embed_is_not_lost() {
    let mut cfg = gate_cfg(SpeakerMismatchAction::Flag);
    cfg.verify_timeout_ms = 3000;
    let mut rig = rig_with(agent_config(cfg)).await;
    rig.enroll().await;
    let base = rig.log.len();
    rig.start_speaking().await;
    let release = Arc::new(Notify::new());
    queue_checks(
        &rig,
        vec![Behavior::WaitFor(Arc::clone(&release), OTHER.to_vec())],
    );
    release.notify_one();
    rig.script.lock().unwrap().final_on_finalize = Some("early release".into());
    rig.feed(&loud_stereo_frame(), 12).await;
    rig.feed(&silent_stereo_frame(), 30).await;
    rig.agent.flush_tts().await.unwrap();
    rig.feed(&silent_stereo_frame(), 30).await;
    let deadline = Instant::now() + Duration::from_millis(1000);
    let mut fin = None;
    while Instant::now() < deadline {
        rig.drain();
        fin = rig.log[base..]
            .iter()
            .find(|e| {
                e.kind == SpeechEventKind::UserSpeechFinal
                    && e.text.as_deref() == Some("early release")
            })
            .cloned();
        if fin.is_some() {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }
    let fin = fin.expect("final within 1 s");
    assert_eq!(fin.speaker.as_deref(), Some("other"));
    assert!(
        !rig.agent
            .speaker_gate_warnings()
            .iter()
            .any(|w| w.contains("verify timeout")),
        "the early release was lost"
    );
    rig.agent.stop().await.unwrap();
}

/// The re-check is still running when agent playback ends. Its `caller` result only labels the
/// final (`caller`, `speaker_rechecked`): the agent is no longer speaking, so there is nothing to
/// interrupt and no `barge_in`, also not later. Order is fixed by the held re-check: playback
/// ends and the final is parked before the re-check is released.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recheck_still_running_when_playback_ends_labels_caller_without_barge() {
    let mut cfg = gate_cfg(SpeakerMismatchAction::Flag);
    cfg.verify_timeout_ms = 3000;
    let mut rig = rig_with(agent_config(cfg)).await;
    rig.enroll().await;
    let base = rig.log.len();
    rig.start_speaking().await;
    let release = Arc::new(Notify::new());
    queue_checks(
        &rig,
        vec![
            Behavior::Vector(OTHER.to_vec()),
            Behavior::WaitFor(Arc::clone(&release), REF.to_vec()),
        ],
    );
    rig.script.lock().unwrap().final_on_finalize = Some("caller after playback".into());
    rig.feed(&loud_stereo_frame(), recheck_bound_frames() - 1)
        .await;
    // The re-check goes out only once the first `other` verdict is in, which the verifier task
    // stores on its own schedule. Keep the utterance going until the fake embedder has taken the
    // second (held) check from the queue, so the re-check is in flight before playback ends.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !rig.queue.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "re-check never went out");
        rig.feed(&loud_stereo_frame(), 1).await;
        sleep(Duration::from_millis(5)).await;
    }
    rig.feed(&silent_stereo_frame(), 30).await;
    rig.drain();
    assert!(
        barges_since(&rig, base).is_empty(),
        "first check said other and the re-check is held: no barge-in yet"
    );

    // Playback ends while the re-check is still held.
    rig.agent.flush_tts().await.unwrap();
    assert!(
        rig.wait_event(SpeechEventKind::AgentSpeakingEnd, 2000)
            .await,
        "playback ended"
    );
    rig.feed(&silent_stereo_frame(), 30).await;
    sleep(Duration::from_millis(300)).await;
    rig.drain();
    let is_final = |e: &SpeechEvent| {
        e.kind == SpeechEventKind::UserSpeechFinal
            && e.text.as_deref() == Some("caller after playback")
    };
    assert!(
        !rig.log[base..].iter().any(is_final),
        "the final waits for the held re-check"
    );

    release.notify_one();
    let deadline = Instant::now() + Duration::from_millis(2000);
    let mut fin = None;
    while Instant::now() < deadline {
        rig.drain();
        fin = rig.log[base..].iter().find(|e| is_final(e)).cloned();
        if fin.is_some() {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }
    let fin = fin.expect("final after the re-check");
    assert_eq!(fin.speaker.as_deref(), Some("caller"));
    assert_eq!(fin.speaker_rechecked, Some(true));
    sleep(Duration::from_millis(300)).await;
    rig.drain();
    assert!(
        barges_since(&rig, base).is_empty(),
        "nothing left to interrupt: no barge_in, also after a drain"
    );
    rig.agent.stop().await.unwrap();
}

// ---- consecutive re-checks up to `recheck_max_windows` ------------------------------------------

fn cfg_cap(cap: u32) -> SpeakerGateConfig {
    SpeakerGateConfig {
        recheck_max_windows: cap,
        verify_timeout_ms: 1000,
        ..gate_cfg(SpeakerMismatchAction::Flag)
    }
}

/// Feeds one loud frame at a time until the fake embedder's queue holds at most `left` checks.
/// The queue is the clock: a check leaves it when its window is embedded.
async fn feed_until_queue_len(rig: &Rig, left: usize) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while rig.queue.lock().unwrap().len() > left {
        assert!(
            Instant::now() < deadline,
            "queue never drained to {left} (now {})",
            rig.queue.lock().unwrap().len()
        );
        rig.feed(&loud_stereo_frame(), 1).await;
        sleep(Duration::from_millis(3)).await;
    }
}

/// Waits (3 s bound) until the gate has held a barge-in for a further window.
async fn wait_hold(rig: &Rig) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while rig.agent.speaker_gate_hold_count() < 1 {
        assert!(Instant::now() < deadline, "barge-in was never held");
        sleep(Duration::from_millis(5)).await;
    }
}

fn others(n: usize) -> Vec<Behavior> {
    vec![Behavior::Vector(OTHER.to_vec()); n]
}

/// `k` windows say other, then the caller speaks: one barge-in on window k+1, same utterance id,
/// before the final; the final says caller with the window count.
async fn other_k_windows_then_caller(k: usize) {
    let mut rig = rig_with(agent_config(cfg_cap(DEFAULT_RECHECK_MAX_WINDOWS))).await;
    rig.enroll().await;
    let base = rig.log.len();
    rig.start_speaking_for(400).await;
    let mut q = others(k);
    q.push(Behavior::Vector(REF.to_vec()));
    queue_checks(&rig, q);
    rig.script.lock().unwrap().final_on_finalize = Some("babble then caller".into());
    feed_until_queue_len(&rig, 1).await;
    rig.drain();
    assert!(
        barges_since(&rig, base).is_empty(),
        "k={k}: the caller's window is not embedded yet: no barge-in"
    );
    feed_until_queue_len(&rig, 0).await;
    assert!(
        rig.wait_event(SpeechEventKind::BargeIn, 3000).await,
        "k={k}"
    );
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    let barges = barges_since(&rig, base);
    assert_eq!(barges.len(), 1, "k={k}: exactly one barge-in");
    let fin = last_final(&rig, base);
    assert_eq!(fin.speaker.as_deref(), Some("caller"), "k={k}");
    assert_eq!(fin.speaker_rechecked, Some(true), "k={k}");
    assert_eq!(fin.speaker_check_windows, Some(k as u32 + 1), "k={k}");
    assert_eq!(barges[0].utterance_id, fin.utterance_id, "k={k}");
    let pos = |pred: &dyn Fn(&SpeechEvent) -> bool| rig.log[base..].iter().position(pred).unwrap();
    assert!(
        pos(&|e| e.kind == SpeechEventKind::BargeIn)
            < pos(&|e| e.kind == SpeechEventKind::UserSpeechFinal),
        "k={k}: barge_in precedes the final"
    );
    assert!(rig.queue.lock().unwrap().is_empty(), "k={k}");
    rig.agent.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recheck_other_for_1_window_then_caller_barges_once() {
    other_k_windows_then_caller(1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recheck_other_for_3_windows_then_caller_barges_once() {
    other_k_windows_then_caller(3).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recheck_other_for_6_windows_then_caller_barges_once() {
    other_k_windows_then_caller(6).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recheck_stops_at_the_cap() {
    let mut rig = rig_with(agent_config(cfg_cap(DEFAULT_RECHECK_MAX_WINDOWS))).await;
    rig.enroll().await;
    let base = rig.log.len();
    rig.start_speaking_for(400).await;
    queue_checks(&rig, others(DEFAULT_RECHECK_MAX_WINDOWS as usize + 1));
    rig.script.lock().unwrap().final_on_finalize = Some("long bystander".into());
    feed_until_queue_len(&rig, 1).await;
    // Many more windows of speech: the default cap holds the 13th check back.
    rig.feed(&loud_stereo_frame(), 100).await;
    sleep(Duration::from_millis(200)).await;
    assert_eq!(
        rig.queue.lock().unwrap().len(),
        1,
        "window 12 is scored, window 13 is not"
    );
    finish_utterance(&mut rig).await;
    let fin = last_final(&rig, base);
    assert_eq!(fin.speaker.as_deref(), Some("other"));
    assert_eq!(fin.speaker_check_windows, Some(DEFAULT_RECHECK_MAX_WINDOWS));
    assert!(barges_since(&rig, base).is_empty());
    rig.agent.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recheck_cap_zero_checks_until_the_final() {
    let mut rig = rig_with(agent_config(cfg_cap(0))).await;
    rig.enroll().await;
    let base = rig.log.len();
    rig.start_speaking_for(600).await;
    let mut q = others(12);
    q.push(Behavior::Vector(REF.to_vec()));
    queue_checks(&rig, q);
    rig.script.lock().unwrap().final_on_finalize = Some("very long bystander".into());
    feed_until_queue_len(&rig, 0).await;
    assert!(rig.wait_event(SpeechEventKind::BargeIn, 3000).await);
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    assert_eq!(barges_since(&rig, base).len(), 1);
    let fin = last_final(&rig, base);
    assert_eq!(fin.speaker.as_deref(), Some("caller"));
    assert_eq!(fin.speaker_check_windows, Some(13));
    rig.agent.stop().await.unwrap();
}

/// A caller re-check result never gets overwritten: no window starts after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recheck_never_downgrades_a_caller_recheck() {
    let mut rig = rig_with(agent_config(cfg_cap(DEFAULT_RECHECK_MAX_WINDOWS))).await;
    rig.enroll().await;
    let base = rig.log.len();
    rig.start_speaking_for(400).await;
    let mut q = vec![
        Behavior::Vector(OTHER.to_vec()),
        Behavior::Vector(REF.to_vec()),
    ];
    q.extend(others(3));
    queue_checks(&rig, q);
    rig.script.lock().unwrap().final_on_finalize = Some("caller late".into());
    feed_until_queue_len(&rig, 3).await;
    rig.feed(&loud_stereo_frame(), 80).await;
    sleep(Duration::from_millis(200)).await;
    assert_eq!(
        rig.queue.lock().unwrap().len(),
        3,
        "no check after a caller verdict"
    );
    finish_utterance(&mut rig).await;
    let fin = last_final(&rig, base);
    assert_eq!(fin.speaker.as_deref(), Some("caller"));
    assert_eq!(fin.speaker_check_windows, Some(2));
    rig.agent.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn caller_first_verdict_is_never_rechecked_default_cap() {
    let mut rig = rig_with(agent_config(cfg_cap(DEFAULT_RECHECK_MAX_WINDOWS))).await;
    rig.enroll().await;
    let base = rig.log.len();
    rig.start_speaking_for(400).await;
    queue_checks(
        &rig,
        vec![
            Behavior::Vector(REF.to_vec()),
            Behavior::Vector(OTHER.to_vec()),
        ],
    );
    rig.script.lock().unwrap().final_on_finalize = Some("caller from the start".into());
    feed_until_queue_len(&rig, 1).await;
    rig.feed(&loud_stereo_frame(), 70).await;
    sleep(Duration::from_millis(200)).await;
    assert_eq!(rig.queue.lock().unwrap().len(), 1, "one check only");
    finish_utterance(&mut rig).await;
    let fin = last_final(&rig, base);
    assert_eq!(fin.speaker.as_deref(), Some("caller"));
    assert_eq!(fin.speaker_check_windows, Some(1));
    assert_eq!(fin.speaker_rechecked, None);
    rig.agent.stop().await.unwrap();
}

/// A caller window result for utterance A is stored, but delivered only after A's final and
/// while B is live (delivery parked): it fires nothing for A or B and never touches B's verdict
/// (`rt.stale-event-by-key`). The verifier is sequential, so B's first check is embedded once the
/// parked delivery is released.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recheck_result_for_an_ended_key_never_touches_the_next_utterance() {
    let mut rig = rig_with(agent_config(cfg_cap(DEFAULT_RECHECK_MAX_WINDOWS))).await;
    rig.enroll().await;
    // Any check beyond the scripted ones says other.
    *rig.default.lock().unwrap() = Behavior::Vector(OTHER.to_vec());
    let base = rig.log.len();
    let lens_before = rig.lens.lock().unwrap().len();
    rig.start_speaking_for(400).await;
    queue_checks(
        &rig,
        vec![
            Behavior::Vector(OTHER.to_vec()), // A1
            Behavior::Vector(REF.to_vec()),   // A2: settles after A's final
            Behavior::Vector(OTHER.to_vec()), // B1
        ],
    );
    rig.script.lock().unwrap().final_on_finalize = Some("utterance a".into());
    feed_until_queue_len(&rig, 2).await;
    wait_hold(&rig).await;
    rig.agent.speaker_gate_park_verdicts(true);
    feed_until_queue_len(&rig, 1).await;
    // A ends: its final reads the stored caller result while delivery is parked.
    finish_utterance(&mut rig).await;
    let fin_a = last_final(&rig, base);
    assert_eq!(fin_a.text.as_deref(), Some("utterance a"));
    assert_eq!(fin_a.speaker.as_deref(), Some("caller"));
    // B is live and speaking; its first check cannot be embedded until the verifier is released.
    let base_b = rig.log.len();
    rig.start_speaking_for(400).await;
    rig.script.lock().unwrap().final_on_finalize = Some("utterance b".into());
    rig.feed(&loud_stereo_frame(), 15).await;
    rig.agent.speaker_gate_park_verdicts(false);
    feed_until_queue_len(&rig, 0).await;
    sleep(Duration::from_millis(300)).await;
    rig.drain();
    assert_eq!(
        rig.lens.lock().unwrap().len(),
        lens_before + 3,
        "A1, A2, B1"
    );
    assert!(
        !rig.agent
            .speaker_gate_warnings()
            .iter()
            .any(|w| w.contains("timeout")),
        "A's result settled, it did not time out"
    );
    assert!(
        barges_since(&rig, base).is_empty(),
        "A's late caller result fires nothing, for A or for B"
    );
    finish_utterance(&mut rig).await;
    let fin_b = last_final(&rig, base_b);
    assert_eq!(fin_b.text.as_deref(), Some("utterance b"));
    assert_eq!(fin_b.speaker.as_deref(), Some("other"));
    assert!(barges_since(&rig, base).is_empty());
    rig.agent.stop().await.unwrap();
}

/// The first verdict is late: the second window is cut on the first frame after it settles (not
/// queued behind it, not at a stale boundary), and carries pre-roll plus the latest window.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_first_verdict_cuts_the_next_window_after_it_settles() {
    let mut rig = rig_with(agent_config(cfg_cap(DEFAULT_RECHECK_MAX_WINDOWS))).await;
    rig.enroll().await;
    let base = rig.log.len();
    let lens_before = rig.lens.lock().unwrap().len();
    rig.start_speaking_for(400).await;
    let release = Arc::new(Notify::new());
    queue_checks(
        &rig,
        vec![
            Behavior::WaitFor(Arc::clone(&release), OTHER.to_vec()),
            Behavior::Vector(REF.to_vec()),
        ],
    );
    rig.script.lock().unwrap().final_on_finalize = Some("late verdict".into());
    // Past the second window's boundary with the first verdict still pending.
    feed_until_queue_len(&rig, 1).await;
    rig.feed(&loud_stereo_frame(), 30).await;
    sleep(Duration::from_millis(100)).await;
    rig.drain();
    assert_eq!(
        rig.lens.lock().unwrap().len(),
        lens_before + 1,
        "no window while the verdict is out"
    );
    assert!(barges_since(&rig, base).is_empty());
    release.notify_one();
    feed_until_queue_len(&rig, 0).await;
    {
        let lens = rig.lens.lock().unwrap();
        assert_eq!(lens.len(), lens_before + 2);
        assert_eq!(
            lens[lens_before + 1],
            (300 + 200) * 32,
            "pre-roll plus the latest window"
        );
    }
    assert!(rig.wait_event(SpeechEventKind::BargeIn, 3000).await);
    rig.agent.stop().await.unwrap();
}

/// A caller re-check result that lands after the final (agent idle) must not interrupt the next
/// reply: the final drops the held barge-in when the agent is not speaking.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn caller_recheck_after_the_final_while_idle_never_barges_the_next_reply() {
    let mut rig = rig_with(agent_config(cfg_cap(2))).await;
    rig.enroll().await;
    let base = rig.log.len();
    rig.start_speaking_for(400).await;
    let release = Arc::new(Notify::new());
    queue_checks(
        &rig,
        vec![
            Behavior::Vector(OTHER.to_vec()),
            Behavior::WaitFor(Arc::clone(&release), REF.to_vec()),
        ],
    );
    rig.script.lock().unwrap().final_on_finalize = Some("caller after playback".into());
    feed_until_queue_len(&rig, 0).await;
    // The window-2 embed waits for `release`, so the first verdict has been handed over; wait
    // until its handler holds the barge-in, then park the next delivery.
    wait_hold(&rig).await;
    rig.agent.speaker_gate_park_verdicts(true);
    release.notify_one();
    rig.feed(&silent_stereo_frame(), 30).await;
    rig.agent.flush_tts().await.unwrap();
    assert!(
        rig.wait_event(SpeechEventKind::AgentSpeakingEnd, 3000)
            .await
    );
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    let fin = last_final(&rig, base);
    assert_eq!(
        fin.speaker.as_deref(),
        Some("caller"),
        "final carries the stored re-check"
    );
    assert!(barges_since(&rig, base).is_empty());
    // Next reply is live when the parked delivery finally runs.
    let base2 = rig.log.len();
    rig.start_speaking_for(400).await;
    rig.agent.speaker_gate_park_verdicts(false);
    sleep(Duration::from_millis(500)).await;
    rig.drain();
    assert!(
        barges_since(&rig, base2).is_empty(),
        "stale caller re-check must not barge into the next reply"
    );
    rig.agent.stop().await.unwrap();
}

/// A window that times out or fails (`unknown`) keeps the barge-in held while later windows run;
/// the caller's window then barges once.
async fn recheck_unknown_then_caller(middle: Behavior) {
    let mut cfg = cfg_cap(DEFAULT_RECHECK_MAX_WINDOWS);
    cfg.verify_timeout_ms = 300;
    let mut rig = rig_with(agent_config(cfg)).await;
    rig.enroll().await;
    let base = rig.log.len();
    rig.start_speaking_for(600).await;
    queue_checks(
        &rig,
        vec![
            Behavior::Vector(OTHER.to_vec()),
            middle,
            Behavior::Vector(REF.to_vec()),
        ],
    );
    rig.script.lock().unwrap().final_on_finalize = Some("babble then caller".into());
    feed_until_queue_len(&rig, 0).await;
    assert!(rig.wait_event(SpeechEventKind::BargeIn, 3000).await);
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    let barges = barges_since(&rig, base);
    assert_eq!(barges.len(), 1, "exactly one barge-in");
    let fin = last_final(&rig, base);
    assert_eq!(fin.speaker.as_deref(), Some("caller"));
    assert_eq!(fin.speaker_check_windows, Some(3));
    assert_eq!(barges[0].utterance_id, fin.utterance_id);
    rig.agent.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recheck_timeout_then_caller_barges_once() {
    recheck_unknown_then_caller(Behavior::Pending).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recheck_failure_then_caller_barges_once() {
    recheck_unknown_then_caller(Behavior::Fail).await;
}

/// Waits (3 s bound) until a final waits for its speaker verdict off the step lock.
async fn wait_final_pending(rig: &Rig) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while rig.agent.speaker_gate_finals_pending() < 1 {
        assert!(Instant::now() < deadline, "no final waits for its verdict");
        sleep(Duration::from_millis(5)).await;
    }
}

/// The agent stops speaking (playback ends) and the utterance closes: a final cannot be produced
/// while the agent speaks (`should_finalize_utterance` needs an idle agent), so the final starts
/// waiting for its verdict, and a new reply is queued before the verdict arrives (its playback
/// does not start while the final waits for its verdict).
async fn end_utterance_then_speak_again(rig: &mut Rig) {
    rig.feed(&silent_stereo_frame(), 30).await;
    rig.agent.flush_tts().await.unwrap();
    assert!(
        rig.wait_event(SpeechEventKind::AgentSpeakingEnd, 3000)
            .await
    );
    rig.feed(&silent_stereo_frame(), 30).await;
    wait_final_pending(rig).await;
    rig.queue_reply_for(600).await;
}

/// The caller's window result is stored while the final waits for it, but the reply the barge-in
/// was held against has ended and a new reply (R2) is queued when the final is emitted: the held
/// barge-in is dropped, before and after the final (`rt.stale-event-by-key`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn caller_recheck_after_its_playback_ended_never_barges_the_next_reply() {
    let mut cfg = cfg_cap(2);
    cfg.verify_timeout_ms = 5000;
    let mut rig = rig_with(agent_config(cfg)).await;
    rig.enroll().await;
    let base = rig.log.len();
    let lens_before = rig.lens.lock().unwrap().len();
    rig.start_speaking_for(600).await;
    let release = Arc::new(Notify::new());
    queue_checks(
        &rig,
        vec![
            Behavior::Vector(OTHER.to_vec()),
            Behavior::WaitFor(Arc::clone(&release), REF.to_vec()),
        ],
    );
    rig.script.lock().unwrap().final_on_finalize = Some("caller over babble".into());
    feed_until_queue_len(&rig, 0).await;
    wait_hold(&rig).await;
    let deadline = Instant::now() + Duration::from_secs(3);
    while rig.lens.lock().unwrap().len() < lens_before + 2 {
        assert!(Instant::now() < deadline, "second window never embedded");
        sleep(Duration::from_millis(5)).await;
    }
    end_utterance_then_speak_again(&mut rig).await;
    rig.drain();
    assert!(barges_since(&rig, base).is_empty(), "nothing fired yet");
    rig.agent.speaker_gate_park_verdicts(true);
    release.notify_one();
    let mut got_final = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && !got_final {
        rig.drain();
        got_final = rig.log[base..]
            .iter()
            .any(|e| e.kind == SpeechEventKind::UserSpeechFinal);
        sleep(Duration::from_millis(10)).await;
    }
    assert!(got_final, "final emitted while delivery is parked");
    rig.agent.speaker_gate_park_verdicts(false);
    sleep(Duration::from_millis(500)).await;
    rig.drain();
    let fin = last_final(&rig, base);
    assert_eq!(fin.speaker.as_deref(), Some("caller"));
    assert!(
        barges_since(&rig, base).is_empty(),
        "A's barge-in belongs to R1: nothing fires into R2, before or after the final"
    );
    rig.agent.stop().await.unwrap();
}

/// Delivery path: the held barge-in was raised during reply R1; R1 ends and R2 starts while A's
/// utterance is still live (no final yet); the caller result then arrives: nothing fires.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn caller_recheck_after_playback_restarted_before_the_final_never_barges() {
    let mut cfg = cfg_cap(2);
    cfg.verify_timeout_ms = 5000;
    let mut rig = rig_with(agent_config(cfg)).await;
    rig.enroll().await;
    let base = rig.log.len();
    let lens_before = rig.lens.lock().unwrap().len();
    rig.start_speaking_for(600).await;
    let release = Arc::new(Notify::new());
    queue_checks(
        &rig,
        vec![
            Behavior::Vector(OTHER.to_vec()),
            Behavior::WaitFor(Arc::clone(&release), REF.to_vec()),
        ],
    );
    rig.script.lock().unwrap().final_on_finalize = Some("caller over babble".into());
    feed_until_queue_len(&rig, 0).await;
    wait_hold(&rig).await;
    let deadline = Instant::now() + Duration::from_secs(3);
    while rig.lens.lock().unwrap().len() < lens_before + 2 {
        assert!(Instant::now() < deadline, "second window never embedded");
        sleep(Duration::from_millis(5)).await;
    }
    // R1 ends and R2 starts; A's utterance is still live.
    rig.agent.flush_tts().await.unwrap();
    assert!(
        rig.wait_event(SpeechEventKind::AgentSpeakingEnd, 3000)
            .await
    );
    rig.start_speaking_for(600).await;
    rig.drain();
    assert!(barges_since(&rig, base).is_empty(), "nothing fired yet");
    release.notify_one();
    sleep(Duration::from_millis(500)).await;
    rig.drain();
    assert!(
        barges_since(&rig, base).is_empty(),
        "the caller result belongs to R1: no barge-in into R2"
    );
    rig.agent.stop().await.unwrap();
}

/// A window that times out at the final: the final reports what the product stores (`other`, the
/// first verdict stands) and the held barge-in is dropped, so nothing fires before or after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recheck_unknown_at_the_final_drops_the_held_barge() {
    let mut cfg = cfg_cap(DEFAULT_RECHECK_MAX_WINDOWS);
    cfg.verify_timeout_ms = 300;
    let mut rig = rig_with(agent_config(cfg)).await;
    rig.enroll().await;
    let base = rig.log.len();
    rig.start_speaking_for(600).await;
    queue_checks(
        &rig,
        vec![Behavior::Vector(OTHER.to_vec()), Behavior::Pending],
    );
    rig.script.lock().unwrap().final_on_finalize = Some("babble".into());
    feed_until_queue_len(&rig, 0).await;
    wait_hold(&rig).await;
    end_utterance_then_speak_again(&mut rig).await;
    // The Pending embed times out: the re-check result is unknown, the stored verdict stays other.
    let deadline = Instant::now() + Duration::from_secs(3);
    while !rig
        .agent
        .speaker_gate_warnings()
        .iter()
        .any(|w| w.contains("verify timeout"))
    {
        assert!(Instant::now() < deadline, "embed never timed out");
        sleep(Duration::from_millis(10)).await;
    }
    let mut got_final = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && !got_final {
        rig.drain();
        got_final = rig.log[base..]
            .iter()
            .any(|e| e.kind == SpeechEventKind::UserSpeechFinal);
        sleep(Duration::from_millis(10)).await;
    }
    assert!(got_final);
    sleep(Duration::from_millis(500)).await;
    rig.drain();
    let fin = last_final(&rig, base);
    assert_eq!(fin.speaker.as_deref(), Some("other"));
    assert!(
        barges_since(&rig, base).is_empty(),
        "no barge-in before or after the final, while the agent speaks again"
    );
    rig.agent.stop().await.unwrap();
}

// ---- a `short` verdict stays provisional while the key can rejoin ---------------------------
//
// A segment below `min_check_speech_ms` ends with `unknown` (`short`). When the same key rejoins
// during the gate hold (brief gap, same stream), the rejoined speech is checked like a first
// check; its window number continues the count (window 2).

/// Check 200 ms with min check 200 ms: a segment that ends before 10 frames of speech is `short`.
fn short_rejoin_cfg(suppress_short: bool, cap: u32) -> SpeakerGateConfig {
    SpeakerGateConfig {
        min_check_speech_ms: 200,
        suppress_short_barge_in: suppress_short,
        recheck_max_windows: cap,
        verify_timeout_ms: 1000,
        ..gate_cfg(SpeakerMismatchAction::Flag)
    }
}

/// Waits (3 s bound) until the verdict handler has applied `n` verdicts in total.
async fn wait_verdicts_applied(rig: &Rig, n: u64) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while rig.agent.speaker_gate_verdicts_applied() < n {
        assert!(
            Instant::now() < deadline,
            "verdict {n} never applied (now {})",
            rig.agent.speaker_gate_verdicts_applied()
        );
        tokio::task::yield_now().await;
    }
}

/// A short segment (about 100 ms of speech), then SpeechEnd. Returns once its `short` verdict is
/// applied, still inside the 80 ms gate hold (the hold counts fed frames, not wall time), so the
/// next loud frames rejoin the same key.
async fn short_segment(rig: &Rig) {
    short_segment_of(rig, 6).await;
}

async fn short_segment_of(rig: &Rig, loud: usize) {
    let before = rig.agent.speaker_gate_verdicts_applied();
    rig.feed(&loud_stereo_frame(), loud).await;
    rig.feed(&silent_stereo_frame(), 2).await;
    wait_verdicts_applied(rig, before + 1).await;
}

fn finals_with(rig: &Rig, base: usize, text: &str) -> usize {
    rig.log[base..]
        .iter()
        .filter(|e| e.kind == SpeechEventKind::UserSpeechFinal && e.text.as_deref() == Some(text))
        .count()
}

/// Short segment, then a bystander rejoins the same key while the agent speaks: the rejoined
/// speech is checked (window 2, `other`), the barge-in is suppressed, and re-checks continue as
/// after any `other` (window 3, `other`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn short_then_rejoin_other_is_checked_and_suppressed() {
    let mut rig = rig_with(agent_config(short_rejoin_cfg(
        false,
        DEFAULT_RECHECK_MAX_WINDOWS,
    )))
    .await;
    rig.enroll().await;
    let base = rig.log.len();
    let embeds = rig.lens.lock().unwrap().len();
    rig.script.lock().unwrap().final_on_finalize = Some("short then bystander".into());
    short_segment(&rig).await;
    rig.start_speaking_for(400).await;
    queue_checks(&rig, others(2));
    feed_until_queue_len(&rig, 0).await;
    rig.drain();
    assert!(
        barges_since(&rig, base).is_empty(),
        "the rejoined bystander is checked: no barge-in"
    );
    finish_utterance(&mut rig).await;
    assert!(barges_since(&rig, base).is_empty(), "no barge-in");
    assert_eq!(
        finals_with(&rig, base, "short then bystander"),
        1,
        "one merged final"
    );
    let fin = last_final(&rig, base);
    assert_eq!(fin.speaker.as_deref(), Some("other"));
    assert_eq!(fin.speaker_check_windows, Some(3));
    assert_eq!(fin.speaker_rechecked, Some(true));
    assert_eq!(
        rig.lens.lock().unwrap().len() - embeds,
        2,
        "windows 2 and 3 embedded"
    );
    rig.agent.stop().await.unwrap();
}

/// Short segment, then the caller rejoins the same key while the agent speaks: one barge-in on
/// the resumed check (window 2), same utterance id, before the final; the final says caller.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn short_then_rejoin_caller_barges_once() {
    let mut rig = rig_with(agent_config(short_rejoin_cfg(
        false,
        DEFAULT_RECHECK_MAX_WINDOWS,
    )))
    .await;
    rig.enroll().await;
    let base = rig.log.len();
    let embeds = rig.lens.lock().unwrap().len();
    rig.script.lock().unwrap().final_on_finalize = Some("short then caller".into());
    short_segment(&rig).await;
    rig.start_speaking_for(400).await;
    queue_checks(&rig, vec![Behavior::Vector(REF.to_vec())]);
    feed_until_queue_len(&rig, 0).await;
    assert!(rig.wait_event(SpeechEventKind::BargeIn, 3000).await);
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    let barges = barges_since(&rig, base);
    assert_eq!(barges.len(), 1, "exactly one barge-in");
    assert_eq!(
        finals_with(&rig, base, "short then caller"),
        1,
        "one merged final"
    );
    let fin = last_final(&rig, base);
    assert_eq!(fin.speaker.as_deref(), Some("caller"));
    assert_eq!(fin.speaker_check_windows, Some(2));
    assert_eq!(fin.speaker_rechecked, Some(true));
    assert_eq!(barges[0].utterance_id, fin.utterance_id, "same utterance");
    let pos = |pred: &dyn Fn(&SpeechEvent) -> bool| rig.log[base..].iter().position(pred).unwrap();
    assert!(
        pos(&|e| e.kind == SpeechEventKind::BargeIn)
            < pos(&|e| e.kind == SpeechEventKind::UserSpeechFinal),
        "barge_in precedes the final"
    );
    assert_eq!(
        rig.lens.lock().unwrap().len() - embeds,
        1,
        "one embed: the resumed check"
    );
    rig.agent.stop().await.unwrap();
}

/// Agent: the playback is active when a short caller-less burst ends. Its `short` verdict does not
/// release the held barge-in while the utterance can rejoin; the caller rejoining releases it once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn short_unknown_rejoin_caller_releases_the_held_barge() {
    let mut rig = rig_with(agent_config(short_rejoin_cfg(
        false,
        DEFAULT_RECHECK_MAX_WINDOWS,
    )))
    .await;
    rig.enroll().await;
    let base = rig.log.len();
    rig.script.lock().unwrap().final_on_finalize = Some("short then caller".into());
    rig.start_speaking_for(400).await;
    short_segment(&rig).await;
    rig.drain();
    assert!(
        barges_since(&rig, base).is_empty(),
        "the provisional short verdict does not release the barge-in"
    );
    queue_checks(&rig, vec![Behavior::Vector(REF.to_vec())]);
    feed_until_queue_len(&rig, 0).await;
    assert!(rig.wait_event(SpeechEventKind::BargeIn, 3000).await);
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    assert_eq!(barges_since(&rig, base).len(), 1, "exactly one barge-in");
    let pos = |pred: &dyn Fn(&SpeechEvent) -> bool| rig.log[base..].iter().position(pred).unwrap();
    assert!(
        pos(&|e| e.kind == SpeechEventKind::BargeIn)
            < pos(&|e| e.kind == SpeechEventKind::UserSpeechFinal),
        "barge_in precedes the final"
    );
    rig.agent.stop().await.unwrap();
}

/// Agent: the held barge-in of a short burst is suppressed when the rejoined speech is `other`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn short_unknown_rejoin_other_suppresses_the_held_barge() {
    let mut rig = rig_with(agent_config(short_rejoin_cfg(
        false,
        DEFAULT_RECHECK_MAX_WINDOWS,
    )))
    .await;
    rig.enroll().await;
    let base = rig.log.len();
    rig.script.lock().unwrap().final_on_finalize = Some("short then bystander".into());
    rig.start_speaking_for(400).await;
    short_segment(&rig).await;
    queue_checks(&rig, others(2));
    feed_until_queue_len(&rig, 0).await;
    rig.drain();
    finish_utterance(&mut rig).await;
    assert!(barges_since(&rig, base).is_empty(), "no barge-in");
    rig.agent.stop().await.unwrap();
}

/// Agent: a short burst that closes without a rejoin keeps failing open (barge-in before the
/// final), and is vetoed with `suppress_short_barge_in`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn short_unknown_closed_without_rejoin_fails_open() {
    for (suppress, expected) in [(false, 1_usize), (true, 0)] {
        let mut rig = rig_with(agent_config(short_rejoin_cfg(
            suppress,
            DEFAULT_RECHECK_MAX_WINDOWS,
        )))
        .await;
        rig.enroll().await;
        let base = rig.log.len();
        rig.script.lock().unwrap().final_on_finalize = Some("stop".into());
        rig.start_speaking_for(400).await;
        short_segment(&rig).await;
        rig.drain();
        assert!(
            barges_since(&rig, base).is_empty(),
            "suppress={suppress}: nothing before the utterance closes"
        );
        rig.feed(&silent_stereo_frame(), 30).await;
        assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
        rig.drain();
        assert_eq!(
            barges_since(&rig, base).len(),
            expected,
            "suppress={suppress}"
        );
        if expected == 1 {
            let pos = |pred: &dyn Fn(&SpeechEvent) -> bool| {
                rig.log[base..].iter().position(pred).unwrap()
            };
            assert!(
                pos(&|e| e.kind == SpeechEventKind::BargeIn)
                    < pos(&|e| e.kind == SpeechEventKind::UserSpeechFinal),
                "barge_in precedes the final"
            );
        }
        rig.agent.stop().await.unwrap();
    }
}

/// Short segment, then a short rejoin: the resumed check is `short` again (window 2), nothing is
/// embedded, the final says `unknown` / `short`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn short_then_short_rejoin_stays_short() {
    let mut rig = rig_with(agent_config(short_rejoin_cfg(
        false,
        DEFAULT_RECHECK_MAX_WINDOWS,
    )))
    .await;
    rig.enroll().await;
    let base = rig.log.len();
    let embeds = rig.lens.lock().unwrap().len();
    rig.script.lock().unwrap().final_on_finalize = Some("short twice".into());
    short_segment(&rig).await;
    let applied = rig.agent.speaker_gate_verdicts_applied();
    rig.feed(&loud_stereo_frame(), 4).await;
    rig.feed(&silent_stereo_frame(), 2).await;
    wait_verdicts_applied(&rig, applied + 1).await;
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    assert_eq!(
        finals_with(&rig, base, "short twice"),
        1,
        "one merged final"
    );
    let fin = last_final(&rig, base);
    assert_eq!(fin.speaker.as_deref(), Some("unknown"));
    assert_eq!(fin.speaker_unknown_reason.as_deref(), Some("short"));
    assert_eq!(
        fin.speaker_check_windows,
        Some(2),
        "the resumed check is window 2"
    );
    assert_eq!(
        rig.lens.lock().unwrap().len() - embeds,
        0,
        "nothing embedded"
    );
    rig.agent.stop().await.unwrap();
}

/// Opt-in `suppress_short_barge_in`: the short segment's barge-in is suppressed, then the caller
/// rejoins the same key; the resumed check says caller and the caller barges in once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn suppress_short_then_rejoin_caller_can_barge() {
    let mut rig = rig_with(agent_config(short_rejoin_cfg(
        true,
        DEFAULT_RECHECK_MAX_WINDOWS,
    )))
    .await;
    rig.enroll().await;
    let base = rig.log.len();
    rig.start_speaking_for(400).await;
    rig.script.lock().unwrap().final_on_finalize = Some("short then caller".into());
    short_segment(&rig).await;
    rig.drain();
    assert!(
        barges_since(&rig, base).is_empty(),
        "short segment: barge-in suppressed"
    );
    queue_checks(&rig, vec![Behavior::Vector(REF.to_vec())]);
    feed_until_queue_len(&rig, 0).await;
    assert!(
        rig.wait_event(SpeechEventKind::BargeIn, 3000).await,
        "the rejoined caller barges in"
    );
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    assert_eq!(barges_since(&rig, base).len(), 1, "exactly one barge-in");
    let fin = last_final(&rig, base);
    assert_eq!(fin.speaker.as_deref(), Some("caller"));
    assert_eq!(fin.speaker_check_windows, Some(2));
    assert_eq!(barges_since(&rig, base)[0].utterance_id, fin.utterance_id);
    rig.agent.stop().await.unwrap();
}

/// The resumed check is window 2 and goes out at 2 × check of counted speech, the short part
/// included, and only once the rejoined speech alone holds a full check (default check 1500 ms).
/// Fed one frame at a time: the frame before the window has no barge-in and less than the bound.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn short_then_rejoin_barge_not_before_window_2_bound() {
    let mut cfg = short_rejoin_cfg(false, DEFAULT_RECHECK_MAX_WINDOWS);
    cfg.check_speech_ms = SpeakerGateConfig::default().check_speech_ms;
    cfg.min_check_speech_ms = SpeakerGateConfig::default().min_check_speech_ms;
    let check_ms = cfg.check_speech_ms as usize;
    let bound_ms = recheck_barge_earliest_ms(cfg.check_speech_ms, 2) as usize;
    let mut rig = rig_with(agent_config(cfg)).await;
    rig.enroll().await;
    let base = rig.log.len();
    rig.script.lock().unwrap().final_on_finalize = Some("short then caller".into());
    // 750 ms of loud frames: short (below 1500 ms).
    short_segment_of(&rig, 37).await;
    rig.start_speaking_for(400).await;
    queue_checks(&rig, vec![Behavior::Vector(REF.to_vec())]);
    let mut prev: Option<(u64, u32, usize)> = None;
    let mut resumed_frames = 0_usize;
    let at_window = loop {
        assert!(resumed_frames < 400, "window 2 never went out");
        rig.feed(&loud_stereo_frame(), 1).await;
        resumed_frames += 1;
        let Some(state) = rig.agent.speaker_gate_live_check_state() else {
            // Before the VAD's SpeechStart for the rejoin.
            assert!(prev.is_none(), "the rejoined utterance ended early");
            continue;
        };
        if state.1 >= 2 {
            break state;
        }
        rig.drain();
        assert!(
            barges_since(&rig, base).is_empty(),
            "no barge-in before window 2 (counted {} ms)",
            state.2
        );
        prev = Some(state);
    };
    let prev = prev.expect("frames before the window");
    assert_eq!(at_window.0, prev.0, "same key");
    assert_eq!(at_window.1, 2, "the resumed check is window 2");
    assert!(
        at_window.2 >= bound_ms,
        "window 2 at {} ms < {bound_ms}",
        at_window.2
    );
    assert!(
        prev.2 < bound_ms,
        "one frame earlier ({} ms) is below the bound",
        prev.2
    );
    assert!(
        resumed_frames * 20 >= check_ms,
        "rejoined speech {} ms < check",
        resumed_frames * 20
    );
    assert!(
        resumed_frames * 20 < bound_ms,
        "the short part counts towards the bound (rejoined alone {} ms)",
        resumed_frames * 20
    );
    feed_until_queue_len(&rig, 0).await;
    assert!(rig.wait_event(SpeechEventKind::BargeIn, 3000).await);
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    assert_eq!(barges_since(&rig, base).len(), 1, "exactly one barge-in");
    let fin = last_final(&rig, base);
    assert_eq!(fin.speaker.as_deref(), Some("caller"));
    assert_eq!(fin.speaker_check_windows, Some(2));
    rig.agent.stop().await.unwrap();
}

/// The verifier is busy with utterance A (its embed waits on `release_a`) when the short segment
/// of B ends, so B's `short` verdict is stored only after B rejoined. The re-open comes from the
/// SpeechEnd record, not from the stored verdict; the late `short` verdict of window 1 is dropped
/// and never answers the resumed check.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn short_verdict_delivered_after_rejoin_is_ignored() {
    let mut cfg = short_rejoin_cfg(false, DEFAULT_RECHECK_MAX_WINDOWS);
    cfg.verify_timeout_ms = 5000;
    let mut rig = rig_with(agent_config(cfg)).await;
    rig.enroll().await;
    let release_a = Arc::new(Notify::new());
    queue_checks(
        &rig,
        vec![Behavior::WaitFor(Arc::clone(&release_a), REF.to_vec())],
    );
    // A: checked, its embed blocks the verifier.
    let finalized = rig.script.lock().unwrap().finalize_calls;
    rig.script.lock().unwrap().final_on_finalize = Some("alpha".into());
    rig.feed(&loud_stereo_frame(), 15).await;
    rig.feed(&silent_stereo_frame(), 30).await;
    let deadline = Instant::now() + Duration::from_secs(3);
    while !rig.queue.lock().unwrap().is_empty() {
        assert!(
            Instant::now() < deadline,
            "A's check never reached the embedder"
        );
        tokio::task::yield_now().await;
    }
    // A's finalize has read its text before the script changes for B + rejoin.
    wait_finalize_calls(&rig, finalized + 1).await;
    let base = rig.log.len();
    let applied = rig.agent.speaker_gate_verdicts_applied();
    // B: short segment; its check waits behind A's.
    rig.script.lock().unwrap().final_on_finalize = Some("short then caller".into());
    rig.feed(&loud_stereo_frame(), 6).await;
    rig.feed(&silent_stereo_frame(), 2).await;
    rig.queue_reply_for(400).await;
    // Rejoin (same key), then let the verifier run: A, B's late short, B's resumed check.
    rig.feed(&loud_stereo_frame(), 2).await;
    assert_eq!(
        rig.agent.speaker_gate_verdicts_applied(),
        applied,
        "no verdict delivered before the rejoin"
    );
    queue_checks(&rig, vec![Behavior::Vector(REF.to_vec())]);
    release_a.notify_one();
    feed_until_queue_len(&rig, 0).await;
    assert!(rig.wait_event(SpeechEventKind::BargeIn, 3000).await);
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    assert_eq!(barges_since(&rig, base).len(), 1, "exactly one barge-in");
    assert_eq!(
        finals_with(&rig, base, "short then caller"),
        1,
        "one merged final"
    );
    let fin = rig.log[base..]
        .iter()
        .rev()
        .find(|e| {
            e.kind == SpeechEventKind::UserSpeechFinal
                && e.text.as_deref() == Some("short then caller")
        })
        .cloned()
        .unwrap();
    assert_eq!(fin.speaker.as_deref(), Some("caller"));
    assert_eq!(fin.speaker_check_windows, Some(2));
    assert_eq!(barges_since(&rig, base)[0].utterance_id, fin.utterance_id);
    rig.agent.stop().await.unwrap();
}

/// The short segment ends before enrollment completes (the enrollment embed waits on
/// `release_enroll`), so the gate keeps it for enrollment; enrollment then completes and the key
/// rejoins: the same re-open rule applies on that path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn short_before_enrollment_then_rejoin_caller_barges_once() {
    let mut cfg = short_rejoin_cfg(false, DEFAULT_RECHECK_MAX_WINDOWS);
    cfg.verify_timeout_ms = 2000;
    let mut rig = rig_with(agent_config(cfg)).await;
    let release_enroll = Arc::new(Notify::new());
    queue_checks(
        &rig,
        vec![Behavior::WaitFor(Arc::clone(&release_enroll), REF.to_vec())],
    );
    rig.utterance("one two three", 20).await;
    rig.utterance("four five six", 20).await;
    let deadline = Instant::now() + Duration::from_secs(3);
    while !rig.queue.lock().unwrap().is_empty() {
        assert!(
            Instant::now() < deadline,
            "enrollment never reached the embedder"
        );
        tokio::task::yield_now().await;
    }
    assert!(!rig.agent.speaker_gate_enrolled());
    rig.drain();
    let base = rig.log.len();
    rig.script.lock().unwrap().final_on_finalize = Some("short then caller".into());
    rig.feed(&loud_stereo_frame(), 6).await;
    rig.feed(&silent_stereo_frame(), 2).await;
    release_enroll.notify_one();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !rig.agent.speaker_gate_enrolled() {
        assert!(Instant::now() < deadline, "never enrolled");
        tokio::task::yield_now().await;
    }
    rig.start_speaking_for(400).await;
    queue_checks(&rig, vec![Behavior::Vector(REF.to_vec())]);
    feed_until_queue_len(&rig, 0).await;
    assert!(rig.wait_event(SpeechEventKind::BargeIn, 3000).await);
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    assert_eq!(barges_since(&rig, base).len(), 1, "exactly one barge-in");
    assert_eq!(
        finals_with(&rig, base, "short then caller"),
        1,
        "one merged final"
    );
    let fin = last_final(&rig, base);
    assert_eq!(fin.speaker.as_deref(), Some("caller"));
    assert_eq!(fin.speaker_check_windows, Some(2));
    assert_eq!(fin.speaker_rechecked, Some(true));
    assert_eq!(barges_since(&rig, base)[0].utterance_id, fin.utterance_id);
    rig.agent.stop().await.unwrap();
}

/// Waits (3 s bound, polling with yield) until the fake embedder's queue holds `left` behaviours.
/// Waits until the fake STT has finalized `calls` utterances in total, so the next
/// `final_on_finalize` change cannot reach an earlier utterance's final.
async fn wait_finalize_calls(rig: &Rig, calls: usize) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while rig.script.lock().unwrap().finalize_calls < calls {
        assert!(
            Instant::now() < deadline,
            "fake STT never reached {calls} finalize calls"
        );
        sleep(Duration::from_millis(5)).await;
    }
}

async fn wait_queue_len(rig: &Rig, left: usize) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while rig.queue.lock().unwrap().len() > left {
        assert!(
            Instant::now() < deadline,
            "embedder queue never reached {left}"
        );
        tokio::task::yield_now().await;
    }
}

/// A short, B short (a short rejoin), then C (the caller) rejoins, while the verifier is busy with
/// an earlier utterance. A short window does not use up a window number: C's check is window 2,
/// scored when the counted speech of A + B + C reaches 2 × check. Both late `short` verdicts are
/// dropped (superseded) and never settle C's pending barge-in.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn short_short_then_rejoin_late_short_verdicts_are_ignored() {
    let mut cfg = short_rejoin_cfg(false, DEFAULT_RECHECK_MAX_WINDOWS);
    // Check and min 400 ms: both short parts together stay below one check, so the counted bound
    // (not the rejoined speech alone) decides the window frame.
    cfg.check_speech_ms = 400;
    cfg.min_check_speech_ms = 400;
    cfg.verify_timeout_ms = 5000;
    let bound_ms = recheck_barge_earliest_ms(cfg.check_speech_ms, 2) as usize;
    let mut rig = rig_with(agent_config(cfg)).await;
    rig.enroll().await;
    let release_a = Arc::new(Notify::new());
    let release_c = Arc::new(Notify::new());
    queue_checks(
        &rig,
        vec![Behavior::WaitFor(Arc::clone(&release_a), REF.to_vec())],
    );
    // Earlier utterance: checked, its embed blocks the verifier.
    let finalized = rig.script.lock().unwrap().finalize_calls;
    rig.script.lock().unwrap().final_on_finalize = Some("alpha".into());
    rig.feed(&loud_stereo_frame(), 25).await;
    rig.feed(&silent_stereo_frame(), 30).await;
    wait_queue_len(&rig, 0).await;
    // alpha's finalize has read its text before the script changes for A + B + C.
    wait_finalize_calls(&rig, finalized + 1).await;
    let base = rig.log.len();
    let applied = rig.agent.speaker_gate_verdicts_applied();
    let superseded = rig.agent.speaker_gate_superseded_verdicts();
    rig.script.lock().unwrap().final_on_finalize = Some("short short then caller".into());
    // A and B: two short segments of one key (B rejoins within the gate hold).
    rig.feed(&loud_stereo_frame(), 6).await;
    rig.feed(&silent_stereo_frame(), 2).await;
    rig.feed(&loud_stereo_frame(), 4).await;
    rig.feed(&silent_stereo_frame(), 2).await;
    rig.queue_reply_for(400).await;
    queue_checks(
        &rig,
        vec![Behavior::WaitFor(Arc::clone(&release_c), REF.to_vec())],
    );
    // C, one frame at a time, until window 2 goes out.
    let mut prev: Option<(u64, u32, usize)> = None;
    let mut frames = 0_usize;
    let at_window = loop {
        assert!(frames < 200, "window 2 never went out");
        rig.feed(&loud_stereo_frame(), 1).await;
        frames += 1;
        let Some(state) = rig.agent.speaker_gate_live_check_state() else {
            assert!(prev.is_none(), "C ended early");
            continue;
        };
        if state.1 >= 2 {
            break state;
        }
        prev = Some(state);
    };
    let prev = prev.expect("frames before the window");
    assert_eq!(
        prev.1, 1,
        "A's short check used window 1; B's short did not use one"
    );
    assert_eq!(at_window.1, 2, "C's check is window 2");
    assert!(at_window.2 >= bound_ms, "window 2 at {} ms", at_window.2);
    assert!(
        prev.2 < bound_ms,
        "one frame earlier ({} ms) is below the bound",
        prev.2
    );
    assert_eq!(
        rig.agent.speaker_gate_verdicts_applied(),
        applied,
        "nothing delivered while the verifier is held"
    );
    // Let the verifier run until it is inside C's embed: alpha, A's and B's late short verdicts.
    release_a.notify_one();
    wait_queue_len(&rig, 0).await;
    assert_eq!(
        rig.agent.speaker_gate_superseded_verdicts() - superseded,
        2,
        "A's and B's late short verdicts are dropped"
    );
    wait_verdicts_applied(&rig, applied + 1).await;
    rig.drain();
    assert!(
        barges_since(&rig, base).is_empty(),
        "no barge-in before C's window-2 verdict"
    );
    release_c.notify_one();
    assert!(rig.wait_event(SpeechEventKind::BargeIn, 3000).await);
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    wait_verdicts_applied(&rig, applied + 2).await;
    rig.drain();
    assert_eq!(barges_since(&rig, base).len(), 1, "exactly one barge-in");
    assert_eq!(
        finals_with(&rig, base, "short short then caller"),
        1,
        "one merged final"
    );
    let fin = rig.log[base..]
        .iter()
        .rev()
        .find(|e| {
            e.kind == SpeechEventKind::UserSpeechFinal
                && e.text.as_deref() == Some("short short then caller")
        })
        .cloned()
        .unwrap();
    assert_eq!(fin.speaker.as_deref(), Some("caller"));
    assert_eq!(fin.speaker_check_windows, Some(2));
    assert_eq!(fin.speaker_rechecked, Some(true));
    assert_eq!(barges_since(&rig, base)[0].utterance_id, fin.utterance_id);
    rig.agent.stop().await.unwrap();
}

/// Gate level (the agent sends `Enroll` only after a final, so it cannot queue one between a
/// key's short end and its rejoin): not enrolled, A ends short and C rejoins before the verifier
/// handles A's check, which it then scores `not_enrolled` (no reference yet) ahead of the Enroll
/// that completes enrollment. That late verdict is dropped like a late `short`: C is not settled
/// by it, its barge-in is deferred until its own window 2, which says caller.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn not_enrolled_short_then_rejoin_late_not_enrolled_verdict_is_ignored() {
    use node_webrtc_rust_speech::speaker_gate::BargeDecision;
    let gate = SpeakerGate::new(SpeakerGateConfig {
        enabled: true,
        model_path: Some("fake.onnx".into()),
        enroll_speech_ms: 400,
        check_speech_ms: 200,
        min_check_speech_ms: 200,
        verify_timeout_ms: 2000,
        ..SpeakerGateConfig::default()
    });
    let release_0 = Arc::new(Notify::new());
    // E0's enrollment (held, then no embedding), E1's enrollment, C's window 2.
    let queue = Arc::new(Mutex::new(VecDeque::from(vec![
        Behavior::WaitForEmpty(Arc::clone(&release_0)),
        Behavior::Vector(REF.to_vec()),
        Behavior::Vector(REF.to_vec()),
    ])));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Verdict>();
    gate.spawn(
        Box::new(FakeEmbedder {
            default: Arc::new(Mutex::new(Behavior::Fail)),
            queue: Arc::clone(&queue),
            lens: Arc::new(Mutex::new(Vec::new())),
        }),
        Box::new(move |v| {
            let _ = tx.send(v);
        }),
    );
    let wait_queue = |n: usize| {
        let queue = Arc::clone(&queue);
        async move {
            let deadline = Instant::now() + Duration::from_secs(3);
            while queue.lock().unwrap().len() > n {
                assert!(
                    Instant::now() < deadline,
                    "embedder queue never reached {n}"
                );
                tokio::task::yield_now().await;
            }
        }
    };
    // E0 (600 ms): its enrollment embed holds the verifier.
    gate.begin(0, &GATE_FRAME);
    gate_frames(&gate, 29);
    gate.end_utterance();
    gate.enroll_utterance(0);
    wait_queue(2).await;
    // E1 (600 ms), kept for enrollment until later.
    gate.begin(1, &GATE_FRAME);
    gate_frames(&gate, 29);
    gate.end_utterance();
    // A: 100 ms on key 7, short; then C rejoins key 7.
    gate.begin(7, &GATE_FRAME);
    gate_frames(&gate, 4);
    gate.end_utterance();
    gate.begin(7, &GATE_FRAME);
    gate_frames(&gate, 2);
    assert_eq!(gate.live_check_state(), Some((7, 1, 160)));
    // The Enroll that completes enrollment is queued after A's check.
    gate.enroll_utterance(1);
    release_0.notify_one();
    let v0 = rx.recv().await.unwrap();
    let v1 = rx.recv().await.unwrap();
    assert_eq!(
        [(v0.key, v0.reason), (v1.key, v1.reason)],
        [(0, Some("not_enrolled")), (1, Some("not_enrolled"))]
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while !gate.is_enrolled() {
        assert!(Instant::now() < deadline, "never enrolled");
        tokio::task::yield_now().await;
    }
    assert_eq!(
        gate.superseded_verdicts(),
        1,
        "A's late not_enrolled verdict is dropped"
    );
    assert_eq!(gate.outcome_for(7), None, "no verdict answers C yet");
    // C, one frame at a time: deferred until window 2 (2 × 200 ms of counted speech).
    let mut frames = 0;
    while gate.live_check_state().map(|s| s.1) == Some(1) {
        assert_eq!(
            gate.barge_decision(7),
            BargeDecision::Defer,
            "frame {frames}"
        );
        gate_frames(&gate, 1);
        frames += 1;
        assert!(frames < 100, "window 2 never went out");
    }
    assert_eq!(gate.live_check_state(), Some((7, 2, 400)));
    let v7 = rx.recv().await.unwrap();
    assert_eq!(
        (v7.key, v7.outcome, v7.window, v7.reason),
        (7, Outcome::Caller, 2, None),
        "the first verdict delivered for key 7 is C's window 2"
    );
    assert_eq!(
        gate.barge_decision(7),
        BargeDecision::Proceed,
        "one barge-in"
    );
    gate.end_utterance();
    let fin = gate.verdict_read_by_final(7, gate.outcome_for(7).unwrap());
    assert_eq!(fin.outcome, Outcome::Caller);
    assert_eq!(fin.window, 2, "speakerCheckWindows 2");
    assert!(fin.recheck, "speakerRechecked");
    assert_ne!(fin.reason, Some("not_enrolled"));
    assert!(rx.try_recv().is_err(), "nothing else delivered");
}

// Gate-level rig for the closed-final case (an agent never rejoins a key after its final).

const GATE_FRAME: [u8; 640] = [1_u8; 640]; // 20 ms, 16 kHz mono s16le

struct QueueEmbedder {
    queue: Arc<Mutex<VecDeque<Vec<f32>>>>,
    calls: Arc<Mutex<usize>>,
}

#[async_trait]
impl SpeakerEmbedder for QueueEmbedder {
    async fn embed(&self, _pcm: Bytes, _rate: u32) -> SpeechResult<Option<Vec<f32>>> {
        *self.calls.lock().unwrap() += 1;
        Ok(self.queue.lock().unwrap().pop_front())
    }
}

fn gate_frames(gate: &SpeakerGate, n: usize) {
    for _ in 0..n {
        gate.push_frame(&GATE_FRAME);
    }
}

/// The final of a `short` key read its verdict (`close_recheck`): a later segment on that key is
/// not checked again. The verifier handles checks in order, so the verdict of a check sent after
/// the segment (key 9) proves no check of key 7 was sent in between.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn short_verdict_closed_by_final_is_not_reopened() {
    let gate = SpeakerGate::new(SpeakerGateConfig {
        enabled: true,
        model_path: Some("fake.onnx".into()),
        enroll_speech_ms: 400,
        check_speech_ms: 200,
        min_check_speech_ms: 200,
        recheck_max_windows: 2,
        ..SpeakerGateConfig::default()
    });
    // Enrollment, key 1, then the next embedded check (key 9; key 7 if it were re-opened).
    let queue = Arc::new(Mutex::new(VecDeque::from(vec![REF.to_vec(); 3])));
    let calls = Arc::new(Mutex::new(0));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Verdict>();
    gate.spawn(
        Box::new(QueueEmbedder {
            queue: Arc::clone(&queue),
            calls: Arc::clone(&calls),
        }),
        Box::new(move |v| {
            let _ = tx.send(v);
        }),
    );
    // Enroll on key 0, then key 1's verdict proves the enrollment was processed before it.
    gate.begin(0, &GATE_FRAME);
    gate_frames(&gate, 29);
    gate.end_utterance();
    gate.enroll_utterance(0);
    gate.begin(1, &GATE_FRAME);
    gate_frames(&gate, 14);
    gate.end_utterance();
    let v0 = rx.recv().await.unwrap();
    assert_eq!(
        (v0.key, v0.outcome),
        (0, Outcome::Unknown),
        "key 0 is checked before enrollment"
    );
    let v1 = rx.recv().await.unwrap();
    assert_eq!((v1.key, v1.outcome), (1, Outcome::Caller));
    assert!(gate.is_enrolled());
    // Key 7: 100 ms of speech, short.
    gate.begin(7, &GATE_FRAME);
    gate_frames(&gate, 4);
    gate.end_utterance();
    let v7 = rx.recv().await.unwrap();
    assert_eq!(
        (v7.key, v7.outcome, v7.reason),
        (7, Outcome::Unknown, Some("short"))
    );
    // Its final reads the verdict, then a segment on the same key (2 windows of speech).
    gate.close_recheck(7);
    gate.begin(7, &GATE_FRAME);
    gate_frames(&gate, 29);
    gate.end_utterance();
    gate.begin(9, &GATE_FRAME);
    gate_frames(&gate, 14);
    gate.end_utterance();
    let next = rx.recv().await.unwrap();
    assert_eq!(next.key, 9, "no check of key 7 after its final");
    assert_eq!(gate.outcome_for(7), Some(Outcome::Unknown));
    assert_eq!(gate.unknown_reason(7), "short");
    assert_eq!(gate.windows_scored(7), 1);
    assert_eq!(*calls.lock().unwrap(), 3, "enrollment, key 1, key 9");
    assert!(matches!(
        gate.barge_decision(7),
        node_webrtc_rust_speech::speaker_gate::BargeDecision::Proceed
    ));
}

/// Gate: a stored `short` verdict holds the barge-in (`Defer`) while the key can still rejoin, and
/// fails open (`Proceed`, or `Suppress` with `suppress_short_barge_in`) once the final read it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn short_unknown_defers_barge_while_the_utterance_can_rejoin() {
    use node_webrtc_rust_speech::speaker_gate::BargeDecision;
    let gate = SpeakerGate::new(SpeakerGateConfig {
        enabled: true,
        model_path: Some("fake.onnx".into()),
        enroll_speech_ms: 400,
        check_speech_ms: 200,
        min_check_speech_ms: 200,
        recheck_max_windows: 2,
        ..SpeakerGateConfig::default()
    });
    let queue = Arc::new(Mutex::new(VecDeque::from(vec![REF.to_vec(); 2])));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Verdict>();
    gate.spawn(
        Box::new(QueueEmbedder {
            queue: Arc::clone(&queue),
            calls: Arc::new(Mutex::new(0)),
        }),
        Box::new(move |v| {
            let _ = tx.send(v);
        }),
    );
    gate.begin(0, &GATE_FRAME);
    gate_frames(&gate, 29);
    gate.end_utterance();
    gate.enroll_utterance(0);
    gate.begin(1, &GATE_FRAME);
    gate_frames(&gate, 14);
    gate.end_utterance();
    let _ = rx.recv().await.unwrap();
    let _ = rx.recv().await.unwrap();
    assert!(gate.is_enrolled());
    gate.begin(7, &GATE_FRAME);
    gate_frames(&gate, 4);
    gate.end_utterance();
    let v7 = rx.recv().await.unwrap();
    assert_eq!(
        (v7.key, v7.outcome, v7.reason),
        (7, Outcome::Unknown, Some("short"))
    );
    assert_eq!(
        gate.barge_decision(7),
        BargeDecision::Defer,
        "short and can rejoin: held"
    );
    gate.close_recheck(7);
    assert_eq!(
        gate.barge_decision(7),
        BargeDecision::Proceed,
        "short and closed: fails open"
    );
}

/// Agent, iteration-18 order (`rt.provisional-verdict-acted-final`): the `short` verdict is stored
/// first, then a qualifying STT partial arrives during the gate hold (`require_stt_partial`). The
/// STT-gated barge-in waits for the hold to expire (no rejoin), then fires once, before the final.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn short_unknown_stt_partial_during_hold_waits_for_hold_expiry() {
    let mut cfg = agent_config(short_rejoin_cfg(false, DEFAULT_RECHECK_MAX_WINDOWS));
    cfg.vad.barge_in.require_stt_partial = true;
    let mut rig = rig_with(cfg).await;
    rig.enroll().await;
    let base = rig.log.len();
    rig.script.lock().unwrap().final_on_finalize = Some("stop it now".into());
    rig.start_speaking_for(400).await;
    short_segment(&rig).await;
    rig.drain();
    assert!(barges_since(&rig, base).is_empty(), "no barge-in yet");
    // The hold is still open (fed frames, 80 ms = 4 frames): the partial reaches the barge path.
    // It is handed out only after audio of this utterance: a partial polled before the STT actor
    // reached that audio belongs to the previous, closed utterance and is ignored.
    {
        let mut script = rig.script.lock().unwrap();
        script.partial_next = Some("stop it now".into());
        script.partial_after_audio = true;
    }
    rig.feed(&silent_stereo_frame(), 1).await;
    assert!(
        rig.wait_event(SpeechEventKind::UserSpeechPartial, 3000)
            .await
    );
    // Barrier: the actor answers it only after the partial (and its barge decision) is handled.
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    assert!(
        barges_since(&rig, base).is_empty(),
        "no barge-in while the hold is open"
    );
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    assert_eq!(barges_since(&rig, base).len(), 1, "exactly one barge-in");
    let pos = |pred: &dyn Fn(&SpeechEvent) -> bool| rig.log[base..].iter().position(pred).unwrap();
    assert!(
        pos(&|e| e.kind == SpeechEventKind::BargeIn)
            < pos(&|e| e.kind == SpeechEventKind::UserSpeechFinal),
        "barge_in precedes the final"
    );
    rig.agent.stop().await.unwrap();
}

// ---- runtime switch (`set_speaker_gate`) ------------------------------------------------------

fn enable() -> SpeakerGateUpdate {
    SpeakerGateUpdate {
        enabled: Some(true),
        ..Default::default()
    }
}

fn disable() -> SpeakerGateUpdate {
    SpeakerGateUpdate {
        enabled: Some(false),
        ..Default::default()
    }
}

/// `modelPath` set, `enabled: false`: the gate is built inactive.
fn disabled_with_model_cfg() -> SpeakerGateConfig {
    SpeakerGateConfig {
        enabled: false,
        ..gate_cfg(SpeakerMismatchAction::Flag)
    }
}

async fn wait_loaded(rig: &Rig) {
    for _ in 0..300 {
        if rig.agent.speaker_gate_loaded() {
            return;
        }
        sleep(Duration::from_millis(10)).await;
    }
    panic!("speaker model not loaded");
}

/// A successful model load emits `speaker_gate_ready` exactly once, with the load time in `wait_ms`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn successful_model_load_emits_speaker_gate_ready_once() {
    let mut rig = rig_with(agent_config(disabled_with_model_cfg())).await;
    assert!(
        !rig.log
            .iter()
            .any(|e| e.kind == SpeechEventKind::SpeakerGateReady),
        "no ready event while the gate is built inactive"
    );
    rig.agent.set_speaker_gate(enable()).unwrap();
    assert!(
        rig.wait_event(SpeechEventKind::SpeakerGateReady, 2000)
            .await
    );
    wait_loaded(&rig).await;
    rig.drain();
    let ready: Vec<_> = rig
        .log
        .iter()
        .filter(|e| e.kind == SpeechEventKind::SpeakerGateReady)
        .collect();
    assert_eq!(ready.len(), 1);
    assert!(ready[0].wait_ms.is_some());
    rig.agent.set_speaker_gate(disable()).unwrap();
    rig.agent.set_speaker_gate(enable()).unwrap();
    rig.drain();
    assert_eq!(
        rig.log
            .iter()
            .filter(|e| e.kind == SpeechEventKind::SpeakerGateReady)
            .count(),
        1,
        "disable then enable does not re-emit"
    );
}

/// A gate built enabled emits `speaker_gate_ready` once, from `start`; a later disable and enable
/// does not emit again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_enabled_gate_emits_speaker_gate_ready_once() {
    let mut rig = rig_with(agent_config(gate_cfg(SpeakerMismatchAction::Flag))).await;
    assert!(
        rig.wait_event(SpeechEventKind::SpeakerGateReady, 2000)
            .await
    );
    rig.agent.set_speaker_gate(disable()).unwrap();
    rig.agent.set_speaker_gate(enable()).unwrap();
    rig.drain();
    let ready: Vec<_> = rig
        .log
        .iter()
        .filter(|e| e.kind == SpeechEventKind::SpeakerGateReady)
        .collect();
    assert_eq!(ready.len(), 1);
    assert!(ready[0].wait_ms.is_some());
}

/// Built disabled: finals carry no speaker fields. After an enable the next utterances are scored
/// (enroll, then `caller`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn constructed_disabled_then_enable_scores_next_utterance() {
    let mut rig = rig_with(agent_config(disabled_with_model_cfg())).await;
    rig.utterance("before the switch", 20).await;
    rig.drain();
    assert_eq!(rig.finals().len(), 1);
    assert!(rig.finals()[0].speaker.is_none(), "gate off: no speaker");
    assert!(rig.finals()[0].speaker_unknown_reason.is_none());
    assert!(
        !rig.agent.speaker_gate_loaded(),
        "no model load while disabled"
    );

    rig.agent.set_speaker_gate(enable()).unwrap();
    wait_loaded(&rig).await;
    rig.enroll().await;
    let n = rig.finals().len();
    assert_eq!(rig.finals()[1].speaker.as_deref(), Some("unknown"));
    assert_eq!(
        rig.finals()[1].speaker_unknown_reason.as_deref(),
        Some("not_enrolled")
    );
    rig.utterance("after the switch", 15).await;
    rig.drain();
    assert_eq!(rig.finals().len(), n + 1);
    assert_eq!(
        rig.finals().last().unwrap().speaker.as_deref(),
        Some("caller")
    );
    rig.agent.stop().await.unwrap();
}

/// Enabling without `modelPath` is a config error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enable_without_model_path_is_config_error() {
    let rig = rig_with(agent_config(SpeakerGateConfig::default())).await;
    let err = rig.agent.set_speaker_gate(enable()).unwrap_err();
    assert!(
        matches!(err, node_webrtc_rust_speech::error::SpeechError::Config(ref m) if m.contains("speakerGate.modelPath not set")),
        "{err:?}"
    );
    // A policy-only update without a gate is a no-op.
    rig.agent
        .set_speaker_gate(SpeakerGateUpdate {
            barge_in: Some(SpeakerGateBargeIn::Anyone),
            ..Default::default()
        })
        .unwrap();
    rig.agent.stop().await.unwrap();
}

/// A barge-in held for the live utterance (its check never settles) fires once when the gate is
/// disabled while the reply plays, before that utterance's final. The final has no verdict, so it
/// is `unknown` / `no_check`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disable_while_held_fires_barge_once_before_the_final() {
    let mut cfg = gate_cfg(SpeakerMismatchAction::Flag);
    cfg.verify_timeout_ms = 5000;
    let mut rig = rig_with(agent_config(cfg)).await;
    rig.enroll().await;
    *rig.default.lock().unwrap() = Behavior::Pending;
    rig.start_speaking_for(20).await;
    rig.script.lock().unwrap().final_on_finalize = Some("switch it off".into());
    rig.feed(&loud_stereo_frame(), 15).await;
    sleep(Duration::from_millis(200)).await;
    rig.drain();
    assert_eq!(rig.count(SpeechEventKind::BargeIn), 0, "barge-in held");

    rig.agent.set_speaker_gate(disable()).unwrap();
    assert!(
        rig.wait_event(SpeechEventKind::BargeIn, 2000).await,
        "disable releases the held barge-in"
    );
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    assert!(rig.wait_event(SpeechEventKind::UserSpeechFinal, 2000).await);
    sleep(Duration::from_millis(100)).await;
    rig.drain();
    assert_eq!(rig.count(SpeechEventKind::BargeIn), 1, "fires exactly once");
    let barge = rig
        .log
        .iter()
        .position(|e| e.kind == SpeechEventKind::BargeIn)
        .unwrap();
    let fin = rig
        .log
        .iter()
        .rposition(|e| e.kind == SpeechEventKind::UserSpeechFinal)
        .unwrap();
    assert!(barge < fin, "barge-in before the final");
    let last = rig.log[fin].clone();
    assert_eq!(last.text.as_deref(), Some("switch it off"));
    assert_eq!(last.speaker.as_deref(), Some("unknown"));
    assert_eq!(last.speaker_unknown_reason.as_deref(), Some("no_check"));
    rig.agent.stop().await.unwrap();
}

/// `bargeIn: anyone`: a bystander's barge-in is not held, and the final is still `other`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn barge_in_anyone_lets_bystander_interrupt_and_still_labels_other() {
    let mut cfg = gate_cfg(SpeakerMismatchAction::Flag);
    cfg.barge_in = SpeakerGateBargeIn::Anyone;
    let mut rig = rig_with(agent_config(cfg)).await;
    rig.enroll().await;
    *rig.default.lock().unwrap() = Behavior::Vector(OTHER.to_vec());
    rig.start_speaking().await;
    rig.script.lock().unwrap().final_on_finalize = Some("buy a car".into());
    rig.feed(&loud_stereo_frame(), 15).await;
    assert!(
        rig.wait_event(SpeechEventKind::BargeIn, 2000).await,
        "anyone: bystander barge-in is not held"
    );
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    let last = rig.finals().last().copied().unwrap().clone();
    assert_eq!(last.speaker.as_deref(), Some("other"));
    rig.agent.stop().await.unwrap();
}

/// A model load that does not finish within `modelLoadTimeoutMs` leaves the gate inactive and
/// emits `error` (`reason: speaker_model_load_failed`). Its thread keeps running: an enable while
/// it runs reuses it (no second load thread, finals stay `unknown` / `loading`) and applies its
/// result once it returns.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_load_timeout_stays_inactive_and_an_enable_reuses_the_running_load() {
    let mut cfg = disabled_with_model_cfg();
    cfg.model_load_timeout_ms = 50;
    let mut rig = rig_with(agent_config(cfg)).await;
    let (release, rx) = std::sync::mpsc::channel::<()>();
    *rig.load_block.lock().unwrap() = Some(rx);
    rig.agent.set_speaker_gate(enable()).unwrap();
    assert!(rig.wait_event(SpeechEventKind::Error, 2000).await);
    let err = rig
        .log
        .iter()
        .find(|e| e.kind == SpeechEventKind::Error)
        .unwrap()
        .clone();
    assert_eq!(err.reason.as_deref(), Some("speaker_model_load_failed"));
    assert!(!rig.agent.speaker_gate_loaded());
    assert!(
        !rig.log
            .iter()
            .any(|e| e.kind == SpeechEventKind::SpeakerGateReady),
        "a failed load emits no ready event"
    );
    rig.utterance("still off", 20).await;
    rig.drain();
    assert!(
        rig.finals().last().unwrap().speaker.is_none(),
        "failed load: gate stays inactive"
    );
    assert!(rig.agent.speaker_gate_load_in_flight(), "thread still runs");

    // Enable while the timed-out thread still runs: no second load; the gate waits for it.
    rig.agent.set_speaker_gate(enable()).unwrap();
    rig.utterance("waits for the running load", 20).await;
    rig.drain();
    let last = rig.finals().last().copied().unwrap().clone();
    assert_eq!(last.speaker_unknown_reason.as_deref(), Some("loading"));
    assert_eq!(
        *rig.load_calls.lock().unwrap(),
        1,
        "the running load is reused"
    );

    release.send(()).unwrap();
    wait_loaded(&rig).await;
    assert_eq!(*rig.load_calls.lock().unwrap(), 1, "its result is applied");
    rig.agent.stop().await.unwrap();
}

/// A timed-out load whose thread returns with no enable pending is dropped; the next enable
/// starts a fresh load.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timed_out_load_returning_without_enable_is_dropped_and_next_enable_loads_fresh() {
    let mut cfg = disabled_with_model_cfg();
    cfg.model_load_timeout_ms = 50;
    let mut rig = rig_with(agent_config(cfg)).await;
    let (release, rx) = std::sync::mpsc::channel::<()>();
    *rig.load_block.lock().unwrap() = Some(rx);
    rig.agent.set_speaker_gate(enable()).unwrap();
    assert!(rig.wait_event(SpeechEventKind::Error, 2000).await);
    release.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while rig.agent.speaker_gate_load_in_flight() {
        assert!(
            Instant::now() < deadline,
            "timed-out load thread never returned"
        );
        sleep(Duration::from_millis(5)).await;
    }
    assert!(!rig.agent.speaker_gate_loaded(), "late result dropped");
    rig.agent.set_speaker_gate(enable()).unwrap();
    wait_loaded(&rig).await;
    assert_eq!(*rig.load_calls.lock().unwrap(), 2, "a fresh load");
    rig.agent.stop().await.unwrap();
}

/// `onMismatch` / `bargeIn` changed while an utterance is live apply from the next onset: the
/// live utterance keeps Flag + callerOnly (final `other`, its barge-in dropped); the next
/// bystander utterance is dropped (`user_speech_ignored`) and barges in at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn policy_change_mid_utterance_applies_from_next_onset() {
    let mut rig = rig_with(agent_config(gate_cfg(SpeakerMismatchAction::Flag))).await;
    rig.enroll().await;
    *rig.default.lock().unwrap() = Behavior::Vector(OTHER.to_vec());
    rig.start_speaking_for(400).await;
    let base = rig.log.len();
    rig.script.lock().unwrap().final_on_finalize = Some("first bystander".into());
    feed_speech_with_partial(&mut rig, base, 15, "first").await;
    rig.agent
        .set_speaker_gate(SpeakerGateUpdate {
            on_mismatch: Some(SpeakerMismatchAction::Drop),
            barge_in: Some(SpeakerGateBargeIn::Anyone),
            ..Default::default()
        })
        .unwrap();
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    wait_kind_since(&mut rig, base, SpeechEventKind::UserSpeechFinal).await;
    let first = rig.log[base..]
        .iter()
        .find(|e| e.kind == SpeechEventKind::UserSpeechFinal)
        .cloned()
        .unwrap();
    assert_eq!(first.text.as_deref(), Some("first bystander"));
    assert_eq!(first.speaker.as_deref(), Some("other"));
    assert!(
        barges_since(&rig, base).is_empty(),
        "live utterance keeps callerOnly"
    );
    assert_eq!(
        rig.log[base..]
            .iter()
            .filter(|e| e.kind == SpeechEventKind::UserSpeechIgnored)
            .count(),
        0
    );

    let second = rig.log.len();
    rig.script.lock().unwrap().final_on_finalize = Some("second bystander".into());
    feed_speech_with_partial(&mut rig, second, 15, "second").await;
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    wait_kind_since(&mut rig, second, SpeechEventKind::UserSpeechIgnored).await;
    assert_eq!(
        rig.log[second..]
            .iter()
            .filter(|e| e.kind == SpeechEventKind::UserSpeechIgnored)
            .count(),
        1,
        "next utterance: onMismatch drop"
    );
    assert_eq!(finals_with(&rig, second, "second bystander"), 0);
    assert_eq!(
        barges_since(&rig, second).len(),
        1,
        "next utterance: bargeIn anyone"
    );
    rig.agent.stop().await.unwrap();
}

/// A partial that is applied after VAD SpeechEnd, while the STT gate hold runs, does not lose the
/// end-of-turn timer: once the hold has expired the final comes after
/// `utterance_finalize_timeout_ms`, with no further inbound frame and while the agent still speaks.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn partial_during_gate_hold_keeps_the_end_of_turn_timer() {
    let mut cfg = agent_config(gate_cfg(SpeakerMismatchAction::Flag));
    cfg.vad.stt_gate_hold_ms = 200;
    cfg.vad.utterance_finalize_timeout_ms = 300;
    let mut rig = rig_with(cfg).await;
    rig.enroll().await;
    // Another voice: its barge-in is dropped, so the playback goes on.
    *rig.default.lock().unwrap() = Behavior::Vector(OTHER.to_vec());
    rig.start_speaking_for(800).await;
    let base = rig.log.len();
    rig.script.lock().unwrap().final_on_finalize = Some("late words".into());
    // Two silent frames end the speech (VAD min silence 40 ms) and start the 200 ms hold. The hold
    // runs on fed audio only, so it stays open until more frames are fed.
    rig.feed(&loud_stereo_frame(), 15).await;
    rig.feed(&silent_stereo_frame(), 2).await;
    {
        let mut script = rig.script.lock().unwrap();
        script.partial_next = Some("late".into());
        script.partial_after_audio = true;
    }
    rig.feed(&silent_stereo_frame(), 1).await;
    wait_kind_since(&mut rig, base, SpeechEventKind::UserSpeechPartial).await;
    // Barrier: the partial is fully applied before the hold goes on.
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    // The other 180 ms of the hold, then no more audio.
    rig.feed(&silent_stereo_frame(), 9).await;
    wait_kind_since(&mut rig, base, SpeechEventKind::UserSpeechFinal).await;
    assert_eq!(finals_with(&rig, base, "late words"), 1);
    assert_eq!(
        rig.log[base..]
            .iter()
            .filter(|e| e.kind == SpeechEventKind::AgentSpeakingEnd)
            .count(),
        0,
        "the final did not wait for the playback end"
    );
    rig.agent.stop().await.unwrap();
}

/// Another voice talks while the agent speaks, so the playback goes on. Its partial is applied
/// before VAD SpeechEnd; then one silent frame ends the speech (the second one in a row, VAD min
/// silence 40 ms), `hold_frames` more run the STT gate hold down, and no more audio comes.
/// The final must arrive after `utterance_finalize_timeout_ms`, before the playback ends.
async fn partial_before_speech_end_then_audio_stops(hold_ms: u32, hold_frames: usize) {
    let mut cfg = agent_config(gate_cfg(SpeakerMismatchAction::Flag));
    cfg.vad.stt_gate_hold_ms = hold_ms;
    cfg.vad.utterance_finalize_timeout_ms = 300;
    let mut rig = rig_with(cfg).await;
    rig.enroll().await;
    *rig.default.lock().unwrap() = Behavior::Vector(OTHER.to_vec());
    rig.start_speaking_for(800).await;
    let base = rig.log.len();
    rig.script.lock().unwrap().final_on_finalize = Some("early words".into());
    feed_speech_with_partial(&mut rig, base, 15, "early").await;
    wait_kind_since(&mut rig, base, SpeechEventKind::UserSpeechPartial).await;
    // Barrier: the partial is fully applied before the speech ends.
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.feed(&silent_stereo_frame(), 1 + hold_frames).await;
    wait_kind_since(&mut rig, base, SpeechEventKind::UserSpeechFinal).await;
    assert_eq!(finals_with(&rig, base, "early words"), 1);
    assert_eq!(
        rig.log[base..]
            .iter()
            .filter(|e| e.kind == SpeechEventKind::AgentSpeakingEnd)
            .count(),
        0,
        "the final did not wait for the playback end"
    );
    rig.agent.stop().await.unwrap();
}

/// With `stt_gate_hold_ms: 0` no hold expires after SpeechEnd, so SpeechEnd itself has to arm the
/// end-of-turn timer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zero_gate_hold_arms_the_end_of_turn_timer() {
    partial_before_speech_end_then_audio_stops(0, 0).await;
}

/// The same turn with a 200 ms hold: the hold expiry arms the timer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gate_hold_expiry_arms_the_end_of_turn_timer() {
    partial_before_speech_end_then_audio_stops(200, 10).await;
}

/// What the utterance is waiting for when the agent is stopped.
#[derive(Clone, Copy, PartialEq)]
enum StopState {
    /// VAD SpeechEnd seen, 160 ms of the 200 ms gate hold left.
    HoldPending,
    /// Hold expired during playback, the end-of-turn timer runs.
    TimerArmed,
    /// VAD still in speech.
    SpeechRunning,
}

/// An utterance that was open at `stop()` ends with the session: after `start()` on the same
/// agent nothing is emitted for it, and the next utterance gets exactly its own final.
async fn restart_after_stop(state: StopState) {
    let mut cfg = agent_config(SpeakerGateConfig::default());
    cfg.vad.stt_gate_hold_ms = 200;
    cfg.vad.utterance_finalize_timeout_ms = 300;
    // The playback of `TimerArmed` must go on while the user speaks.
    cfg.vad.barge_in.enabled = false;
    let mut rig = rig_with(cfg).await;
    if state == StopState::TimerArmed {
        rig.start_speaking_for(800).await;
    }
    let base = rig.log.len();
    feed_speech_with_partial(&mut rig, base, 15, "old words").await;
    wait_kind_since(&mut rig, base, SpeechEventKind::UserSpeechPartial).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    let more_silence = match state {
        StopState::HoldPending => 3,
        StopState::TimerArmed => 11,
        StopState::SpeechRunning => 0,
    };
    rig.feed(&silent_stereo_frame(), more_silence).await;
    rig.agent.stop().await.unwrap();
    rig.drain();
    assert!(
        !rig.log[base..]
            .iter()
            .any(|e| e.kind == SpeechEventKind::UserSpeechFinal),
        "setup: the old utterance is still open at stop()"
    );
    let old_id = rig.log[base..]
        .iter()
        .find(|e| e.kind == SpeechEventKind::UserSpeechPartial)
        .and_then(|e| e.utterance_id.clone())
        .expect("the old partial has an utterance id");

    let restart = rig.log.len();
    rig.agent.start(None).await.unwrap();
    // The new STT stream never heard the old words: the fake has no final to give for them.
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    // Twice the finalize timeout, no audio.
    sleep(Duration::from_millis(600)).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    let results = |log: &[SpeechEvent]| -> Vec<(SpeechEventKind, Option<String>, Option<String>)> {
        log.iter()
            .filter(|e| {
                matches!(
                    e.kind,
                    SpeechEventKind::UserSpeechPartial
                        | SpeechEventKind::UserSpeechFinal
                        | SpeechEventKind::UserSttNotFound
                )
            })
            .map(|e| (e.kind, e.text.clone(), e.utterance_id.clone()))
            .collect()
    };
    assert_eq!(
        results(&rig.log[restart..]),
        vec![],
        "no result for the old utterance {old_id} after the restart; all events: {:?}",
        rig.log[restart..]
            .iter()
            .map(|e| (e.kind, e.utterance_id.clone()))
            .collect::<Vec<_>>()
    );

    let next = rig.log.len();
    rig.utterance("new words", 20).await;
    wait_kind_since(&mut rig, next, SpeechEventKind::UserSpeechFinal).await;
    let got = results(&rig.log[next..]);
    assert_eq!(got.len(), 1, "one result for the new utterance: {got:?}");
    assert_eq!(got[0].1.as_deref(), Some("new words"));
    assert_ne!(got[0].2.as_deref(), Some(old_id.as_str()));
    rig.agent.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_after_stop_does_not_finish_the_old_utterance() {
    restart_after_stop(StopState::HoldPending).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_after_stop_with_an_armed_timer_does_not_finish_the_old_utterance() {
    restart_after_stop(StopState::TimerArmed).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_after_stop_during_speech_does_not_finish_the_old_utterance() {
    restart_after_stop(StopState::SpeechRunning).await;
}

/// The turn of `gate_hold_expiry_arms_the_end_of_turn_timer` on an agent that was stopped and
/// started again, `pause` after `stop()`: no more audio comes, so only the wall-clock check can
/// end the turn.
async fn restarted_agent_ends_the_turn_without_more_audio(pause: Duration) {
    let mut cfg = agent_config(SpeakerGateConfig::default());
    cfg.vad.stt_gate_hold_ms = 200;
    cfg.vad.utterance_finalize_timeout_ms = 300;
    // The playback must go on while the user speaks.
    cfg.vad.barge_in.enabled = false;
    let mut rig = rig_with(cfg).await;
    rig.agent.stop().await.unwrap();
    if !pause.is_zero() {
        sleep(pause).await;
    }
    rig.agent.start(None).await.unwrap();
    rig.start_speaking_for(800).await;
    let base = rig.log.len();
    rig.script.lock().unwrap().final_on_finalize = Some("early words".into());
    feed_speech_with_partial(&mut rig, base, 15, "early").await;
    wait_kind_since(&mut rig, base, SpeechEventKind::UserSpeechPartial).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    // One more silent frame ends the speech, ten run the 200 ms hold down.
    rig.feed(&silent_stereo_frame(), 11).await;
    wait_kind_since(&mut rig, base, SpeechEventKind::UserSpeechFinal).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    assert_eq!(finals_with(&rig, base, "early words"), 1);
    assert_eq!(
        rig.log[base..]
            .iter()
            .filter(|e| e.kind == SpeechEventKind::UserSpeechFinal)
            .count(),
        1
    );
    assert_eq!(
        rig.log[base..]
            .iter()
            .filter(|e| e.kind == SpeechEventKind::AgentSpeakingEnd)
            .count(),
        0,
        "the final did not wait for the playback end"
    );
    rig.agent.stop().await.unwrap();
}

/// The check task of the first session has ended before the restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_after_a_pause_keeps_the_end_of_turn_timer() {
    restarted_agent_ends_the_turn_without_more_audio(Duration::from_millis(250)).await;
}

/// The check task of the first session is usually still asleep when the second one starts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_at_once_keeps_the_end_of_turn_timer() {
    restarted_agent_ends_the_turn_without_more_audio(Duration::ZERO).await;
}

/// The user talks across a stop and a start: the speech after the start is a turn of its own,
/// with its own SpeechStart and exactly one final.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_during_speech_hears_speech_that_goes_on() {
    let mut rig = rig_with(agent_config(SpeakerGateConfig::default())).await;
    rig.feed(&loud_stereo_frame(), 15).await;
    rig.drain();
    assert_eq!(rig.count(SpeechEventKind::VadTriggered), 1, "setup");
    rig.agent.stop().await.unwrap();
    rig.drain();
    let restart = rig.log.len();
    rig.agent.start(None).await.unwrap();
    // No silence first.
    rig.utterance("new words", 20).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    let kinds: Vec<_> = rig.log[restart..].iter().map(|e| e.kind).collect();
    let count = |kind| kinds.iter().filter(|k| **k == kind).count();
    assert_eq!(
        count(SpeechEventKind::VadTriggered),
        1,
        "one SpeechStart after the restart: {kinds:?}"
    );
    assert_eq!(count(SpeechEventKind::UserSpeechFinal), 1, "{kinds:?}");
    assert_eq!(finals_with(&rig, restart, "new words"), 1);
    rig.agent.stop().await.unwrap();
}

/// The user is cut off by a stop. A host STT hold begun after the next start, before anyone
/// speaks, holds nothing of the old session: its replay emits no result.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_during_speech_does_not_seed_a_hold_with_old_audio() {
    let mut rig = rig_with(agent_config(SpeakerGateConfig::default())).await;
    rig.feed(&loud_stereo_frame(), 15).await;
    rig.agent.stop().await.unwrap();
    rig.drain();
    let restart = rig.log.len();
    rig.agent.start(None).await.unwrap();
    rig.script.lock().unwrap().final_on_finalize = Some("old words".into());
    rig.agent
        .begin_stt_hold(BeginSttHoldOptions::default())
        .await
        .unwrap();
    rig.agent
        .release_stt_hold(ReleaseSttHoldOptions { replay: true })
        .await
        .unwrap();
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    assert_eq!(
        results_since(&rig, restart),
        vec![],
        "nobody spoke after the restart"
    );
    rig.agent.stop().await.unwrap();
}

/// Starts `stop()` while a step of the old session is parked, then releases the step: after
/// `stop()` returned if it does not wait for the step, else while `stop()` waits for it. Returns
/// once both are done: how long after the release `stop()` returned, `None` when it was first.
async fn stop_around_a_parked_step(
    agent: &Arc<VoiceAgent>,
    release: impl FnOnce(),
) -> Option<Duration> {
    let agent = Arc::clone(agent);
    let mut stop = tokio::spawn(async move { agent.stop().await });
    // Well below the bounds of `stop()`, so a loaded host does not release after them.
    let returned = tokio::time::timeout(Duration::from_millis(100), &mut stop).await;
    release();
    let released = Instant::now();
    match returned {
        Ok(result) => {
            result.unwrap().unwrap();
            None
        }
        Err(_) => {
            stop.await.unwrap().unwrap();
            Some(released.elapsed())
        }
    }
}

/// Results emitted at or after `base`.
fn results_since(rig: &Rig, base: usize) -> Vec<(SpeechEventKind, Option<String>)> {
    rig.log[base..]
        .iter()
        .filter(|e| {
            matches!(
                e.kind,
                SpeechEventKind::UserSpeechPartial
                    | SpeechEventKind::UserSpeechFinal
                    | SpeechEventKind::UserSttNotFound
            )
        })
        .map(|e| (e.kind, e.text.clone()))
        .collect()
}

/// A SpeechStart frame that saw the agent running just before `stop()` does not leave an open
/// utterance for the next session.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restart_drops_the_utterance_of_a_frame_in_flight_at_stop() {
    let mut cfg = agent_config(SpeakerGateConfig::default());
    // The parked frame alone is a SpeechStart.
    cfg.vad.min_speech_duration_ms = 20;
    cfg.vad.stt_listen_timeout_ms = 300;
    let mut rig = rig_with(cfg).await;
    let entered = Arc::new(Notify::new());
    let go = Arc::new(Notify::new());
    let (hook_entered, hook_go) = (Arc::clone(&entered), Arc::clone(&go));
    rig.agent.set_inbound_running_hook(Some(Arc::new(move || {
        let (entered, go) = (Arc::clone(&hook_entered), Arc::clone(&hook_go));
        Box::pin(async move {
            entered.notify_one();
            go.notified().await;
        })
    })));
    let agent = Arc::clone(&rig.agent);
    let frame = tokio::spawn(async move {
        agent
            .process_inbound_pcm(Bytes::from(loud_stereo_frame()), 20)
            .await
    });
    entered.notified().await;
    rig.agent.set_inbound_running_hook(None);
    stop_around_a_parked_step(&rig.agent, || go.notify_one()).await;
    frame.await.unwrap().unwrap();
    rig.drain();

    let restart = rig.log.len();
    rig.agent.start(None).await.unwrap();
    // Silence only, for more than the listen timeout in audio and in wall time.
    for _ in 0..30 {
        rig.feed(&silent_stereo_frame(), 1).await;
        sleep(Duration::from_millis(20)).await;
    }
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    assert_eq!(
        results_since(&rig, restart),
        vec![],
        "nobody spoke after the restart"
    );
    rig.agent.stop().await.unwrap();
}

/// `stop()` does not wait for ever for a frame that never ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_stop_is_bounded_when_a_frame_never_ends() {
    let rig = rig_with(agent_config(SpeakerGateConfig::default())).await;
    let entered = Arc::new(Notify::new());
    let hook_entered = Arc::clone(&entered);
    rig.agent.set_inbound_running_hook(Some(Arc::new(move || {
        let entered = Arc::clone(&hook_entered);
        Box::pin(async move {
            entered.notify_one();
            std::future::pending::<()>().await;
        })
    })));
    let agent = Arc::clone(&rig.agent);
    let frame = tokio::spawn(async move {
        agent
            .process_inbound_pcm(Bytes::from(loud_stereo_frame()), 20)
            .await
    });
    entered.notified().await;
    tokio::time::timeout(Duration::from_secs(20), rig.agent.stop())
        .await
        .expect("stop() is bounded")
        .unwrap();
    frame.abort();
}

/// An event handler that stops the agent while a frame is being processed: `stop()` waits for
/// the frame and returns soon after it ended. If the two waited for each other, `stop()` would
/// return only at its 2 s bound.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restart_stop_from_an_event_handler_returns() {
    let rig = rig_with(agent_config(SpeakerGateConfig::default())).await;
    let mut events = rig.agent.subscribe_events();
    let agent = Arc::clone(&rig.agent);
    let handler = tokio::spawn(async move {
        while events.recv().await.unwrap().kind != SpeechEventKind::VadTriggered {}
        let entered = Arc::new(Notify::new());
        let go = Arc::new(Notify::new());
        let (hook_entered, hook_go) = (Arc::clone(&entered), Arc::clone(&go));
        agent.set_inbound_running_hook(Some(Arc::new(move || {
            let (entered, go) = (Arc::clone(&hook_entered), Arc::clone(&hook_go));
            Box::pin(async move {
                entered.notify_one();
                go.notified().await;
            })
        })));
        entered.notified().await;
        agent.set_inbound_running_hook(None);
        stop_around_a_parked_step(&agent, || go.notify_one()).await
    });
    // Frames go on until the handler is done; one of them is parked.
    tokio::time::timeout(Duration::from_secs(20), async {
        while !handler.is_finished() {
            rig.feed(&loud_stereo_frame(), 1).await;
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("stop() returned");
    let after_release = handler
        .await
        .unwrap()
        .expect("stop() waited for the parked frame");
    assert!(
        after_release < Duration::from_millis(1500),
        "stop() returned {after_release:?} after the frame was released"
    );
    assert!(!rig.agent.is_running());
}

/// A transcript the STT result pump took just before `stop()` is not applied once `stop()` has
/// returned.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restart_drops_a_transcript_taken_before_stop() {
    let mut cfg = agent_config(SpeakerGateConfig::default());
    cfg.vad.utterance_finalize_timeout_ms = 300;
    let mut rig = rig_with(cfg).await;
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let go_rx = Mutex::new(Some(go_rx));
    rig.agent.set_stt_result_taken_hook(Some(Arc::new(move || {
        // Only the first result is parked.
        let Some(go) = go_rx.lock().unwrap().take() else {
            return;
        };
        entered_tx.send(()).unwrap();
        let _ = tokio::task::block_in_place(|| go.recv_timeout(Duration::from_secs(20)));
    })));
    // The user speaks, and the vendor answers with a partial.
    rig.feed(&loud_stereo_frame(), 10).await;
    {
        let mut script = rig.script.lock().unwrap();
        script.partial_next = Some("old words".into());
        script.partial_after_audio = true;
    }
    rig.feed(&loud_stereo_frame(), 1).await;
    tokio::task::block_in_place(|| entered_rx.recv_timeout(Duration::from_secs(10)))
        .expect("the pump took the partial");
    stop_around_a_parked_step(&rig.agent, || go_tx.send(()).unwrap()).await;
    // Barrier: the pump holds the agent while it handles a result, so once only the test holds it,
    // that result has been applied or dropped.
    let deadline = Instant::now() + Duration::from_secs(10);
    while Arc::strong_count(&rig.agent) > 1 {
        assert!(Instant::now() < deadline, "the old pump never ended");
        sleep(Duration::from_millis(1)).await;
    }
    rig.drain();

    let stopped = rig.log.len();
    rig.agent.start(None).await.unwrap();
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    // Twice the finalize timeout, no audio.
    sleep(Duration::from_millis(600)).await;
    rig.drain();
    assert_eq!(
        results_since(&rig, stopped),
        vec![],
        "nobody spoke after the restart"
    );
    rig.agent.stop().await.unwrap();
}

/// Speech that a real vendor transcribes: feeds `loud` frames one at a time and, once this
/// utterance's STT stream is open (`stt_stream_start` logged after `base`), scripts one partial
/// for it, then waits until the fake handed it out (no sleeps).
async fn feed_speech_with_partial(rig: &mut Rig, base: usize, loud: usize, partial: &str) {
    let mut scripted = false;
    for _ in 0..loud {
        rig.feed(&loud_stereo_frame(), 1).await;
        rig.drain();
        if !scripted
            && rig.log[base..]
                .iter()
                .any(|e| e.kind == SpeechEventKind::SttStreamStart)
        {
            let mut script = rig.script.lock().unwrap();
            script.partial_next = Some(partial.into());
            script.partial_after_audio = true;
            scripted = true;
        }
    }
    assert!(scripted, "stt stream never opened");
    // One frame of audio after the script (the fake hands the partial out only after audio
    // pushed since it was scripted), then wait without feeding. Feeding silence until the poll
    // runs let a slow poll close the utterance (VAD min silence is two frames), so the speech
    // fed next opened a new utterance.
    rig.feed(&silent_stereo_frame(), 1).await;
    let deadline = Instant::now() + Duration::from_secs(3);
    while rig.script.lock().unwrap().partial_next.is_some() {
        assert!(Instant::now() < deadline, "partial never polled");
        sleep(Duration::from_millis(5)).await;
    }
}

/// Waits for an event of `kind` logged at or after `base`.
async fn wait_kind_since(rig: &mut Rig, base: usize, kind: SpeechEventKind) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        rig.drain();
        if rig.log[base..].iter().any(|e| e.kind == kind) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "no {kind:?} since {base}: {:?}",
            rig.log[base..]
                .iter()
                .map(|e| (e.kind, e.text.clone(), e.speaker.clone()))
                .collect::<Vec<_>>()
        );
        sleep(Duration::from_millis(5)).await;
    }
}

async fn wait_finals_pending(rig: &Rig, n: u64) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while rig.agent.speaker_gate_finals_pending() != n {
        assert!(
            Instant::now() < deadline,
            "finals pending never reached {n}"
        );
        sleep(Duration::from_millis(5)).await;
    }
}

fn assert_one_barge_before_final(rig: &Rig, base: usize, text: &str) -> SpeechEvent {
    assert_eq!(barges_since(rig, base).len(), 1, "fires exactly once");
    let barge = rig.log[base..]
        .iter()
        .position(|e| e.kind == SpeechEventKind::BargeIn)
        .unwrap();
    let fin = rig.log[base..]
        .iter()
        .position(|e| e.kind == SpeechEventKind::UserSpeechFinal && e.text.as_deref() == Some(text))
        .expect("the final");
    assert!(barge < fin, "barge-in before the final");
    rig.log[base + fin].clone()
}

/// Disabled while a barge-in is held during playback, before the turn ends: exactly one barge-in
/// at disable time; it stops playback, the utterance then finalizes, and its final comes after
/// the barge-in (`unknown` / `no_check`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disable_while_held_during_playback_fires_barge_then_the_final() {
    let mut cfg = gate_cfg(SpeakerMismatchAction::Flag);
    cfg.verify_timeout_ms = 5000;
    let mut rig = rig_with(agent_config(cfg)).await;
    rig.enroll().await;
    *rig.default.lock().unwrap() = Behavior::Pending;
    rig.start_speaking_for(400).await;
    let base = rig.log.len();
    let checks = rig.lens.lock().unwrap().len();
    rig.script.lock().unwrap().final_on_finalize = Some("held then off".into());
    feed_speech_with_partial(&mut rig, base, 15, "held").await;
    let deadline = Instant::now() + Duration::from_secs(3);
    while rig.lens.lock().unwrap().len() == checks {
        assert!(
            Instant::now() < deadline,
            "check never reached the embedder"
        );
        rig.feed(&loud_stereo_frame(), 1).await;
    }
    rig.drain();
    assert!(barges_since(&rig, base).is_empty(), "barge-in held");

    rig.agent.set_speaker_gate(disable()).unwrap();
    wait_kind_since(&mut rig, base, SpeechEventKind::BargeIn).await;
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    wait_kind_since(&mut rig, base, SpeechEventKind::UserSpeechFinal).await;
    rig.drain();
    let fin = assert_one_barge_before_final(&rig, base, "held then off");
    assert_eq!(fin.speaker.as_deref(), Some("unknown"));
    assert_eq!(fin.speaker_unknown_reason.as_deref(), Some("no_check"));
    rig.agent.stop().await.unwrap();
}

/// The final already waits for its verdict while the reply plays (a vendor partial, then C2
/// closes the turn during playback) when the gate is disabled: once `set_speaker_gate` returns,
/// the held barge-in fires exactly once, before that final (`unknown` / `no_check`). The final
/// owns the held barge-in, so this exercises its `cut` branch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disable_while_final_waits_fires_barge_once_before_the_final() {
    let mut cfg = gate_cfg(SpeakerMismatchAction::Flag);
    cfg.verify_timeout_ms = 5000;
    let mut rig = rig_with(agent_config(cfg)).await;
    rig.enroll().await;
    *rig.default.lock().unwrap() = Behavior::Pending;
    rig.start_speaking_for(400).await;
    let base = rig.log.len();
    rig.script.lock().unwrap().final_on_finalize = Some("final waits".into());
    feed_speech_with_partial(&mut rig, base, 15, "partial").await;
    rig.feed(&silent_stereo_frame(), 30).await;
    // Pump STT results while the final waits for its verdict (C2 closes the turn while the
    // reply still plays).
    let agent = Arc::clone(&rig.agent);
    let idle = tokio::spawn(async move { agent.wait_stt_idle(Duration::from_secs(10)).await });
    wait_finals_pending(&rig, 1).await;
    rig.drain();
    assert!(barges_since(&rig, base).is_empty(), "barge-in held");

    rig.agent.set_speaker_gate(disable()).unwrap();
    assert!(idle.await.unwrap());
    wait_kind_since(&mut rig, base, SpeechEventKind::UserSpeechFinal).await;
    wait_finals_pending(&rig, 0).await;
    rig.drain();
    let fin = assert_one_barge_before_final(&rig, base, "final waits");
    assert_eq!(fin.speaker.as_deref(), Some("unknown"));
    assert_eq!(fin.speaker_unknown_reason.as_deref(), Some("no_check"));
    rig.agent.stop().await.unwrap();
}

/// The waiting final's verdict (`other`) arrives right after the disable returned: the utterance
/// is already cut, so its held barge-in still fires exactly once, before the final.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn other_verdict_right_after_disable_still_fires_barge_once_before_the_final() {
    let mut cfg = gate_cfg(SpeakerMismatchAction::Flag);
    cfg.verify_timeout_ms = 5000;
    let mut rig = rig_with(agent_config(cfg)).await;
    rig.enroll().await;
    let release = Arc::new(Notify::new());
    queue_checks(
        &rig,
        vec![Behavior::WaitFor(Arc::clone(&release), OTHER.to_vec())],
    );
    rig.start_speaking_for(400).await;
    let base = rig.log.len();
    rig.script.lock().unwrap().final_on_finalize = Some("other after disable".into());
    feed_speech_with_partial(&mut rig, base, 15, "partial").await;
    rig.feed(&silent_stereo_frame(), 30).await;
    // Pump STT results while the final waits for its verdict (C2 closes the turn while the
    // reply still plays).
    let agent = Arc::clone(&rig.agent);
    let idle = tokio::spawn(async move { agent.wait_stt_idle(Duration::from_secs(10)).await });
    wait_finals_pending(&rig, 1).await;
    rig.drain();
    assert!(barges_since(&rig, base).is_empty(), "barge-in held");

    rig.agent.set_speaker_gate(disable()).unwrap();
    release.notify_one();
    assert!(idle.await.unwrap());
    wait_kind_since(&mut rig, base, SpeechEventKind::UserSpeechFinal).await;
    wait_finals_pending(&rig, 0).await;
    rig.drain();
    assert_one_barge_before_final(&rig, base, "other after disable");
    rig.agent.stop().await.unwrap();
}

/// The first check says `other` while the reply plays, so the barge-in is held for a re-check;
/// the re-check stays in flight when the final arrives and owns the held barge-in. A disable
/// then wakes the final, which reads the stored `other`: only the cut fires the held barge-in,
/// exactly once, before the final (`other`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disable_while_final_waits_on_recheck_fires_held_barge_once() {
    let mut cfg = gate_cfg(SpeakerMismatchAction::Flag);
    cfg.verify_timeout_ms = 5000;
    let mut rig = rig_with(agent_config(cfg)).await;
    rig.enroll().await;
    queue_checks(
        &rig,
        vec![Behavior::Vector(OTHER.to_vec()), Behavior::Pending],
    );
    rig.start_speaking_for(400).await;
    let base = rig.log.len();
    rig.script.lock().unwrap().final_on_finalize = Some("recheck then off".into());
    feed_speech_with_partial(&mut rig, base, 15, "partial").await;
    let deadline = Instant::now() + Duration::from_secs(3);
    while !rig.queue.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "re-check never sent");
        rig.feed(&loud_stereo_frame(), 1).await;
    }
    rig.drain();
    assert!(barges_since(&rig, base).is_empty(), "barge-in held");

    rig.feed(&silent_stereo_frame(), 30).await;
    // Pump STT results while the final waits on the re-check (C2 closes the turn while the
    // reply still plays).
    let agent = Arc::clone(&rig.agent);
    let idle = tokio::spawn(async move { agent.wait_stt_idle(Duration::from_secs(10)).await });
    wait_finals_pending(&rig, 1).await;
    rig.drain();
    assert!(barges_since(&rig, base).is_empty(), "barge-in still held");

    rig.agent.set_speaker_gate(disable()).unwrap();
    assert!(idle.await.unwrap());
    wait_kind_since(&mut rig, base, SpeechEventKind::UserSpeechFinal).await;
    wait_finals_pending(&rig, 0).await;
    rig.drain();
    let fin = assert_one_barge_before_final(&rig, base, "recheck then off");
    assert_eq!(fin.speaker.as_deref(), Some("other"));
    rig.agent.stop().await.unwrap();
}

/// While the model loads, finals are `unknown` / `loading` and nothing is held.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn final_while_loading_is_unknown_loading() {
    let mut rig = rig_with(agent_config(disabled_with_model_cfg())).await;
    let (release, rx) = std::sync::mpsc::channel::<()>();
    *rig.load_block.lock().unwrap() = Some(rx);
    rig.agent.set_speaker_gate(enable()).unwrap();
    rig.utterance("while loading", 20).await;
    rig.drain();
    let last = rig.finals().last().copied().unwrap().clone();
    assert_eq!(last.speaker.as_deref(), Some("unknown"));
    assert_eq!(last.speaker_unknown_reason.as_deref(), Some("loading"));
    release.send(()).unwrap();
    wait_loaded(&rig).await;
    rig.agent.stop().await.unwrap();
}

/// Enrollment survives disable and enable: the first utterance after re-enabling is `caller`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enrollment_survives_disable_and_enable() {
    let mut rig = rig_with(agent_config(gate_cfg(SpeakerMismatchAction::Flag))).await;
    rig.enroll().await;
    rig.agent.set_speaker_gate(disable()).unwrap();
    rig.utterance("gate off", 15).await;
    rig.drain();
    assert!(rig.finals().last().unwrap().speaker.is_none());
    assert!(rig.agent.speaker_gate_enrolled());
    rig.agent.set_speaker_gate(enable()).unwrap();
    rig.utterance("gate on again", 15).await;
    rig.drain();
    assert_eq!(
        rig.finals().last().unwrap().speaker.as_deref(),
        Some("caller")
    );
    rig.agent.stop().await.unwrap();
}

/// A final that waits for its speaker verdict when `stop()` is called is emitted (with
/// `unknown`) before `stop()` returns, and nothing of that utterance comes later. After a
/// restart the next turn's final arrives: the old final's event slot does not block it.
/// `verifyTimeoutMs` is 30 s, so code that lets the final wait out its bound fails on order.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn final_waiting_for_verdict_is_emitted_before_stop_returns() {
    let mut gate = gate_cfg(SpeakerMismatchAction::Flag);
    gate.verify_timeout_ms = 30_000;
    let mut cfg = agent_config(gate);
    cfg.tts = None;
    let mut rig = rig_with(cfg).await;
    rig.enroll().await;
    // The check of the next utterance waits until the test releases it.
    let release = Arc::new(Notify::new());
    rig.queue
        .lock()
        .unwrap()
        .push_back(Behavior::WaitFor(Arc::clone(&release), REF.to_vec()));
    rig.script.lock().unwrap().final_on_finalize = Some("final before verdict".into());
    rig.feed(&loud_stereo_frame(), 15).await;
    rig.feed(&silent_stereo_frame(), 30).await;
    let deadline = Instant::now() + Duration::from_secs(10);
    while rig.agent.speaker_gate_finals_pending() == 0 {
        assert!(
            Instant::now() < deadline,
            "the final never waited for its verdict"
        );
        sleep(Duration::from_millis(5)).await;
    }
    rig.drain();
    let base = rig.log.len();

    rig.agent.stop().await.unwrap();
    rig.drain();
    let stopped_at = rig.log.len();
    let old: Vec<_> = rig.log[base..]
        .iter()
        .filter(|e| e.kind == SpeechEventKind::UserSpeechFinal)
        .map(|e| (e.text.clone(), e.speaker.clone()))
        .collect();
    assert_eq!(
        old,
        vec![(
            Some("final before verdict".to_string()),
            Some("unknown".to_string())
        )],
        "the waiting final is emitted before stop() returns"
    );
    assert_eq!(rig.agent.speaker_gate_finals_pending(), 0);
    let old_id = rig.log[base..stopped_at]
        .iter()
        .find(|e| e.kind == SpeechEventKind::UserSpeechFinal)
        .and_then(|e| e.utterance_id.clone())
        .expect("the old final carries its utterance id");
    // The held check may finish now; its verdict belongs to the stopped session.
    let applied = rig.agent.speaker_gate_verdicts_applied();
    release.notify_one();

    rig.agent.start(None).await.unwrap();
    // The released check's verdict has gone through the verdict handler.
    wait_verdicts_applied(&rig, applied + 1).await;
    rig.utterance("next words", 20).await;
    rig.drain();
    let later: Vec<_> = rig.log[stopped_at..]
        .iter()
        .filter(|e| e.kind == SpeechEventKind::UserSpeechFinal)
        .map(|e| e.text.clone())
        .collect();
    assert_eq!(
        later,
        vec![Some("next words".to_string())],
        "only the new turn's final comes after stop() returned"
    );
    let of_old: Vec<_> = rig.log[stopped_at..]
        .iter()
        .filter(|e| e.utterance_id.as_deref() == Some(old_id.as_str()))
        .map(|e| e.kind)
        .collect();
    assert!(
        of_old.is_empty(),
        "events of the old utterance after stop() returned: {of_old:?}"
    );
    rig.agent.stop().await.unwrap();
}
