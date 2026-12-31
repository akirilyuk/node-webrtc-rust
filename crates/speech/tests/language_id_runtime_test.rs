//! `VoiceAgent::set_language_id_enabled`: language ID switched on and off during a call.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use node_webrtc_rust_speech::config::{
    LanguageIdConfig, LanguageIdTiming, SendTextToTtsOptions, SttConfig, SttVendor, TtsConfig,
    TtsVendor, VadConfig, VoiceAgentConfig, VoiceSessionContext,
};
use node_webrtc_rust_speech::events::{SpeechEvent, SpeechEventKind};
use node_webrtc_rust_speech::pipeline::{
    LanguageIdProvider, LanguageIdResult, SttProvider, SttTranscript, TtsAudioChunk, TtsProvider,
    VendorFactory,
};
use node_webrtc_rust_speech::{SpeechError, VendorRegistry, VoiceAgent};
use node_webrtc_rust_vendor_mock::MockFactory;
use tokio::sync::Semaphore;

type Rx = tokio::sync::broadcast::Receiver<SpeechEvent>;

/// Fake identifier: counts calls, can park the first call or never return.
struct FakeLanguageId {
    calls: Arc<AtomicUsize>,
    /// Never returns (a model that never finishes loading).
    block: bool,
    /// The first call waits for a permit.
    park_first: Option<Arc<Semaphore>>,
    results: Vec<LanguageIdResult>,
    /// Session contexts bound to this provider.
    bound: Arc<Mutex<Vec<VoiceSessionContext>>>,
}

#[async_trait::async_trait]
impl LanguageIdProvider for FakeLanguageId {
    fn bind_session_context(&self, ctx: &VoiceSessionContext) {
        self.bound.lock().unwrap().push(ctx.clone());
    }

    async fn identify(
        &self,
        _pcm: Bytes,
        _sample_rate: u32,
    ) -> node_webrtc_rust_speech::SpeechResult<Option<LanguageIdResult>> {
        let index = self.calls.fetch_add(1, Ordering::SeqCst);
        if self.block {
            std::future::pending::<()>().await;
        }
        if index == 0 {
            if let Some(sem) = &self.park_first {
                sem.acquire().await.unwrap().forget();
            }
        }
        Ok(Some(
            self.results
                .get(index)
                .or_else(|| self.results.last())
                .cloned()
                .unwrap_or_else(|| LanguageIdResult::new("en".to_string())),
        ))
    }
}

/// Emits `Final` after `finalize_utterance` (once per finalize).
struct FinalAfterFinalizeStt {
    finalized: Arc<Mutex<bool>>,
}

#[async_trait::async_trait]
impl SttProvider for FinalAfterFinalizeStt {
    fn vendor_name(&self) -> &'static str {
        "final-after-finalize"
    }

    async fn start(&mut self) -> node_webrtc_rust_speech::SpeechResult<()> {
        Ok(())
    }

    async fn push_audio(&mut self, _pcm: Bytes) -> node_webrtc_rust_speech::SpeechResult<()> {
        Ok(())
    }

    async fn poll_transcript(
        &mut self,
    ) -> node_webrtc_rust_speech::SpeechResult<Option<SttTranscript>> {
        let mut finalized = self.finalized.lock().unwrap();
        if !*finalized {
            return Ok(None);
        }
        *finalized = false;
        Ok(Some(SttTranscript::Final("hello".into())))
    }

    async fn finalize_utterance(&mut self) -> node_webrtc_rust_speech::SpeechResult<()> {
        *self.finalized.lock().unwrap() = true;
        Ok(())
    }

    async fn stop(&mut self) -> node_webrtc_rust_speech::SpeechResult<()> {
        Ok(())
    }
}

/// 5 s of audio per synthesis: playback is still running when the user's speech ends.
struct LongAudioTts;

#[async_trait::async_trait]
impl TtsProvider for LongAudioTts {
    fn vendor_name(&self) -> &'static str {
        "long-audio-mock"
    }

    async fn synthesize(
        &self,
        _text: &str,
    ) -> node_webrtc_rust_speech::SpeechResult<Vec<TtsAudioChunk>> {
        tokio::time::sleep(Duration::from_millis(80)).await;
        Ok(vec![TtsAudioChunk {
            pcm: Bytes::from(vec![0_u8; 48_000 * 5 * 4]),
            duration_ms: 5000,
        }])
    }
}

struct LidFactory {
    long_tts: bool,
    calls: Arc<AtomicUsize>,
    created: Arc<AtomicUsize>,
    block: bool,
    park_first: Option<Arc<Semaphore>>,
    results: Vec<LanguageIdResult>,
    bound: Arc<Mutex<Vec<VoiceSessionContext>>>,
}

impl VendorFactory for LidFactory {
    fn create_stt(
        &self,
        config: &SttConfig,
    ) -> node_webrtc_rust_speech::SpeechResult<Box<dyn SttProvider>> {
        if config.provider == SttVendor::Mock {
            Ok(Box::new(FinalAfterFinalizeStt {
                finalized: Arc::new(Mutex::new(false)),
            }))
        } else {
            MockFactory.create_stt(config)
        }
    }

    fn create_tts(
        &self,
        config: &TtsConfig,
    ) -> node_webrtc_rust_speech::SpeechResult<Box<dyn TtsProvider>> {
        if self.long_tts {
            return Ok(Box::new(LongAudioTts));
        }
        MockFactory.create_tts(config)
    }

    fn create_language_id(
        &self,
        _config: &LanguageIdConfig,
    ) -> node_webrtc_rust_speech::SpeechResult<Option<Box<dyn LanguageIdProvider>>> {
        self.created.fetch_add(1, Ordering::SeqCst);
        Ok(Some(Box::new(FakeLanguageId {
            calls: Arc::clone(&self.calls),
            block: self.block,
            park_first: self.park_first.clone(),
            results: self.results.clone(),
            bound: Arc::clone(&self.bound),
        })))
    }
}

/// Agent knobs. Defaults: STT gate on, no blocking, one `en` result.
struct Setup {
    language_id: Option<LanguageIdConfig>,
    gate_stt: bool,
    block: bool,
    long_tts: bool,
    park_first: Option<Arc<Semaphore>>,
    results: Vec<LanguageIdResult>,
    start_ctx: Option<VoiceSessionContext>,
}

impl Setup {
    fn new(language_id: Option<LanguageIdConfig>) -> Self {
        Self {
            language_id,
            gate_stt: true,
            block: false,
            long_tts: false,
            park_first: None,
            results: Vec::new(),
            start_ctx: None,
        }
    }
}

struct Harness {
    agent: Arc<VoiceAgent>,
    /// Identify calls.
    calls: Arc<AtomicUsize>,
    /// Providers created.
    created: Arc<AtomicUsize>,
    /// Session contexts bound to language ID providers.
    bound: Arc<Mutex<Vec<VoiceSessionContext>>>,
    rx: Rx,
}

fn loud_stereo_frame() -> Vec<u8> {
    let mut pcm = Vec::with_capacity(3840);
    for _ in 0..960 {
        pcm.extend_from_slice(&(i16::MAX / 3).to_le_bytes());
        pcm.extend_from_slice(&(i16::MAX / 3).to_le_bytes());
    }
    pcm
}

fn lid_config(enabled: Option<bool>, model_path: Option<&str>) -> LanguageIdConfig {
    LanguageIdConfig {
        enabled,
        model_path: model_path.map(str::to_string),
        allowlist: None,
        allowlist_max_gap: None,
        allowlist_min_margin: None,
        report_out_of_set: None,
        min_speech_ms: Some(200),
        continuous: None,
        lid_max_clip_ms: None,
        lid_gate_max_wait_ms: None,
        timing: None,
        tts_exclusion: None,
        endpoint: None,
        api_key: None,
        timeout_ms: None,
    }
}

async fn build(setup: Setup) -> Harness {
    let calls = Arc::new(AtomicUsize::new(0));
    let created = Arc::new(AtomicUsize::new(0));
    let bound = Arc::new(Mutex::new(Vec::new()));
    let factory = Arc::new(LidFactory {
        long_tts: setup.long_tts,
        calls: Arc::clone(&calls),
        created: Arc::clone(&created),
        block: setup.block,
        park_first: setup.park_first,
        results: setup.results,
        bound: Arc::clone(&bound),
    });
    let mut registry = VendorRegistry::new();
    registry.register_stt(
        SttVendor::Mock,
        Arc::clone(&factory) as Arc<dyn VendorFactory>,
    );
    registry.register_stt(
        SttVendor::LocalSherpa,
        Arc::clone(&factory) as Arc<dyn VendorFactory>,
    );
    registry.register_tts(
        TtsVendor::Mock,
        Arc::clone(&factory) as Arc<dyn VendorFactory>,
    );

    let mut vad = VadConfig {
        threshold: 0.05,
        min_speech_duration_ms: 40,
        min_silence_duration_ms: 20,
        speech_pad_ms: 20,
        gate_stt: setup.gate_stt,
        ..VadConfig::default()
    };
    if setup.gate_stt {
        vad.stt_gate_hold_ms = 80;
        vad.stt_listen_timeout_ms = 60_000;
    }
    let config = VoiceAgentConfig {
        stt: Some(SttConfig {
            provider: SttVendor::Mock,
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
        language_id: setup.language_id,
        vad,
        ..Default::default()
    };
    let agent = VoiceAgent::new(config, Arc::new(registry)).unwrap();
    let rx = agent.subscribe_events();
    let writer: node_webrtc_rust_speech::PcmWriter = Arc::new(|_pcm, _ms| Ok(()));
    agent.attach(Arc::new(|| Ok(None)), writer).await.unwrap();
    agent.start(setup.start_ctx).await.unwrap();
    Harness {
        agent,
        calls,
        created,
        bound,
        rx,
    }
}

async fn frames(agent: &VoiceAgent, pcm: &[u8], count: usize) {
    for _ in 0..count {
        agent
            .process_inbound_pcm(Bytes::from(pcm.to_vec()), 20)
            .await
            .unwrap();
    }
}

async fn loud(agent: &VoiceAgent, count: usize) {
    frames(agent, &loud_stereo_frame(), count).await;
}

async fn silence(agent: &VoiceAgent, count: usize) {
    frames(agent, &vec![0_u8; 3840], count).await;
}

fn kinds(events: &[SpeechEvent]) -> Vec<SpeechEventKind> {
    events.iter().map(|e| e.kind).collect()
}

fn lid_events(events: &[SpeechEvent]) -> Vec<&SpeechEvent> {
    events
        .iter()
        .filter(|e| {
            matches!(
                e.kind,
                SpeechEventKind::UserLanguage | SpeechEventKind::LanguageIdSkipped
            )
        })
        .collect()
}

/// Feeds silence and collects events until `done` holds; panics with the events seen after 8 s.
async fn collect_until(h: &mut Harness, done: impl Fn(&[SpeechEvent]) -> bool) -> Vec<SpeechEvent> {
    let mut events = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        while let Ok(event) = h.rx.try_recv() {
            events.push(event);
        }
        if done(&events) {
            return events;
        }
        silence(&h.agent, 1).await;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("deadline: events seen {:?}", kinds(&events));
}

fn has(events: &[SpeechEvent], kind: SpeechEventKind) -> bool {
    events.iter().any(|e| e.kind == kind)
}

/// Collects up to the utterance's `UserSpeechFinal`.
async fn until_final(h: &mut Harness) -> Vec<SpeechEvent> {
    collect_until(h, |e| has(e, SpeechEventKind::UserSpeechFinal)).await
}

/// One whole utterance: speech, then silence up to its final.
async fn utterance(h: &mut Harness) -> Vec<SpeechEvent> {
    loud(&h.agent, 12).await;
    until_final(h).await
}

fn assert_no_lid(events: &[SpeechEvent], h: &Harness, calls_before: usize) {
    assert!(
        lid_events(events).is_empty(),
        "no LID event expected, got {:?}",
        kinds(events)
    );
    assert_eq!(
        h.calls.load(Ordering::SeqCst),
        calls_before,
        "no identify expected"
    );
}

#[tokio::test]
async fn built_disabled_then_enabled_emits_user_language_from_next_utterance() {
    let mut h = build(Setup::new(Some(lid_config(Some(false), Some("/fake/lid"))))).await;

    let first = utterance(&mut h).await;
    assert!(
        has(&first, SpeechEventKind::UserSpeakingEnd),
        "{:?}",
        kinds(&first)
    );
    assert_no_lid(&first, &h, 0);
    assert_eq!(
        h.created.load(Ordering::SeqCst),
        0,
        "no provider while disabled"
    );

    h.agent.set_language_id_enabled(true).await.unwrap();
    assert_eq!(
        h.created.load(Ordering::SeqCst),
        1,
        "enable creates the provider once"
    );

    let second = utterance(&mut h).await;
    assert!(
        has(&second, SpeechEventKind::UserLanguage),
        "utterance 2 emits user_language, got {:?}",
        kinds(&second)
    );
    h.agent.stop().await.unwrap();
}

#[tokio::test]
async fn enable_during_an_utterance_applies_from_the_next_one() {
    let mut h = build(Setup::new(Some(lid_config(Some(false), Some("/fake/lid"))))).await;

    loud(&h.agent, 12).await;
    h.agent.set_language_id_enabled(true).await.unwrap();
    loud(&h.agent, 8).await;
    let first = until_final(&mut h).await;
    assert_no_lid(&first, &h, 0);

    let second = utterance(&mut h).await;
    assert!(
        has(&second, SpeechEventKind::UserLanguage),
        "next utterance emits user_language, got {:?}",
        kinds(&second)
    );
    h.agent.stop().await.unwrap();
}

#[tokio::test]
async fn disable_stops_language_id_events() {
    let mut h = build(Setup::new(Some(lid_config(None, Some("/fake/lid"))))).await;

    let first = utterance(&mut h).await;
    assert!(
        has(&first, SpeechEventKind::UserLanguage),
        "{:?}",
        kinds(&first)
    );
    let calls = h.calls.load(Ordering::SeqCst);

    h.agent.set_language_id_enabled(false).await.unwrap();
    let second = utterance(&mut h).await;
    assert!(
        has(&second, SpeechEventKind::UserSpeakingEnd),
        "{:?}",
        kinds(&second)
    );
    assert_no_lid(&second, &h, calls);
    h.agent.stop().await.unwrap();
}

#[tokio::test]
async fn enable_without_model_path_is_a_config_error_and_disable_is_ok() {
    for language_id in [None, Some(lid_config(None, None))] {
        let h = build(Setup::new(language_id)).await;
        let err = h.agent.set_language_id_enabled(true).await.unwrap_err();
        assert!(
            matches!(&err, SpeechError::Config(m) if m.contains("languageId.modelPath not set")),
            "got {err:?}"
        );
        h.agent.set_language_id_enabled(false).await.unwrap();
        assert_eq!(h.created.load(Ordering::SeqCst), 0);
        h.agent.stop().await.unwrap();
    }
}

#[tokio::test]
async fn enable_does_not_wait_for_a_provider_that_never_finishes() {
    let mut cfg = lid_config(Some(false), Some("/fake/lid"));
    cfg.tts_exclusion = Some(true);
    cfg.lid_gate_max_wait_ms = Some(300);
    let mut setup = Setup::new(Some(cfg));
    setup.block = true;
    let mut h = build(setup).await;

    tokio::time::timeout(
        Duration::from_millis(500),
        h.agent.set_language_id_enabled(true),
    )
    .await
    .expect("enable must not block on the provider")
    .unwrap();
    assert_eq!(h.created.load(Ordering::SeqCst), 1);

    // The next utterance still ends and finalizes while the identify never returns.
    let events = utterance(&mut h).await;
    assert!(
        has(&events, SpeechEventKind::UserSpeakingEnd),
        "{:?}",
        kinds(&events)
    );
    assert!(
        !has(&events, SpeechEventKind::UserLanguage),
        "{:?}",
        kinds(&events)
    );
    h.agent.stop().await.unwrap();
}

#[tokio::test]
async fn stt_enabled_mid_speech_still_reports_no_audio() {
    // Never switched: STT off at SpeechStart, on again mid-speech. The utterance has no LID
    // audio, and the `no_audio` skip still goes out exactly once.
    let mut h = build(Setup::new(Some(lid_config(None, Some("/fake/lid"))))).await;
    h.agent.set_stt_enabled(false).await;
    loud(&h.agent, 12).await;
    h.agent.set_stt_enabled(true).await;
    loud(&h.agent, 8).await;
    let events = collect_until(&mut h, |e| has(e, SpeechEventKind::UserSpeakingEnd)).await;
    let skips: Vec<_> = events
        .iter()
        .filter(|e| e.kind == SpeechEventKind::LanguageIdSkipped)
        .collect();
    assert_eq!(skips.len(), 1, "{:?}", kinds(&events));
    assert_eq!(skips[0].reason.as_deref(), Some("no_audio"));
    h.agent.stop().await.unwrap();
}

#[tokio::test]
async fn enable_mid_utterance_while_tts_plays_emits_no_lid_event() {
    let mut cfg = lid_config(Some(false), Some("/fake/lid"));
    cfg.tts_exclusion = Some(true);
    let mut setup = Setup::new(Some(cfg));
    setup.long_tts = true;
    let mut h = build(setup).await;

    h.agent
        .send_text_to_tts_with_options(
            "this is a longer agent preface to keep playback active across user speech end",
            SendTextToTtsOptions {
                non_blocking: true,
                // The user's speech must not cut the agent off: playback runs past SpeechEnd.
                interruptible: false,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    // The agent is audibly speaking before the user starts.
    let mut events = Vec::new();
    let start_deadline = Instant::now() + Duration::from_secs(5);
    while !has(&events, SpeechEventKind::AgentSpeakingStart) {
        assert!(
            Instant::now() < start_deadline,
            "agent never started speaking"
        );
        while let Ok(event) = h.rx.try_recv() {
            events.push(event);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    loud(&h.agent, 8).await;
    h.agent.set_language_id_enabled(true).await.unwrap();
    loud(&h.agent, 4).await;
    // The VAD ends the user's speech on these frames. The agent is still speaking at that
    // moment: the `deferred_tts` path.
    silence(&h.agent, 10).await;
    while let Ok(event) = h.rx.try_recv() {
        events.push(event);
    }
    assert!(
        has(&events, SpeechEventKind::AgentSpeakingStart)
            && !has(&events, SpeechEventKind::AgentSpeakingEnd),
        "TTS must be playing at SpeechEnd: {:?}",
        kinds(&events)
    );
    events.extend(until_final(&mut h).await);
    h.agent.wait_tts_playback_idle().await.unwrap();
    // A deferred identify would run after the drain: give it room, then look.
    for _ in 0..30 {
        silence(&h.agent, 1).await;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    while let Ok(event) = h.rx.try_recv() {
        events.push(event);
    }
    assert_no_lid(&events, &h, 0);
    h.agent.stop().await.unwrap();
}

#[tokio::test]
async fn disable_then_enable_in_one_utterance_emits_nothing_for_it() {
    let mut h = build(Setup::new(Some(lid_config(None, Some("/fake/lid"))))).await;

    loud(&h.agent, 12).await;
    h.agent.set_language_id_enabled(false).await.unwrap();
    loud(&h.agent, 4).await;
    h.agent.set_language_id_enabled(true).await.unwrap();
    loud(&h.agent, 4).await;
    let first = until_final(&mut h).await;
    assert_no_lid(&first, &h, 0);

    let second = utterance(&mut h).await;
    assert!(
        has(&second, SpeechEventKind::UserLanguage),
        "next utterance emits user_language, got {:?}",
        kinds(&second)
    );
    assert_eq!(h.calls.load(Ordering::SeqCst), 1);
    h.agent.stop().await.unwrap();
}

#[tokio::test]
async fn disable_during_early_identify_never_identifies_an_empty_clip() {
    let sem = Arc::new(Semaphore::new(0));
    let mut cfg = lid_config(None, Some("/fake/lid"));
    cfg.timing = Some(LanguageIdTiming::Early);
    cfg.allowlist = Some(vec!["en".into(), "es".into()]);
    cfg.tts_exclusion = Some(true);
    let mut setup = Setup::new(Some(cfg));
    setup.park_first = Some(Arc::clone(&sem));
    // Early pick `en` in the set by 0.86 (< the default 2.0 margin): held for a second pass.
    setup.results = vec![LanguageIdResult {
        language: "en".into(),
        raw_language: Some("en".into()),
        gap: Some(0.0),
        allowed_logits: Some(vec![("en".into(), 15.142), ("es".into(), 14.2837)]),
    }];
    let mut h = build(setup).await;

    // Speech until the early identify takes its clip and parks.
    let deadline = Instant::now() + Duration::from_secs(8);
    while h.calls.load(Ordering::SeqCst) == 0 {
        assert!(Instant::now() < deadline, "early identify never started");
        loud(&h.agent, 1).await;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // More voiced audio after the early clip, so a second pass would have something to judge
    // unless the disable emptied the clip state.
    loud(&h.agent, 4).await;
    h.agent.set_language_id_enabled(false).await.unwrap();
    silence(&h.agent, 10).await;
    sem.add_permits(1);
    let events = collect_until(&mut h, |e| has(e, SpeechEventKind::UserSpeechFinal)).await;
    assert_eq!(
        h.calls.load(Ordering::SeqCst),
        1,
        "no second identify on an emptied clip"
    );
    let langs: Vec<_> = events
        .iter()
        .filter(|e| e.kind == SpeechEventKind::UserLanguage)
        .filter_map(|e| e.language.clone())
        .collect();
    assert_eq!(langs, vec!["en".to_string()], "{:?}", kinds(&events));
    h.agent.stop().await.unwrap();
}

#[tokio::test]
async fn disable_during_identify_still_reports_undetermined() {
    let sem = Arc::new(Semaphore::new(0));
    let mut setup = Setup::new(Some(lid_config(None, Some("/fake/lid"))));
    setup.park_first = Some(Arc::clone(&sem));
    // An empty code: no usable decision.
    setup.results = vec![LanguageIdResult::new(String::new())];
    let mut h = build(setup).await;

    loud(&h.agent, 12).await;
    let deadline = Instant::now() + Duration::from_secs(8);
    while h.calls.load(Ordering::SeqCst) == 0 {
        assert!(Instant::now() < deadline, "identify never started");
        silence(&h.agent, 1).await;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    h.agent.set_language_id_enabled(false).await.unwrap();
    sem.add_permits(1);
    let events = collect_until(&mut h, |e| {
        has(e, SpeechEventKind::UserSpeechFinal) && !lid_events(e).is_empty()
    })
    .await;
    // Let any duplicate show up before counting.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut all = events;
    while let Ok(event) = h.rx.try_recv() {
        all.push(event);
    }
    let lid = lid_events(&all);
    assert_eq!(lid.len(), 1, "{:?}", kinds(&all));
    assert_eq!(lid[0].kind, SpeechEventKind::LanguageIdSkipped);
    assert_eq!(lid[0].reason.as_deref(), Some("undetermined"));
    assert_eq!(h.calls.load(Ordering::SeqCst), 1);
    h.agent.stop().await.unwrap();
}

/// `gate_stt: false` has no utterance boundary until speech: silence opens an idle live record.
async fn speech_without_gate_expects_user_language(h: &mut Harness) {
    loud(&h.agent, 12).await;
    let events = collect_until(h, |e| has(e, SpeechEventKind::UserLanguage)).await;
    assert!(has(&events, SpeechEventKind::UserLanguage));
}

#[tokio::test]
async fn enable_in_silence_without_stt_gate_applies_to_the_next_utterance() {
    let mut setup = Setup::new(Some(lid_config(Some(false), Some("/fake/lid"))));
    setup.gate_stt = false;
    let mut h = build(setup).await;
    silence(&h.agent, 20).await;
    h.agent.set_language_id_enabled(true).await.unwrap();
    silence(&h.agent, 20).await;
    speech_without_gate_expects_user_language(&mut h).await;
    h.agent.stop().await.unwrap();
}

#[tokio::test]
async fn disable_then_enable_in_silence_without_stt_gate() {
    let mut setup = Setup::new(Some(lid_config(None, Some("/fake/lid"))));
    setup.gate_stt = false;
    let mut h = build(setup).await;
    silence(&h.agent, 20).await;
    h.agent.set_language_id_enabled(false).await.unwrap();
    silence(&h.agent, 20).await;
    h.agent.set_language_id_enabled(true).await.unwrap();
    silence(&h.agent, 20).await;
    speech_without_gate_expects_user_language(&mut h).await;
    h.agent.stop().await.unwrap();
}

fn ctx_s1() -> VoiceSessionContext {
    VoiceSessionContext {
        session_id: Some("s1".into()),
        ..Default::default()
    }
}

fn last_bound_session_id(h: &Harness) -> Option<String> {
    h.bound
        .lock()
        .unwrap()
        .last()
        .and_then(|c| c.session_id.clone())
}

#[tokio::test]
async fn start_binds_session_context_to_language_id() {
    let mut setup = Setup::new(Some(lid_config(Some(true), Some("/fake/lid"))));
    setup.start_ctx = Some(ctx_s1());
    let h = build(setup).await;
    assert_eq!(last_bound_session_id(&h).as_deref(), Some("s1"));
}

#[tokio::test]
async fn runtime_enable_binds_session_context() {
    let mut setup = Setup::new(Some(lid_config(Some(false), Some("/fake/lid"))));
    setup.start_ctx = Some(ctx_s1());
    let h = build(setup).await;
    assert!(
        h.bound.lock().unwrap().is_empty(),
        "no provider while disabled"
    );
    h.agent.set_language_id_enabled(true).await.unwrap();
    assert_eq!(last_bound_session_id(&h).as_deref(), Some("s1"));
}
