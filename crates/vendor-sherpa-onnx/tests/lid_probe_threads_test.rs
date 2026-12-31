//! The LID load must not spawn an ONNX Runtime thread pool sized from the host's cores.
//!
//! sherpa-onnx 1.13.2 opens the Whisper encoder once in a throwaway `Ort::Session` with default
//! `SessionOptions` to read `model_type`; ORT then sizes its intra-op pool to the physical cores
//! (40 on a staging node), and on a 1-CPU pod those spinning workers starve the load. The musl
//! build patches the probe (`scripts/ci/patches/sherpa-onnx-1.13.2-lid-probe-threads.patch`).
//!
//! Runs only in the musl LID job (build.yml step (d)): the glibc build links upstream sherpa
//! prebuilts, which this patch does not touch, so the test fails there by design (peak_extra=40).
//! The runner image ships the musl libs only. Linux only (reads /proc/self/task), #[ignore] like
//! the other LID model tests; set SHERPA_LID_MODEL_PATH.

#![cfg(target_os = "linux")]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use node_webrtc_rust_speech::config::LanguageIdConfig;
use node_webrtc_rust_vendor_sherpa_onnx::preload_language_id;

fn thread_count() -> usize {
    std::fs::read_dir("/proc/self/task")
        .expect("read /proc/self/task")
        .count()
}

#[test]
#[ignore = "needs SHERPA_LID_MODEL_PATH (Whisper tiny)"]
fn lid_load_does_not_spawn_host_sized_thread_pool() {
    let model = std::env::var("SHERPA_LID_MODEL_PATH").expect("set SHERPA_LID_MODEL_PATH");
    std::env::remove_var("SHERPA_LID_NUM_THREADS");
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
        endpoint: None,
        api_key: None,
        timeout_ms: None,
    };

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

    preload_language_id(&config).expect("preload");
    peak.fetch_max(thread_count(), Ordering::Relaxed);
    stop.store(true, Ordering::Relaxed);
    sampler.join().expect("sampler");

    // The sampler itself is one thread of the baseline+1; allow it plus the 1-thread sessions.
    let extra = peak.load(Ordering::Relaxed).saturating_sub(baseline);
    eprintln!("lid load: baseline={baseline} peak_extra={extra}");
    assert!(
        extra <= 4,
        "LID load added {extra} threads (baseline {baseline}); the probe session is not limited to 1 thread"
    );
}
