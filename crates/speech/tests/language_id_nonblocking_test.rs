//! Language ID must not block inbound PCM, STT, or TTS.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

use bytes::Bytes;
use node_webrtc_rust_speech::config::{
    LanguageIdConfig, LanguageIdTiming, SendTextToTtsOptions, SttConfig, SttVendor, TtsConfig,
    TtsVendor, VadConfig, VoiceAgentConfig,
};
use node_webrtc_rust_speech::events::SpeechEventKind;
use node_webrtc_rust_speech::pipeline::{
    LanguageIdProvider, LanguageIdResult, SttProvider, SttTranscript, TtsAudioChunk, TtsProvider,
    VendorFactory,
};
use node_webrtc_rust_speech::{VendorRegistry, VoiceAgent};
use node_webrtc_rust_vendor_mock::MockFactory;

const LID_SLEEP_MS: u64 = 1500;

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

struct SlowLanguageId {
    sleep_ms: u64,
}

#[async_trait::async_trait]
impl LanguageIdProvider for SlowLanguageId {
    async fn identify(
        &self,
        _pcm: Bytes,
        _sample_rate: u32,
    ) -> node_webrtc_rust_speech::SpeechResult<Option<LanguageIdResult>> {
        tokio::time::sleep(Duration::from_millis(self.sleep_ms)).await;
        Ok(Some(LanguageIdResult {
            language: "en".into(),
            ..Default::default()
        }))
    }
}

struct CountingLanguageId {
    calls: Arc<AtomicUsize>,
    sleep_ms: u64,
    languages: Vec<String>,
}

struct FailingLanguageId;

#[async_trait::async_trait]
impl LanguageIdProvider for FailingLanguageId {
    async fn identify(
        &self,
        _pcm: Bytes,
        _sample_rate: u32,
    ) -> node_webrtc_rust_speech::SpeechResult<Option<LanguageIdResult>> {
        Err(node_webrtc_rust_speech::SpeechError::Internal(
            "mock LID failure".into(),
        ))
    }
}

struct TimedOverlapLanguageId {
    guard: Arc<OverlapGuard>,
    sleep_ms: u64,
    started_at: Arc<Mutex<Option<Instant>>>,
    ended_at: Arc<Mutex<Option<Instant>>>,
}

#[async_trait::async_trait]
impl LanguageIdProvider for TimedOverlapLanguageId {
    async fn identify(
        &self,
        _pcm: Bytes,
        _sample_rate: u32,
    ) -> node_webrtc_rust_speech::SpeechResult<Option<LanguageIdResult>> {
        *self.started_at.lock().unwrap() = Some(Instant::now());
        self.guard.enter_lid();
        tokio::time::sleep(Duration::from_millis(self.sleep_ms)).await;
        self.guard.leave_lid();
        *self.ended_at.lock().unwrap() = Some(Instant::now());
        Ok(Some(LanguageIdResult {
            language: "en".into(),
            ..Default::default()
        }))
    }
}

#[async_trait::async_trait]
impl LanguageIdProvider for CountingLanguageId {
    async fn identify(
        &self,
        _pcm: Bytes,
        _sample_rate: u32,
    ) -> node_webrtc_rust_speech::SpeechResult<Option<LanguageIdResult>> {
        let index = self.calls.fetch_add(1, Ordering::SeqCst);
        let spec = self
            .languages
            .get(index)
            .or_else(|| self.languages.last())
            .cloned()
            .unwrap_or_else(|| "en".into());
        // "...@1500": this call takes 1500 ms instead of `sleep_ms`.
        let (language, sleep_ms) = match spec.rsplit_once('@') {
            Some((l, ms)) => (l.to_string(), ms.parse::<u64>().expect("sleep ms")),
            None => (spec, self.sleep_ms),
        };
        tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
        // "es|el": restricted-mode decision `es` from raw top `el` (as the sherpa provider
        // reports when the allowlist maps to model languages); "ja|ja": decided out of set.
        // "es|ja|es=14.9,en=14.0": as above, plus the allowlisted languages' logits.
        if let Some((decided, rest)) = language.split_once('|') {
            let (raw, logits) = match rest.split_once('|') {
                Some((raw, logits)) => (raw, Some(logits)),
                None => (rest, None),
            };
            let allowed_logits = logits.map(|l| {
                l.split(',')
                    .filter_map(|kv| kv.split_once('='))
                    .map(|(c, v)| (c.to_string(), v.parse::<f32>().expect("logit")))
                    .collect()
            });
            return Ok(Some(LanguageIdResult {
                language: decided.to_string(),
                raw_language: Some(raw.to_string()),
                gap: Some(1.0),
                allowed_logits,
            }));
        }
        Ok(Some(LanguageIdResult::new(language)))
    }
}

struct CountingStt {
    bytes: Arc<Mutex<usize>>,
}

#[async_trait::async_trait]
impl SttProvider for CountingStt {
    fn vendor_name(&self) -> &'static str {
        "counting"
    }

    async fn start(&mut self) -> node_webrtc_rust_speech::SpeechResult<()> {
        Ok(())
    }

    async fn push_audio(&mut self, pcm: Bytes) -> node_webrtc_rust_speech::SpeechResult<()> {
        *self.bytes.lock().unwrap() += pcm.len();
        Ok(())
    }

    async fn poll_transcript(
        &mut self,
    ) -> node_webrtc_rust_speech::SpeechResult<Option<SttTranscript>> {
        Ok(None)
    }

    async fn stop(&mut self) -> node_webrtc_rust_speech::SpeechResult<()> {
        Ok(())
    }
}

struct LidTestFactory {
    stt_bytes: Arc<Mutex<usize>>,
    lid_sleep_ms: u64,
}

impl VendorFactory for LidTestFactory {
    fn create_stt(
        &self,
        config: &SttConfig,
    ) -> node_webrtc_rust_speech::SpeechResult<Box<dyn SttProvider>> {
        if config.provider == SttVendor::Mock {
            Ok(Box::new(CountingStt {
                bytes: Arc::clone(&self.stt_bytes),
            }))
        } else {
            MockFactory.create_stt(config)
        }
    }

    fn create_tts(
        &self,
        config: &TtsConfig,
    ) -> node_webrtc_rust_speech::SpeechResult<Box<dyn TtsProvider>> {
        MockFactory.create_tts(config)
    }

    fn create_language_id(
        &self,
        _config: &LanguageIdConfig,
    ) -> node_webrtc_rust_speech::SpeechResult<Option<Box<dyn LanguageIdProvider>>> {
        Ok(Some(Box::new(SlowLanguageId {
            sleep_ms: self.lid_sleep_ms,
        })))
    }
}

fn agent_with_slow_lid(stt_bytes: Arc<Mutex<usize>>) -> Arc<VoiceAgent> {
    let factory = Arc::new(LidTestFactory {
        stt_bytes: Arc::clone(&stt_bytes),
        lid_sleep_ms: LID_SLEEP_MS,
    });
    let mut registry = VendorRegistry::new();
    registry.register_stt(
        SttVendor::Mock,
        Arc::clone(&factory) as Arc<dyn VendorFactory>,
    );
    registry.register_stt(SttVendor::LocalSherpa, factory);
    registry.register_tts(TtsVendor::Mock, Arc::new(MockFactory));

    let vad = VadConfig {
        threshold: 0.05,
        min_speech_duration_ms: 40,
        min_silence_duration_ms: 20,
        speech_pad_ms: 20,
        gate_stt: true,
        stt_gate_hold_ms: 80,
        ..VadConfig::default()
    };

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
        language_id: Some(LanguageIdConfig {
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
        }),
        vad,
        ..Default::default()
    };

    VoiceAgent::new(config, Arc::new(registry)).unwrap()
}

/// Distinct utterance per call. The phrase cache (`PhraseCache::global()`) is process-wide and
/// keyed by project, vendor, model, voice, endpoint and text, so two tests in one binary that
/// speak the same text with the same fake vendor would share entries and see a cache hit (fewer
/// vendor calls, an extra `TtsPhraseCacheHit` event) depending on test order.
fn unique_text(base: &str) -> String {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    format!(
        "{base} #{}",
        NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    )
}

#[tokio::test]
async fn language_id_does_not_block_inbound_pcm_or_stt() {
    let stt_bytes = Arc::new(Mutex::new(0_usize));
    let factory = Arc::new(LidTestFactory {
        stt_bytes: Arc::clone(&stt_bytes),
        lid_sleep_ms: LID_SLEEP_MS,
    });
    let mut registry = VendorRegistry::new();
    registry.register_stt(
        SttVendor::Mock,
        Arc::clone(&factory) as Arc<dyn VendorFactory>,
    );
    registry.register_stt(SttVendor::LocalSherpa, factory);
    registry.register_tts(TtsVendor::Mock, Arc::new(MockFactory));

    let mut vad = VadConfig {
        threshold: 0.05,
        min_speech_duration_ms: 40,
        min_silence_duration_ms: 20,
        speech_pad_ms: 20,
        ..VadConfig::default()
    };
    // gate_stt off: mock STT never emits finals; gate-hold finalize would skip speaking_end.
    // C1 (`stt_listen_timeout_ms`) closes the stream and pairs user_speaking_end with LID.
    vad.gate_stt = false;
    vad.stt_listen_timeout_ms = 400;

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
        language_id: Some(LanguageIdConfig {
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
        }),
        vad,
        ..Default::default()
    };

    let agent = VoiceAgent::new(config, Arc::new(registry)).unwrap();
    let mut rx = agent.subscribe_events();

    let writer: node_webrtc_rust_speech::PcmWriter = Arc::new(|_pcm, _ms| Ok(()));
    agent.attach(Arc::new(|| Ok(None)), writer).await.unwrap();
    agent.start(None).await.unwrap();

    let loud = loud_stereo_frame();

    // VAD speech start (min_speech_duration_ms=40 → 3 frames).
    for _ in 0..3 {
        agent
            .process_inbound_pcm(Bytes::from(loud.clone()), 20)
            .await
            .unwrap();
    }

    // The STT actor pushes the audio to the provider; wait until it did.
    assert!(agent.wait_stt_idle(Duration::from_secs(10)).await);
    let bytes_before_lid = *stt_bytes.lock().unwrap();
    assert!(
        bytes_before_lid > 0,
        "STT should receive speech before LID threshold"
    );

    // Frames 4–13: default mode buffers only (no mid-utterance identify).
    let batch_start = Instant::now();
    let mut per_frame_max_ms = 0_u128;
    for _ in 0..10 {
        let frame_start = Instant::now();
        agent
            .process_inbound_pcm(Bytes::from(loud.clone()), 20)
            .await
            .unwrap();
        per_frame_max_ms = per_frame_max_ms.max(frame_start.elapsed().as_millis());
    }
    let batch_elapsed = batch_start.elapsed();

    assert!(
        per_frame_max_ms < 200,
        "each process_inbound_pcm must return well under LID sleep (max {per_frame_max_ms} ms)"
    );
    assert!(
        batch_elapsed < Duration::from_millis(400),
        "10 frames after min_speech_ms buffer must not await identify (batch {batch_elapsed:?})"
    );

    // STT must keep receiving audio; identify waits for user_speaking_end.
    assert!(agent.wait_stt_idle(Duration::from_secs(10)).await);
    let bytes_mid = *stt_bytes.lock().unwrap();
    assert!(
        bytes_mid > bytes_before_lid,
        "STT push_audio must continue while LID is only buffered"
    );

    let silent = silent_stereo_frame();
    for _ in 0..20 {
        agent
            .process_inbound_pcm(Bytes::from(silent.clone()), 20)
            .await
            .unwrap();
    }

    let deadline = Instant::now() + Duration::from_secs(4);
    let mut saw_user_language = false;
    while Instant::now() < deadline {
        agent
            .process_inbound_pcm(Bytes::from(silent.clone()), 20)
            .await
            .unwrap();
        if wait_for_user_language(&agent, &mut rx).await {
            saw_user_language = true;
            break;
        }
    }
    assert!(
        saw_user_language,
        "expected user_language after background identify"
    );
}

/// Staging regression (`usage-credits-smoke`): echo TTS clip was delayed ~45s while Whisper LID
/// ran on the blocking pool. Full stack STT+TTS+LID+VAD — first outbound PCM must not await
/// slow `identify` while LID is in flight.
#[tokio::test]
async fn language_id_does_not_block_tts_playback() {
    let stt_bytes = Arc::new(Mutex::new(0_usize));
    let agent = agent_with_slow_lid(Arc::clone(&stt_bytes));
    let mut rx = agent.subscribe_events();

    let first_ms: Arc<Mutex<Option<u128>>> = Arc::new(Mutex::new(None));
    let first_ms_w = Arc::clone(&first_ms);
    let send_start: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
    let send_start_w = Arc::clone(&send_start);
    let written_bytes: Arc<Mutex<usize>> = Arc::new(Mutex::new(0));
    let written_bytes_w = Arc::clone(&written_bytes);

    let writer: node_webrtc_rust_speech::PcmWriter = Arc::new(move |pcm, _ms| {
        *written_bytes_w.lock().unwrap() += pcm.len();
        if let Some(t0) = *send_start_w.lock().unwrap() {
            let mut slot = first_ms_w.lock().unwrap();
            if slot.is_none() {
                *slot = Some(t0.elapsed().as_millis());
            }
        }
        Ok(())
    });

    agent.attach(Arc::new(|| Ok(None)), writer).await.unwrap();
    agent.start(None).await.unwrap();

    let loud = loud_stereo_frame();
    let silent = silent_stereo_frame();

    // VAD speech start + buffer past min_speech_ms (default mode does not identify yet).
    for _ in 0..12 {
        agent
            .process_inbound_pcm(Bytes::from(loud.clone()), 20)
            .await
            .unwrap();
    }

    *send_start.lock().unwrap() = Some(Instant::now());
    agent
        .send_text_to_tts_with_options(
            &unique_text("one two three"),
            SendTextToTtsOptions {
                non_blocking: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let poll_deadline = Instant::now() + Duration::from_millis(800);
    while Instant::now() < poll_deadline {
        if first_ms.lock().unwrap().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let ms = first_ms
        .lock()
        .unwrap()
        .expect("expected first outbound PCM within 800ms");
    assert!(
        ms < 500,
        "first TTS PCM must not await LID sleep ({LID_SLEEP_MS}ms); got {ms}ms"
    );

    let nbytes = *written_bytes.lock().unwrap();
    assert!(nbytes > 0, "writer must receive non-empty PCM");

    for _ in 0..5 {
        agent
            .process_inbound_pcm(Bytes::from(silent.clone()), 20)
            .await
            .unwrap();
    }

    agent.wait_tts_playback_idle().await.unwrap();

    assert!(
        wait_for_user_language_with_pcm(&agent, &mut rx, &silent).await,
        "expected user_language after background identify"
    );

    agent.stop().await.unwrap();
}

struct OverlapGuard {
    lid_in_flight: AtomicUsize,
    tts_in_flight: AtomicUsize,
    violated: AtomicBool,
}

impl OverlapGuard {
    fn enter_lid(&self) {
        self.lid_in_flight.fetch_add(1, Ordering::SeqCst);
        if self.tts_in_flight.load(Ordering::SeqCst) > 0 {
            self.violated.store(true, Ordering::SeqCst);
        }
    }

    fn leave_lid(&self) {
        self.lid_in_flight.fetch_sub(1, Ordering::SeqCst);
    }

    fn enter_tts(&self) {
        self.tts_in_flight.fetch_add(1, Ordering::SeqCst);
        if self.lid_in_flight.load(Ordering::SeqCst) > 0 {
            self.violated.store(true, Ordering::SeqCst);
        }
    }

    fn leave_tts(&self) {
        self.tts_in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

struct OverlapTrackingLanguageId {
    guard: Arc<OverlapGuard>,
    sleep_ms: u64,
}

#[async_trait::async_trait]
impl LanguageIdProvider for OverlapTrackingLanguageId {
    async fn identify(
        &self,
        _pcm: Bytes,
        _sample_rate: u32,
    ) -> node_webrtc_rust_speech::SpeechResult<Option<LanguageIdResult>> {
        self.guard.enter_lid();
        tokio::time::sleep(Duration::from_millis(self.sleep_ms)).await;
        self.guard.leave_lid();
        Ok(Some(LanguageIdResult {
            language: "en".into(),
            ..Default::default()
        }))
    }
}

struct OverlapTrackingTts {
    guard: Arc<OverlapGuard>,
}

#[async_trait::async_trait]
impl TtsProvider for OverlapTrackingTts {
    fn vendor_name(&self) -> &'static str {
        "overlap-mock"
    }

    async fn synthesize(
        &self,
        text: &str,
    ) -> node_webrtc_rust_speech::SpeechResult<Vec<TtsAudioChunk>> {
        self.guard.enter_tts();
        let duration_ms = (text.len() as u32 * 50).clamp(100, 5000);
        tokio::time::sleep(Duration::from_millis(80)).await;
        let samples = 48_000 * duration_ms / 1000;
        let pcm = Bytes::from(vec![0_u8; samples as usize * 4]);
        self.guard.leave_tts();
        Ok(vec![TtsAudioChunk { pcm, duration_ms }])
    }
}

struct OverlapLidTestFactory {
    stt_bytes: Arc<Mutex<usize>>,
    guard: Arc<OverlapGuard>,
    lid_sleep_ms: u64,
}

impl VendorFactory for OverlapLidTestFactory {
    fn create_stt(
        &self,
        config: &SttConfig,
    ) -> node_webrtc_rust_speech::SpeechResult<Box<dyn SttProvider>> {
        if config.provider == SttVendor::Mock {
            Ok(Box::new(FinalOnceStt {
                bytes: Arc::clone(&self.stt_bytes),
                finalized: Arc::new(Mutex::new(false)),
                emitted: AtomicBool::new(false),
            }))
        } else {
            MockFactory.create_stt(config)
        }
    }

    fn create_tts(
        &self,
        _config: &TtsConfig,
    ) -> node_webrtc_rust_speech::SpeechResult<Box<dyn TtsProvider>> {
        Ok(Box::new(OverlapTrackingTts {
            guard: Arc::clone(&self.guard),
        }))
    }

    fn create_language_id(
        &self,
        _config: &LanguageIdConfig,
    ) -> node_webrtc_rust_speech::SpeechResult<Option<Box<dyn LanguageIdProvider>>> {
        Ok(Some(Box::new(OverlapTrackingLanguageId {
            guard: Arc::clone(&self.guard),
            sleep_ms: self.lid_sleep_ms,
        })))
    }
}

fn agent_with_overlap_tracking_lid(
    stt_bytes: Arc<Mutex<usize>>,
    guard: Arc<OverlapGuard>,
) -> Arc<VoiceAgent> {
    let factory = Arc::new(OverlapLidTestFactory {
        stt_bytes: Arc::clone(&stt_bytes),
        guard,
        lid_sleep_ms: LID_SLEEP_MS,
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
    registry.register_tts(TtsVendor::Mock, factory as Arc<dyn VendorFactory>);

    let vad = VadConfig {
        threshold: 0.05,
        min_speech_duration_ms: 40,
        min_silence_duration_ms: 20,
        speech_pad_ms: 20,
        gate_stt: true,
        stt_gate_hold_ms: 80,
        stt_listen_timeout_ms: 60_000,
        ..VadConfig::default()
    };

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
        language_id: Some(LanguageIdConfig {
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
        }),
        vad,
        ..Default::default()
    };

    VoiceAgent::new(config, Arc::new(registry)).unwrap()
}

#[tokio::test]
async fn language_id_does_not_overlap_tts_synthesis() {
    let stt_bytes = Arc::new(Mutex::new(0_usize));
    let guard = Arc::new(OverlapGuard {
        lid_in_flight: AtomicUsize::new(0),
        tts_in_flight: AtomicUsize::new(0),
        violated: AtomicBool::new(false),
    });
    let agent = agent_with_overlap_tracking_lid(Arc::clone(&stt_bytes), Arc::clone(&guard));
    let mut rx = agent.subscribe_events();

    let writer: node_webrtc_rust_speech::PcmWriter = Arc::new(|_pcm, _ms| Ok(()));
    agent.attach(Arc::new(|| Ok(None)), writer).await.unwrap();
    agent.start(None).await.unwrap();

    let loud = loud_stereo_frame();
    let silent = silent_stereo_frame();

    // VAD speech start (min_speech_duration_ms=40 → 3 frames) without crossing LID threshold.
    for _ in 0..3 {
        agent
            .process_inbound_pcm(Bytes::from(loud.clone()), 20)
            .await
            .unwrap();
    }

    agent
        .send_text_to_tts_with_options(
            &unique_text("one two three"),
            SendTextToTtsOptions {
                non_blocking: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // Cross min_speech_ms while TTS is active — default mode buffers only; identify at hang-up.
    for _ in 0..10 {
        agent
            .process_inbound_pcm(Bytes::from(loud.clone()), 20)
            .await
            .unwrap();
    }

    // user_speaking_end + hang-up defer while TTS may still be active — must defer, not overlap.
    for _ in 0..12 {
        agent
            .process_inbound_pcm(Bytes::from(silent.clone()), 20)
            .await
            .unwrap();
    }

    agent.wait_tts_playback_idle().await.unwrap();

    assert!(
        !guard.violated.load(Ordering::SeqCst),
        "LID identify must not overlap TTS synthesize"
    );

    assert!(
        wait_for_user_language_with_pcm(&agent, &mut rx, &silent).await,
        "expected user_language after deferred identify"
    );

    agent.stop().await.unwrap();
}

/// Staging echo-smoke order: speech crosses minSpeechMs, speaking_end, then immediate `speak("echo. …")`.
/// LID starts at speech end; with exclusion on, deferred identify must not overlap Piper synthesis.
#[tokio::test]
async fn language_id_leftover_min_speech_must_not_overlap_later_tts() {
    let stt_bytes = Arc::new(Mutex::new(0_usize));
    let guard = Arc::new(OverlapGuard {
        lid_in_flight: AtomicUsize::new(0),
        tts_in_flight: AtomicUsize::new(0),
        violated: AtomicBool::new(false),
    });
    let agent = agent_with_overlap_tracking_lid(Arc::clone(&stt_bytes), Arc::clone(&guard));
    let mut rx = agent.subscribe_events();

    let writer: node_webrtc_rust_speech::PcmWriter = Arc::new(|_pcm, _ms| Ok(()));
    agent.attach(Arc::new(|| Ok(None)), writer).await.unwrap();
    agent.start(None).await.unwrap();

    let loud = loud_stereo_frame();
    let silent = silent_stereo_frame();

    // Buffer past min_speech_ms=200 without mid-utterance identify.
    for _ in 0..12 {
        agent
            .process_inbound_pcm(Bytes::from(loud.clone()), 20)
            .await
            .unwrap();
    }

    // Silence → speaking_end + hang-up defer (staging: final handler then immediate speak).
    for _ in 0..5 {
        agent
            .process_inbound_pcm(Bytes::from(silent.clone()), 20)
            .await
            .unwrap();
    }

    agent
        .send_text_to_tts_with_options(
            "echo. One, two, three, four, five, six, seven, eight, nine, ten",
            SendTextToTtsOptions {
                non_blocking: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();

    agent.wait_tts_playback_idle().await.unwrap();

    assert!(
        !guard.violated.load(Ordering::SeqCst),
        "LID at speech end with exclusion on must not overlap TTS when speak() follows user_speech_final"
    );

    assert!(
        wait_for_user_language_with_pcm(&agent, &mut rx, &silent).await,
        "expected user_language after deferred identify when TTS was active at SpeechEnd"
    );

    agent.stop().await.unwrap();
}

/// Emits `Final` on each `poll_transcript` after `finalize_utterance` (repeatable per utterance).
struct RepeatFinalStt {
    bytes: Arc<Mutex<usize>>,
    finalized: Arc<Mutex<bool>>,
}

#[async_trait::async_trait]
impl SttProvider for RepeatFinalStt {
    fn vendor_name(&self) -> &'static str {
        "repeat-final"
    }

    async fn start(&mut self) -> node_webrtc_rust_speech::SpeechResult<()> {
        Ok(())
    }

    async fn push_audio(&mut self, pcm: Bytes) -> node_webrtc_rust_speech::SpeechResult<()> {
        *self.bytes.lock().unwrap() += pcm.len();
        Ok(())
    }

    async fn poll_transcript(
        &mut self,
    ) -> node_webrtc_rust_speech::SpeechResult<Option<SttTranscript>> {
        if !*self.finalized.lock().unwrap() {
            return Ok(None);
        }
        *self.finalized.lock().unwrap() = false;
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

/// Emits `Final` only on the first `poll_transcript` after `finalize_utterance` (Sherpa-like).
struct FinalOnceStt {
    bytes: Arc<Mutex<usize>>,
    finalized: Arc<Mutex<bool>>,
    emitted: AtomicBool,
}

#[async_trait::async_trait]
impl SttProvider for FinalOnceStt {
    fn vendor_name(&self) -> &'static str {
        "final-once"
    }

    async fn start(&mut self) -> node_webrtc_rust_speech::SpeechResult<()> {
        Ok(())
    }

    async fn push_audio(&mut self, pcm: Bytes) -> node_webrtc_rust_speech::SpeechResult<()> {
        *self.bytes.lock().unwrap() += pcm.len();
        Ok(())
    }

    async fn poll_transcript(
        &mut self,
    ) -> node_webrtc_rust_speech::SpeechResult<Option<SttTranscript>> {
        if self.emitted.load(Ordering::SeqCst) {
            return Ok(None);
        }
        if !*self.finalized.lock().unwrap() {
            return Ok(None);
        }
        *self.finalized.lock().unwrap() = false;
        self.emitted.store(true, Ordering::SeqCst);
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

struct FinalOnceLidFactory {
    stt_bytes: Arc<Mutex<usize>>,
    lid_sleep_ms: u64,
}

impl VendorFactory for FinalOnceLidFactory {
    fn create_stt(
        &self,
        config: &SttConfig,
    ) -> node_webrtc_rust_speech::SpeechResult<Box<dyn SttProvider>> {
        if config.provider == SttVendor::Mock {
            Ok(Box::new(FinalOnceStt {
                bytes: Arc::clone(&self.stt_bytes),
                finalized: Arc::new(Mutex::new(false)),
                emitted: AtomicBool::new(false),
            }))
        } else {
            MockFactory.create_stt(config)
        }
    }

    fn create_tts(
        &self,
        config: &TtsConfig,
    ) -> node_webrtc_rust_speech::SpeechResult<Box<dyn TtsProvider>> {
        MockFactory.create_tts(config)
    }

    fn create_language_id(
        &self,
        _config: &LanguageIdConfig,
    ) -> node_webrtc_rust_speech::SpeechResult<Option<Box<dyn LanguageIdProvider>>> {
        Ok(Some(Box::new(SlowLanguageId {
            sleep_ms: self.lid_sleep_ms,
        })))
    }
}

fn agent_with_final_once_stt(lid_sleep_ms: u64) -> Arc<VoiceAgent> {
    let stt_bytes = Arc::new(Mutex::new(0_usize));
    let factory = Arc::new(FinalOnceLidFactory {
        stt_bytes: Arc::clone(&stt_bytes),
        lid_sleep_ms,
    });
    let mut registry = VendorRegistry::new();
    registry.register_stt(
        SttVendor::Mock,
        Arc::clone(&factory) as Arc<dyn VendorFactory>,
    );
    registry.register_stt(SttVendor::LocalSherpa, factory);
    registry.register_tts(TtsVendor::Mock, Arc::new(MockFactory));

    let vad = VadConfig {
        threshold: 0.05,
        min_speech_duration_ms: 40,
        min_silence_duration_ms: 20,
        speech_pad_ms: 20,
        gate_stt: true,
        stt_gate_hold_ms: 80,
        stt_listen_timeout_ms: 60_000,
        ..VadConfig::default()
    };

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
        language_id: Some(LanguageIdConfig {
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
        }),
        vad,
        ..Default::default()
    };

    VoiceAgent::new(config, Arc::new(registry)).unwrap()
}

struct LidGateWakeupFactory {
    stt_bytes: Arc<Mutex<usize>>,
}

impl VendorFactory for LidGateWakeupFactory {
    fn create_stt(
        &self,
        config: &SttConfig,
    ) -> node_webrtc_rust_speech::SpeechResult<Box<dyn SttProvider>> {
        if config.provider == SttVendor::Mock {
            Ok(Box::new(RepeatFinalStt {
                bytes: Arc::clone(&self.stt_bytes),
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
        MockFactory.create_tts(config)
    }

    fn create_language_id(
        &self,
        _config: &LanguageIdConfig,
    ) -> node_webrtc_rust_speech::SpeechResult<Option<Box<dyn LanguageIdProvider>>> {
        Ok(Some(Box::new(SlowLanguageId { sleep_ms: 1 })))
    }
}

fn agent_for_lid_gate_wakeup_test() -> Arc<VoiceAgent> {
    let stt_bytes = Arc::new(Mutex::new(0_usize));
    let factory = Arc::new(LidGateWakeupFactory {
        stt_bytes: Arc::clone(&stt_bytes),
    });
    let mut registry = VendorRegistry::new();
    registry.register_stt(
        SttVendor::Mock,
        Arc::clone(&factory) as Arc<dyn VendorFactory>,
    );
    registry.register_stt(SttVendor::LocalSherpa, factory);
    registry.register_tts(TtsVendor::Mock, Arc::new(MockFactory));

    let vad = VadConfig {
        threshold: 0.05,
        min_speech_duration_ms: 40,
        min_silence_duration_ms: 20,
        speech_pad_ms: 20,
        gate_stt: true,
        stt_gate_hold_ms: 0,
        stt_listen_timeout_ms: 60_000,
        ..VadConfig::default()
    };

    VoiceAgent::new(
        VoiceAgentConfig {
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
            language_id: Some(LanguageIdConfig {
                enabled: Some(true),
                model_path: Some("/fake/lid-model".into()),
                allowlist: None,
                allowlist_max_gap: None,
                allowlist_min_margin: None,
                report_out_of_set: None,
                min_speech_ms: Some(200),
                continuous: None,
                lid_max_clip_ms: None,
                lid_gate_max_wait_ms: Some(300),
                timing: None,
                tts_exclusion: Some(true),
                endpoint: None,
                api_key: None,
                timeout_ms: None,
            }),
            vad,
            ..Default::default()
        },
        Arc::new(registry),
    )
    .unwrap()
}

struct CountingLidTestFactory {
    stt_bytes: Arc<Mutex<usize>>,
    lid_calls: Arc<AtomicUsize>,
    lid_sleep_ms: u64,
    lid_languages: Vec<String>,
}

impl VendorFactory for CountingLidTestFactory {
    fn create_stt(
        &self,
        config: &SttConfig,
    ) -> node_webrtc_rust_speech::SpeechResult<Box<dyn SttProvider>> {
        if config.provider == SttVendor::Mock {
            Ok(Box::new(CountingStt {
                bytes: Arc::clone(&self.stt_bytes),
            }))
        } else {
            MockFactory.create_stt(config)
        }
    }

    fn create_tts(
        &self,
        config: &TtsConfig,
    ) -> node_webrtc_rust_speech::SpeechResult<Box<dyn TtsProvider>> {
        MockFactory.create_tts(config)
    }

    fn create_language_id(
        &self,
        _config: &LanguageIdConfig,
    ) -> node_webrtc_rust_speech::SpeechResult<Option<Box<dyn LanguageIdProvider>>> {
        Ok(Some(Box::new(CountingLanguageId {
            calls: Arc::clone(&self.lid_calls),
            sleep_ms: self.lid_sleep_ms,
            languages: self.lid_languages.clone(),
        })))
    }
}

fn agent_with_counting_lid(
    stt_bytes: Arc<Mutex<usize>>,
    lid_calls: Arc<AtomicUsize>,
    gate_stt: bool,
    continuous: Option<bool>,
    include_stt: bool,
    lid_languages: Vec<String>,
) -> Arc<VoiceAgent> {
    agent_with_counting_lid_allowlist(
        stt_bytes,
        lid_calls,
        gate_stt,
        continuous,
        include_stt,
        lid_languages,
        None,
    )
}

fn agent_with_counting_lid_allowlist(
    stt_bytes: Arc<Mutex<usize>>,
    lid_calls: Arc<AtomicUsize>,
    gate_stt: bool,
    continuous: Option<bool>,
    include_stt: bool,
    lid_languages: Vec<String>,
    allowlist: Option<Vec<String>>,
) -> Arc<VoiceAgent> {
    agent_with_counting_lid_timing(
        stt_bytes,
        lid_calls,
        gate_stt,
        continuous,
        include_stt,
        lid_languages,
        allowlist,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn agent_with_counting_lid_timing(
    stt_bytes: Arc<Mutex<usize>>,
    lid_calls: Arc<AtomicUsize>,
    gate_stt: bool,
    continuous: Option<bool>,
    include_stt: bool,
    lid_languages: Vec<String>,
    allowlist: Option<Vec<String>>,
    timing: Option<LanguageIdTiming>,
) -> Arc<VoiceAgent> {
    agent_with_counting_lid_timing_min(
        stt_bytes,
        lid_calls,
        gate_stt,
        continuous,
        include_stt,
        lid_languages,
        allowlist,
        timing,
        200,
        None,
    )
}

/// Same as [`agent_with_counting_lid_timing`] with an explicit LID `min_speech_ms` and optional
/// VAD `min_silence_duration_ms` override (to keep short pauses inside one utterance).
#[allow(clippy::too_many_arguments)]
fn agent_with_counting_lid_timing_min(
    stt_bytes: Arc<Mutex<usize>>,
    lid_calls: Arc<AtomicUsize>,
    gate_stt: bool,
    continuous: Option<bool>,
    include_stt: bool,
    lid_languages: Vec<String>,
    allowlist: Option<Vec<String>>,
    timing: Option<LanguageIdTiming>,
    min_speech_ms: u32,
    min_silence_ms: Option<u32>,
) -> Arc<VoiceAgent> {
    agent_with_counting_lid_gate(
        stt_bytes,
        lid_calls,
        gate_stt,
        continuous,
        include_stt,
        lid_languages,
        allowlist,
        timing,
        min_speech_ms,
        min_silence_ms,
        None,
        Some(true),
    )
}

/// Same as [`agent_with_counting_lid_timing_min`] with an explicit `lid_gate_max_wait_ms`.
#[allow(clippy::too_many_arguments)]
fn agent_with_counting_lid_gate(
    stt_bytes: Arc<Mutex<usize>>,
    lid_calls: Arc<AtomicUsize>,
    gate_stt: bool,
    continuous: Option<bool>,
    include_stt: bool,
    lid_languages: Vec<String>,
    allowlist: Option<Vec<String>>,
    timing: Option<LanguageIdTiming>,
    min_speech_ms: u32,
    min_silence_ms: Option<u32>,
    lid_gate_max_wait_ms: Option<u32>,
    tts_exclusion: Option<bool>,
) -> Arc<VoiceAgent> {
    agent_with_counting_lid_report(
        stt_bytes,
        lid_calls,
        gate_stt,
        continuous,
        include_stt,
        lid_languages,
        allowlist,
        timing,
        min_speech_ms,
        min_silence_ms,
        lid_gate_max_wait_ms,
        tts_exclusion,
        None,
    )
}

/// Same as [`agent_with_counting_lid_gate`] with an explicit `report_out_of_set`.
#[allow(clippy::too_many_arguments)]
fn agent_with_counting_lid_report(
    stt_bytes: Arc<Mutex<usize>>,
    lid_calls: Arc<AtomicUsize>,
    gate_stt: bool,
    continuous: Option<bool>,
    include_stt: bool,
    lid_languages: Vec<String>,
    allowlist: Option<Vec<String>>,
    timing: Option<LanguageIdTiming>,
    min_speech_ms: u32,
    min_silence_ms: Option<u32>,
    lid_gate_max_wait_ms: Option<u32>,
    tts_exclusion: Option<bool>,
    report_out_of_set: Option<bool>,
) -> Arc<VoiceAgent> {
    let factory = Arc::new(CountingLidTestFactory {
        stt_bytes: Arc::clone(&stt_bytes),
        lid_calls: Arc::clone(&lid_calls),
        lid_sleep_ms: 50,
        lid_languages,
    });
    let mut registry = VendorRegistry::new();
    registry.register_stt(
        SttVendor::Mock,
        Arc::clone(&factory) as Arc<dyn VendorFactory>,
    );
    registry.register_stt(SttVendor::LocalSherpa, factory);
    registry.register_tts(TtsVendor::Mock, Arc::new(MockFactory));

    let mut vad = VadConfig {
        threshold: 0.05,
        min_speech_duration_ms: 40,
        min_silence_duration_ms: 20,
        speech_pad_ms: 20,
        gate_stt,
        ..VadConfig::default()
    };
    if gate_stt {
        vad.stt_gate_hold_ms = 80;
    }
    if let Some(ms) = min_silence_ms {
        vad.min_silence_duration_ms = ms;
    }

    let config = VoiceAgentConfig {
        stt: if include_stt {
            Some(SttConfig {
                provider: SttVendor::Mock,
                model: None,
                model_path: None,
                language: Some("en".into()),
                api_key: None,
                endpoint: None,
                transport: None,
            })
        } else {
            None
        },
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
        language_id: Some(LanguageIdConfig {
            enabled: Some(true),
            model_path: Some("/fake/lid-model".into()),
            allowlist,
            allowlist_max_gap: None,
            allowlist_min_margin: None,
            report_out_of_set,
            min_speech_ms: Some(min_speech_ms),
            continuous,
            lid_max_clip_ms: None,
            lid_gate_max_wait_ms,
            timing,
            tts_exclusion,
            endpoint: None,
            api_key: None,
            timeout_ms: None,
        }),
        vad,
        ..Default::default()
    };

    VoiceAgent::new(config, Arc::new(registry)).unwrap()
}

async fn wait_for_event(
    rx: &mut tokio::sync::broadcast::Receiver<node_webrtc_rust_speech::events::SpeechEvent>,
    kind: SpeechEventKind,
) -> bool {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        while let Ok(event) = rx.try_recv() {
            if event.kind == kind {
                return true;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    false
}

async fn wait_for_user_language(
    _agent: &VoiceAgent,
    rx: &mut tokio::sync::broadcast::Receiver<node_webrtc_rust_speech::events::SpeechEvent>,
) -> bool {
    wait_for_event(rx, SpeechEventKind::UserLanguage).await
}

async fn collect_events_until_final(
    rx: &mut tokio::sync::broadcast::Receiver<node_webrtc_rust_speech::events::SpeechEvent>,
    agent: &VoiceAgent,
    silent: &[u8],
) -> Vec<node_webrtc_rust_speech::events::SpeechEvent> {
    let mut events = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        while let Ok(event) = rx.try_recv() {
            events.push(event);
            if events.last().map(|e| e.kind) == Some(SpeechEventKind::UserSpeechFinal) {
                return events;
            }
        }
        agent
            .process_inbound_pcm(Bytes::from(silent.to_vec()), 20)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    events
}

type InstantSlot = Arc<Mutex<Option<Instant>>>;

fn agent_with_timed_overlap_lid(
    stt_bytes: Arc<Mutex<usize>>,
    guard: Arc<OverlapGuard>,
    lid_sleep_ms: u64,
) -> (Arc<VoiceAgent>, InstantSlot, InstantSlot) {
    let started_at = Arc::new(Mutex::new(None));
    let ended_at = Arc::new(Mutex::new(None));
    let lid_started = Arc::clone(&started_at);
    let lid_ended = Arc::clone(&ended_at);
    let guard_c = Arc::clone(&guard);

    struct TimedOverlapLidFactory {
        stt_bytes: Arc<Mutex<usize>>,
        guard: Arc<OverlapGuard>,
        lid_sleep_ms: u64,
        started_at: Arc<Mutex<Option<Instant>>>,
        ended_at: Arc<Mutex<Option<Instant>>>,
    }

    impl VendorFactory for TimedOverlapLidFactory {
        fn create_stt(
            &self,
            config: &SttConfig,
        ) -> node_webrtc_rust_speech::SpeechResult<Box<dyn SttProvider>> {
            if config.provider == SttVendor::Mock {
                Ok(Box::new(FinalOnceStt {
                    bytes: Arc::clone(&self.stt_bytes),
                    finalized: Arc::new(Mutex::new(false)),
                    emitted: AtomicBool::new(false),
                }))
            } else {
                MockFactory.create_stt(config)
            }
        }

        fn create_tts(
            &self,
            _config: &TtsConfig,
        ) -> node_webrtc_rust_speech::SpeechResult<Box<dyn TtsProvider>> {
            Ok(Box::new(OverlapTrackingTts {
                guard: Arc::clone(&self.guard),
            }))
        }

        fn create_language_id(
            &self,
            _config: &LanguageIdConfig,
        ) -> node_webrtc_rust_speech::SpeechResult<Option<Box<dyn LanguageIdProvider>>> {
            Ok(Some(Box::new(TimedOverlapLanguageId {
                guard: Arc::clone(&self.guard),
                sleep_ms: self.lid_sleep_ms,
                started_at: Arc::clone(&self.started_at),
                ended_at: Arc::clone(&self.ended_at),
            })))
        }
    }

    let factory = Arc::new(TimedOverlapLidFactory {
        stt_bytes: Arc::clone(&stt_bytes),
        guard: guard_c,
        lid_sleep_ms,
        started_at: lid_started,
        ended_at: lid_ended,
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
    registry.register_tts(TtsVendor::Mock, factory as Arc<dyn VendorFactory>);

    let vad = VadConfig {
        threshold: 0.05,
        min_speech_duration_ms: 40,
        min_silence_duration_ms: 20,
        speech_pad_ms: 20,
        gate_stt: true,
        stt_gate_hold_ms: 80,
        stt_listen_timeout_ms: 60_000,
        ..VadConfig::default()
    };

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
        language_id: Some(LanguageIdConfig {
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
        }),
        vad,
        ..Default::default()
    };

    (
        VoiceAgent::new(config, Arc::new(registry)).unwrap(),
        started_at,
        ended_at,
    )
}

async fn wait_for_user_language_with_pcm(
    agent: &VoiceAgent,
    rx: &mut tokio::sync::broadcast::Receiver<node_webrtc_rust_speech::events::SpeechEvent>,
    silent: &[u8],
) -> bool {
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        drive_silent_frames(agent, silent, 5).await;
        if wait_for_user_language(agent, rx).await {
            return true;
        }
    }
    false
}

async fn drive_loud_frames(agent: &VoiceAgent, loud: &[u8], count: usize) {
    for _ in 0..count {
        agent
            .process_inbound_pcm(Bytes::from(loud.to_vec()), 20)
            .await
            .unwrap();
    }
}

async fn drive_silent_frames(agent: &VoiceAgent, silent: &[u8], count: usize) {
    for _ in 0..count {
        agent
            .process_inbound_pcm(Bytes::from(silent.to_vec()), 20)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn language_id_runs_once_per_utterance_by_default() {
    let stt_bytes = Arc::new(Mutex::new(0_usize));
    let lid_calls = Arc::new(AtomicUsize::new(0));
    // gate_stt off so VAD closes utterances without waiting for mock STT finals.
    let agent = agent_with_counting_lid(
        Arc::clone(&stt_bytes),
        Arc::clone(&lid_calls),
        false,
        None,
        false,
        vec!["en".into(), "de".into()],
    );
    let mut rx = agent.subscribe_events();

    let writer: node_webrtc_rust_speech::PcmWriter = Arc::new(|_pcm, _ms| Ok(()));
    agent.attach(Arc::new(|| Ok(None)), writer).await.unwrap();
    agent.start(None).await.unwrap();

    let loud = loud_stereo_frame();
    let silent = silent_stereo_frame();

    // Utterance A: buffer past min_speech_ms, then keep speaking — no mid-utterance identify.
    drive_loud_frames(&agent, &loud, 12).await;
    assert!(
        wait_for_event(&mut rx, SpeechEventKind::UserSpeakingStart).await,
        "expected user_speaking_start for utterance A"
    );

    drive_loud_frames(&agent, &loud, 80).await;
    assert_eq!(
        lid_calls.load(Ordering::SeqCst),
        0,
        "default mode must not identify during speech before speaking_end"
    );

    drive_silent_frames(&agent, &silent, 12).await;
    assert!(
        wait_for_user_language(&agent, &mut rx).await,
        "expected user_language after speaking_end for utterance A"
    );
    assert_eq!(
        lid_calls.load(Ordering::SeqCst),
        1,
        "default mode must identify exactly once per utterance at hang-up"
    );

    // Silence long enough for VAD SpeechEnd before the next SpeechStart (new utterance).
    drive_silent_frames(&agent, &silent, 12).await;

    assert_eq!(
        lid_calls.load(Ordering::SeqCst),
        1,
        "silence between utterances must not start a second identify"
    );

    // Utterance B: new turn.
    drive_loud_frames(&agent, &loud, 12).await;
    assert!(
        wait_for_event(&mut rx, SpeechEventKind::UserSpeakingStart).await,
        "expected user_speaking_start for utterance B"
    );
    drive_silent_frames(&agent, &silent, 12).await;
    assert!(
        wait_for_user_language(&agent, &mut rx).await,
        "expected user_language for utterance B"
    );
    assert_eq!(
        lid_calls.load(Ordering::SeqCst),
        2,
        "new utterance should start a second identify"
    );

    agent.stop().await.unwrap();
}

#[tokio::test]
async fn continuous_language_id_rechecks_during_long_utterance() {
    let stt_bytes = Arc::new(Mutex::new(0_usize));
    let lid_calls = Arc::new(AtomicUsize::new(0));
    let agent = agent_with_counting_lid(
        Arc::clone(&stt_bytes),
        Arc::clone(&lid_calls),
        true,
        Some(true),
        true,
        vec!["en".into()],
    );
    let mut rx = agent.subscribe_events();

    let writer: node_webrtc_rust_speech::PcmWriter = Arc::new(|_pcm, _ms| Ok(()));
    agent.attach(Arc::new(|| Ok(None)), writer).await.unwrap();
    agent.start(None).await.unwrap();

    let loud = loud_stereo_frame();

    drive_loud_frames(&agent, &loud, 12).await;
    assert!(
        wait_for_user_language(&agent, &mut rx).await,
        "expected first user_language in continuous mode"
    );

    // Keep speaking through a second min_speech_ms window after first identify completes.
    drive_loud_frames(&agent, &loud, 80).await;

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && lid_calls.load(Ordering::SeqCst) < 2 {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        lid_calls.load(Ordering::SeqCst) > 1,
        "continuous mode should identify more than once during one long utterance"
    );

    agent.stop().await.unwrap();
}

#[tokio::test]
async fn hangup_does_not_start_second_identify_after_inbound_lid() {
    let stt_bytes = Arc::new(Mutex::new(0_usize));
    let lid_calls = Arc::new(AtomicUsize::new(0));
    let agent = agent_with_counting_lid(
        Arc::clone(&stt_bytes),
        Arc::clone(&lid_calls),
        false,
        None,
        false,
        vec!["en".into()],
    );
    let mut rx = agent.subscribe_events();

    let writer: node_webrtc_rust_speech::PcmWriter = Arc::new(|_pcm, _ms| Ok(()));
    agent.attach(Arc::new(|| Ok(None)), writer).await.unwrap();
    agent.start(None).await.unwrap();

    let loud = loud_stereo_frame();
    let silent = silent_stereo_frame();

    // Buffer past min_speech_ms=200 — default mode does not spawn identify mid-utterance.
    for _ in 0..12 {
        agent
            .process_inbound_pcm(Bytes::from(loud.clone()), 20)
            .await
            .unwrap();
    }
    assert_eq!(
        lid_calls.load(Ordering::SeqCst),
        0,
        "default mode must not identify at minSpeechMs while user is still speaking"
    );

    // TTS starts — speaking_end identify must defer, not overlap or double-spawn.
    agent
        .send_text_to_tts_with_options(
            &unique_text("one two three"),
            SendTextToTtsOptions {
                non_blocking: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();

    for _ in 0..5 {
        agent
            .process_inbound_pcm(Bytes::from(silent.clone()), 20)
            .await
            .unwrap();
    }

    assert_eq!(
        lid_calls.load(Ordering::SeqCst),
        0,
        "hang-up identify must defer while TTS is active"
    );

    agent.wait_tts_playback_idle().await.unwrap();

    let lang_deadline = Instant::now() + Duration::from_secs(3);
    let mut saw_user_language = false;
    while Instant::now() < lang_deadline {
        while let Ok(event) = rx.try_recv() {
            if event.kind == SpeechEventKind::UserLanguage {
                assert_eq!(event.language.as_deref(), Some("en"));
                saw_user_language = true;
                break;
            }
        }
        if saw_user_language {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        saw_user_language,
        "expected user_language from deferred speaking_end identify"
    );
    assert_eq!(
        lid_calls.load(Ordering::SeqCst),
        1,
        "speaking_end must yield exactly one identify after TTS idle"
    );

    agent.stop().await.unwrap();
}

#[tokio::test]
async fn short_utterance_still_gets_user_language_after_tts_idle() {
    let stt_bytes = Arc::new(Mutex::new(0_usize));
    let lid_calls = Arc::new(AtomicUsize::new(0));
    // gate_stt off so VAD emits user_speaking_end without waiting for mock STT finals.
    let agent = agent_with_counting_lid(
        Arc::clone(&stt_bytes),
        Arc::clone(&lid_calls),
        false,
        None,
        false,
        vec!["en".into()],
    );
    let mut rx = agent.subscribe_events();

    let writer: node_webrtc_rust_speech::PcmWriter = Arc::new(|_pcm, _ms| Ok(()));
    agent.attach(Arc::new(|| Ok(None)), writer).await.unwrap();
    agent.start(None).await.unwrap();

    let loud = loud_stereo_frame();
    let silent = silent_stereo_frame();

    // VAD speech start only — below min_speech_ms=200 for inbound LID.
    for _ in 0..3 {
        agent
            .process_inbound_pcm(Bytes::from(loud.clone()), 20)
            .await
            .unwrap();
    }

    agent
        .send_text_to_tts_with_options(
            &unique_text("one two three"),
            SendTextToTtsOptions {
                non_blocking: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();

    for _ in 0..5 {
        agent
            .process_inbound_pcm(Bytes::from(silent.clone()), 20)
            .await
            .unwrap();
    }

    agent.wait_tts_playback_idle().await.unwrap();

    let lang_deadline = Instant::now() + Duration::from_secs(3);
    let mut saw_user_language = false;
    while Instant::now() < lang_deadline {
        while let Ok(event) = rx.try_recv() {
            if event.kind == SpeechEventKind::UserLanguage {
                assert_eq!(event.language.as_deref(), Some("en"));
                saw_user_language = true;
                break;
            }
        }
        if saw_user_language {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        saw_user_language,
        "short utterance should get user_language after deferred hang-up identify"
    );
    assert_eq!(
        lid_calls.load(Ordering::SeqCst),
        1,
        "short utterance should run exactly one identify after TTS idle"
    );

    agent.stop().await.unwrap();
}

#[tokio::test]
async fn default_lid_completes_before_user_speech_final() {
    let agent = agent_with_final_once_stt(250);
    let mut rx = agent.subscribe_events();

    let writer: node_webrtc_rust_speech::PcmWriter = Arc::new(|_pcm, _ms| Ok(()));
    agent.attach(Arc::new(|| Ok(None)), writer).await.unwrap();
    agent.start(None).await.unwrap();

    let loud = loud_stereo_frame();
    let silent = silent_stereo_frame();

    drive_loud_frames(&agent, &loud, 12).await;
    let events = collect_events_until_final(&mut rx, &agent, &silent).await;

    let lang_idx = events
        .iter()
        .position(|e| e.kind == SpeechEventKind::UserLanguage);
    let end_idx = events
        .iter()
        .position(|e| e.kind == SpeechEventKind::UserSpeakingEnd);
    let final_idx = events
        .iter()
        .position(|e| e.kind == SpeechEventKind::UserSpeechFinal);

    assert!(lang_idx.is_some(), "expected user_language");
    assert!(end_idx.is_some(), "expected user_speaking_end");
    assert!(final_idx.is_some(), "expected user_speech_final");
    assert!(
        lang_idx.unwrap() < end_idx.unwrap(),
        "user_language must precede user_speaking_end"
    );
    assert!(
        end_idx.unwrap() + 1 == final_idx.unwrap(),
        "user_speaking_end must immediately precede user_speech_final"
    );

    agent.stop().await.unwrap();
}

#[tokio::test]
async fn detached_speak_after_final_never_overlaps_lid() {
    let stt_bytes = Arc::new(Mutex::new(0_usize));
    let guard = Arc::new(OverlapGuard {
        lid_in_flight: AtomicUsize::new(0),
        tts_in_flight: AtomicUsize::new(0),
        violated: AtomicBool::new(false),
    });
    let (agent, _lid_start, lid_end) =
        agent_with_timed_overlap_lid(Arc::clone(&stt_bytes), Arc::clone(&guard), 300);
    let mut rx = agent.subscribe_events();

    let writer: node_webrtc_rust_speech::PcmWriter = Arc::new(|_pcm, _ms| Ok(()));
    agent.attach(Arc::new(|| Ok(None)), writer).await.unwrap();
    agent.start(None).await.unwrap();

    let loud = loud_stereo_frame();
    let silent = silent_stereo_frame();

    drive_loud_frames(&agent, &loud, 12).await;
    drive_silent_frames(&agent, &silent, 40).await;
    assert!(
        wait_for_event(&mut rx, SpeechEventKind::UserSpeechFinal).await,
        "expected user_speech_final before detached speak"
    );

    let agent_spawn = Arc::clone(&agent);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        agent_spawn
            .send_text_to_tts_with_options(
                "echo. one two three",
                SendTextToTtsOptions {
                    non_blocking: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    });

    agent.wait_tts_playback_idle().await.unwrap();

    assert!(
        !guard.violated.load(Ordering::SeqCst),
        "detached speak after final must not overlap LID"
    );
    assert!(
        lid_end.lock().unwrap().is_some(),
        "LID should have completed"
    );

    agent.stop().await.unwrap();
}

#[tokio::test]
async fn tts_active_at_speech_end_defers_lid_to_drain() {
    let stt_bytes = Arc::new(Mutex::new(0_usize));
    let guard = Arc::new(OverlapGuard {
        lid_in_flight: AtomicUsize::new(0),
        tts_in_flight: AtomicUsize::new(0),
        violated: AtomicBool::new(false),
    });
    let agent = agent_with_overlap_tracking_lid(Arc::clone(&stt_bytes), Arc::clone(&guard));
    let mut rx = agent.subscribe_events();

    let writer: node_webrtc_rust_speech::PcmWriter = Arc::new(|_pcm, _ms| Ok(()));
    agent.attach(Arc::new(|| Ok(None)), writer).await.unwrap();
    agent.start(None).await.unwrap();

    let loud = loud_stereo_frame();
    let silent = silent_stereo_frame();

    agent
        .send_text_to_tts_with_options(
            "this is a longer agent preface to keep playback active across user speech end",
            SendTextToTtsOptions {
                non_blocking: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();

    drive_loud_frames(&agent, &loud, 8).await;
    drive_silent_frames(&agent, &silent, 40).await;

    agent.wait_tts_playback_idle().await.unwrap();

    assert!(
        !guard.violated.load(Ordering::SeqCst),
        "deferred LID after TTS drain must not overlap synthesis"
    );
    assert!(
        wait_for_user_language_with_pcm(&agent, &mut rx, &silent).await,
        "expected user_language after deferred identify when TTS was active at SpeechEnd"
    );

    agent.stop().await.unwrap();
}

struct FailingLidFactory {
    stt_bytes: Arc<Mutex<usize>>,
}

impl VendorFactory for FailingLidFactory {
    fn create_stt(
        &self,
        config: &SttConfig,
    ) -> node_webrtc_rust_speech::SpeechResult<Box<dyn SttProvider>> {
        if config.provider == SttVendor::Mock {
            Ok(Box::new(FinalOnceStt {
                bytes: Arc::clone(&self.stt_bytes),
                finalized: Arc::new(Mutex::new(false)),
                emitted: AtomicBool::new(false),
            }))
        } else {
            MockFactory.create_stt(config)
        }
    }

    fn create_tts(
        &self,
        config: &TtsConfig,
    ) -> node_webrtc_rust_speech::SpeechResult<Box<dyn TtsProvider>> {
        MockFactory.create_tts(config)
    }

    fn create_language_id(
        &self,
        _config: &LanguageIdConfig,
    ) -> node_webrtc_rust_speech::SpeechResult<Option<Box<dyn LanguageIdProvider>>> {
        Ok(Some(Box::new(FailingLanguageId)))
    }
}

#[tokio::test]
async fn lid_error_does_not_block_final() {
    let stt_bytes = Arc::new(Mutex::new(0_usize));
    let factory = Arc::new(FailingLidFactory {
        stt_bytes: Arc::clone(&stt_bytes),
    });
    let mut registry = VendorRegistry::new();
    registry.register_stt(
        SttVendor::Mock,
        Arc::clone(&factory) as Arc<dyn VendorFactory>,
    );
    registry.register_stt(SttVendor::LocalSherpa, factory);
    registry.register_tts(TtsVendor::Mock, Arc::new(MockFactory));

    let vad = VadConfig {
        threshold: 0.05,
        min_speech_duration_ms: 40,
        min_silence_duration_ms: 20,
        speech_pad_ms: 20,
        gate_stt: true,
        stt_gate_hold_ms: 80,
        ..VadConfig::default()
    };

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
        language_id: Some(LanguageIdConfig {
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
        }),
        vad,
        ..Default::default()
    };

    let agent = VoiceAgent::new(config, Arc::new(registry)).unwrap();
    let mut rx = agent.subscribe_events();

    let writer: node_webrtc_rust_speech::PcmWriter = Arc::new(|_pcm, _ms| Ok(()));
    agent.attach(Arc::new(|| Ok(None)), writer).await.unwrap();
    agent.start(None).await.unwrap();

    let loud = loud_stereo_frame();
    let silent = silent_stereo_frame();

    drive_loud_frames(&agent, &loud, 12).await;
    let events = collect_events_until_final(&mut rx, &agent, &silent).await;

    assert!(
        events
            .iter()
            .any(|e| e.kind == SpeechEventKind::UserSpeechFinal),
        "expected user_speech_final despite LID error"
    );
    assert!(
        !events
            .iter()
            .any(|e| e.kind == SpeechEventKind::UserLanguage),
        "LID error must not emit user_language"
    );

    agent.stop().await.unwrap();
}

#[tokio::test]
async fn tts_synthesis_waits_for_in_flight_lid() {
    let stt_bytes = Arc::new(Mutex::new(0_usize));
    let guard = Arc::new(OverlapGuard {
        lid_in_flight: AtomicUsize::new(0),
        tts_in_flight: AtomicUsize::new(0),
        violated: AtomicBool::new(false),
    });
    let started_at = Arc::new(Mutex::new(None));
    let ended_at = Arc::new(Mutex::new(None));

    struct TimedOverlapLidFactory {
        stt_bytes: Arc<Mutex<usize>>,
        guard: Arc<OverlapGuard>,
        lid_sleep_ms: u64,
        started_at: Arc<Mutex<Option<Instant>>>,
        ended_at: Arc<Mutex<Option<Instant>>>,
    }

    impl VendorFactory for TimedOverlapLidFactory {
        fn create_stt(
            &self,
            config: &SttConfig,
        ) -> node_webrtc_rust_speech::SpeechResult<Box<dyn SttProvider>> {
            if config.provider == SttVendor::Mock {
                Ok(Box::new(FinalOnceStt {
                    bytes: Arc::clone(&self.stt_bytes),
                    finalized: Arc::new(Mutex::new(false)),
                    emitted: AtomicBool::new(false),
                }))
            } else {
                MockFactory.create_stt(config)
            }
        }

        fn create_tts(
            &self,
            _config: &TtsConfig,
        ) -> node_webrtc_rust_speech::SpeechResult<Box<dyn TtsProvider>> {
            Ok(Box::new(OverlapTrackingTts {
                guard: Arc::clone(&self.guard),
            }))
        }

        fn create_language_id(
            &self,
            _config: &LanguageIdConfig,
        ) -> node_webrtc_rust_speech::SpeechResult<Option<Box<dyn LanguageIdProvider>>> {
            Ok(Some(Box::new(TimedOverlapLanguageId {
                guard: Arc::clone(&self.guard),
                sleep_ms: self.lid_sleep_ms,
                started_at: Arc::clone(&self.started_at),
                ended_at: Arc::clone(&self.ended_at),
            })))
        }
    }

    let factory = Arc::new(TimedOverlapLidFactory {
        stt_bytes: Arc::clone(&stt_bytes),
        guard: Arc::clone(&guard),
        lid_sleep_ms: 300,
        started_at: Arc::clone(&started_at),
        ended_at: Arc::clone(&ended_at),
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
    registry.register_tts(TtsVendor::Mock, factory as Arc<dyn VendorFactory>);

    let vad = VadConfig {
        threshold: 0.05,
        min_speech_duration_ms: 40,
        min_silence_duration_ms: 20,
        speech_pad_ms: 20,
        gate_stt: true,
        stt_gate_hold_ms: 80,
        stt_listen_timeout_ms: 60_000,
        ..VadConfig::default()
    };

    let agent = VoiceAgent::new(
        VoiceAgentConfig {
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
            language_id: Some(LanguageIdConfig {
                enabled: Some(true),
                model_path: Some("/fake/lid-model".into()),
                allowlist: None,
                allowlist_max_gap: None,
                allowlist_min_margin: None,
                report_out_of_set: None,
                min_speech_ms: Some(200),
                continuous: Some(true),
                lid_max_clip_ms: None,
                lid_gate_max_wait_ms: None,
                timing: None,
                tts_exclusion: Some(true),
                endpoint: None,
                api_key: None,
                timeout_ms: None,
            }),
            vad,
            ..Default::default()
        },
        Arc::new(registry),
    )
    .unwrap();

    let writer: node_webrtc_rust_speech::PcmWriter = Arc::new(|_pcm, _ms| Ok(()));
    agent.attach(Arc::new(|| Ok(None)), writer).await.unwrap();
    agent.start(None).await.unwrap();

    let loud = loud_stereo_frame();
    drive_loud_frames(&agent, &loud, 15).await;

    let lid_started_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < lid_started_deadline && started_at.lock().unwrap().is_none() {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        started_at.lock().unwrap().is_some(),
        "continuous LID should start mid-utterance"
    );

    agent
        .send_text_to_tts_with_options(
            "during lid",
            SendTextToTtsOptions {
                non_blocking: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();

    agent.wait_tts_playback_idle().await.unwrap();

    assert!(
        !guard.violated.load(Ordering::SeqCst),
        "TTS synthesis must wait for in-flight continuous LID"
    );
    let lid_done_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < lid_done_deadline && ended_at.lock().unwrap().is_none() {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        ended_at.lock().unwrap().is_some(),
        "continuous LID identify should complete"
    );

    agent.stop().await.unwrap();
}

#[tokio::test]
async fn lid_gate_bound_never_fires_with_mock() {
    let agent = agent_with_final_once_stt(200);
    let mut rx = agent.subscribe_events();

    let writer: node_webrtc_rust_speech::PcmWriter = Arc::new(|_pcm, _ms| Ok(()));
    agent.attach(Arc::new(|| Ok(None)), writer).await.unwrap();
    agent.start(None).await.unwrap();

    let loud = loud_stereo_frame();
    let silent = silent_stereo_frame();

    drive_loud_frames(&agent, &loud, 12).await;
    drive_silent_frames(&agent, &silent, 40).await;
    assert!(
        wait_for_event(&mut rx, SpeechEventKind::UserSpeechFinal).await,
        "expected user_speech_final after mock LID"
    );

    assert_eq!(
        agent.lid_gate_bound_hits(),
        0,
        "lid_gate_max_wait_ms bound must not fire with 200ms mock LID"
    );

    agent.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lid_gate_wakeup_is_never_lost() {
    let agent = agent_for_lid_gate_wakeup_test();
    let mut rx = agent.subscribe_events();

    let writer: node_webrtc_rust_speech::PcmWriter = Arc::new(|_pcm, _ms| Ok(()));
    agent.attach(Arc::new(|| Ok(None)), writer).await.unwrap();
    agent.start(None).await.unwrap();

    let loud = loud_stereo_frame();
    let silent = silent_stereo_frame();

    for iteration in 0..100 {
        drive_loud_frames(&agent, &loud, 12).await;
        let close_trigger = Instant::now();
        let final_deadline = close_trigger + Duration::from_millis(150);
        let mut saw_final = false;

        while Instant::now() < final_deadline {
            drive_silent_frames(&agent, &silent, 1).await;
            while let Ok(event) = rx.try_recv() {
                if event.kind == SpeechEventKind::UserSpeechFinal {
                    saw_final = true;
                    break;
                }
            }
            if saw_final {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }

        assert!(
            saw_final,
            "iteration {iteration}: user_speech_final must arrive within 150ms of close (gate bound={})",
            agent.lid_gate_bound_hits()
        );
    }

    assert_eq!(
        agent.lid_gate_bound_hits(),
        0,
        "lid_gate_max_wait_ms fault bound must never fire when LID completes promptly (hits={})",
        agent.lid_gate_bound_hits()
    );

    agent.stop().await.unwrap();
}

/// Tokio `Notify` regression mirrored by `wait_lid_identify_complete`: `enable()` before
/// `notify_waiters()` receives the completion; the agent's old check-then-`notified().await`
/// loop lost wakeups under the same ordering (see `lid_gate_wakeup_is_never_lost`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lid_gate_enable_before_notify_receives_wakeup() {
    for _ in 0..100 {
        let notify = Arc::new(Notify::new());
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        notify.notify_waiters();
        tokio::time::timeout(Duration::from_millis(50), notified.as_mut())
            .await
            .expect("enable before notify must receive the wakeup");
    }
}

struct RecordingTts {
    synthesis_started: Arc<Mutex<Option<Instant>>>,
}

#[async_trait::async_trait]
impl TtsProvider for RecordingTts {
    fn vendor_name(&self) -> &'static str {
        "recording-mock"
    }

    async fn synthesize(
        &self,
        _text: &str,
    ) -> node_webrtc_rust_speech::SpeechResult<Vec<TtsAudioChunk>> {
        *self.synthesis_started.lock().unwrap() = Some(Instant::now());
        tokio::time::sleep(Duration::from_millis(40)).await;
        Ok(vec![TtsAudioChunk {
            pcm: Bytes::from(vec![0_u8; 4800 * 4]),
            duration_ms: 100,
        }])
    }
}

#[tokio::test]
async fn remote_tts_exclusion_off_does_not_gate_final_or_tts() {
    let stt_bytes = Arc::new(Mutex::new(0_usize));
    let lid_started = Arc::new(Mutex::new(None));
    let lid_ended = Arc::new(Mutex::new(None));
    let tts_started = Arc::new(Mutex::new(None));

    struct RemoteLidFactory {
        stt_bytes: Arc<Mutex<usize>>,
        lid_started: Arc<Mutex<Option<Instant>>>,
        lid_ended: Arc<Mutex<Option<Instant>>>,
        tts_started: Arc<Mutex<Option<Instant>>>,
    }

    impl VendorFactory for RemoteLidFactory {
        fn create_stt(
            &self,
            config: &SttConfig,
        ) -> node_webrtc_rust_speech::SpeechResult<Box<dyn SttProvider>> {
            if config.provider == SttVendor::Mock {
                Ok(Box::new(FinalOnceStt {
                    bytes: Arc::clone(&self.stt_bytes),
                    finalized: Arc::new(Mutex::new(false)),
                    emitted: AtomicBool::new(false),
                }))
            } else {
                MockFactory.create_stt(config)
            }
        }

        fn create_tts(
            &self,
            _config: &TtsConfig,
        ) -> node_webrtc_rust_speech::SpeechResult<Box<dyn TtsProvider>> {
            Ok(Box::new(RecordingTts {
                synthesis_started: Arc::clone(&self.tts_started),
            }))
        }

        fn create_language_id(
            &self,
            _config: &LanguageIdConfig,
        ) -> node_webrtc_rust_speech::SpeechResult<Option<Box<dyn LanguageIdProvider>>> {
            Ok(Some(Box::new(TimedOverlapLanguageId {
                guard: Arc::new(OverlapGuard {
                    lid_in_flight: AtomicUsize::new(0),
                    tts_in_flight: AtomicUsize::new(0),
                    violated: AtomicBool::new(false),
                }),
                sleep_ms: 300,
                started_at: Arc::clone(&self.lid_started),
                ended_at: Arc::clone(&self.lid_ended),
            })))
        }
    }

    let factory = Arc::new(RemoteLidFactory {
        stt_bytes: Arc::clone(&stt_bytes),
        lid_started: Arc::clone(&lid_started),
        lid_ended: Arc::clone(&lid_ended),
        tts_started: Arc::clone(&tts_started),
    });
    let mut registry = VendorRegistry::new();
    registry.register_stt(
        SttVendor::Mock,
        Arc::clone(&factory) as Arc<dyn VendorFactory>,
    );
    registry.register_tts(
        TtsVendor::Mock,
        Arc::clone(&factory) as Arc<dyn VendorFactory>,
    );
    registry.register_stt(SttVendor::LocalSherpa, factory);

    let vad = VadConfig {
        threshold: 0.05,
        min_speech_duration_ms: 40,
        min_silence_duration_ms: 20,
        speech_pad_ms: 20,
        gate_stt: true,
        stt_gate_hold_ms: 80,
        stt_listen_timeout_ms: 60_000,
        ..VadConfig::default()
    };

    let agent = VoiceAgent::new(
        VoiceAgentConfig {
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
            language_id: Some(LanguageIdConfig {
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
                tts_exclusion: Some(false),
                endpoint: None,
                api_key: None,
                timeout_ms: None,
            }),
            vad,
            ..Default::default()
        },
        Arc::new(registry),
    )
    .unwrap();

    let mut rx = agent.subscribe_events();
    let writer: node_webrtc_rust_speech::PcmWriter = Arc::new(|_pcm, _ms| Ok(()));
    agent.attach(Arc::new(|| Ok(None)), writer).await.unwrap();
    agent.start(None).await.unwrap();

    let loud = loud_stereo_frame();
    let silent = silent_stereo_frame();
    let utterance_start = Instant::now();

    drive_loud_frames(&agent, &loud, 12).await;
    drive_silent_frames(&agent, &silent, 40).await;

    assert!(
        wait_for_event(&mut rx, SpeechEventKind::UserSpeechFinal).await,
        "expected user_speech_final without waiting for slow LID"
    );
    let final_at = Instant::now();
    assert!(
        final_at.duration_since(utterance_start) < Duration::from_millis(400),
        "final must not await 300ms mock LID when ttsExclusion is off"
    );

    agent
        .send_text_to_tts_with_options(
            "remote echo",
            SendTextToTtsOptions {
                non_blocking: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let tts_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < tts_deadline && tts_started.lock().unwrap().is_none() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        tts_started.lock().unwrap().is_some(),
        "TTS synthesis should start while LID may still be in flight"
    );

    let lid_done_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < lid_done_deadline && lid_ended.lock().unwrap().is_none() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        lid_ended.lock().unwrap().is_some(),
        "LID should complete in background"
    );
    assert!(
        tts_started.lock().unwrap().unwrap() < lid_ended.lock().unwrap().unwrap(),
        "TTS synthesis must start before LID completes when exclusion is off"
    );
    assert!(
        lid_started.lock().unwrap().is_some(),
        "LID should have started at speech end"
    );

    assert!(
        wait_for_user_language_with_pcm(&agent, &mut rx, &silent).await,
        "user_language should still arrive after background identify"
    );
    assert_eq!(
        agent.lid_gate_bound_hits(),
        0,
        "gate bound must not fire when final is not gated"
    );

    agent.stop().await.unwrap();
}

fn count_kind(
    events: &[node_webrtc_rust_speech::events::SpeechEvent],
    kind: SpeechEventKind,
) -> usize {
    events.iter().filter(|e| e.kind == kind).count()
}

fn drain_events(
    rx: &mut tokio::sync::broadcast::Receiver<node_webrtc_rust_speech::events::SpeechEvent>,
) -> Vec<node_webrtc_rust_speech::events::SpeechEvent> {
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    events
}

#[tokio::test]
async fn short_utterance_emits_language_id_skipped_too_short_before_final() {
    let agent = agent_with_final_once_stt(50);
    let mut rx = agent.subscribe_events();

    let writer: node_webrtc_rust_speech::PcmWriter = Arc::new(|_pcm, _ms| Ok(()));
    agent.attach(Arc::new(|| Ok(None)), writer).await.unwrap();
    agent.start(None).await.unwrap();

    let loud = loud_stereo_frame();
    let silent = silent_stereo_frame();

    // Below min_speech_ms=200: no identify is started.
    drive_loud_frames(&agent, &loud, 3).await;
    let mut events = collect_events_until_final(&mut rx, &agent, &silent).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    events.extend(drain_events(&mut rx));

    assert_eq!(
        count_kind(&events, SpeechEventKind::LanguageIdSkipped),
        1,
        "exactly one language_id_skipped per short utterance"
    );
    assert_eq!(count_kind(&events, SpeechEventKind::UserLanguage), 0);
    let skipped_idx = events
        .iter()
        .position(|e| e.kind == SpeechEventKind::LanguageIdSkipped)
        .unwrap();
    let skipped = &events[skipped_idx];
    assert_eq!(skipped.reason.as_deref(), Some("too_short"));
    let speech_ms = skipped.speech_ms.expect("speech_ms");
    assert!(speech_ms > 0 && speech_ms < 200, "speech_ms={speech_ms}");
    assert!(skipped.utterance_id.is_some());
    assert!(skipped.text.is_none());
    let end_idx = events
        .iter()
        .position(|e| e.kind == SpeechEventKind::UserSpeakingEnd)
        .expect("user_speaking_end");
    let final_idx = events
        .iter()
        .position(|e| e.kind == SpeechEventKind::UserSpeechFinal)
        .expect("user_speech_final");
    assert!(
        skipped_idx < end_idx,
        "skipped must precede user_speaking_end"
    );
    assert!(
        skipped_idx < final_idx,
        "skipped must precede user_speech_final"
    );

    agent.stop().await.unwrap();
}

#[tokio::test]
async fn long_utterance_does_not_emit_language_id_skipped() {
    let agent = agent_with_final_once_stt(50);
    let mut rx = agent.subscribe_events();

    let writer: node_webrtc_rust_speech::PcmWriter = Arc::new(|_pcm, _ms| Ok(()));
    agent.attach(Arc::new(|| Ok(None)), writer).await.unwrap();
    agent.start(None).await.unwrap();

    let loud = loud_stereo_frame();
    let silent = silent_stereo_frame();

    drive_loud_frames(&agent, &loud, 12).await;
    let mut events = collect_events_until_final(&mut rx, &agent, &silent).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    events.extend(drain_events(&mut rx));

    assert_eq!(count_kind(&events, SpeechEventKind::UserLanguage), 1);
    assert_eq!(count_kind(&events, SpeechEventKind::LanguageIdSkipped), 0);

    agent.stop().await.unwrap();
}

#[tokio::test]
async fn continuous_short_utterance_emits_language_id_skipped_too_short() {
    let stt_bytes = Arc::new(Mutex::new(0_usize));
    let lid_calls = Arc::new(AtomicUsize::new(0));
    let agent = agent_with_counting_lid(
        Arc::clone(&stt_bytes),
        Arc::clone(&lid_calls),
        false,
        Some(true),
        false,
        vec!["en".into()],
    );
    let mut rx = agent.subscribe_events();

    let writer: node_webrtc_rust_speech::PcmWriter = Arc::new(|_pcm, _ms| Ok(()));
    agent.attach(Arc::new(|| Ok(None)), writer).await.unwrap();
    agent.start(None).await.unwrap();

    let loud = loud_stereo_frame();
    let silent = silent_stereo_frame();

    drive_loud_frames(&agent, &loud, 3).await;
    drive_silent_frames(&agent, &silent, 10).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let events = drain_events(&mut rx);

    assert_eq!(count_kind(&events, SpeechEventKind::LanguageIdSkipped), 1);
    let skipped = events
        .iter()
        .find(|e| e.kind == SpeechEventKind::LanguageIdSkipped)
        .unwrap();
    assert_eq!(skipped.reason.as_deref(), Some("too_short"));
    assert_eq!(lid_calls.load(Ordering::SeqCst), 0, "no identify may run");
    assert_eq!(count_kind(&events, SpeechEventKind::UserLanguage), 0);

    agent.stop().await.unwrap();
}

#[tokio::test]
async fn tts_active_at_speech_end_emits_language_id_skipped_deferred_tts() {
    let stt_bytes = Arc::new(Mutex::new(0_usize));
    let guard = Arc::new(OverlapGuard {
        lid_in_flight: AtomicUsize::new(0),
        tts_in_flight: AtomicUsize::new(0),
        violated: AtomicBool::new(false),
    });
    let agent = agent_with_overlap_tracking_lid(Arc::clone(&stt_bytes), Arc::clone(&guard));
    let mut rx = agent.subscribe_events();

    let writer: node_webrtc_rust_speech::PcmWriter = Arc::new(|_pcm, _ms| Ok(()));
    agent.attach(Arc::new(|| Ok(None)), writer).await.unwrap();
    agent.start(None).await.unwrap();

    let loud = loud_stereo_frame();
    let silent = silent_stereo_frame();

    agent
        .send_text_to_tts_with_options(
            "this is a longer agent preface to keep playback active across user speech end",
            SendTextToTtsOptions {
                non_blocking: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();

    drive_loud_frames(&agent, &loud, 8).await;
    drive_silent_frames(&agent, &silent, 40).await;
    agent.wait_tts_playback_idle().await.unwrap();

    // Keep every event (do not use wait_for_event, which discards what it skips).
    let mut events = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline && count_kind(&events, SpeechEventKind::UserLanguage) == 0 {
        drive_silent_frames(&agent, &silent, 5).await;
        events.extend(drain_events(&mut rx));
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    assert_eq!(
        count_kind(&events, SpeechEventKind::LanguageIdSkipped),
        1,
        "exactly one language_id_skipped for the deferred utterance"
    );
    let skipped_idx = events
        .iter()
        .position(|e| e.kind == SpeechEventKind::LanguageIdSkipped)
        .unwrap();
    assert_eq!(events[skipped_idx].reason.as_deref(), Some("deferred_tts"));
    let lang_idx = events
        .iter()
        .position(|e| e.kind == SpeechEventKind::UserLanguage)
        .expect("deferred identify still yields user_language after TTS drain");
    assert!(skipped_idx < lang_idx);

    agent.stop().await.unwrap();
}

/// Default-mode utterance with `loud_frames` of speech, then silence until idle; returns all events.
async fn run_one_utterance_events(
    agent: &VoiceAgent,
    rx: &mut tokio::sync::broadcast::Receiver<node_webrtc_rust_speech::events::SpeechEvent>,
    loud_frames: usize,
) -> Vec<node_webrtc_rust_speech::events::SpeechEvent> {
    let writer: node_webrtc_rust_speech::PcmWriter = Arc::new(|_pcm, _ms| Ok(()));
    agent.attach(Arc::new(|| Ok(None)), writer).await.unwrap();
    agent.start(None).await.unwrap();
    let loud = loud_stereo_frame();
    let silent = silent_stereo_frame();
    drive_loud_frames(agent, &loud, loud_frames).await;
    drive_silent_frames(agent, &silent, 15).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    drive_silent_frames(agent, &silent, 5).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    drain_events(rx)
}

/// Invariant: exactly one of `user_language` / `language_id_skipped` per closed utterance.
fn assert_one_first_outcome(
    events: &[node_webrtc_rust_speech::events::SpeechEvent],
) -> &node_webrtc_rust_speech::events::SpeechEvent {
    let outcomes: Vec<_> = events
        .iter()
        .filter(|e| {
            matches!(
                e.kind,
                SpeechEventKind::UserLanguage | SpeechEventKind::LanguageIdSkipped
            )
        })
        .collect();
    assert_eq!(
        outcomes.len(),
        1,
        "expected exactly one outcome: {outcomes:?}"
    );
    outcomes[0]
}

#[tokio::test]
async fn identify_returning_empty_code_emits_undetermined() {
    let agent = agent_with_counting_lid(
        Arc::new(Mutex::new(0)),
        Arc::new(AtomicUsize::new(0)),
        false,
        None,
        false,
        vec!["".into()],
    );
    let mut rx = agent.subscribe_events();
    let events = run_one_utterance_events(&agent, &mut rx, 12).await;
    let outcome = assert_one_first_outcome(&events);
    assert_eq!(outcome.kind, SpeechEventKind::LanguageIdSkipped);
    assert_eq!(outcome.reason.as_deref(), Some("undetermined"));
    assert!(outcome.speech_ms.unwrap_or(0) >= 200);
    // Identify finished before close, so the skipped event precedes user_speaking_end.
    let skipped_idx = events
        .iter()
        .position(|e| e.kind == SpeechEventKind::LanguageIdSkipped)
        .unwrap();
    let end_idx = events
        .iter()
        .position(|e| e.kind == SpeechEventKind::UserSpeakingEnd)
        .unwrap();
    assert!(skipped_idx < end_idx);
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn identify_returning_disallowed_code_emits_undetermined() {
    let agent = agent_with_counting_lid_allowlist(
        Arc::new(Mutex::new(0)),
        Arc::new(AtomicUsize::new(0)),
        false,
        None,
        false,
        vec!["de".into()],
        Some(vec!["en".into(), "fr".into()]),
    );
    let mut rx = agent.subscribe_events();
    let events = run_one_utterance_events(&agent, &mut rx, 12).await;
    let outcome = assert_one_first_outcome(&events);
    assert_eq!(outcome.kind, SpeechEventKind::LanguageIdSkipped);
    assert_eq!(outcome.reason.as_deref(), Some("undetermined"));
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn long_utterance_emits_exactly_one_user_language() {
    let agent = agent_with_counting_lid(
        Arc::new(Mutex::new(0)),
        Arc::new(AtomicUsize::new(0)),
        false,
        None,
        false,
        vec!["en".into()],
    );
    let mut rx = agent.subscribe_events();
    let events = run_one_utterance_events(&agent, &mut rx, 12).await;
    let outcome = assert_one_first_outcome(&events);
    assert_eq!(outcome.kind, SpeechEventKind::UserLanguage);
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn same_language_on_second_utterance_still_reports_first_outcome() {
    let agent = agent_with_counting_lid(
        Arc::new(Mutex::new(0)),
        Arc::new(AtomicUsize::new(0)),
        false,
        None,
        true,
        vec!["en".into()],
    );
    let mut rx = agent.subscribe_events();
    let first = run_one_utterance_events(&agent, &mut rx, 12).await;
    assert_eq!(
        assert_one_first_outcome(&first).kind,
        SpeechEventKind::UserLanguage
    );
    let loud = loud_stereo_frame();
    let silent = silent_stereo_frame();
    drive_loud_frames(&agent, &loud, 12).await;
    drive_silent_frames(&agent, &silent, 15).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    drive_silent_frames(&agent, &silent, 5).await;
    let second = drain_events(&mut rx);
    assert_eq!(
        assert_one_first_outcome(&second).kind,
        SpeechEventKind::UserLanguage
    );
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn no_audio_or_short_utterances_report_one_outcome() {
    // too_short: covered with ordering in short_utterance_emits_language_id_skipped_*; here the
    // invariant form (exactly one outcome, no user_language).
    let agent = agent_with_counting_lid(
        Arc::new(Mutex::new(0)),
        Arc::new(AtomicUsize::new(0)),
        false,
        None,
        false,
        vec!["en".into()],
    );
    let mut rx = agent.subscribe_events();
    let events = run_one_utterance_events(&agent, &mut rx, 3).await;
    let outcome = assert_one_first_outcome(&events);
    assert_eq!(outcome.reason.as_deref(), Some("too_short"));
    agent.stop().await.unwrap();
}

fn timing_agent(
    timing: Option<LanguageIdTiming>,
    continuous: Option<bool>,
    languages: Vec<String>,
    lid_calls: Arc<AtomicUsize>,
) -> Arc<VoiceAgent> {
    // No STT: VAD closes the utterance by itself (single-utterance tests).
    agent_with_counting_lid_timing(
        Arc::new(Mutex::new(0)),
        lid_calls,
        false,
        continuous,
        false,
        languages,
        None,
        timing,
    )
}

#[tokio::test]
async fn early_timing_identifies_once_before_close_for_long_utterance() {
    let lid_calls = Arc::new(AtomicUsize::new(0));
    let agent = timing_agent(
        Some(LanguageIdTiming::Early),
        None,
        vec!["en".into(), "de".into()],
        Arc::clone(&lid_calls),
    );
    let mut rx = agent.subscribe_events();
    let writer: node_webrtc_rust_speech::PcmWriter = Arc::new(|_pcm, _ms| Ok(()));
    agent.attach(Arc::new(|| Ok(None)), writer).await.unwrap();
    agent.start(None).await.unwrap();
    let loud = loud_stereo_frame();
    let silent = silent_stereo_frame();

    // Long continuous speech: well past min_speech_ms several times over.
    drive_loud_frames(&agent, &loud, 12).await;
    // user_language must arrive while the user is still speaking (early), before any close.
    assert!(
        wait_for_user_language(&agent, &mut rx).await,
        "early mode should emit user_language mid-utterance"
    );
    drive_loud_frames(&agent, &loud, 80).await;
    drive_silent_frames(&agent, &silent, 15).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    let events = drain_events(&mut rx);
    assert_eq!(
        lid_calls.load(Ordering::SeqCst),
        1,
        "early mode must identify exactly once per utterance"
    );
    // The first user_language was consumed above; nothing else for this utterance.
    assert_eq!(count_kind(&events, SpeechEventKind::UserLanguage), 0);
    assert_eq!(count_kind(&events, SpeechEventKind::LanguageIdSkipped), 0);
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn early_timing_user_language_precedes_final() {
    let lid_calls = Arc::new(AtomicUsize::new(0));
    let agent = timing_agent(
        Some(LanguageIdTiming::Early),
        None,
        vec!["en".into()],
        Arc::clone(&lid_calls),
    );
    let mut rx = agent.subscribe_events();
    let events = run_one_utterance_events(&agent, &mut rx, 12).await;
    let outcome = assert_one_first_outcome(&events);
    assert_eq!(outcome.kind, SpeechEventKind::UserLanguage);
    let lang_idx = events
        .iter()
        .position(|e| e.kind == SpeechEventKind::UserLanguage)
        .unwrap();
    let end_idx = events
        .iter()
        .position(|e| e.kind == SpeechEventKind::UserSpeakingEnd)
        .unwrap();
    assert!(lang_idx < end_idx);
    assert_eq!(lid_calls.load(Ordering::SeqCst), 1);
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn early_timing_short_utterance_emits_too_short_without_identify() {
    let lid_calls = Arc::new(AtomicUsize::new(0));
    let agent = timing_agent(
        Some(LanguageIdTiming::Early),
        None,
        vec!["en".into()],
        Arc::clone(&lid_calls),
    );
    let mut rx = agent.subscribe_events();
    let events = run_one_utterance_events(&agent, &mut rx, 3).await;
    let outcome = assert_one_first_outcome(&events);
    assert_eq!(outcome.reason.as_deref(), Some("too_short"));
    assert_eq!(lid_calls.load(Ordering::SeqCst), 0);
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn continuous_alias_matches_timing_continuous() {
    // `continuous: true` (deprecated) must behave as timing=continuous: repeated identifies.
    let lid_calls = Arc::new(AtomicUsize::new(0));
    let agent = timing_agent(None, Some(true), vec!["en".into()], Arc::clone(&lid_calls));
    let mut rx = agent.subscribe_events();
    let writer: node_webrtc_rust_speech::PcmWriter = Arc::new(|_pcm, _ms| Ok(()));
    agent.attach(Arc::new(|| Ok(None)), writer).await.unwrap();
    agent.start(None).await.unwrap();
    let loud = loud_stereo_frame();
    drive_loud_frames(&agent, &loud, 12).await;
    assert!(wait_for_user_language(&agent, &mut rx).await);
    drive_loud_frames(&agent, &loud, 80).await;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && lid_calls.load(Ordering::SeqCst) < 2 {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        lid_calls.load(Ordering::SeqCst) > 1,
        "alias must be continuous"
    );
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn explicit_timing_overrides_continuous_flag() {
    // timing=end_of_utterance wins over continuous=true: no mid-utterance identify.
    let lid_calls = Arc::new(AtomicUsize::new(0));
    let agent = timing_agent(
        Some(LanguageIdTiming::EndOfUtterance),
        Some(true),
        vec!["en".into()],
        Arc::clone(&lid_calls),
    );
    let writer: node_webrtc_rust_speech::PcmWriter = Arc::new(|_pcm, _ms| Ok(()));
    agent.attach(Arc::new(|| Ok(None)), writer).await.unwrap();
    agent.start(None).await.unwrap();
    let loud = loud_stereo_frame();
    drive_loud_frames(&agent, &loud, 40).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        lid_calls.load(Ordering::SeqCst),
        0,
        "no identify before the utterance closes"
    );
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn one_outcome_per_utterance_in_all_timings() {
    for (timing, loud_frames, expect_language) in [
        (LanguageIdTiming::EndOfUtterance, 12, true),
        (LanguageIdTiming::EndOfUtterance, 3, false),
        (LanguageIdTiming::Early, 12, true),
        (LanguageIdTiming::Early, 3, false),
        (LanguageIdTiming::Continuous, 12, true),
        (LanguageIdTiming::Continuous, 3, false),
    ] {
        let lid_calls = Arc::new(AtomicUsize::new(0));
        let agent = timing_agent(Some(timing), None, vec!["en".into()], lid_calls);
        let mut rx = agent.subscribe_events();
        let events = run_one_utterance_events(&agent, &mut rx, loud_frames).await;
        let outcome = assert_one_first_outcome(&events);
        let expected = if expect_language {
            SpeechEventKind::UserLanguage
        } else {
            SpeechEventKind::LanguageIdSkipped
        };
        assert_eq!(
            outcome.kind, expected,
            "timing={timing:?} frames={loud_frames}"
        );
        agent.stop().await.unwrap();
    }
}

/// Agent with LID `min_speech_ms` = 1500 and a VAD that keeps silences shorter than
/// `min_silence_ms` inside one utterance.
fn voiced_min_agent(
    timing: Option<LanguageIdTiming>,
    lid_calls: Arc<AtomicUsize>,
    min_silence_ms: u32,
) -> Arc<VoiceAgent> {
    agent_with_counting_lid_timing_min(
        Arc::new(Mutex::new(0)),
        lid_calls,
        false,
        None,
        false,
        vec!["en".into()],
        None,
        timing,
        1500,
        Some(min_silence_ms),
    )
}

/// Feeds `segments` (`true` = loud speech frames, `false` = silence), then silence until the VAD
/// closes the utterance; returns all events.
async fn run_segments_events(
    agent: &VoiceAgent,
    rx: &mut tokio::sync::broadcast::Receiver<node_webrtc_rust_speech::events::SpeechEvent>,
    segments: &[(bool, usize)],
) -> Vec<node_webrtc_rust_speech::events::SpeechEvent> {
    let writer: node_webrtc_rust_speech::PcmWriter = Arc::new(|_pcm, _ms| Ok(()));
    agent.attach(Arc::new(|| Ok(None)), writer).await.unwrap();
    agent.start(None).await.unwrap();
    let loud = loud_stereo_frame();
    let silent = silent_stereo_frame();
    for (voiced, frames) in segments {
        if *voiced {
            drive_loud_frames(agent, &loud, *frames).await;
        } else {
            drive_silent_frames(agent, &silent, *frames).await;
        }
    }
    // Close the utterance (well past the VAD silence window of every caller).
    drive_silent_frames(agent, &silent, 90).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    drive_silent_frames(agent, &silent, 5).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    drain_events(rx)
}

#[tokio::test]
async fn early_timing_short_speech_with_long_trailing_silence_is_too_short() {
    let lid_calls = Arc::new(AtomicUsize::new(0));
    let agent = voiced_min_agent(Some(LanguageIdTiming::Early), Arc::clone(&lid_calls), 1500);
    let mut rx = agent.subscribe_events();
    // 800 ms speech + 1200 ms trailing silence: buffer is ~2000 ms but only ~800 ms is speech.
    let events = run_segments_events(&agent, &mut rx, &[(true, 40), (false, 60)]).await;
    let outcome = assert_one_first_outcome(&events);
    assert_eq!(outcome.kind, SpeechEventKind::LanguageIdSkipped);
    assert_eq!(outcome.reason.as_deref(), Some("too_short"));
    assert_eq!(lid_calls.load(Ordering::SeqCst), 0);
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn end_of_utterance_timing_short_speech_with_trailing_silence_is_too_short() {
    let lid_calls = Arc::new(AtomicUsize::new(0));
    let agent = voiced_min_agent(None, Arc::clone(&lid_calls), 1500);
    let mut rx = agent.subscribe_events();
    let events = run_segments_events(&agent, &mut rx, &[(true, 40), (false, 60)]).await;
    let outcome = assert_one_first_outcome(&events);
    assert_eq!(outcome.kind, SpeechEventKind::LanguageIdSkipped);
    assert_eq!(outcome.reason.as_deref(), Some("too_short"));
    assert_eq!(lid_calls.load(Ordering::SeqCst), 0);
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn early_timing_identifies_once_voiced_reaches_min() {
    let lid_calls = Arc::new(AtomicUsize::new(0));
    let agent = voiced_min_agent(Some(LanguageIdTiming::Early), Arc::clone(&lid_calls), 600);
    let mut rx = agent.subscribe_events();
    let writer: node_webrtc_rust_speech::PcmWriter = Arc::new(|_pcm, _ms| Ok(()));
    agent.attach(Arc::new(|| Ok(None)), writer).await.unwrap();
    agent.start(None).await.unwrap();
    let loud = loud_stereo_frame();
    let silent = silent_stereo_frame();
    // 70 frames = 1400 ms of speech fed (< 1500 ms): no identify may have started.
    drive_loud_frames(&agent, &loud, 70).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        lid_calls.load(Ordering::SeqCst),
        0,
        "identify must not start before 1500 ms of speech was fed"
    );
    // Feed up to 1600 ms of speech in total; the threshold is crossed within this window.
    drive_loud_frames(&agent, &loud, 10).await;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && lid_calls.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(lid_calls.load(Ordering::SeqCst), 1);
    drive_silent_frames(&agent, &silent, 50).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    drive_silent_frames(&agent, &silent, 5).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let events = drain_events(&mut rx);
    assert_eq!(count_kind(&events, SpeechEventKind::UserLanguage), 1);
    assert_eq!(
        lid_calls.load(Ordering::SeqCst),
        1,
        "early mode identifies exactly once"
    );
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn pauses_between_words_count_trailing_silence_does_not() {
    // 700 ms speech + 400 ms pause + 700 ms speech: 1800 ms (gap counted) >= 1500 ms.
    let lid_calls = Arc::new(AtomicUsize::new(0));
    let agent = voiced_min_agent(None, Arc::clone(&lid_calls), 600);
    let mut rx = agent.subscribe_events();
    let events = run_segments_events(&agent, &mut rx, &[(true, 35), (false, 20), (true, 35)]).await;
    let outcome = assert_one_first_outcome(&events);
    assert_eq!(outcome.kind, SpeechEventKind::UserLanguage);
    assert_eq!(lid_calls.load(Ordering::SeqCst), 1);
    agent.stop().await.unwrap();

    // 500 + 300 + 500: 1300 ms < 1500 ms (the long trailing silence is not counted).
    let lid_calls = Arc::new(AtomicUsize::new(0));
    let agent = voiced_min_agent(None, Arc::clone(&lid_calls), 600);
    let mut rx = agent.subscribe_events();
    let events = run_segments_events(&agent, &mut rx, &[(true, 25), (false, 15), (true, 25)]).await;
    let outcome = assert_one_first_outcome(&events);
    assert_eq!(outcome.reason.as_deref(), Some("too_short"));
    assert_eq!(lid_calls.load(Ordering::SeqCst), 0);
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn early_timing_does_not_identify_during_trailing_silence() {
    let lid_calls = Arc::new(AtomicUsize::new(0));
    let agent = voiced_min_agent(Some(LanguageIdTiming::Early), Arc::clone(&lid_calls), 1500);
    let mut rx = agent.subscribe_events();
    // 1000 ms speech, then trailing silence long enough to close the utterance.
    let events = run_segments_events(&agent, &mut rx, &[(true, 50), (false, 80)]).await;
    let outcome = assert_one_first_outcome(&events);
    assert_eq!(outcome.reason.as_deref(), Some("too_short"));
    assert_eq!(lid_calls.load(Ordering::SeqCst), 0);
    agent.stop().await.unwrap();
}

fn early_allowlist_agent(
    languages: Vec<&str>,
    allowlist: Option<Vec<&str>>,
    lid_calls: Arc<AtomicUsize>,
) -> Arc<VoiceAgent> {
    agent_with_counting_lid_timing(
        Arc::new(Mutex::new(0)),
        lid_calls,
        false,
        None,
        false,
        languages.into_iter().map(String::from).collect(),
        allowlist.map(|l| l.into_iter().map(String::from).collect()),
        Some(LanguageIdTiming::Early),
    )
}

fn early_allowlist_agent_report(
    languages: Vec<&str>,
    allowlist: Vec<&str>,
    report_out_of_set: Option<bool>,
    lid_calls: Arc<AtomicUsize>,
) -> Arc<VoiceAgent> {
    agent_with_counting_lid_report(
        Arc::new(Mutex::new(0)),
        lid_calls,
        false,
        None,
        false,
        languages.into_iter().map(String::from).collect(),
        Some(allowlist.into_iter().map(String::from).collect()),
        Some(LanguageIdTiming::Early),
        200,
        None,
        None,
        Some(true),
        report_out_of_set,
    )
}

fn user_language_codes(events: &[node_webrtc_rust_speech::events::SpeechEvent]) -> Vec<String> {
    events
        .iter()
        .filter(|e| e.kind == SpeechEventKind::UserLanguage)
        .filter_map(|e| e.language.clone())
        .collect()
}

#[tokio::test]
async fn early_out_of_set_beyond_gap_runs_second_pass_at_speech_end() {
    // Early identify (mid-utterance) returns `ja`, outside {en, es} beyond the gap: no outcome
    // yet; the second identify on the end-of-utterance clip decides `es`.
    let lid_calls = Arc::new(AtomicUsize::new(0));
    let agent = early_allowlist_agent(
        vec!["ja|ja", "es|es"],
        Some(vec!["en", "es"]),
        Arc::clone(&lid_calls),
    );
    let mut rx = agent.subscribe_events();
    let events = run_one_utterance_events(&agent, &mut rx, 40).await;
    assert_eq!(
        lid_calls.load(Ordering::SeqCst),
        2,
        "early + one second pass"
    );
    let outcome = assert_one_first_outcome(&events);
    assert_eq!(outcome.kind, SpeechEventKind::UserLanguage);
    assert_eq!(user_language_codes(&events), vec!["es".to_string()]);
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn out_of_set_beyond_gap_reported_when_opted_in() {
    let lid_calls = Arc::new(AtomicUsize::new(0));
    let agent = early_allowlist_agent_report(
        vec!["de|de", "de|de", "de|de"],
        vec!["en"],
        Some(true),
        Arc::clone(&lid_calls),
    );
    let mut rx = agent.subscribe_events();
    let events = run_one_utterance_events(&agent, &mut rx, 40).await;
    let outcome = assert_one_first_outcome(&events);
    assert_eq!(outcome.kind, SpeechEventKind::UserLanguage);
    assert_eq!(user_language_codes(&events), vec!["de".to_string()]);
    assert_eq!(count_kind(&events, SpeechEventKind::LanguageIdSkipped), 0);
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn out_of_set_beyond_gap_skipped_by_default() {
    let lid_calls = Arc::new(AtomicUsize::new(0));
    let agent = early_allowlist_agent_report(
        vec!["de|de", "de|de", "de|de"],
        vec!["en"],
        None,
        Arc::clone(&lid_calls),
    );
    let mut rx = agent.subscribe_events();
    let events = run_one_utterance_events(&agent, &mut rx, 40).await;
    let outcome = assert_one_first_outcome(&events);
    assert_eq!(outcome.kind, SpeechEventKind::LanguageIdSkipped);
    assert_eq!(outcome.reason.as_deref(), Some("undetermined"));
    assert!(user_language_codes(&events).is_empty());
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn report_out_of_set_still_runs_second_pass() {
    // Early out-of-set pick `ja`; the second identify decides the allowed `es`, so the opt-in
    // does not short-circuit the second pass.
    let lid_calls = Arc::new(AtomicUsize::new(0));
    let agent = early_allowlist_agent_report(
        vec!["ja|ja", "es|es"],
        vec!["en", "es"],
        Some(true),
        Arc::clone(&lid_calls),
    );
    let mut rx = agent.subscribe_events();
    let events = run_one_utterance_events(&agent, &mut rx, 40).await;
    assert_eq!(lid_calls.load(Ordering::SeqCst), 2);
    assert_eq!(user_language_codes(&events), vec!["es".to_string()]);
    assert_one_first_outcome(&events);
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn early_in_set_runs_no_second_pass() {
    let lid_calls = Arc::new(AtomicUsize::new(0));
    let agent = early_allowlist_agent(
        vec!["es", "en"],
        Some(vec!["en", "es"]),
        Arc::clone(&lid_calls),
    );
    let mut rx = agent.subscribe_events();
    let events = run_one_utterance_events(&agent, &mut rx, 40).await;
    assert_eq!(lid_calls.load(Ordering::SeqCst), 1);
    assert_eq!(user_language_codes(&events), vec!["es".to_string()]);
    assert_one_first_outcome(&events);
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn second_pass_still_out_of_set_is_undetermined_once() {
    let lid_calls = Arc::new(AtomicUsize::new(0));
    let agent = early_allowlist_agent(
        vec!["ja|ja", "ja|ja", "ja|ja"],
        Some(vec!["en", "es"]),
        Arc::clone(&lid_calls),
    );
    let mut rx = agent.subscribe_events();
    let events = run_one_utterance_events(&agent, &mut rx, 40).await;
    assert_eq!(
        lid_calls.load(Ordering::SeqCst),
        2,
        "never more than one second pass"
    );
    let outcome = assert_one_first_outcome(&events);
    assert_eq!(outcome.kind, SpeechEventKind::LanguageIdSkipped);
    assert_eq!(outcome.reason.as_deref(), Some("undetermined"));
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn second_pass_starts_inline_when_speech_ended_during_early_identify() {
    // Short utterance: the early identify is still running when speech ends, so the second
    // pass starts from the identify task itself; still exactly one outcome. The
    // early clip is taken at frame 12; 4 more voiced frames give the second pass new audio.
    let lid_calls = Arc::new(AtomicUsize::new(0));
    let agent = early_allowlist_agent(
        vec!["ja|ja", "es|es"],
        Some(vec!["en", "es"]),
        Arc::clone(&lid_calls),
    );
    let mut rx = agent.subscribe_events();
    let events = run_one_utterance_events(&agent, &mut rx, 16).await;
    assert_eq!(lid_calls.load(Ordering::SeqCst), 2);
    assert_eq!(user_language_codes(&events), vec!["es".to_string()]);
    assert_one_first_outcome(&events);
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn early_in_set_low_margin_flipped_by_full_clip_decides_es() {
    // Real-path logits (2026-11-16): early raw `en` in the set by 0.86 (< 2.0), the
    // end-of-utterance clip clearly `es`. The summed logits decide `es`; no `en` is emitted.
    let lid_calls = Arc::new(AtomicUsize::new(0));
    let agent = early_allowlist_agent(
        vec!["en|en|en=15.142,es=14.2837", "es|es|es=22.7962,en=17.9841"],
        Some(vec!["en", "es"]),
        Arc::clone(&lid_calls),
    );
    let mut rx = agent.subscribe_events();
    let events = run_one_utterance_events(&agent, &mut rx, 40).await;
    assert_eq!(
        lid_calls.load(Ordering::SeqCst),
        2,
        "early + one second pass"
    );
    assert_eq!(user_language_codes(&events), vec!["es".to_string()]);
    assert_one_first_outcome(&events);
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn early_es_lead_survives_narrow_full_clip_en() {
    // Early restricted `es` by 0.94 (raw `ja`), full clip `en` by 0.05: replacing the early pick
    // would switch wrongly; the sum keeps `es`.
    let lid_calls = Arc::new(AtomicUsize::new(0));
    let agent = early_allowlist_agent(
        vec!["es|ja|es=14.94,en=14.00", "en|ja|en=16.37,es=16.32"],
        Some(vec!["en", "es"]),
        Arc::clone(&lid_calls),
    );
    let mut rx = agent.subscribe_events();
    let events = run_one_utterance_events(&agent, &mut rx, 40).await;
    assert_eq!(lid_calls.load(Ordering::SeqCst), 2);
    assert_eq!(user_language_codes(&events), vec!["es".to_string()]);
    assert_one_first_outcome(&events);
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn early_in_set_high_margin_runs_no_second_pass() {
    let lid_calls = Arc::new(AtomicUsize::new(0));
    let agent = early_allowlist_agent(
        vec!["es|es|es=17.0,en=14.0", "en|en|en=20.0,es=10.0"],
        Some(vec!["en", "es"]),
        Arc::clone(&lid_calls),
    );
    let mut rx = agent.subscribe_events();
    let events = run_one_utterance_events(&agent, &mut rx, 40).await;
    assert_eq!(
        lid_calls.load(Ordering::SeqCst),
        1,
        "margin 3.0 >= 2.0: no second pass"
    );
    assert_eq!(user_language_codes(&events), vec!["es".to_string()]);
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn low_margin_second_pass_without_scores_keeps_early_pick() {
    let lid_calls = Arc::new(AtomicUsize::new(0));
    let agent = early_allowlist_agent(
        vec!["es|es|es=15.0,en=14.5", "en"],
        Some(vec!["en", "es"]),
        Arc::clone(&lid_calls),
    );
    let mut rx = agent.subscribe_events();
    let events = run_one_utterance_events(&agent, &mut rx, 40).await;
    assert_eq!(lid_calls.load(Ordering::SeqCst), 2);
    assert_eq!(user_language_codes(&events), vec!["es".to_string()]);
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn low_margin_pass2_never_runs_emits_early_pick() {
    // Early `en` in the set by 0.86 (< 2.0) is held for the second pass, but the utterance ends
    // with no voiced audio after the early clip: the second pass does not run, and the held pick
    // is final (before #606's hold it was emitted at once; it must not go undetermined).
    let lid_calls = Arc::new(AtomicUsize::new(0));
    let agent = early_allowlist_agent(
        vec!["en|en|en=15.142,es=14.2837", "es|es|es=22.7962,en=17.9841"],
        Some(vec!["en", "es"]),
        Arc::clone(&lid_calls),
    );
    let mut rx = agent.subscribe_events();
    let writer: node_webrtc_rust_speech::PcmWriter = Arc::new(|_pcm, _ms| Ok(()));
    agent.attach(Arc::new(|| Ok(None)), writer).await.unwrap();
    agent.start(None).await.unwrap();
    let loud = loud_stereo_frame();
    let silent = silent_stereo_frame();
    // Voice only until the early identify takes its clip (current-thread runtime: the sleep
    // lets the spawned identify run and count before the next frame).
    for _ in 0..100 {
        if lid_calls.load(Ordering::SeqCst) > 0 {
            break;
        }
        drive_loud_frames(&agent, &loud, 1).await;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        lid_calls.load(Ordering::SeqCst),
        1,
        "early identify started"
    );
    drive_silent_frames(&agent, &silent, 15).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    drive_silent_frames(&agent, &silent, 5).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let events = drain_events(&mut rx);
    assert_eq!(lid_calls.load(Ordering::SeqCst), 1, "no second identify");
    assert_eq!(user_language_codes(&events), vec!["en".to_string()]);
    assert_one_first_outcome(&events);
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn low_margin_gate_expiry_emits_early_pick_once() {
    // Early `en` (margin 0.86) is held; the second pass takes 1500 ms, past the 300 ms LID gate.
    // The early pick is final at the gate release, before `user_speaking_end`; the late
    // second-pass `es` neither re-emits nor flips it.
    let lid_calls = Arc::new(AtomicUsize::new(0));
    let agent = agent_with_counting_lid_gate(
        Arc::new(Mutex::new(0)),
        Arc::clone(&lid_calls),
        false,
        None,
        false,
        vec![
            "en|en|en=15.142,es=14.2837".to_string(),
            "es|es|es=22.7962,en=17.9841@1500".to_string(),
        ],
        Some(vec!["en".to_string(), "es".to_string()]),
        Some(LanguageIdTiming::Early),
        200,
        None,
        Some(300),
        Some(true),
    );
    let mut rx = agent.subscribe_events();
    let mut events = run_one_utterance_events(&agent, &mut rx, 40).await;
    assert_eq!(
        lid_calls.load(Ordering::SeqCst),
        2,
        "the second pass started"
    );
    assert!(agent.lid_gate_bound_hits() >= 1, "the LID gate expired");
    assert_eq!(user_language_codes(&events), vec!["en".to_string()]);
    let lang_at = events
        .iter()
        .position(|e| e.kind == SpeechEventKind::UserLanguage)
        .expect("user_language");
    let end_at = events
        .iter()
        .position(|e| e.kind == SpeechEventKind::UserSpeakingEnd)
        .expect("user_speaking_end");
    assert!(
        lang_at < end_at,
        "early pick emitted no later than the gate release"
    );
    // Let the slow second pass finish: no second outcome, no flip.
    tokio::time::sleep(Duration::from_millis(1800)).await;
    events.extend(drain_events(&mut rx));
    assert_eq!(user_language_codes(&events), vec!["en".to_string()]);
    assert_one_first_outcome(&events);
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn low_margin_gate_off_second_pass_decides_after_speaking_end() {
    // Staging shape (SPEECH_POOL_MODE, cluster TTS): the LID gate is off, so the utterance
    // closes without waiting; the held low-margin `en` is decided by the 600 ms second pass,
    // which reports `es` after `user_speaking_end`. No early `en` is emitted.
    let lid_calls = Arc::new(AtomicUsize::new(0));
    let agent = agent_with_counting_lid_gate(
        Arc::new(Mutex::new(0)),
        Arc::clone(&lid_calls),
        false,
        None,
        false,
        vec![
            "en|en|en=15.142,es=14.2837".to_string(),
            "es|es|es=22.7962,en=17.9841@600".to_string(),
        ],
        Some(vec!["en".to_string(), "es".to_string()]),
        Some(LanguageIdTiming::Early),
        200,
        None,
        None,
        Some(false),
    );
    let mut rx = agent.subscribe_events();
    let mut events = run_one_utterance_events(&agent, &mut rx, 40).await;
    tokio::time::sleep(Duration::from_millis(900)).await;
    events.extend(drain_events(&mut rx));
    assert_eq!(lid_calls.load(Ordering::SeqCst), 2);
    assert_eq!(user_language_codes(&events), vec!["es".to_string()]);
    let lang_at = events
        .iter()
        .position(|e| e.kind == SpeechEventKind::UserLanguage)
        .expect("user_language");
    let end_at = events
        .iter()
        .position(|e| e.kind == SpeechEventKind::UserSpeakingEnd)
        .expect("user_speaking_end");
    assert!(
        end_at < lang_at,
        "gate off: pass 2 decides after user_speaking_end"
    );
    assert_eq!(agent.lid_gate_bound_hits(), 0);
    assert_one_first_outcome(&events);
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn allowlist_without_restricted_decision_runs_one_identify() {
    // Allowlist ["xx"] maps to no model language: the provider returns its plain argmax (no
    // `raw_language`), so there is no second pass. One identify, filtered as before.
    let lid_calls = Arc::new(AtomicUsize::new(0));
    let agent = early_allowlist_agent(vec!["ja", "es"], Some(vec!["xx"]), Arc::clone(&lid_calls));
    let mut rx = agent.subscribe_events();
    let events = run_one_utterance_events(&agent, &mut rx, 40).await;
    assert_eq!(lid_calls.load(Ordering::SeqCst), 1, "no second pass");
    let outcome = assert_one_first_outcome(&events);
    assert_eq!(outcome.kind, SpeechEventKind::LanguageIdSkipped);
    assert_eq!(outcome.reason.as_deref(), Some("undetermined"));
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn allowlist_raw_language_within_gap_emits_allowed_code() {
    let lid_calls = Arc::new(AtomicUsize::new(0));
    let agent = early_allowlist_agent(
        vec!["es|el"],
        Some(vec!["en", "es"]),
        Arc::clone(&lid_calls),
    );
    let mut rx = agent.subscribe_events();
    let events = run_one_utterance_events(&agent, &mut rx, 40).await;
    assert_eq!(lid_calls.load(Ordering::SeqCst), 1);
    assert_eq!(user_language_codes(&events), vec!["es".to_string()]);
    agent.stop().await.unwrap();
}

#[tokio::test]
async fn early_without_allowlist_is_unchanged() {
    let lid_calls = Arc::new(AtomicUsize::new(0));
    let agent = early_allowlist_agent(vec!["ja", "es"], None, Arc::clone(&lid_calls));
    let mut rx = agent.subscribe_events();
    let events = run_one_utterance_events(&agent, &mut rx, 40).await;
    assert_eq!(
        lid_calls.load(Ordering::SeqCst),
        1,
        "no second pass without an allowlist"
    );
    assert_eq!(user_language_codes(&events), vec!["ja".to_string()]);
    agent.stop().await.unwrap();
}

/// Identify that starts, tells the test, then waits for a release signal (no sleep).
struct GatedLanguageId {
    started: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait::async_trait]
impl LanguageIdProvider for GatedLanguageId {
    async fn identify(
        &self,
        _pcm: Bytes,
        _sample_rate: u32,
    ) -> node_webrtc_rust_speech::SpeechResult<Option<LanguageIdResult>> {
        self.started.notify_one();
        self.release.notified().await;
        Ok(Some(LanguageIdResult {
            language: "en".into(),
            ..Default::default()
        }))
    }
}

struct GatedLidFactory {
    started: Arc<Notify>,
    release: Arc<Notify>,
}

impl VendorFactory for GatedLidFactory {
    fn create_stt(
        &self,
        config: &SttConfig,
    ) -> node_webrtc_rust_speech::SpeechResult<Box<dyn SttProvider>> {
        if config.provider == SttVendor::Mock {
            Ok(Box::new(CountingStt {
                bytes: Arc::new(Mutex::new(0)),
            }))
        } else {
            MockFactory.create_stt(config)
        }
    }

    fn create_tts(
        &self,
        config: &TtsConfig,
    ) -> node_webrtc_rust_speech::SpeechResult<Box<dyn TtsProvider>> {
        MockFactory.create_tts(config)
    }

    fn create_language_id(
        &self,
        _config: &LanguageIdConfig,
    ) -> node_webrtc_rust_speech::SpeechResult<Option<Box<dyn LanguageIdProvider>>> {
        Ok(Some(Box::new(GatedLanguageId {
            started: Arc::clone(&self.started),
            release: Arc::clone(&self.release),
        })))
    }
}

/// An agent whose identify is held by the test (`started` when it enters, `release` to finish).
/// `gate_wait_ms` is the LID gate wait, which also bounds the wait of `stop()`.
async fn gated_lid_agent(
    gate_wait_ms: Option<u32>,
) -> (
    Arc<VoiceAgent>,
    tokio::sync::broadcast::Receiver<node_webrtc_rust_speech::SpeechEvent>,
    Arc<Notify>,
    Arc<Notify>,
) {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let factory = Arc::new(GatedLidFactory {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
    });
    let mut registry = VendorRegistry::new();
    registry.register_stt(
        SttVendor::Mock,
        Arc::clone(&factory) as Arc<dyn VendorFactory>,
    );
    registry.register_stt(SttVendor::LocalSherpa, factory);
    registry.register_tts(TtsVendor::Mock, Arc::new(MockFactory));

    let vad = VadConfig {
        threshold: 0.05,
        min_speech_duration_ms: 40,
        min_silence_duration_ms: 20,
        speech_pad_ms: 20,
        gate_stt: false,
        stt_listen_timeout_ms: 400,
        ..VadConfig::default()
    };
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
        language_id: Some(LanguageIdConfig {
            enabled: Some(true),
            model_path: Some("/fake/lid-model".into()),
            allowlist: None,
            allowlist_max_gap: None,
            allowlist_min_margin: None,
            report_out_of_set: None,
            min_speech_ms: Some(200),
            continuous: None,
            lid_max_clip_ms: None,
            lid_gate_max_wait_ms: gate_wait_ms,
            timing: None,
            tts_exclusion: Some(true),
            endpoint: None,
            api_key: None,
            timeout_ms: None,
        }),
        vad,
        ..Default::default()
    };
    let agent = VoiceAgent::new(config, Arc::new(registry)).unwrap();
    let rx = agent.subscribe_events();
    let writer: node_webrtc_rust_speech::PcmWriter = Arc::new(|_pcm, _ms| Ok(()));
    agent.attach(Arc::new(|| Ok(None)), writer).await.unwrap();
    agent.start(None).await.unwrap();
    (agent, rx, started, release)
}

/// One utterance, then silence until its identify has entered the fake (which holds it).
async fn speak_until_identify_held(agent: &VoiceAgent, started: &Notify) {
    let loud = loud_stereo_frame();
    let silent = silent_stereo_frame();
    drive_loud_frames(agent, &loud, 16).await;
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        drive_silent_frames(agent, &silent, 5).await;
        if tokio::time::timeout(Duration::from_millis(50), started.notified())
            .await
            .is_ok()
        {
            return;
        }
    }
    panic!("identify never started");
}

/// The first utterance id and the utterance ids of every `user_language` received so far.
fn take_languages(
    rx: &mut tokio::sync::broadcast::Receiver<node_webrtc_rust_speech::SpeechEvent>,
    utterance_id: &mut Option<String>,
    languages: &mut Vec<Option<String>>,
) {
    while let Ok(event) = rx.try_recv() {
        match event.kind {
            SpeechEventKind::UserSpeakingStart if utterance_id.is_none() => {
                *utterance_id = event.utterance_id.clone();
            }
            SpeechEventKind::UserLanguage => languages.push(event.utterance_id.clone()),
            _ => {}
        }
    }
}

/// `stop()` waits for the identify of the open utterance (released while it waits): its
/// language event is in the stream before `stop()` returns, once, with the utterance's id.
#[tokio::test]
async fn stop_emits_the_language_result_of_the_open_utterance_before_it_returns() {
    let (agent, mut rx, started, release) = gated_lid_agent(None).await;
    speak_until_identify_held(&agent, &started).await;

    let hook_release = Arc::clone(&release);
    agent.set_stop_lid_wait_hook(Some(Arc::new(move || hook_release.notify_one())));
    agent.stop().await.unwrap();

    let (mut utterance_id, mut languages) = (None, Vec::new());
    take_languages(&mut rx, &mut utterance_id, &mut languages);
    assert!(utterance_id.is_some(), "no user_speaking_start seen");
    assert_eq!(
        languages,
        vec![utterance_id.clone()],
        "the user_language of the open utterance comes before stop() returns"
    );
    assert!(agent.wait_lid_idle(Duration::from_secs(5)).await);
    take_languages(&mut rx, &mut utterance_id, &mut languages);
    assert_eq!(languages, vec![utterance_id], "exactly one user_language");
}

/// The identify ends only after `stop()` stopped waiting for it (LID gate wait 200 ms): the
/// result is dropped, no `user_language` of the ended session arrives.
#[tokio::test]
async fn stop_drops_a_language_result_that_comes_after_its_bound() {
    let (agent, mut rx, started, release) = gated_lid_agent(Some(200)).await;
    speak_until_identify_held(&agent, &started).await;

    agent.stop().await.unwrap();
    release.notify_one();
    assert!(
        agent.wait_lid_idle(Duration::from_secs(5)).await,
        "the identify did not finish"
    );

    let (mut utterance_id, mut languages) = (None, Vec::new());
    take_languages(&mut rx, &mut utterance_id, &mut languages);
    assert!(utterance_id.is_some(), "no user_speaking_start seen");
    assert!(
        languages.is_empty(),
        "user_language of an ended session: {languages:?}"
    );
}

/// As above with a restart: the old utterance's identify ends after `stop()` and `start()`
/// returned. The new session gets no `user_language` of the old utterance.
#[tokio::test]
async fn restarted_session_gets_no_language_result_of_the_old_utterance() {
    let (agent, mut rx, started, release) = gated_lid_agent(Some(200)).await;
    speak_until_identify_held(&agent, &started).await;
    let (mut utterance_id, mut languages) = (None, Vec::new());

    agent.stop().await.unwrap();
    take_languages(&mut rx, &mut utterance_id, &mut languages);
    let before_stop_returned = languages.len();
    agent.start(None).await.unwrap();
    release.notify_one();
    assert!(
        agent.wait_lid_idle(Duration::from_secs(5)).await,
        "the identify did not finish"
    );

    take_languages(&mut rx, &mut utterance_id, &mut languages);
    assert!(utterance_id.is_some(), "no user_speaking_start seen");
    let late: Vec<_> = languages[before_stop_returned..]
        .iter()
        .filter(|id| **id == utterance_id)
        .collect();
    assert!(
        late.is_empty(),
        "user_language of the old utterance after stop() returned: {late:?}"
    );
    agent.stop().await.unwrap();
}
