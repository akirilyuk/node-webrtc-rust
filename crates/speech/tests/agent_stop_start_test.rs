//! `start()` while `stop()` still runs, and a `start()` that fails.
//!
//! A scripted STT fake (finals on finalize, one scripted partial, failing starts) and the mock TTS.
//! The tests hold `stop()` with a test hook and synchronise on hooks and notifies, never on sleeps.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use bytes::Bytes;
use node_webrtc_rust_speech::config::{
    SttVendor, TtsConfig, TtsVendor, VadConfig, VoiceAgentConfig,
};
use node_webrtc_rust_speech::error::SpeechError;
use node_webrtc_rust_speech::events::{SpeechEvent, SpeechEventKind};
use node_webrtc_rust_speech::pipeline::{SttProvider, SttTranscript, VendorFactory};
use node_webrtc_rust_speech::{PcmWriter, SpeechResult, VendorRegistry, VoiceAgent};
use node_webrtc_rust_vendor_mock::MockFactory;
use tokio::sync::{broadcast, Notify};
use tokio::time::{sleep, Duration};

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

#[derive(Default)]
struct Script {
    final_on_finalize: Option<String>,
    /// Handed out once by the next `poll_transcript` as a partial.
    partial_next: Option<String>,
    /// With `partial_next`: hand it out only after audio was pushed since it was scripted.
    partial_after_audio: bool,
    /// The next this many provider `start` calls fail.
    fail_starts: usize,
    /// Bytes pushed to every provider so far.
    pushed_bytes: usize,
    /// Taken by the next provider `start`: it notifies the first, then waits for the second.
    hold_start: Option<(Arc<Notify>, Arc<Notify>)>,
}

struct ScriptedStt {
    script: Arc<Mutex<Script>>,
    queue: VecDeque<SttTranscript>,
}

#[async_trait]
impl SttProvider for ScriptedStt {
    fn vendor_name(&self) -> &'static str {
        "scripted-stop-start"
    }
    async fn start(&mut self) -> SpeechResult<()> {
        let hold = {
            let mut script = self.script.lock().unwrap();
            if script.fail_starts > 0 {
                script.fail_starts -= 1;
                return Err(SpeechError::Stt("scripted start failure".into()));
            }
            script.hold_start.take()
        };
        if let Some((entered, go)) = hold {
            entered.notify_one();
            go.notified().await;
        }
        Ok(())
    }
    async fn stop(&mut self) -> SpeechResult<()> {
        Ok(())
    }
    async fn push_audio(&mut self, pcm: Bytes) -> SpeechResult<()> {
        let mut script = self.script.lock().unwrap();
        script.partial_after_audio = false;
        script.pushed_bytes += pcm.len();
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
        let text = self.script.lock().unwrap().final_on_finalize.clone();
        if let Some(text) = text {
            self.queue.push_back(SttTranscript::Final(text));
        }
        Ok(())
    }
}

struct ScriptedFactory {
    script: Arc<Mutex<Script>>,
}

impl VendorFactory for ScriptedFactory {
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
}

fn agent_config() -> VoiceAgentConfig {
    let mut vad = VadConfig {
        enabled: true,
        threshold: 0.05,
        min_speech_duration_ms: 40,
        min_silence_duration_ms: 40,
        gate_stt: true,
        stt_gate_hold_ms: 200,
        utterance_finalize_timeout_ms: 300,
        ..VadConfig::default()
    };
    // The playback must go on while the user speaks.
    vad.barge_in.enabled = false;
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
        ..Default::default()
    }
}

struct Rig {
    agent: Arc<VoiceAgent>,
    script: Arc<Mutex<Script>>,
    events: broadcast::Receiver<SpeechEvent>,
    log: Vec<SpeechEvent>,
}

/// An attached agent that is not started yet.
async fn attached_rig() -> Rig {
    let writer: PcmWriter = Arc::new(|_pcm, _ms| {
        tokio::task::block_in_place(|| std::thread::sleep(Duration::from_millis(4)));
        Ok(())
    });
    attached_rig_with_writer(writer).await
}

/// Like `attached_rig`, with the given PCM writer.
async fn attached_rig_with_writer(writer: PcmWriter) -> Rig {
    let script = Arc::new(Mutex::new(Script::default()));
    let mut registry = VendorRegistry::new();
    registry.register_stt(
        SttVendor::LocalSherpa,
        Arc::new(ScriptedFactory {
            script: Arc::clone(&script),
        }),
    );
    registry.register_tts(TtsVendor::Mock, Arc::new(MockFactory));
    let agent = VoiceAgent::new(agent_config(), Arc::new(registry)).unwrap();
    let events = agent.subscribe_events();
    agent.attach(Arc::new(|| Ok(None)), writer).await.unwrap();
    Rig {
        agent,
        script,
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

    fn count_since(&self, base: usize, kind: SpeechEventKind) -> usize {
        self.log[base..].iter().filter(|e| e.kind == kind).count()
    }

    fn kinds_since(&self, base: usize) -> Vec<(SpeechEventKind, Option<String>)> {
        self.log[base..]
            .iter()
            .map(|e| (e.kind, e.text.clone()))
            .collect()
    }

    /// Waits for an event of `kind` logged at or after `base`.
    async fn wait_kind_since(&mut self, base: usize, kind: SpeechEventKind) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.drain();
            if self.count_since(base, kind) > 0 {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "no {kind:?} since {base}: {:?}",
                self.kinds_since(base)
            );
            sleep(Duration::from_millis(5)).await;
        }
    }

    /// Starts a long playback and returns once it has started.
    async fn start_speaking_for(&mut self, repeat: usize) {
        self.drain();
        let base = self.log.len();
        let agent = Arc::clone(&self.agent);
        let text = "interrupt this mock playback please ".repeat(repeat);
        tokio::spawn(async move {
            let _ = agent.send_text_to_tts(&text).await;
        });
        self.wait_kind_since(base, SpeechEventKind::AgentSpeakingStart)
            .await;
    }

    /// Feeds `loud` frames one at a time and, once this utterance's STT stream is open, scripts
    /// one partial for it; then one silent frame, and waits until the fake handed the partial out.
    async fn feed_speech_with_partial(&mut self, base: usize, loud: usize, partial: &str) {
        let mut scripted = false;
        for _ in 0..loud {
            self.feed(&loud_stereo_frame(), 1).await;
            self.drain();
            if !scripted && self.count_since(base, SpeechEventKind::SttStreamStart) > 0 {
                let mut script = self.script.lock().unwrap();
                script.partial_next = Some(partial.into());
                script.partial_after_audio = true;
                scripted = true;
            }
        }
        assert!(
            scripted,
            "stt stream never opened: {:?}",
            self.kinds_since(base)
        );
        self.feed(&silent_stereo_frame(), 1).await;
        let deadline = Instant::now() + Duration::from_secs(3);
        while self.script.lock().unwrap().partial_next.is_some() {
            assert!(Instant::now() < deadline, "partial never polled");
            sleep(Duration::from_millis(5)).await;
        }
    }
}

/// `start()` is called while a `stop()` is held in its run (right before it stops the STT
/// actor). After both returned the agent runs the new session: a turn gets its SpeechStart and
/// exactly one final.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn start_during_stop_keeps_the_new_session() {
    let mut rig = attached_rig().await;
    rig.agent.start(None).await.unwrap();

    let entered = Arc::new(Notify::new());
    let go = Arc::new(Notify::new());
    let (hook_entered, hook_go) = (Arc::clone(&entered), Arc::clone(&go));
    rig.agent.set_stop_stt_actor_hook(Some(Arc::new(move || {
        let (entered, go) = (Arc::clone(&hook_entered), Arc::clone(&hook_go));
        Box::pin(async move {
            entered.notify_one();
            go.notified().await;
        })
    })));
    let waiting = Arc::new(Notify::new());
    let hook_waiting = Arc::clone(&waiting);
    rig.agent
        .set_lifecycle_wait_hook(Some(Arc::new(move || hook_waiting.notify_one())));

    let agent = Arc::clone(&rig.agent);
    let stop = tokio::spawn(async move { agent.stop().await });
    entered.notified().await;
    // Only this stop is held.
    rig.agent.set_stop_stt_actor_hook(None);

    let agent = Arc::clone(&rig.agent);
    let mut start = tokio::spawn(async move { agent.start(None).await });
    // Release the stop once the start has either returned or waits for the stop.
    let start_returned_during_stop = tokio::select! {
        result = &mut start => Some(result.unwrap()),
        _ = waiting.notified() => None,
    };
    go.notify_one();
    let stop_result = stop.await.unwrap();
    let start_result = match start_returned_during_stop {
        Some(result) => result,
        None => start.await.unwrap(),
    };
    stop_result.unwrap();
    start_result.unwrap();
    rig.agent.set_lifecycle_wait_hook(None);
    assert!(rig.agent.is_running(), "the new session runs");

    rig.drain();
    let base = rig.log.len();
    rig.script.lock().unwrap().final_on_finalize = Some("new words".into());
    rig.feed(&loud_stereo_frame(), 20).await;
    rig.feed(&silent_stereo_frame(), 30).await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.wait_kind_since(base, SpeechEventKind::UserSpeechFinal)
        .await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    assert_eq!(
        rig.count_since(base, SpeechEventKind::VadTriggered),
        1,
        "one SpeechStart: {:?}",
        rig.kinds_since(base)
    );
    assert_eq!(
        rig.count_since(base, SpeechEventKind::UserSpeechFinal),
        1,
        "one final: {:?}",
        rig.kinds_since(base)
    );
    rig.agent.stop().await.unwrap();
}

/// A `start()` whose STT provider fails to start returns the error and leaves the agent stopped:
/// the next `start()` succeeds, and a turn that gets only audio and then nothing ends with its
/// final from the end-of-turn timer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_start_leaves_the_agent_stopped() {
    let mut rig = attached_rig().await;
    rig.script.lock().unwrap().fail_starts = 1;
    let failed = rig.agent.start(None).await;
    assert!(failed.is_err(), "the first start fails: {failed:?}");
    assert!(
        !rig.agent.is_running(),
        "a failed start leaves the agent stopped"
    );

    rig.agent
        .start(None)
        .await
        .expect("a start after a failed start");
    assert!(rig.agent.is_running());

    rig.start_speaking_for(800).await;
    let base = rig.log.len();
    rig.script.lock().unwrap().final_on_finalize = Some("early words".into());
    rig.feed_speech_with_partial(base, 15, "early").await;
    rig.wait_kind_since(base, SpeechEventKind::UserSpeechPartial)
        .await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    // One more silent frame ends the speech, ten run the 200 ms hold down; then no more audio.
    rig.feed(&silent_stereo_frame(), 11).await;
    rig.wait_kind_since(base, SpeechEventKind::UserSpeechFinal)
        .await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    rig.drain();
    let finals: Vec<_> = rig.log[base..]
        .iter()
        .filter(|e| e.kind == SpeechEventKind::UserSpeechFinal)
        .map(|e| e.text.clone())
        .collect();
    assert_eq!(finals, vec![Some("early words".to_string())]);
    assert_eq!(
        rig.count_since(base, SpeechEventKind::AgentSpeakingEnd),
        0,
        "the final did not wait for the playback end"
    );
    rig.agent.stop().await.unwrap();
}

impl Rig {
    /// One turn: speech, then silence until its final is emitted.
    async fn turn_with_final(&mut self, text: &str) {
        self.drain();
        let base = self.log.len();
        self.script.lock().unwrap().final_on_finalize = Some(text.into());
        self.feed(&loud_stereo_frame(), 20).await;
        self.feed(&silent_stereo_frame(), 30).await;
        assert!(self.agent.wait_stt_idle(Duration::from_secs(10)).await);
        self.wait_kind_since(base, SpeechEventKind::UserSpeechFinal)
            .await;
    }

    fn pushed_bytes(&self) -> usize {
        self.script.lock().unwrap().pushed_bytes
    }
}

fn swapped_stt_config() -> node_webrtc_rust_speech::SttConfig {
    let mut config = agent_config().stt.unwrap();
    config.language = Some("de".into());
    config
}

/// After `stop()` and `start()` the replay snapshot of the previous session is gone: a replay
/// returns an error and feeds no audio of the old caller into the new STT stream.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replay_after_restart_does_not_replay_the_old_session() {
    let mut rig = attached_rig().await;
    rig.agent.start(None).await.unwrap();
    rig.turn_with_final("old words").await;
    rig.agent.stop().await.unwrap();
    rig.agent.start(None).await.unwrap();

    let pushed = rig.pushed_bytes();
    let replay = rig.agent.replay_last_utterance().await;
    assert!(
        replay.is_err(),
        "a replay after a restart has no snapshot: {replay:?}"
    );
    assert_eq!(
        rig.pushed_bytes(),
        pushed,
        "the replay fed audio of the old session to the STT provider"
    );
    rig.agent.stop().await.unwrap();
}

/// A replay in the same session (utterance, STT config swap, replay) still works.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replay_in_the_same_session_still_works() {
    let mut rig = attached_rig().await;
    rig.agent.start(None).await.unwrap();
    rig.turn_with_final("same words").await;
    rig.agent
        .update_stt_config(swapped_stt_config())
        .await
        .unwrap();

    let pushed = rig.pushed_bytes();
    rig.agent
        .replay_last_utterance()
        .await
        .expect("a replay in the same session");
    assert!(
        rig.pushed_bytes() > pushed,
        "the replay fed the utterance to the STT provider"
    );
    rig.agent.stop().await.unwrap();
}

/// A caller drops the `start()` future while the STT provider still starts. The agent is left
/// stopped, and the next `start()` succeeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropped_start_leaves_the_agent_stopped() {
    let mut rig = attached_rig().await;
    let (entered, go) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    rig.script.lock().unwrap().hold_start = Some((Arc::clone(&entered), Arc::clone(&go)));

    let agent = Arc::clone(&rig.agent);
    let start = tokio::spawn(async move { agent.start(None).await });
    entered.notified().await;
    start.abort();
    assert!(start.await.unwrap_err().is_cancelled());
    assert!(
        !rig.agent.is_running(),
        "a dropped start leaves the agent stopped"
    );
    // The provider of the dropped start may finish its start now; it belongs to no session.
    go.notify_one();

    rig.agent
        .start(None)
        .await
        .expect("a start after a dropped start");
    assert!(rig.agent.is_running());
    rig.turn_with_final("words after a dropped start").await;
    rig.agent.stop().await.unwrap();
}

/// Blocks every PCM write while `held`, like a NAPI writer whose outbound track nobody reads.
/// With `hold_after`, a write that was held stays in the writer after `held` is cleared, until
/// `hold_after` is cleared too.
#[derive(Default)]
struct WriterGate {
    state: Mutex<(bool, bool)>,
    released: std::sync::Condvar,
    /// Notified when a write blocks.
    blocked: Notify,
}

impl WriterGate {
    fn set(&self, held: bool) {
        self.state.lock().unwrap().0 = held;
        self.released.notify_all();
    }

    fn set_hold_after(&self, hold: bool) {
        self.state.lock().unwrap().1 = hold;
        self.released.notify_all();
    }

    fn writer(self: &Arc<Self>) -> PcmWriter {
        let gate = Arc::clone(self);
        Arc::new(move |_pcm, _ms| {
            tokio::task::block_in_place(|| {
                let mut state = gate.state.lock().unwrap();
                if !state.0 {
                    return;
                }
                gate.blocked.notify_one();
                while state.0 || state.1 {
                    state = gate.released.wait(state).unwrap();
                }
            });
            Ok(())
        })
    }
}

/// Like the test below, in a forced order: the aborted drain worker leaves the writer only
/// after `start()` has returned, so whatever it does next runs inside the new session.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn drain_worker_of_an_unhealthy_stop_does_not_act_in_the_new_session() {
    let gate = Arc::new(WriterGate::default());
    let mut rig = attached_rig_with_writer(gate.writer()).await;
    rig.agent.start(None).await.unwrap();
    rig.start_speaking_for(800).await;
    gate.set_hold_after(true);
    gate.set(true);
    gate.blocked.notified().await;

    let stopped = rig.agent.stop().await;
    assert!(
        matches!(stopped, Err(SpeechError::TtsShutdownUnhealthy)),
        "the drain worker did not end within its bound: {stopped:?}"
    );
    gate.set(false);
    rig.agent.start(None).await.unwrap();
    let speaking_before_release = rig.agent.agent_speaking_state().await;
    // The old worker leaves the writer now, inside the new session.
    gate.set_hold_after(false);
    assert!(
        !speaking_before_release,
        "the new session starts with the agent speaking (state of the ended session)"
    );
    rig.turn_with_final("words after an unhealthy stop").await;
    rig.agent.stop().await.unwrap();
}

/// The TTS drain worker is stuck in the PCM writer past the join bound, so `stop()` aborts it
/// while the agent speaks. After `start()` a turn still gets its final: the playback state of
/// the ended session does not hold the new one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unhealthy_stop_does_not_leave_the_agent_speaking() {
    let gate = Arc::new(WriterGate::default());
    let mut rig = attached_rig_with_writer(gate.writer()).await;
    rig.agent.start(None).await.unwrap();
    rig.start_speaking_for(800).await;
    gate.set(true);
    // The drain worker is inside the writer now.
    gate.blocked.notified().await;

    let stopped = rig.agent.stop().await;
    assert!(
        matches!(stopped, Err(SpeechError::TtsShutdownUnhealthy)),
        "the drain worker did not end within its bound: {stopped:?}"
    );
    // The aborted worker leaves the writer now; it is cancelled at its next await.
    gate.set(false);

    rig.agent.start(None).await.unwrap();
    rig.turn_with_final("words after an unhealthy stop").await;
    rig.agent.stop().await.unwrap();
}

/// A `start()` future dropped where no runtime runs (the runtime that polled it is gone) while
/// the STT provider starts. The agent is left stopped and a `start()` on a new runtime succeeds.
#[test]
fn start_dropped_without_a_runtime_leaves_the_agent_stopped() {
    let runtime = || {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
    };
    let first = runtime();
    let rig = first.block_on(attached_rig());
    let (entered, go) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    rig.script.lock().unwrap().hold_start = Some((Arc::clone(&entered), Arc::clone(&go)));
    let agent = Arc::clone(&rig.agent);
    let mut start = Box::pin(async move { agent.start(None).await });
    first.block_on(async {
        tokio::select! {
            result = &mut start => panic!("the held start returned: {result:?}"),
            _ = entered.notified() => {}
        }
    });
    drop(first);
    drop(start);
    assert!(
        !rig.agent.is_running(),
        "a dropped start leaves the agent stopped"
    );

    let second = runtime();
    second.block_on(async move {
        rig.agent
            .start(None)
            .await
            .expect("a start after a start dropped without a runtime");
        assert!(rig.agent.is_running());
        rig.agent.stop().await.unwrap();
        drop(rig);
    });
}
