//! `start()` while `stop()` still runs, and a `start()` that fails.
//!
//! A scripted STT fake (finals on finalize, one scripted partial, failing starts) and the mock TTS.
//! The tests hold `stop()` with a test hook and synchronise on hooks and notifies, never on sleeps.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use bytes::Bytes;
use node_webrtc_rust_speech::config::{
    LanguageIdConfig, SendTextToTtsOptions, SttVendor, TtsConfig, TtsVendor, VadConfig,
    VoiceAgentConfig,
};
use node_webrtc_rust_speech::error::SpeechError;
use node_webrtc_rust_speech::events::{SpeechEvent, SpeechEventKind};
use node_webrtc_rust_speech::pipeline::{
    LanguageIdProvider, LanguageIdResult, SttProvider, SttTranscript, TtsAudioChunk,
    TtsProgressiveSink, TtsProvider, VendorFactory,
};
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
    /// Handed out once by the next `poll_transcript` as a final nobody asked for.
    final_next: Option<String>,
    /// The next `poll_transcript` fails once with this message.
    error_next: Option<String>,
    /// Taken by the next synthesis: it streams its audio as one chunk, waits for this, then
    /// streams the same audio again as a second chunk.
    second_tts_chunk: Option<Arc<Notify>>,
    /// Language of the config of every STT provider created, in order.
    stt_languages: Vec<Option<String>>,
    /// Language-ID identify calls so far.
    lid_calls: usize,
    /// The next this many provider `start` calls fail.
    fail_starts: usize,
    /// Bytes pushed to every provider so far.
    pushed_bytes: usize,
    /// Taken by the next provider `start`: it notifies the first, then waits for the second.
    hold_start: Option<(Arc<Notify>, Arc<Notify>)>,
    /// Like `hold_start`, for the next provider `stop`.
    hold_stop: Option<(Arc<Notify>, Arc<Notify>)>,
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
        let hold = self.script.lock().unwrap().hold_stop.take();
        if let Some((entered, go)) = hold {
            entered.notify_one();
            go.notified().await;
        }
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
            if let Some(message) = script.error_next.take() {
                return Err(SpeechError::Stt(message));
            }
            if let Some(text) = script.final_next.take() {
                return Ok(Some(SttTranscript::Final(text)));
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

/// The mock TTS, with an optional second chunk (`Script::second_tts_chunk`).
struct ScriptedTts {
    script: Arc<Mutex<Script>>,
    mock: Box<dyn TtsProvider>,
}

#[async_trait]
impl TtsProvider for ScriptedTts {
    fn vendor_name(&self) -> &'static str {
        self.mock.vendor_name()
    }
    async fn synthesize(&self, text: &str) -> SpeechResult<Vec<TtsAudioChunk>> {
        self.mock.synthesize(text).await
    }
    async fn synthesize_progressive(
        &self,
        text: &str,
        sink: Option<TtsProgressiveSink>,
    ) -> SpeechResult<Vec<TtsAudioChunk>> {
        let second = self.script.lock().unwrap().second_tts_chunk.take();
        let (Some(second), Some(sink)) = (second, sink.clone()) else {
            return self.mock.synthesize_progressive(text, sink).await;
        };
        let mut chunks = self.mock.synthesize(text).await?;
        let chunk = chunks[0].clone();
        sink.send(chunk.clone());
        second.notified().await;
        sink.send(chunk.clone());
        chunks.push(chunk);
        Ok(chunks)
    }
}

/// Says `en` and counts its calls in `Script::lid_calls`.
struct ScriptedLanguageId {
    script: Arc<Mutex<Script>>,
}

#[async_trait]
impl LanguageIdProvider for ScriptedLanguageId {
    async fn identify(
        &self,
        _pcm: Bytes,
        _sample_rate: u32,
    ) -> SpeechResult<Option<LanguageIdResult>> {
        self.script.lock().unwrap().lid_calls += 1;
        Ok(Some(LanguageIdResult::new("en")))
    }
}

struct ScriptedFactory {
    script: Arc<Mutex<Script>>,
}

impl VendorFactory for ScriptedFactory {
    fn create_stt(
        &self,
        config: &node_webrtc_rust_speech::SttConfig,
    ) -> SpeechResult<Box<dyn SttProvider>> {
        self.script
            .lock()
            .unwrap()
            .stt_languages
            .push(config.language.clone());
        Ok(Box::new(ScriptedStt {
            script: Arc::clone(&self.script),
            queue: VecDeque::new(),
        }))
    }
    fn create_tts(&self, config: &TtsConfig) -> SpeechResult<Box<dyn TtsProvider>> {
        Ok(Box::new(ScriptedTts {
            script: Arc::clone(&self.script),
            mock: MockFactory.create_tts(config)?,
        }))
    }
    fn create_language_id(
        &self,
        _config: &LanguageIdConfig,
    ) -> SpeechResult<Option<Box<dyn LanguageIdProvider>>> {
        Ok(Some(Box::new(ScriptedLanguageId {
            script: Arc::clone(&self.script),
        })))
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
    attached_rig_with_config(agent_config()).await
}

/// Like `attached_rig`, with the given config.
async fn attached_rig_with_config(config: VoiceAgentConfig) -> Rig {
    let writer: PcmWriter = Arc::new(|_pcm, _ms| {
        tokio::task::block_in_place(|| std::thread::sleep(Duration::from_millis(4)));
        Ok(())
    });
    build_rig(config, writer).await
}

/// Like `attached_rig`, with the given PCM writer.
async fn attached_rig_with_writer(writer: PcmWriter) -> Rig {
    build_rig(agent_config(), writer).await
}

async fn build_rig(config: VoiceAgentConfig, writer: PcmWriter) -> Rig {
    let script = Arc::new(Mutex::new(Script::default()));
    let mut registry = VendorRegistry::new();
    let factory = Arc::new(ScriptedFactory {
        script: Arc::clone(&script),
    });
    registry.register_stt(SttVendor::LocalSherpa, factory.clone());
    registry.register_tts(TtsVendor::Mock, factory);
    let agent = VoiceAgent::new(config, Arc::new(registry)).unwrap();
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
        // Longer than the longest reply a test waits for (6 s).
        let deadline = Instant::now() + Duration::from_secs(20);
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

    fn stt_languages(&self) -> Vec<String> {
        let script = self.script.lock().unwrap();
        script.stt_languages.iter().flatten().cloned().collect()
    }

    fn lid_calls(&self) -> usize {
        self.script.lock().unwrap().lid_calls
    }

    fn pushed_bytes(&self) -> usize {
        self.script.lock().unwrap().pushed_bytes
    }
}

fn swapped_stt_config() -> node_webrtc_rust_speech::SttConfig {
    stt_config_with_language("de")
}

fn stt_config_with_language(language: &str) -> node_webrtc_rust_speech::SttConfig {
    let mut config = agent_config().stt.unwrap();
    config.language = Some(language.into());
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
    /// A write that was held returns an error when it is released.
    fail_held: AtomicBool,
    /// The task of every write, in the order they entered the writer.
    writes: Mutex<Vec<tokio::task::Id>>,
    /// The task whose write was held last.
    held_task: Mutex<Option<tokio::task::Id>>,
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
            let task = tokio::task::id();
            gate.writes.lock().unwrap().push(task);
            tokio::task::block_in_place(|| {
                let mut state = gate.state.lock().unwrap();
                if !state.0 {
                    return Ok(());
                }
                *gate.held_task.lock().unwrap() = Some(task);
                gate.blocked.notify_one();
                while state.0 || state.1 {
                    state = gate.released.wait(state).unwrap();
                }
                if gate.fail_held.load(Ordering::SeqCst) {
                    return Err(SpeechError::Internal("held write failed".into()));
                }
                Ok(())
            })
        })
    }

    /// Writes entered by the task whose write was held, the held one included.
    fn writes_of_held_task(&self) -> usize {
        let held = self.held_task.lock().unwrap().expect("a write was held");
        let writes = self.writes.lock().unwrap();
        writes.iter().filter(|task| **task == held).count()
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

/// Holds the poll of the STT result pump that took the next result, until `release`.
#[derive(Default)]
struct PumpGate {
    /// (a result was taken, the gate is open)
    state: Mutex<(bool, bool)>,
    released: std::sync::Condvar,
    taken: Notify,
}

impl PumpGate {
    fn install(self: &Arc<Self>, agent: &VoiceAgent) {
        let gate = Arc::clone(self);
        agent.set_stt_result_taken_hook(Some(Arc::new(move || {
            let mut state = gate.state.lock().unwrap();
            if state.0 {
                return;
            }
            state.0 = true;
            gate.taken.notify_one();
            drop(state);
            tokio::task::block_in_place(|| {
                let mut state = gate.state.lock().unwrap();
                while !state.1 {
                    state = gate.released.wait(state).unwrap();
                }
            });
        })));
    }

    async fn wait_taken(&self) {
        tokio::time::timeout(Duration::from_secs(10), self.taken.notified())
            .await
            .expect("the pump took the scripted result");
    }

    fn release(&self) {
        self.state.lock().unwrap().1 = true;
        self.released.notify_all();
    }
}

impl Rig {
    /// The pump holds a result of session 1. Ends that session, starts the next one and lets the
    /// held poll run to its end inside it. Returns the log index of the new session's start.
    async fn release_stale_pump_in_the_new_session(&mut self, gate: &PumpGate) -> usize {
        let base = self.start_next_to_a_stale_pump(gate).await;
        self.end_stale_pump(gate).await;
        base
    }

    /// Ends session 1 and starts the next one while the pump still holds its result. Returns the
    /// log index of the new session's start.
    async fn start_next_to_a_stale_pump(&mut self, gate: &PumpGate) -> usize {
        gate.wait_taken().await;
        self.agent.stop().await.unwrap();
        self.script.lock().unwrap().final_on_finalize = None;
        self.agent.start(None).await.unwrap();
        self.agent.set_stt_result_taken_hook(None);
        self.drain();
        self.log.len()
    }

    /// Lets the held pump poll go on and waits until it has ended.
    async fn end_stale_pump(&mut self, gate: &PumpGate) {
        // A pump poll holds a strong reference to the agent while it handles a result. The only
        // other one is the rig's, so a count of 1 means that the old poll has ended.
        assert!(
            Arc::strong_count(&self.agent) > 1,
            "the old pump poll is still held"
        );
        gate.release();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Arc::strong_count(&self.agent) > 1 {
            assert!(Instant::now() < deadline, "the old pump poll never ended");
            sleep(Duration::from_millis(1)).await;
        }
        self.drain();
    }

    /// Nothing of the ended session was emitted since `base`, and a turn gets its own final only.
    async fn assert_clean_new_session(&mut self, base: usize) {
        assert_eq!(
            self.kinds_since(base),
            vec![],
            "events of the ended session in the new one"
        );
        self.turn_with_final("new words").await;
        assert!(self.agent.wait_stt_idle(Duration::from_secs(10)).await);
        self.drain();
        let finals: Vec<_> = self.log[base..]
            .iter()
            .filter(|e| e.kind == SpeechEventKind::UserSpeechFinal)
            .map(|e| e.text.clone())
            .collect();
        assert_eq!(finals, vec![Some("new words".to_string())]);
        assert_eq!(self.count_since(base, SpeechEventKind::Error), 0);
    }
}

/// The pump is held on the final of a closed utterance past the bound of `stop()`, and goes on
/// inside the next session: that final is not emitted there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stale_pump_keyed_final_is_not_emitted_in_the_new_session() {
    let mut rig = attached_rig().await;
    rig.agent.start(None).await.unwrap();
    let gate = Arc::new(PumpGate::default());
    let _release = release_pump_on_drop(&gate);
    gate.install(&rig.agent);
    rig.script.lock().unwrap().final_on_finalize = Some("old words".into());
    rig.feed(&loud_stereo_frame(), 20).await;
    rig.feed(&silent_stereo_frame(), 30).await;

    let base = rig.release_stale_pump_in_the_new_session(&gate).await;
    rig.assert_clean_new_session(base).await;
    rig.agent.stop().await.unwrap();
}

/// Like the test above with a final the vendor sent while the user still spoke, so it names no
/// utterance.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stale_pump_keyless_final_is_not_emitted_in_the_new_session() {
    let mut rig = attached_rig().await;
    rig.agent.start(None).await.unwrap();
    let gate = Arc::new(PumpGate::default());
    let _release = release_pump_on_drop(&gate);
    gate.install(&rig.agent);
    rig.feed(&loud_stereo_frame(), 20).await;
    rig.script.lock().unwrap().final_next = Some("old words".into());
    rig.feed(&loud_stereo_frame(), 5).await;

    let base = rig.release_stale_pump_in_the_new_session(&gate).await;
    rig.assert_clean_new_session(base).await;
    rig.agent.stop().await.unwrap();
}

/// Like the tests above with a vendor error.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stale_pump_vendor_error_is_not_emitted_in_the_new_session() {
    let mut rig = attached_rig().await;
    rig.agent.start(None).await.unwrap();
    let gate = Arc::new(PumpGate::default());
    let _release = release_pump_on_drop(&gate);
    gate.install(&rig.agent);
    rig.feed(&loud_stereo_frame(), 20).await;
    rig.script.lock().unwrap().error_next = Some("old vendor error".into());
    rig.feed(&loud_stereo_frame(), 5).await;

    let base = rig.release_stale_pump_in_the_new_session(&gate).await;
    rig.assert_clean_new_session(base).await;
    rig.agent.stop().await.unwrap();
}

impl Rig {
    /// Session 1 speaks and its drain worker is held in the writer past the bound of `stop()`.
    /// Starts the next session and a 3 s reply `new` in it. Returns the log index of the new
    /// session's start, with the old worker still held and the new reply playing. `second_chunk`:
    /// see `Script::second_tts_chunk`, for the new reply.
    async fn speak_next_to_a_stale_drain_worker(
        &mut self,
        gate: &WriterGate,
        second_chunk: Option<Arc<Notify>>,
    ) -> usize {
        self.agent.start(None).await.unwrap();
        self.start_speaking_for(800).await;
        gate.set_hold_after(true);
        gate.set(true);
        gate.blocked.notified().await;
        let stopped = self.agent.stop().await;
        assert!(
            matches!(stopped, Err(SpeechError::TtsShutdownUnhealthy)),
            "the drain worker did not end within its bound: {stopped:?}"
        );
        gate.set(false);
        self.agent.start(None).await.unwrap();
        self.drain();
        let base = self.log.len();
        // Its own text: a phrase another test has cached would not reach the scripted TTS.
        let letter = if second_chunk.is_some() { "m" } else { "n" };
        self.script.lock().unwrap().second_tts_chunk = second_chunk;
        self.agent
            .send_text_to_tts_with_options(
                // The mock speaks 50 ms per character.
                &letter.repeat(60),
                SendTextToTtsOptions {
                    non_blocking: true,
                    reply_id: Some("new".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        self.wait_kind_since(base, SpeechEventKind::AgentSpeakingStart)
            .await;
        // The new session's synthesis and drain workers, and the old drain worker.
        assert_eq!(self.agent.tts_worker_tasks_alive(), 3);
        base
    }

    /// Lets the held write return and waits until the old drain worker's task has ended.
    async fn end_stale_drain_worker(&mut self, gate: &WriterGate) {
        gate.set_hold_after(false);
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.agent.tts_worker_tasks_alive() > 2 {
            assert!(Instant::now() < deadline, "the old worker never ended");
            sleep(Duration::from_millis(1)).await;
        }
        self.drain();
    }

    /// The reply `new` plays to its end, and only then the agent stops speaking.
    async fn assert_new_reply_plays_to_its_end(&mut self, base: usize) {
        self.wait_kind_since(base, SpeechEventKind::AgentReplyEnd)
            .await;
        self.wait_kind_since(base, SpeechEventKind::AgentSpeakingEnd)
            .await;
        let ends: Vec<_> = self.log[base..]
            .iter()
            .filter(|e| {
                matches!(
                    e.kind,
                    SpeechEventKind::AgentReplyEnd | SpeechEventKind::AgentSpeakingEnd
                )
            })
            .map(|e| (e.kind, e.reply_id.clone(), e.interrupted))
            .collect();
        assert_eq!(
            ends,
            vec![
                (
                    SpeechEventKind::AgentReplyEnd,
                    Some("new".to_string()),
                    Some(false)
                ),
                (SpeechEventKind::AgentSpeakingEnd, None, None),
            ]
        );
    }
}

/// Releases a held writer or pump when a test fails: the runtime waits for blocked threads when
/// it is dropped, so a failed test would hang instead of reporting.
struct ReleaseOnDrop<F: FnMut()>(F);

impl<F: FnMut()> Drop for ReleaseOnDrop<F> {
    fn drop(&mut self) {
        (self.0)();
    }
}

fn release_writer_on_drop(gate: &Arc<WriterGate>) -> impl Drop {
    let gate = Arc::clone(gate);
    ReleaseOnDrop(move || {
        gate.set(false);
        gate.set_hold_after(false);
    })
}

fn release_pump_on_drop(gate: &Arc<PumpGate>) -> impl Drop {
    let gate = Arc::clone(gate);
    ReleaseOnDrop(move || gate.release())
}

/// The old drain worker leaves the writer while the new session speaks: it does not end the new
/// playback.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stale_drain_worker_does_not_end_the_new_playback() {
    let gate = Arc::new(WriterGate::default());
    let _release = release_writer_on_drop(&gate);
    let mut rig = attached_rig_with_writer(gate.writer()).await;
    let base = rig.speak_next_to_a_stale_drain_worker(&gate, None).await;
    rig.end_stale_drain_worker(&gate).await;
    assert_eq!(
        rig.count_since(base, SpeechEventKind::AgentSpeakingEnd),
        0,
        "the old worker ended the new playback: {:?}",
        rig.kinds_since(base)
    );
    assert!(
        rig.agent.agent_speaking_state().await,
        "the new reply still plays"
    );
    rig.assert_new_reply_plays_to_its_end(base).await;
    rig.agent.stop().await.unwrap();
}

/// The held write of the old drain worker fails when it is released: the new session's reply is
/// not flushed and no error is emitted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stale_drain_worker_write_error_does_not_flush_the_new_playback() {
    let gate = Arc::new(WriterGate::default());
    gate.fail_held.store(true, Ordering::SeqCst);
    let _release = release_writer_on_drop(&gate);
    let mut rig = attached_rig_with_writer(gate.writer()).await;
    let base = rig.speak_next_to_a_stale_drain_worker(&gate, None).await;
    rig.end_stale_drain_worker(&gate).await;
    assert_eq!(
        rig.count_since(base, SpeechEventKind::Error),
        0,
        "the old worker's write error reached the new session: {:?}",
        rig.kinds_since(base)
    );
    rig.assert_new_reply_plays_to_its_end(base).await;
    rig.agent.stop().await.unwrap();
}

/// The old drain worker leaves the writer while the new session has a chunk queued and a wake-up
/// pending: it writes no frame of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stale_drain_worker_writes_no_frame_in_the_new_session() {
    let gate = Arc::new(WriterGate::default());
    let _release = release_writer_on_drop(&gate);
    let mut rig = attached_rig_with_writer(gate.writer()).await;
    let second = Arc::new(Notify::new());
    let base = rig
        .speak_next_to_a_stale_drain_worker(&gate, Some(Arc::clone(&second)))
        .await;
    // The new drain worker plays the first 3 s chunk. Queue the second one: its wake-up stays
    // pending, because that worker is busy.
    second.notify_one();
    let deadline = Instant::now() + Duration::from_secs(2);
    while rig.agent.tts_buffer().is_producing().await {
        assert!(Instant::now() < deadline, "the synthesis never ended");
        sleep(Duration::from_millis(1)).await;
    }
    assert!(
        rig.agent.tts_buffer().pending_count().await > 0,
        "audio of the new reply is queued"
    );
    let writes = gate.writes_of_held_task();
    rig.end_stale_drain_worker(&gate).await;
    assert_eq!(
        gate.writes_of_held_task() - writes,
        0,
        "frames the old worker wrote in the new session"
    );
    rig.assert_new_reply_plays_to_its_end(base).await;
    rig.agent.stop().await.unwrap();
}

/// `stop()` waits a bounded time for the result the pump is applying: a final the pump holds when
/// `stop()` is called, and applies within that bound, is still emitted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stop_keeps_a_final_the_pump_applies_within_its_bound() {
    let mut rig = attached_rig().await;
    rig.agent.start(None).await.unwrap();
    let gate = Arc::new(PumpGate::default());
    let _release = release_pump_on_drop(&gate);
    gate.install(&rig.agent);
    rig.script.lock().unwrap().final_on_finalize = Some("last words".into());
    rig.feed(&loud_stereo_frame(), 20).await;
    rig.feed(&silent_stereo_frame(), 30).await;
    gate.wait_taken().await;

    let agent = Arc::clone(&rig.agent);
    let mut stop = tokio::spawn(async move { agent.stop().await });
    // Well below the 500 ms `stop()` waits for the pump, so a loaded host does not release late.
    let returned = tokio::time::timeout(Duration::from_millis(100), &mut stop).await;
    assert!(returned.is_err(), "stop() waits for the pump: {returned:?}");
    gate.release();
    stop.await.unwrap().unwrap();

    rig.drain();
    let results: Vec<_> = rig
        .log
        .iter()
        .filter(|e| {
            matches!(
                e.kind,
                SpeechEventKind::UserSpeechFinal | SpeechEventKind::UserSttNotFound
            )
        })
        .map(|e| (e.kind, e.text.clone()))
        .collect();
    assert_eq!(
        results,
        vec![(
            SpeechEventKind::UserSpeechFinal,
            Some("last words".to_string())
        )]
    );
}

/// Like the stale pump tests above with an applied STT config swap: the new session reports none.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stale_pump_config_swap_is_not_reported_in_the_new_session() {
    let mut rig = attached_rig().await;
    rig.agent.start(None).await.unwrap();
    let gate = Arc::new(PumpGate::default());
    let _release = release_pump_on_drop(&gate);
    gate.install(&rig.agent);
    let agent = Arc::clone(&rig.agent);
    let update = tokio::spawn(async move { agent.update_stt_config(swapped_stt_config()).await });

    let base = rig.release_stale_pump_in_the_new_session(&gate).await;
    update.await.unwrap().unwrap();
    rig.assert_clean_new_session(base).await;
    rig.agent.stop().await.unwrap();
}

/// A stale final that names no utterance does not count as the end of what the user says in the
/// new session: language ID runs once, after the user stops.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stale_pump_keyless_final_does_not_start_language_id_in_the_new_session() {
    let mut config = agent_config();
    config.language_id = Some(LanguageIdConfig {
        enabled: Some(true),
        model_path: Some("/fake/lid-model".into()),
        allowlist: None,
        allowlist_max_gap: None,
        allowlist_min_margin: None,
        report_out_of_set: None,
        min_speech_ms: Some(200),
        continuous: None,
        lid_max_clip_ms: None,
        lid_gate_max_wait_ms: None,
        timing: None,
        tts_exclusion: Some(true),
        endpoint: None,
        api_key: None,
        timeout_ms: None,
    });
    let mut rig = attached_rig_with_config(config).await;
    rig.agent.start(None).await.unwrap();
    let gate = Arc::new(PumpGate::default());
    let _release = release_pump_on_drop(&gate);
    gate.install(&rig.agent);
    rig.feed(&loud_stereo_frame(), 20).await;
    rig.script.lock().unwrap().final_next = Some("old words".into());
    rig.feed(&loud_stereo_frame(), 5).await;

    let base = rig.start_next_to_a_stale_pump(&gate).await;
    rig.script.lock().unwrap().final_on_finalize = Some("new words".into());
    rig.feed(&loud_stereo_frame(), 20).await;
    assert_eq!(rig.lid_calls(), 0);
    rig.end_stale_pump(&gate).await;
    // The user goes on speaking.
    rig.feed(&loud_stereo_frame(), 5).await;
    assert_eq!(
        rig.lid_calls(),
        0,
        "the old final started language ID while the user speaks"
    );
    rig.feed(&silent_stereo_frame(), 30).await;
    rig.wait_kind_since(base, SpeechEventKind::UserSpeechFinal)
        .await;
    assert!(rig.agent.wait_stt_idle(Duration::from_secs(10)).await);
    assert_eq!(rig.lid_calls(), 1);
    rig.agent.stop().await.unwrap();
}

/// The actor has swapped the STT provider, and the pump is held on that result past the bound of
/// `stop()`: the next session uses the new config, and reports no config update.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stt_config_applied_before_a_stuck_stop_survives_the_restart() {
    let mut rig = attached_rig().await;
    rig.agent.start(None).await.unwrap();
    let gate = Arc::new(PumpGate::default());
    let _release = release_pump_on_drop(&gate);
    gate.install(&rig.agent);
    let agent = Arc::clone(&rig.agent);
    let update = tokio::spawn(async move { agent.update_stt_config(swapped_stt_config()).await });

    let base = rig.release_stale_pump_in_the_new_session(&gate).await;
    update.await.unwrap().unwrap();
    assert_eq!(
        rig.stt_languages(),
        ["en", "de", "de"],
        "created with the agent, by the swap, by the restart"
    );
    rig.assert_clean_new_session(base).await;
    rig.agent.stop().await.unwrap();
}

/// The actor has swapped the STT provider, and the pump waits for the step of a frame when a
/// `stop()` that is not stuck aborts it: the next session uses the new config.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stt_config_applied_during_a_healthy_stop_survives_the_restart() {
    let mut rig = attached_rig().await;
    rig.agent.start(None).await.unwrap();
    let taken = Arc::new(Notify::new());
    let hook_taken = Arc::clone(&taken);
    rig.agent
        .set_stt_result_taken_hook(Some(Arc::new(move || hook_taken.notify_one())));

    // The swap waits in the start of the new provider.
    let (entered, go) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    rig.script.lock().unwrap().hold_start = Some((Arc::clone(&entered), Arc::clone(&go)));
    let agent = Arc::clone(&rig.agent);
    let update = tokio::spawn(async move { agent.update_stt_config(swapped_stt_config()).await });
    entered.notified().await;

    // A frame parks in its step, so the pump cannot apply a result.
    let (parked, unpark) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (hook_parked, hook_unpark) = (Arc::clone(&parked), Arc::clone(&unpark));
    rig.agent.set_inbound_running_hook(Some(Arc::new(move || {
        let (parked, unpark) = (Arc::clone(&hook_parked), Arc::clone(&hook_unpark));
        Box::pin(async move {
            parked.notify_one();
            unpark.notified().await;
        })
    })));
    let agent = Arc::clone(&rig.agent);
    let frame = tokio::spawn(async move {
        agent
            .process_inbound_pcm(Bytes::from(silent_stereo_frame()), 20)
            .await
    });
    parked.notified().await;
    rig.agent.set_inbound_running_hook(None);

    // The swap succeeds, and the pump takes its result.
    go.notify_one();
    tokio::time::timeout(Duration::from_secs(10), taken.notified())
        .await
        .expect("the pump took the swap result");
    rig.agent.set_stt_result_taken_hook(None);

    // `stop()` ends the actor and the pump, then waits for the frame. The frame goes on only once
    // the actor is gone and the update has seen that.
    let agent = Arc::clone(&rig.agent);
    let stop = tokio::spawn(async move { agent.stop().await });
    let _ = update.await.unwrap();
    unpark.notify_one();
    frame.await.unwrap().unwrap();
    stop.await.unwrap().unwrap();
    rig.drain();
    assert_eq!(
        rig.count_since(0, SpeechEventKind::SttConfigUpdated),
        0,
        "the pump was aborted before it applied the swap"
    );

    rig.agent.start(None).await.unwrap();
    assert_eq!(
        rig.stt_languages(),
        ["en", "de", "de"],
        "created with the agent, by the swap, by the restart"
    );
    let base = rig.log.len();
    rig.assert_clean_new_session(base).await;
    rig.agent.stop().await.unwrap();
}

/// The session applied the config `de`. While `stop()` waits for the provider to stop, the host
/// updates to `fr`: the next sessions use `fr`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stt_config_updated_during_stop_is_not_replaced_by_an_older_swap() {
    let rig = attached_rig().await;
    rig.agent.start(None).await.unwrap();
    rig.agent
        .update_stt_config(swapped_stt_config())
        .await
        .unwrap();

    let (entered, go) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    rig.script.lock().unwrap().hold_stop = Some((Arc::clone(&entered), Arc::clone(&go)));
    let agent = Arc::clone(&rig.agent);
    let stop = tokio::spawn(async move { agent.stop().await });
    entered.notified().await;
    rig.agent
        .update_stt_config(stt_config_with_language("fr"))
        .await
        .unwrap();
    go.notify_one();
    stop.await.unwrap().unwrap();

    rig.agent.start(None).await.unwrap();
    rig.agent.stop().await.unwrap();
    rig.agent.start(None).await.unwrap();
    assert_eq!(
        rig.stt_languages(),
        ["en", "de", "fr", "fr"],
        "created with the agent, by the swap, by the update during the stop, by the 2nd restart"
    );
    rig.agent.stop().await.unwrap();
}

/// Like the test above, and the pump applies the older swap only after the update to `fr`, within
/// the time `stop()` waits for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stt_config_updated_during_stop_is_not_replaced_by_a_swap_the_pump_holds() {
    let rig = attached_rig().await;
    rig.agent.start(None).await.unwrap();
    let gate = Arc::new(PumpGate::default());
    let _release = release_pump_on_drop(&gate);
    gate.install(&rig.agent);
    let agent = Arc::clone(&rig.agent);
    let update = tokio::spawn(async move { agent.update_stt_config(swapped_stt_config()).await });
    gate.wait_taken().await;

    let (entered, go) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    rig.script.lock().unwrap().hold_stop = Some((Arc::clone(&entered), Arc::clone(&go)));
    let agent = Arc::clone(&rig.agent);
    let stop = tokio::spawn(async move { agent.stop().await });
    entered.notified().await;
    rig.agent
        .update_stt_config(stt_config_with_language("fr"))
        .await
        .unwrap();
    gate.release();
    go.notify_one();
    stop.await.unwrap().unwrap();
    update.await.unwrap().unwrap();

    rig.agent.start(None).await.unwrap();
    rig.agent.stop().await.unwrap();
    rig.agent.start(None).await.unwrap();
    assert_eq!(rig.stt_languages(), ["en", "de", "fr", "fr"]);
    rig.agent.stop().await.unwrap();
}
