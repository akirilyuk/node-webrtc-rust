//! MixGraph NAPI bindings (control plane + PCM push/render for helpers mixer).

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use napi::bindgen_prelude::*;
use napi::JsObject;
use napi_derive::napi;
use node_webrtc_rust_mixer::{Frame, MixGraph, Quat, Vec3, FRAME_BYTES};

use crate::media::JsLocalAudioTrack;
use crate::mixer::mix_pump::{NativeMixPump, NativeTtsQueue, PumpCmd, PUMP_FRAME};
use crate::mixer::types::{
    JsClientPose, JsDistanceParams, JsMixAccountingEntry, JsMixPlacement, JsMixStats,
    JsNativePumpStats, JsQuat, JsVec3,
};

/// Conference mix graph control handle (poses, groups, mutes, placements).
#[napi]
pub struct JsMixGraph {
    inner: Arc<Mutex<MixGraph>>,
    /// Native client-mix pumps by listener id.
    pumps: Mutex<HashMap<String, NativeMixPump>>,
    /// Mapping from the caller's monotonic millisecond clock to `Instant`, fixed by the
    /// first `renderOutput(listenerId, atMs)` call: `(origin_instant, origin_ms)`.
    render_origin: Mutex<Option<(Instant, f64)>>,
}

/// Maps a caller timestamp (`at_ms`, e.g. `performance.now()`) to an `Instant` through the
/// origin set by the first call. Earlier, non-finite or unrepresentable values map to the
/// origin itself. The offset is rounded to whole microseconds so that timestamps spaced
/// exactly 20 ms apart in the caller's float domain stay exactly one media tick apart.
fn instant_for_at_ms(origin: &mut Option<(Instant, f64)>, at_ms: f64) -> Instant {
    let (origin_instant, origin_ms) = *origin.get_or_insert_with(|| (Instant::now(), at_ms));
    let delta_us = ((at_ms - origin_ms) * 1000.0).round();
    if !delta_us.is_finite() || delta_us <= 0.0 || delta_us >= u64::MAX as f64 {
        return origin_instant;
    }
    origin_instant
        .checked_add(Duration::from_micros(delta_us as u64))
        .unwrap_or(origin_instant)
}

#[napi]
impl JsMixGraph {
    #[napi(constructor)]
    pub fn new() -> Self {
        // Start OTel before the mixer caches its counter: an instrument created before the
        // global meter provider exists stays a no-op forever (voice sessions init lazily).
        #[cfg(feature = "otel")]
        let _ = node_webrtc_rust_speech::otel::init_from_env();
        Self {
            inner: Arc::new(Mutex::new(MixGraph::new())),
            pumps: Mutex::new(HashMap::new()),
            render_origin: Mutex::new(None),
        }
    }

    #[napi]
    pub fn add_input(&self, participant_id: String) -> Result<()> {
        self.inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?
            .add_input(participant_id);
        Ok(())
    }

    #[napi]
    pub fn remove_input(&self, participant_id: String) -> Result<()> {
        self.inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?
            .remove_input(&participant_id);
        Ok(())
    }

    #[napi]
    pub fn set_mixing_enabled(&self, enabled: bool) -> Result<()> {
        self.inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?
            .set_mixing_enabled(enabled);
        Ok(())
    }

    #[napi]
    pub fn mixing_enabled(&self) -> Result<bool> {
        Ok(self
            .inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?
            .mixing_enabled())
    }

    #[napi]
    pub fn set_global_mute(&self, target: String, muted: bool) -> Result<()> {
        self.inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?
            .set_global_mute(target, muted);
        Ok(())
    }

    #[napi]
    pub fn is_globally_muted(&self, target: String) -> Result<bool> {
        Ok(self
            .inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?
            .is_globally_muted(&target))
    }

    #[napi]
    pub fn set_listener_mute(&self, listener: String, target: String, muted: bool) -> Result<()> {
        self.inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?
            .set_listener_mute(listener, target, muted);
        Ok(())
    }

    #[napi]
    pub fn is_listener_muted(&self, listener: String, target: String) -> Result<bool> {
        Ok(self
            .inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?
            .is_listener_muted(&listener, &target))
    }

    #[napi]
    pub fn set_listener_sources(&self, listener: String, sources: Vec<String>) -> Result<()> {
        self.inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?
            .set_listener_sources(listener, &sources);
        Ok(())
    }

    #[napi]
    pub fn listener_sources(&self, listener: String) -> Result<Option<Vec<String>>> {
        let graph = self
            .inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?;
        Ok(graph
            .listener_sources(&listener)
            .map(|set| set.iter().cloned().collect()))
    }

    #[napi]
    pub fn clear_listener_routes(&self, listener: String) -> Result<()> {
        self.inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?
            .clear_listener_routes(&listener);
        Ok(())
    }

    #[napi]
    pub fn set_pose(&self, participant_id: String, pose: JsClientPose) -> Result<()> {
        let pose = pose.try_into()?;
        self.inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?
            .set_pose(participant_id, pose);
        Ok(())
    }

    #[napi]
    pub fn clear_pose(&self, participant_id: String) -> Result<()> {
        self.inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?
            .clear_pose(&participant_id);
        Ok(())
    }

    #[napi]
    pub fn pose(&self, participant_id: String) -> Result<Option<JsClientPose>> {
        let graph = self
            .inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?;
        Ok(graph.pose(&participant_id).map(Into::into))
    }

    #[napi]
    pub fn set_positional_enabled(&self, enabled: bool) -> Result<()> {
        self.inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?
            .set_positional_enabled(enabled);
        Ok(())
    }

    #[napi]
    pub fn positional_enabled(&self) -> Result<bool> {
        Ok(self
            .inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?
            .positional_enabled())
    }

    #[napi]
    pub fn set_default_mix_placement(&self, placement: JsMixPlacement) -> Result<()> {
        self.inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?
            .set_default_mix_placement(placement.into());
        Ok(())
    }

    #[napi]
    pub fn default_mix_placement(&self) -> Result<JsMixPlacement> {
        Ok(self
            .inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?
            .default_mix_placement()
            .into())
    }

    #[napi]
    pub fn set_tts_mix_placement(&self, placement: JsMixPlacement) -> Result<()> {
        self.inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?
            .set_tts_mix_placement(placement.into());
        Ok(())
    }

    #[napi]
    pub fn tts_mix_placement(&self) -> Result<JsMixPlacement> {
        Ok(self
            .inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?
            .tts_mix_placement()
            .into())
    }

    #[napi]
    pub fn set_source_mix_placement(
        &self,
        participant_id: String,
        placement: JsMixPlacement,
    ) -> Result<()> {
        self.inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?
            .set_source_mix_placement(participant_id, placement.into());
        Ok(())
    }

    #[napi]
    pub fn clear_source_mix_placement(&self, participant_id: String) -> Result<()> {
        self.inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?
            .clear_source_mix_placement(&participant_id);
        Ok(())
    }

    #[napi]
    pub fn source_mix_placement(&self, participant_id: String) -> Result<Option<JsMixPlacement>> {
        let graph = self
            .inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?;
        Ok(graph.source_mix_placement(&participant_id).map(Into::into))
    }

    #[napi]
    pub fn set_tts_pose(&self, participant_id: String, pose: JsClientPose) -> Result<()> {
        let pose = pose.try_into()?;
        self.inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?
            .set_tts_pose(participant_id, pose);
        Ok(())
    }

    #[napi]
    pub fn clear_tts_pose(&self, participant_id: String) -> Result<()> {
        self.inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?
            .clear_tts_pose(&participant_id);
        Ok(())
    }

    #[napi]
    pub fn tts_pose(&self, participant_id: String) -> Result<Option<JsClientPose>> {
        let graph = self
            .inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?;
        Ok(graph.tts_pose(&participant_id).map(Into::into))
    }

    #[napi]
    pub fn set_distance_params(&self, params: JsDistanceParams) -> Result<()> {
        self.inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?
            .set_distance_params(params.into());
        Ok(())
    }

    #[napi]
    pub fn distance_params(&self) -> Result<JsDistanceParams> {
        Ok(self
            .inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?
            .distance_params()
            .into())
    }

    #[napi]
    pub fn set_group_members(&self, group_id: String, members: Vec<String>) -> Result<()> {
        self.inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?
            .set_group_members(group_id, &members);
        Ok(())
    }

    #[napi]
    pub fn move_to_group(&self, participant_id: String, group_id: String) -> Result<()> {
        self.inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?
            .move_to_group(participant_id, group_id);
        Ok(())
    }

    #[napi]
    pub fn remove_from_group(&self, participant_id: String) -> Result<()> {
        self.inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?
            .remove_from_group(&participant_id);
        Ok(())
    }

    /// Queues a 20 ms stereo PCM frame for a participant (3840 bytes @ 48 kHz). Frames are
    /// played one per 20 ms render tick; bunched pushes are buffered, not overwritten.
    #[napi]
    pub fn push_frame(&self, participant_id: String, pcm: Buffer) -> Result<()> {
        if pcm.len() != FRAME_BYTES {
            return Err(Error::from_reason(format!(
                "mix pushFrame expects {FRAME_BYTES} bytes (48 kHz stereo 20 ms), got {}",
                pcm.len()
            )));
        }
        let frame = Frame::new(Bytes::copy_from_slice(pcm.as_ref()), None);
        self.inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?
            .push_frame(participant_id, frame);
        Ok(())
    }

    /// Renders mixed stereo PCM for `listener_id` (3840 bytes; silence when ungrouped or mixing off).
    ///
    /// `at_ms` is the scheduled render time on the caller's monotonic millisecond clock
    /// (`performance.now()`): listeners rendered with the same value in one slot hear the same
    /// tick, and a catch-up render at `at_ms + 20` plays the next frame instead of repeating
    /// the previous one. Without it the render time is the moment of the call.
    #[napi]
    pub fn render_output(&self, listener_id: String, at_ms: Option<f64>) -> Result<Buffer> {
        let now = match at_ms {
            Some(at_ms) => {
                let mut origin = self
                    .render_origin
                    .lock()
                    .map_err(|_| Error::from_reason("mix graph lock poisoned"))?;
                instant_for_at_ms(&mut origin, at_ms)
            }
            None => Instant::now(),
        };
        let frame = self
            .inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?
            .render_output(&listener_id, now);
        Ok(Buffer::from(frame.pcm.as_ref()))
    }

    /// Queue counters and depth/target for one source, or `null` when it is not registered.
    #[napi]
    pub fn mix_stats(&self, participant_id: String) -> Result<Option<JsMixStats>> {
        Ok(self
            .inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?
            .source_stats(&participant_id)
            .map(Into::into))
    }

    /// @internal Test-only, not public API: turns the mix accounting read by
    /// `__testMixAccountingLog` on or off (off by default; production never records it).
    #[napi(js_name = "__testSetMixAccounting")]
    pub fn test_set_mix_accounting(&self, enabled: bool) -> Result<()> {
        self.inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?
            .set_accounting(enabled);
        Ok(())
    }

    /// @internal Test-only, not public API: pushed frames of `source_id` that `listener_id`
    /// did not hear on its own (queue merges plus this listener's merges and skips), from
    /// bounded rings. Used by the mix continuity tests to attribute every missing frame.
    #[napi(js_name = "__testMixAccountingLog")]
    pub fn test_mix_accounting_log(
        &self,
        listener_id: String,
        source_id: String,
    ) -> Result<Vec<JsMixAccountingEntry>> {
        Ok(self
            .inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?
            .accounting_log(&listener_id, &source_id)
            .into_iter()
            .map(Into::into)
            .collect())
    }

    /// @internal Test-only, not public API: highest push seq of `source_id` at or before the
    /// last tick `listener_id` heard of it (`null` before that or with the accounting off).
    #[napi(js_name = "__testMixHeardHi")]
    pub fn test_mix_heard_hi(&self, listener_id: String, source_id: String) -> Result<Option<f64>> {
        Ok(self
            .inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?
            .accounting_heard_hi(&listener_id, &source_id)
            .map(|v| v as f64))
    }

    /// Pans a TTS frame for `listener_id` using the graph's TTS pose or placement.
    #[napi]
    pub fn pan_tts_frame(&self, pcm: Buffer, listener_id: String) -> Result<Buffer> {
        if pcm.len() != FRAME_BYTES {
            return Err(Error::from_reason(format!(
                "mix panTtsFrame expects {FRAME_BYTES} bytes (48 kHz stereo 20 ms), got {}",
                pcm.len()
            )));
        }
        let frame = Frame::new(Bytes::copy_from_slice(pcm.as_ref()), None);
        let out = self
            .inner
            .lock()
            .map_err(|_| Error::from_reason("mix graph lock poisoned"))?
            .pan_tts_frame(&frame, &listener_id);
        Ok(Buffer::from(out.pcm.as_ref()))
    }

    /// Starts the native mix pump for `listener_id`: a Rust task that is then the sole writer
    /// of `pc_outbound`. TTS written to `tts_sidecar` (JS or VoiceAgent drain) feeds its queue.
    #[napi]
    pub fn start_native_pump(
        &self,
        listener_id: String,
        pc_outbound: &JsLocalAudioTrack,
        tts_sidecar: &JsLocalAudioTrack,
    ) -> Result<()> {
        let mut pumps = self
            .pumps
            .lock()
            .map_err(|_| Error::from_reason("mix pumps lock poisoned"))?;
        if pumps.contains_key(&listener_id) {
            return Err(Error::from_reason(format!(
                "native mix pump already running for {listener_id}"
            )));
        }
        let queue = Arc::new(NativeTtsQueue::new());
        tts_sidecar.set_tts_sink(Some(Arc::clone(&queue)));
        let pump = NativeMixPump::spawn(
            Arc::clone(&self.inner),
            listener_id.clone(),
            pc_outbound.inner(),
            pc_outbound.write_tee_handle(),
            queue,
        );
        if crate::speech::voice_debug_enabled() {
            eprintln!("[voice-debug] native mix pump started listener={listener_id}");
        }
        pumps.insert(listener_id, pump);
        Ok(())
    }

    /// Stops the native pump for `listener_id` and detaches the TTS sink from the sidecar.
    #[napi]
    pub fn stop_native_pump(
        &self,
        listener_id: String,
        tts_sidecar: Option<&JsLocalAudioTrack>,
    ) -> Result<()> {
        let removed = self
            .pumps
            .lock()
            .map_err(|_| Error::from_reason("mix pumps lock poisoned"))?
            .remove(&listener_id);
        if let Some(pump) = removed {
            let _ = pump.cmd_tx.send(PumpCmd::Stop);
        }
        if let Some(sidecar) = tts_sidecar {
            sidecar.set_tts_sink(None);
        }
        Ok(())
    }

    fn pump_sender(
        &self,
        listener_id: &str,
    ) -> Result<Option<tokio::sync::mpsc::UnboundedSender<PumpCmd>>> {
        Ok(self
            .pumps
            .lock()
            .map_err(|_| Error::from_reason("mix pumps lock poisoned"))?
            .get(listener_id)
            .map(|p| p.cmd_tx.clone()))
    }

    /// Queues `PumpCmd::Pause` on the calling thread, so a `resumeNativePump` called right after
    /// (without awaiting) cannot overtake it. `None`: no such pump, or its task has ended.
    fn request_pause(
        &self,
        listener_id: &str,
    ) -> Result<Option<tokio::sync::oneshot::Receiver<()>>> {
        let Some(tx) = self.pump_sender(listener_id)? else {
            return Ok(None);
        };
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        Ok(tx.send(PumpCmd::Pause(ack_tx)).ok().map(|()| ack_rx))
    }

    /// Pauses ticking and waits (bounded) for any in-flight write to finish. The pause is queued
    /// when this is called; only the wait for its ack is asynchronous.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn pause_native_pump(&self, env: Env, listener_id: String) -> Result<JsObject> {
        let ack_rx = self.request_pause(&listener_id)?;
        env.execute_tokio_future(
            async move {
                if let Some(ack_rx) = ack_rx {
                    if tokio::time::timeout(Duration::from_secs(2), ack_rx)
                        .await
                        .is_err()
                    {
                        log::warn!("native mix pump pause timed out listener={listener_id}");
                    }
                }
                Ok(())
            },
            |env, ()| env.get_undefined(),
        )
    }

    #[napi]
    pub fn resume_native_pump(&self, listener_id: String) -> Result<()> {
        if let Some(tx) = self.pump_sender(&listener_id)? {
            let _ = tx.send(PumpCmd::Resume);
        }
        Ok(())
    }

    /// Writes `frames` mixed frames (queued TTS or silence), optionally paced at 20 ms.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn burst_native_pump(
        &self,
        env: Env,
        listener_id: String,
        frames: u32,
        paced: bool,
    ) -> Result<JsObject> {
        let done_rx = self.request_burst(&listener_id, frames, paced)?;
        env.execute_tokio_future(
            async move {
                if let Some(done_rx) = done_rx {
                    let bound = PUMP_FRAME * frames + Duration::from_secs(2);
                    if tokio::time::timeout(bound, done_rx).await.is_err() {
                        log::warn!("native mix pump burst timed out listener={listener_id}");
                    }
                }
                Ok(())
            },
            |env, ()| env.get_undefined(),
        )
    }

    /// Queues `PumpCmd::Burst` on the calling thread (ordering as for `request_pause`).
    fn request_burst(
        &self,
        listener_id: &str,
        frames: u32,
        paced: bool,
    ) -> Result<Option<tokio::sync::oneshot::Receiver<()>>> {
        let Some(tx) = self.pump_sender(listener_id)? else {
            return Ok(None);
        };
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        Ok(tx
            .send(PumpCmd::Burst {
                frames,
                paced,
                done: done_tx,
            })
            .ok()
            .map(|()| done_rx))
    }

    /// Discards queued native TTS (barge-in); returns the discarded frame count.
    #[napi]
    pub fn discard_native_tts(&self, listener_id: String) -> Result<u32> {
        let pumps = self
            .pumps
            .lock()
            .map_err(|_| Error::from_reason("mix pumps lock poisoned"))?;
        Ok(pumps.get(&listener_id).map_or(0, |p| p.queue.discard()))
    }

    /// Native pump counters, or `null` when no pump runs for the listener.
    #[napi]
    pub fn native_pump_stats(&self, listener_id: String) -> Result<Option<JsNativePumpStats>> {
        let pumps = self
            .pumps
            .lock()
            .map_err(|_| Error::from_reason("mix pumps lock poisoned"))?;
        Ok(pumps.get(&listener_id).map(|p| JsNativePumpStats {
            tts_queue_frames: p.queue.len() as u32,
            tts_queue_max_depth_frames: p.queue.take_max_depth() as u32,
            frames_written: p.stats.frames_written.load(Ordering::Relaxed) as f64,
            slots_skipped: p.stats.slots_skipped.load(Ordering::Relaxed) as f64,
            rebases: p.stats.rebases.load(Ordering::Relaxed) as f64,
        }))
    }
}

impl JsMixGraph {
    pub(crate) fn graph_handle(&self) -> Arc<Mutex<MixGraph>> {
        Arc::clone(&self.inner)
    }
}

impl Drop for JsMixGraph {
    fn drop(&mut self) {
        if let Ok(pumps) = self.pumps.get_mut() {
            for pump in pumps.values() {
                let _ = pump.cmd_tx.send(PumpCmd::Stop);
            }
        }
    }
}

impl Default for JsMixGraph {
    fn default() -> Self {
        Self::new()
    }
}

/// Identity quaternion helper for pose setup from TypeScript.
#[napi]
pub fn js_quat_identity() -> JsQuat {
    Quat::IDENTITY.into()
}

/// Origin position helper for pose setup from TypeScript.
#[napi]
pub fn js_vec3_zero() -> JsVec3 {
    Vec3::ZERO.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn at_ms_maps_to_origin_plus_offset() {
        let mut origin = None;
        let t0 = instant_for_at_ms(&mut origin, 5_000.25);
        assert_eq!(
            instant_for_at_ms(&mut origin, 5_000.25),
            t0,
            "same timestamp, same instant"
        );
        assert_eq!(
            instant_for_at_ms(&mut origin, 5_020.25),
            t0 + Duration::from_millis(20)
        );
    }

    #[test]
    fn at_ms_slots_stay_exactly_one_tick_apart_despite_float_noise() {
        let mut origin = None;
        let base = 123_456.789_012_345_f64;
        let t0 = instant_for_at_ms(&mut origin, base);
        for n in 1..2_000u64 {
            let at = instant_for_at_ms(&mut origin, base + n as f64 * 20.0);
            assert_eq!(at - t0, Duration::from_millis(20 * n), "slot {n}");
        }
    }

    #[test]
    fn at_ms_earlier_or_non_finite_maps_to_origin() {
        let mut origin = None;
        let t0 = instant_for_at_ms(&mut origin, 1_000.0);
        assert_eq!(instant_for_at_ms(&mut origin, 10.0), t0);
        assert_eq!(instant_for_at_ms(&mut origin, f64::NAN), t0);
        assert_eq!(instant_for_at_ms(&mut origin, f64::INFINITY), t0);
        assert_eq!(instant_for_at_ms(&mut origin, f64::NEG_INFINITY), t0);
        assert_eq!(instant_for_at_ms(&mut origin, 1e300), t0);
    }

    #[cfg(feature = "otel")]
    #[test]
    fn constructing_a_mix_graph_starts_otel() {
        let _graph = JsMixGraph::new();
        assert!(
            node_webrtc_rust_speech::otel::is_enabled(),
            "OTel must be initialised before the mixer caches its counter"
        );
    }

    /// A pause requested and not yet awaited must not let a later resume overtake it: the
    /// command goes into the pump's queue when the request is made, not when it is awaited.
    /// (`pause_native_pump` itself needs a JS `Env`; it queues through `request_pause`.)
    #[test]
    fn pause_requested_before_resume_reaches_the_pump_first() {
        let graph = JsMixGraph::new();
        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        graph.pumps.lock().unwrap().insert(
            "l".to_string(),
            NativeMixPump {
                cmd_tx,
                queue: Arc::new(NativeTtsQueue::new()),
                stats: Arc::new(Default::default()),
            },
        );
        let _ack = graph.request_pause("l").unwrap();
        graph.resume_native_pump("l".to_string()).unwrap();
        let mut order = Vec::new();
        while let Ok(cmd) = cmd_rx.try_recv() {
            order.push(match cmd {
                PumpCmd::Pause(_) => "pause",
                PumpCmd::Resume => "resume",
                _ => "other",
            });
        }
        assert_eq!(order, ["pause", "resume"]);
    }

    /// A burst requested and not yet awaited must reach the pump before a later resume
    /// (`burst_native_pump` needs a JS `Env`; it queues through `request_burst`).
    #[test]
    fn burst_requested_before_resume_reaches_the_pump_first() {
        let graph = JsMixGraph::new();
        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        graph.pumps.lock().unwrap().insert(
            "l".to_string(),
            NativeMixPump {
                cmd_tx,
                queue: Arc::new(NativeTtsQueue::new()),
                stats: Arc::new(Default::default()),
            },
        );
        let _done = graph.request_burst("l", 1, false).unwrap();
        graph.resume_native_pump("l".to_string()).unwrap();
        let mut order = Vec::new();
        while let Ok(cmd) = cmd_rx.try_recv() {
            order.push(match cmd {
                PumpCmd::Burst { .. } => "burst",
                PumpCmd::Resume => "resume",
                _ => "other",
            });
        }
        assert_eq!(order, ["burst", "resume"]);
    }
}
