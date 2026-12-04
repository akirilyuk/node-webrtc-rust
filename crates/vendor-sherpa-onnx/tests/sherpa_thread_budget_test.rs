//! Every sherpa model type the runner ships loads within its thread budget.
//!
//! A sherpa-onnx factory that opens an ONNX Runtime session with default options (a probe, or a
//! value sized from the host) starts a pool sized from the host's cores: 40 threads on a 40-core
//! CI host, competing for a 1-CPU container's quota. This loads each type with its
//! `SHERPA_*_NUM_THREADS` env unset and asserts the process gained at most
//! `budget + 1` threads during the load (the `+ 1` is the sampler thread).
//!
//! budget = the loader's default thread count for the type, capped at the CPUs this process may
//! use (`std::thread::available_parallelism`, which reads the affinity mask and cgroup quota).
//! CI runs it twice in the musl job: on the many-core host as-is (a host-sized pool fails), and
//! under `taskset -c 0` (budget 1; the CPU cap path in the loader and the sherpa patch runs).
//!
//! Types: LID (Whisper), STT (streaming transducer), TTS (Piper VITS), speaker embedding
//! (TitaNet). Denoise is not a sherpa model in the runner (nnnoiseless, pure Rust, no ORT).
//! Linux only (reads /proc/self/task); #[ignore] like the other model tests; needs
//! SHERPA_LID_MODEL_PATH, SHERPA_STT_MODEL_PATH, SHERPA_TTS_MODEL_PATH, SHERPA_SPEAKER_MODEL.

#![cfg(target_os = "linux")]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use node_webrtc_rust_speech::config::{
    LanguageIdConfig, SpeakerGateConfig, SttConfig, SttVendor, TtsConfig, TtsVendor,
};
use node_webrtc_rust_vendor_sherpa_onnx::{
    create_offline_tts, create_online_recognizer, preload_language_id, SherpaSpeakerEmbedder,
};

fn thread_count() -> usize {
    std::fs::read_dir("/proc/self/task")
        .expect("read /proc/self/task")
        .count()
}

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("set {name}"))
}

/// The loader's default thread count, capped at the CPUs this process may use.
fn budget(default_threads: usize) -> usize {
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    default_threads.min(cpus).max(1)
}

/// Runs `load` while a side thread samples the process thread count every 10 ms. Keeps what
/// `load` returns alive until the last sample, so pool threads it owns are counted.
fn assert_load_within_budget<T>(
    label: &str,
    env_name: &str,
    default_threads: usize,
    load: impl FnOnce() -> T,
) {
    std::env::remove_var(env_name);
    let budget = budget(default_threads);
    let baseline = thread_count();
    let peak = Arc::new(AtomicUsize::new(baseline));
    let stop = Arc::new(AtomicBool::new(false));
    let sampler = {
        let (peak, stop) = (peak.clone(), stop.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                peak.fetch_max(thread_count(), Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(10));
            }
        })
    };

    let started = Instant::now();
    let loaded = load();
    let load_ms = started.elapsed().as_millis();
    peak.fetch_max(thread_count(), Ordering::Relaxed);
    stop.store(true, Ordering::Relaxed);
    sampler.join().expect("sampler");
    drop(loaded);

    let extra = peak.load(Ordering::Relaxed).saturating_sub(baseline);
    eprintln!("thread budget: type={label} baseline={baseline} peak_extra={extra} budget={budget} load_ms={load_ms}");
    assert!(
        extra <= budget + 1,
        "{label} load added {extra} threads (baseline {baseline}, budget {budget} + 1 sampler): \
         a session is sized from the host, not the process CPU limit"
    );
}

#[test]
#[ignore = "needs SHERPA_LID_MODEL_PATH (Whisper tiny)"]
fn lid_load_within_thread_budget() {
    let model = env("SHERPA_LID_MODEL_PATH");
    let config = LanguageIdConfig {
        enabled: Some(true),
        model_path: Some(model),
        allowlist: None,
        allowlist_max_gap: None,
        allowlist_min_margin: None,
        report_out_of_set: None,
        min_speech_ms: None,
        continuous: None,
        lid_max_clip_ms: None,
        lid_gate_max_wait_ms: None,
        timing: None,
        tts_exclusion: None,
    };
    assert_load_within_budget("lid", "SHERPA_LID_NUM_THREADS", 1, || {
        preload_language_id(&config).expect("preload LID")
    });
}

#[test]
#[ignore = "needs SHERPA_STT_MODEL_PATH"]
fn stt_load_within_thread_budget() {
    let config = SttConfig {
        provider: SttVendor::LocalSherpa,
        model: None,
        model_path: Some(env("SHERPA_STT_MODEL_PATH")),
        language: Some("en".into()),
        api_key: None,
        endpoint: None,
        transport: None,
    };
    assert_load_within_budget("stt", "SHERPA_STT_NUM_THREADS", 1, || {
        create_online_recognizer(&config).expect("create STT recognizer")
    });
}

#[test]
#[ignore = "needs SHERPA_TTS_MODEL_PATH"]
fn tts_load_within_thread_budget() {
    let config = TtsConfig {
        provider: TtsVendor::LocalSherpa,
        model: None,
        model_path: Some(env("SHERPA_TTS_MODEL_PATH")),
        voice: Some("0".into()),
        api_key: None,
        endpoint: None,
        sentence_case: Default::default(),
        transport: None,
    };
    assert_load_within_budget("tts", "SHERPA_TTS_NUM_THREADS", 2, || {
        create_offline_tts(&config).expect("create TTS")
    });
}

#[test]
#[ignore = "needs SHERPA_SPEAKER_MODEL (TitaNet small)"]
fn speaker_load_within_thread_budget() {
    let config = SpeakerGateConfig {
        enabled: true,
        model_path: Some(env("SHERPA_SPEAKER_MODEL")),
        ..SpeakerGateConfig::default()
    };
    // The speaker extractor has no env; it is created with 1 thread. `SherpaSpeakerEmbedder::new`
    // also starts its own persistent worker thread (`speaker.rs` `spawn_worker`), so the load adds
    // that thread plus the sampler: peak_extra 2 with budget 1 is in bounds, and an ORT pool
    // thread on top of it fails.
    assert_load_within_budget("speaker", "SHERPA_SPEAKER_NUM_THREADS", 1, || {
        SherpaSpeakerEmbedder::new(&config).expect("load speaker model")
    });
}
