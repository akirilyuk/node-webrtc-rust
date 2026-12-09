//! Allocation guard for the inbound audio path: allocations per `process_inbound_pcm` call must
//! not grow. `BASELINE` is the value measured on unmodified code (phase 0 of the speech perf
//! plan); later phases only ratchet it down.
//!
//! The counter is thread-local and the agent runs on a `current_thread` runtime, so only the
//! measuring thread is counted. The runtime clock is paused and frames are paced at 20 ms of
//! virtual time (`probe::measure_inbound_allocs_per_frame`), so timer-driven work in the STT actor
//! fires once per frame interval whatever the host speed or load.

#[path = "../benches/support/probe.rs"]
mod probe;

/// Allocations per voiced inbound frame (mock STT, energy VAD, gate open), frames paced at 20 ms
/// on a paused tokio clock. Measured at origin/main 2633051: 50 idle runs and 200 runs under CPU
/// load all gave exactly 8.872 (4436 allocations over 500 frames), so no headroom is added.
///
/// The earlier 7.06 baseline (0.9.26) was measured on the wall clock: frames ran less than 1 ms
/// apart, so how often the STT actor's timers fired depended on host speed. On main the same
/// code gave 7.034 to 7.050 idle and 7.07 under load (nwr#686 tests-full). The paced number is
/// higher because the actor's 20 ms poll now runs at audio rate, as it does in production.
const BASELINE: f64 = 8.872;

#[test]
fn inbound_frame_allocs_do_not_exceed_baseline() {
    let allocs_per_frame = probe::measure_inbound_allocs_per_frame();
    println!("inbound_frame_allocs={allocs_per_frame}");
    assert!(
        allocs_per_frame <= BASELINE,
        "inbound allocations per frame regressed: {allocs_per_frame} > baseline {BASELINE}"
    );
}
