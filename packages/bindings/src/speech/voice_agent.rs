//! VoiceAgent NAPI bindings.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use bytes::Bytes;
use napi::bindgen_prelude::*;
use napi::{JsFunction, JsObject};
use napi_derive::napi;
use node_webrtc_rust_mixer::{Frame, FRAME_BYTES};
use node_webrtc_rust_speech::inbound_pump::{spawn_inbound_pump, InboundPumpHandles, InboundRead};
use node_webrtc_rust_speech::{
    PcmReader, PcmWriter, SendTextToTtsOptions, SpeechEvent, VoiceAgent,
};
use tokio::sync::{broadcast, mpsc, Mutex, Notify};

use crate::media::{JsLocalAudioTrack, JsMediaStreamTrack};
use crate::mixer::JsMixGraph;
use crate::speech::call_order::CallOrder;
use crate::speech::events::{speech_event_to_js, wire_speech_callback};
use crate::speech::registry::default_vendor_registry;
use crate::speech::types::{
    speech_err, JsBeginSttHoldOptions, JsReleaseSttHoldOptions, JsSpeakerGateUpdate, JsSpeechEvent,
    JsSttConfig, JsSttHoldMode, JsSttHoldRelease, JsTtsConfig, JsUpdateTtsOptions,
    JsVoiceAgentConfig, JsVoiceSessionContext,
};

/// `VOICE_DEBUG=1|true|yes`, read once per process.
pub(crate) fn voice_debug_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        matches!(
            std::env::var("VOICE_DEBUG").ok().as_deref(),
            Some("1") | Some("true") | Some("yes")
        )
    })
}

struct VoiceAgentState {
    callback_wired: bool,
    outbound: Option<Arc<node_webrtc_rust_core::LocalAudioTrack>>,
}

/// Voice agent with VAD, STT/TTS orchestration for one peer connection session.
#[napi]
pub struct JsVoiceAgent {
    inner: Arc<VoiceAgent>,
    state: Arc<Mutex<VoiceAgentState>>,
    /// Events forwarded from the broadcast bus; drained by `next_speech_event`.
    events_rx: Arc<Mutex<mpsc::UnboundedReceiver<SpeechEvent>>>,
    /// Sender half and bus receiver, consumed by the forwarder spawned on the first `start`.
    forwarder_init: std::sync::Mutex<
        Option<(
            broadcast::Receiver<SpeechEvent>,
            mpsc::UnboundedSender<SpeechEvent>,
        )>,
    >,
    /// Broadcast events lost before the forwarder (never expected: the forwarder is native).
    events_lagged: Arc<AtomicU64>,
    /// Woken by `stop()` so a pending `next_speech_event` resolves `None`.
    stop_notify: Arc<Notify>,
    /// Set by `stop()`, cleared by `start()`: a late `next_speech_event` must not wait forever.
    stopped: AtomicBool,
    /// Held around each native `start()`/`stop()` call and the `stopped` update after it, so the
    /// flag is written in the order the native calls ran.
    lifecycle: Mutex<()>,
    /// `start()` calls that entered and did not return yet. `start()` clears `stopped` on entry;
    /// after each native call `stopped` becomes `!is_running() && starts_pending == 0`, so it ends
    /// as the last native call left the agent and a start still to run keeps it clear.
    starts_pending: AtomicU64,
    /// Native inbound PCM loop task (see `start_native_inbound`).
    native_inbound: std::sync::Mutex<Option<InboundPumpHandles>>,
    /// Orders the toggles (`set_stt_enabled`, STT holds, ...) in call order.
    call_order: CallOrder,
    /// Own order for `setSharedReplyActive`: the other toggles can wait for the utterance step,
    /// and the barge-in state must not wait with them.
    shared_reply_order: CallOrder,
    /// Own order for `updateTts`: a config swap can wait for the TTS queue, and the other
    /// toggles must not wait with it.
    tts_config_order: CallOrder,
    /// Test hook: notified when a `stop()` has entered, before its native call.
    #[cfg(test)]
    stop_entered_hook: Notify,
    /// Test hook: notified when a `start()` must wait for `lifecycle`.
    #[cfg(test)]
    start_waiting_hook: Notify,
}

/// Moves every bus event into `tx` in order. The bus holds 256 events, so this must keep
/// reading; it runs natively, so a stalled JS thread cannot make it lag.
pub(crate) async fn forward_events(
    mut rx: broadcast::Receiver<SpeechEvent>,
    tx: mpsc::UnboundedSender<SpeechEvent>,
    lagged: Arc<AtomicU64>,
) {
    loop {
        match rx.recv().await {
            Ok(event) => {
                if tx.send(event).is_err() {
                    break;
                }
            }
            Err(broadcast::error::RecvError::Lagged(n)) => {
                lagged.fetch_add(n, Ordering::Relaxed);
                eprintln!("[voice] speech events lagged: {n} dropped before the JS forwarder");
            }
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
}

/// Receiver-stopped errors that mean "wait for the next RTP burst" (same set as the TS loop).
pub(crate) fn is_stream_end(message: &str) -> bool {
    message.contains("DataChannel is not opened")
        || message.contains("ErrClosedPipe")
        || message.contains("closed pipe")
}

impl Drop for JsVoiceAgent {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.native_inbound.lock() {
            if let Some(handles) = slot.take() {
                handles.abort();
            }
        }
    }
}

#[napi]
impl JsVoiceAgent {
    #[napi(constructor)]
    pub fn new(config: Option<JsVoiceAgentConfig>) -> Result<Self> {
        if voice_debug_enabled() {
            eprintln!("[voice-debug] JsVoiceAgent native module loaded (rebuild with npm run build:native if missing pipeline logs)");
        }
        let config = config.unwrap_or_default().try_into()?;
        let registry = default_vendor_registry();
        let agent = VoiceAgent::new(config, registry).map_err(speech_err)?;
        let bus_rx = agent.subscribe_events();
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        Ok(Self {
            inner: agent,
            state: Arc::new(Mutex::new(VoiceAgentState {
                callback_wired: false,
                outbound: None,
            })),
            events_rx: Arc::new(Mutex::new(events_rx)),
            forwarder_init: std::sync::Mutex::new(Some((bus_rx, events_tx))),
            events_lagged: Arc::new(AtomicU64::new(0)),
            stop_notify: Arc::new(Notify::new()),
            stopped: AtomicBool::new(false),
            lifecycle: Mutex::new(()),
            starts_pending: AtomicU64::new(0),
            native_inbound: std::sync::Mutex::new(None),
            call_order: CallOrder::default(),
            shared_reply_order: CallOrder::default(),
            tts_config_order: CallOrder::default(),
            #[cfg(test)]
            stop_entered_hook: Notify::new(),
            #[cfg(test)]
            start_waiting_hook: Notify::new(),
        })
    }

    /// Attaches outbound local audio track for TTS injection.
    #[napi]
    pub async fn attach(&self, outbound_track: &JsLocalAudioTrack) -> Result<()> {
        let outbound = outbound_track.inner();
        // Live Arc so `setWriteSampleTee` after attach still receives TTS frames.
        let write_tee = outbound_track.write_tee_handle();
        let tts_sink = outbound_track.tts_sink_handle();
        let pcm_writer: PcmWriter = {
            let track = Arc::clone(&outbound);
            Arc::new(move |pcm, duration_ms| {
                let track = Arc::clone(&track);
                let write_tee = Arc::clone(&write_tee);
                let bytes = pcm;
                crate::media::notify_write_tee_handle(&write_tee, bytes.as_ref(), duration_ms);
                // Native mix pump sink: feed its queue directly, no Opus encode on the sidecar.
                let sink = tts_sink.lock().ok().and_then(|g| g.clone());
                if let Some(queue) = sink {
                    queue.push_pcm(bytes.as_ref());
                    return Ok(());
                }
                tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(async move {
                        track
                            .write_sample(bytes, Duration::from_millis(duration_ms as u64))
                            .await
                            .map_err(|e| node_webrtc_rust_speech::SpeechError::Tts(e.to_string()))
                    })
                })
            })
        };
        let pcm_reader: PcmReader = Arc::new(|| Ok(None));
        self.inner
            .attach(pcm_reader, pcm_writer)
            .await
            .map_err(speech_err)?;
        self.state.lock().await.outbound = Some(outbound);
        Ok(())
    }

    #[napi]
    pub async fn start(&self, session_context: Option<JsVoiceSessionContext>) -> Result<()> {
        self.starts_pending.fetch_add(1, Ordering::SeqCst);
        // Cleared on entry: a consumer that awaits `next_speech_event` while the start runs keeps
        // waiting for the new session's events.
        self.stopped.store(false, Ordering::SeqCst);
        // Spawned here (not in the constructor, which may run outside the runtime).
        let init = self.forwarder_init.lock().ok().and_then(|mut g| g.take());
        if let Some((rx, tx)) = init {
            napi::bindgen_prelude::spawn(forward_events(rx, tx, Arc::clone(&self.events_lagged)));
        }
        let lifecycle = match self.lifecycle.try_lock() {
            Ok(guard) => guard,
            Err(_) => {
                #[cfg(test)]
                self.start_waiting_hook.notify_one();
                self.lifecycle.lock().await
            }
        };
        let result = self
            .inner
            .start(session_context.map(Into::into))
            .await
            .map_err(speech_err);
        self.starts_pending.fetch_sub(1, Ordering::SeqCst);
        // A failed start leaves the agent stopped: a waiting consumer ends, unless another
        // `start()` entered meanwhile.
        self.update_stopped();
        drop(lifecycle);
        result
    }

    /// Under `lifecycle`, after a native call: `stopped` follows the agent unless a `start()` is
    /// still to run; wakes a waiting `next_speech_event` when it became true.
    fn update_stopped(&self) {
        let stopped = !self.inner.is_running() && self.starts_pending.load(Ordering::SeqCst) == 0;
        let was = self.stopped.swap(stopped, Ordering::SeqCst);
        if stopped && !was {
            self.stop_notify.notify_waiters();
        }
    }

    #[napi]
    pub async fn stop(&self) -> Result<()> {
        #[cfg(test)]
        self.stop_entered_hook.notify_one();
        if let Ok(mut slot) = self.native_inbound.lock() {
            if let Some(handles) = slot.take() {
                handles.abort();
            }
        }
        let lifecycle = self.lifecycle.lock().await;
        let result = self.inner.stop().await.map_err(speech_err);
        self.update_stopped();
        drop(lifecycle);
        result
    }

    /// Runs the inbound PCM loop natively: reads `track`, pushes frames into `mix_graph` for
    /// `participant_id` (unless globally muted), notifies the track's read tee and feeds the
    /// agent. Call after `start`.
    #[napi]
    pub fn start_native_inbound(
        &self,
        track: &JsMediaStreamTrack,
        mix_graph: Option<&JsMixGraph>,
        participant_id: Option<String>,
    ) -> Result<()> {
        let remote = track
            .remote_track()
            .ok_or_else(|| Error::from_reason("startNativeInbound requires a remote track"))?;
        let read_tee = track.read_tee_handle();
        let graph = mix_graph.map(JsMixGraph::graph_handle);
        let mut slot = self
            .native_inbound
            .lock()
            .map_err(|_| Error::from_reason("native inbound lock poisoned"))?;
        if slot.as_ref().is_some_and(|h| !h.is_finished()) {
            return Err(Error::from_reason("native inbound loop already running"));
        }
        if voice_debug_enabled() {
            eprintln!(
                "[voice-debug] native inbound loop started participant={}",
                participant_id.as_deref().unwrap_or("none")
            );
        }
        let read_agent = Arc::clone(&self.inner);
        let process_agent = Arc::clone(&self.inner);
        // The reader task (read, mix graph, read tee) never waits for the agent: frames reach
        // the agent through an unbounded queue (see `inbound_pump`).
        *slot = Some(spawn_inbound_pump(
            move || {
                let remote = remote.clone();
                async move {
                    match remote.read_sample().await {
                        Ok(sample) => InboundRead::Pcm {
                            duration_ms: sample.duration.as_millis() as u32,
                            pcm: sample.pcm,
                            concealed: sample.concealed,
                        },
                        Err(err) if is_stream_end(&err.to_string()) => InboundRead::StreamEnd,
                        Err(err) => InboundRead::Error(err.to_string()),
                    }
                }
            },
            move |pcm: &Bytes, dur: u32| {
                if let (Some(graph), Some(pid)) = (&graph, &participant_id) {
                    let mut g = graph.lock().unwrap_or_else(|e| e.into_inner());
                    if !g.is_globally_muted(pid) {
                        #[allow(clippy::chunks_exact_to_as_chunks)]
                        for chunk in pcm.chunks_exact(FRAME_BYTES) {
                            g.push_frame(
                                pid.clone(),
                                Frame::new(Bytes::copy_from_slice(chunk), None),
                            );
                        }
                    }
                }
                crate::media::notify_write_tee_handle(&read_tee, pcm.as_ref(), dur);
            },
            move |pcm, dur, concealed| {
                let agent = Arc::clone(&process_agent);
                async move {
                    agent
                        .process_inbound_pcm_with_meta(pcm, dur, concealed)
                        .await
                        .map_err(|e| e.to_string())
                }
            },
            move || read_agent.is_running(),
            napi::bindgen_prelude::spawn,
        ));
        Ok(())
    }

    /// Queues `text` for TTS. Jobs are queued and played in call order: the queue place is
    /// taken synchronously when this method is called, before the returned promise is created,
    /// so concurrent calls never overtake each other.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn send_text_to_tts(
        &self,
        env: Env,
        text: String,
        non_blocking: Option<bool>,
        interruptible: Option<bool>,
        reply_id: Option<String>,
    ) -> Result<JsObject> {
        let ticket = self.inner.reserve_tts_send_for_reply(reply_id.as_deref());
        let options = SendTextToTtsOptions {
            non_blocking: non_blocking.unwrap_or(false),
            interruptible: interruptible.unwrap_or(true),
            reply_id,
        };
        let agent = Arc::clone(&self.inner);
        env.execute_tokio_future(
            async move {
                agent
                    .send_text_to_tts_reserved(ticket, &text, options)
                    .await
                    .map_err(speech_err)
            },
            |env, ()| env.get_undefined(),
        )
    }

    /// @internal Test-only, not public API: delays the send holding ticket `n` (0-based per
    /// agent) by `delays_ms[n]` ms before it reaches the queue. `null` clears it.
    #[napi(js_name = "__testSetTtsPreEnqueueDelays")]
    pub fn test_set_tts_pre_enqueue_delays(&self, delays_ms: Option<Vec<u32>>) {
        let hook = delays_ms.map(|delays| {
            let delays = Arc::new(delays);
            let hook: node_webrtc_rust_speech::agent::TtsPreEnqueueHook =
                Arc::new(move |ticket: u64| {
                    let ms = delays.get(ticket as usize).copied().unwrap_or(0);
                    Box::pin(async move {
                        if ms > 0 {
                            tokio::time::sleep(Duration::from_millis(u64::from(ms))).await;
                        }
                    })
                });
            hook
        });
        self.inner.set_tts_pre_enqueue_hook(hook);
    }

    /// Change the speaker gate during a call (applies from the next utterance; enrollment is
    /// kept). Throws when enabling without `speakerGate.modelPath`, or on an invalid value.
    #[napi]
    pub fn set_speaker_gate(&self, update: JsSpeakerGateUpdate) -> Result<()> {
        let update: node_webrtc_rust_speech::config::SpeakerGateUpdate = update.try_into()?;
        // The model load and the disable cut run on tokio tasks: enter napi's runtime.
        let inner = Arc::clone(&self.inner);
        napi::bindgen_prelude::within_runtime_if_available(move || inner.set_speaker_gate(update))
            .map_err(speech_err)
    }

    /// Forget the enrolled caller voice (speaker gate); the next utterances enroll again.
    #[napi]
    pub fn reset_speaker_enrollment(&self) {
        self.inner.reset_speaker_enrollment();
    }

    /// Multi-party listener: another agent's reply is (or is no longer) playing to this client;
    /// barge-in gates treat it as this agent speaking.
    /// Calls of this method keep their order, also when not awaited, and do not wait for others.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn set_shared_reply_active(&self, env: Env, active: bool) -> Result<JsObject> {
        env.execute_tokio_future(self.ordered_set_shared_reply_active(active), |env, ()| {
            env.get_undefined()
        })
    }

    fn ordered_set_shared_reply_active(
        &self,
        active: bool,
    ) -> impl std::future::Future<Output = Result<()>> + Send + 'static {
        let turn = self.shared_reply_order.ticket();
        let agent = Arc::clone(&self.inner);
        turn.run(async move {
            agent.set_shared_reply_active(active).await;
            Ok(())
        })
    }

    /// Cancels every `sendTextToTts` called before this call (queued or on its way to the
    /// queue); the cut is taken synchronously at call time.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn flush_tts(&self, env: Env) -> Result<JsObject> {
        let cut = self.inner.begin_flush_tts();
        let agent = Arc::clone(&self.inner);
        env.execute_tokio_future(
            async move { agent.flush_tts_from(cut).await.map_err(speech_err) },
            |env, ()| env.get_undefined(),
        )
    }

    /// Wait until outbound TTS playback finishes (synthesis queue drained and agent not speaking).
    #[napi]
    pub async fn wait_tts_playback_idle(&self) -> Result<()> {
        self.inner
            .wait_tts_playback_idle()
            .await
            .map_err(speech_err)
    }

    /// Awaits the next speech event from the native forwarder. Resolves `null` after `stop()`.
    /// Use this from one consumer only.
    #[napi]
    pub async fn next_speech_event(&self) -> Result<Option<JsSpeechEvent>> {
        let mut rx = self.events_rx.lock().await;
        if let Ok(e) = rx.try_recv() {
            return Ok(Some(speech_event_to_js(e)));
        }
        // Register for the stop wake-up before checking the flag, so none can be missed.
        let notified = self.stop_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.stopped.load(Ordering::SeqCst) {
            return Ok(rx.try_recv().ok().map(speech_event_to_js));
        }
        tokio::select! {
            biased;
            event = rx.recv() => Ok(event.map(speech_event_to_js)),
            _ = &mut notified => Ok(rx.try_recv().ok().map(speech_event_to_js)),
        }
    }

    /// Non-blocking variant of `next_speech_event` (kept for compatibility).
    #[napi]
    pub async fn pull_speech_event(&self) -> Result<Option<JsSpeechEvent>> {
        let Ok(mut rx) = self.events_rx.try_lock() else {
            return Ok(None);
        };
        Ok(rx.try_recv().ok().map(speech_event_to_js))
    }

    #[napi]
    pub fn set_on_speech_event(&self, env: Env, callback: JsFunction) -> Result<()> {
        let mut state = self.state.blocking_lock();
        if state.callback_wired {
            return Ok(());
        }
        state.callback_wired = true;
        let rx = self.inner.subscribe_events();
        wire_speech_callback(&env, callback, rx)
    }

    /// Processes one inbound PCM frame (48 kHz stereo) through VAD/STT.
    #[napi]
    pub async fn process_inbound_pcm(&self, data: Buffer, duration_ms: u32) -> Result<()> {
        self.inner
            .process_inbound_pcm(Bytes::copy_from_slice(data.as_ref()), duration_ms)
            .await
            .map_err(speech_err)
    }

    /// When `false`, inbound PCM still runs VAD but skips STT and user speech events.
    /// Calls take effect in call order, also when they are not awaited.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn set_stt_enabled(&self, env: Env, enabled: bool) -> Result<JsObject> {
        env.execute_tokio_future(self.ordered_set_stt_enabled(enabled), |env, ()| {
            env.get_undefined()
        })
    }

    fn ordered_set_stt_enabled(
        &self,
        enabled: bool,
    ) -> impl std::future::Future<Output = Result<()>> + Send + 'static {
        let turn = self.call_order.ticket();
        let agent = Arc::clone(&self.inner);
        turn.run(async move {
            agent.set_stt_enabled(enabled).await;
            Ok(())
        })
    }

    /// Switch spoken-language ID on or off for later utterances. Enabling needs
    /// `languageId.modelPath` in the agent config.
    /// Calls take effect in call order, also when they are not awaited.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn set_language_id_enabled(&self, env: Env, enabled: bool) -> Result<JsObject> {
        env.execute_tokio_future(self.ordered_set_language_id_enabled(enabled), |env, ()| {
            env.get_undefined()
        })
    }

    fn ordered_set_language_id_enabled(
        &self,
        enabled: bool,
    ) -> impl std::future::Future<Output = Result<()>> + Send + 'static {
        let turn = self.call_order.ticket();
        let agent = Arc::clone(&self.inner);
        turn.run(async move {
            agent
                .set_language_id_enabled(enabled)
                .await
                .map_err(speech_err)
        })
    }

    #[napi]
    pub async fn stt_enabled(&self) -> Result<bool> {
        Ok(self.inner.stt_enabled().await)
    }

    /// Inbound media clock: ms of inbound audio processed since attach (concealed frames
    /// included). `user_utterance_split.fromStartMs` is on this clock.
    #[napi]
    pub async fn inbound_media_ms(&self) -> Result<f64> {
        Ok(self.inner.inbound_media_ms().await as f64)
    }

    /// Apply a new STT config after the current utterance finalizes (or immediately when idle).
    /// Calls take effect in call order, also when they are not awaited. When idle, the promise
    /// resolves once the new STT is in use; during an utterance it resolves once the config is
    /// queued. Later calls do not wait for the vendor before they start.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn update_stt(&self, env: Env, config: JsSttConfig) -> Result<JsObject> {
        env.execute_tokio_future(self.ordered_update_stt(config), |env, ()| {
            env.get_undefined()
        })
    }

    fn ordered_update_stt(
        &self,
        config: JsSttConfig,
    ) -> impl std::future::Future<Output = Result<()>> + Send + 'static {
        let config: Result<node_webrtc_rust_speech::SttConfig> = config.try_into();
        let turn = self.call_order.ticket();
        let agent = Arc::clone(&self.inner);
        async move {
            // Only the queueing is ordered: waiting for the vendor happens outside the turn.
            let pending = turn
                .run(async {
                    agent
                        .begin_update_stt_config(config?)
                        .await
                        .map_err(speech_err)
                })
                .await?;
            agent
                .finish_update_stt_config(pending)
                .await
                .map_err(speech_err)
        }
    }

    /// Apply a new TTS config before the next synthesis job.
    /// Calls take effect in call order, also when they are not awaited. With `cancelInflight`,
    /// the sends called before this call are cancelled. Sends made after the call stay queued;
    /// one whose synthesis has already started when the update runs is still cut off.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn update_tts(
        &self,
        env: Env,
        config: JsTtsConfig,
        options: Option<JsUpdateTtsOptions>,
    ) -> Result<JsObject> {
        env.execute_tokio_future(self.ordered_update_tts(config, options), |env, ()| {
            env.get_undefined()
        })
    }

    fn ordered_update_tts(
        &self,
        config: JsTtsConfig,
        options: Option<JsUpdateTtsOptions>,
    ) -> impl std::future::Future<Output = Result<()>> + Send + 'static {
        let config: Result<node_webrtc_rust_speech::config::TtsConfig> = config.try_into();
        let cancel_inflight = options.unwrap_or_default().cancel_inflight.unwrap_or(false);
        // The cut is taken now: the update runs later, and a send called in between is kept.
        let cut = (config.is_ok() && cancel_inflight).then(|| self.inner.begin_flush_tts());
        let turn = self.tts_config_order.ticket();
        let agent = Arc::clone(&self.inner);
        turn.run(async move {
            agent
                .update_tts_config_from(config?, cut)
                .await
                .map_err(speech_err)
        })
    }

    /// Start a host STT hold: stop feeding/polling the current STT and buffer user PCM.
    /// Calls take effect in call order, also when they are not awaited.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn begin_stt_hold(&self, env: Env, options: JsBeginSttHoldOptions) -> Result<JsObject> {
        env.execute_tokio_future(self.ordered_begin_stt_hold(options), |env, ()| {
            env.get_undefined()
        })
    }

    fn ordered_begin_stt_hold(
        &self,
        options: JsBeginSttHoldOptions,
    ) -> impl std::future::Future<Output = Result<()>> + Send + 'static {
        use node_webrtc_rust_speech::stt_hold::{BeginSttHoldOptions, SttHoldMode};
        let turn = self.call_order.ticket();
        let agent = Arc::clone(&self.inner);
        turn.run(async move {
            agent
                .begin_stt_hold(BeginSttHoldOptions {
                    mode: match options.mode {
                        JsSttHoldMode::BufferReplay => SttHoldMode::BufferReplay,
                        JsSttHoldMode::FirstUtterance => SttHoldMode::FirstUtterance,
                    },
                    max_buffer_ms: options.max_buffer_ms,
                })
                .await
                .map_err(speech_err)
        })
    }

    /// End the hold after `update_stt`; `replay` decodes held audio through the new STT.
    /// Resolves with how the hold ended (`released_empty` when nothing was replayed).
    /// Starts after the earlier calls of the toggle queue, and holds up none of the later ones:
    /// await `releaseSttHold` before the next `beginSttHold` or `cancelSttHold`.
    #[napi(ts_return_type = "Promise<JsSttHoldRelease>")]
    pub fn release_stt_hold(&self, env: Env, options: JsReleaseSttHoldOptions) -> Result<JsObject> {
        env.execute_tokio_future(self.ordered_release_stt_hold(options), |_env, released| {
            Ok(released)
        })
    }

    fn ordered_release_stt_hold(
        &self,
        options: JsReleaseSttHoldOptions,
    ) -> impl std::future::Future<Output = Result<JsSttHoldRelease>> + Send + 'static {
        use node_webrtc_rust_speech::stt_hold::ReleaseSttHoldOptions;
        let turn = self.call_order.ticket();
        let agent = Arc::clone(&self.inner);
        async move {
            // Waits for the earlier calls; the release itself (a replay can take seconds) runs
            // outside the turn.
            turn.run(async {}).await;
            let released = agent
                .release_stt_hold(ReleaseSttHoldOptions {
                    replay: options.replay,
                })
                .await
                .map_err(speech_err)?;
            Ok(JsSttHoldRelease {
                hold_outcome: released.outcome.to_string(),
                buffered_ms: released.buffered_ms,
                dropped_ms: released.dropped_ms,
            })
        }
    }

    /// Abort the hold: the old STT resumes and receives the buffered audio.
    /// Calls take effect in call order, also when they are not awaited.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn cancel_stt_hold(&self, env: Env) -> Result<JsObject> {
        env.execute_tokio_future(self.ordered_cancel_stt_hold(), |env, ()| {
            env.get_undefined()
        })
    }

    fn ordered_cancel_stt_hold(
        &self,
    ) -> impl std::future::Future<Output = Result<()>> + Send + 'static {
        let turn = self.call_order.ticket();
        let agent = Arc::clone(&self.inner);
        turn.run(async move { agent.cancel_stt_hold().await.map_err(speech_err) })
    }

    /// Re-transcribe the last utterance PCM on the current STT provider (after `update_stt`).
    /// Starts after the earlier calls of the toggle queue and holds up none of the later ones.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn replay_last_utterance(&self, env: Env) -> Result<JsObject> {
        env.execute_tokio_future(self.ordered_replay_last_utterance(), |env, ()| {
            env.get_undefined()
        })
    }

    fn ordered_replay_last_utterance(
        &self,
    ) -> impl std::future::Future<Output = Result<()>> + Send + 'static {
        let turn = self.call_order.ticket();
        let agent = Arc::clone(&self.inner);
        async move {
            turn.run(async {}).await;
            agent.replay_last_utterance().await.map_err(speech_err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{forward_events, is_stream_end};
    use node_webrtc_rust_speech::{SpeechEvent, SpeechEventBus};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use tokio::sync::Notify;

    #[tokio::test]
    async fn forwarder_delivers_a_burst_beyond_bus_capacity_in_order() {
        let bus = SpeechEventBus::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let lagged = Arc::new(AtomicU64::new(0));
        tokio::spawn(forward_events(bus.subscribe(), tx, Arc::clone(&lagged)));
        // 1,000 events while the consumer reads nothing; batches of 200 stay under the bus
        // capacity (256) and yield so the forwarder keeps draining it.
        for batch in 0..5 {
            for i in 0..200 {
                bus.emit(SpeechEvent::user_speech_partial(
                    format!("{}", batch * 200 + i),
                    None,
                ));
            }
            // The forwarder reads continuously but tokio's cooperative budget makes it yield
            // every 128 events: let it finish this batch before the next one.
            let target = (batch + 1) * 200;
            for _ in 0..1000 {
                if rx.len() >= target {
                    break;
                }
                tokio::task::yield_now().await;
            }
            assert!(rx.len() >= target, "forwarder fell behind at batch {batch}");
        }
        for expected in 0..1000 {
            let event = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
                .await
                .expect("event within 5 s")
                .expect("channel open");
            assert_eq!(event.text.as_deref(), Some(expected.to_string().as_str()));
        }
        assert_eq!(lagged.load(Ordering::Relaxed), 0);
    }

    fn mock_agent() -> super::JsVoiceAgent {
        agent_with(crate::speech::registry::default_vendor_registry())
    }

    /// Next provider `start`: notifies `.0`, waits for `.1`, then fails when `.2` is set.
    type StartHold = Arc<std::sync::Mutex<Option<(Arc<Notify>, Arc<Notify>, bool)>>>;

    struct HeldStt {
        hold: StartHold,
    }

    #[async_trait::async_trait]
    impl node_webrtc_rust_speech::pipeline::SttProvider for HeldStt {
        fn vendor_name(&self) -> &'static str {
            "held-start"
        }
        async fn start(&mut self) -> node_webrtc_rust_speech::SpeechResult<()> {
            let hold = self.hold.lock().unwrap().take();
            if let Some((entered, go, fail)) = hold {
                entered.notify_one();
                go.notified().await;
                if fail {
                    return Err(node_webrtc_rust_speech::SpeechError::Stt(
                        "scripted start failure".into(),
                    ));
                }
            }
            Ok(())
        }
        async fn stop(&mut self) -> node_webrtc_rust_speech::SpeechResult<()> {
            Ok(())
        }
        async fn push_audio(
            &mut self,
            _pcm: bytes::Bytes,
        ) -> node_webrtc_rust_speech::SpeechResult<()> {
            Ok(())
        }
        async fn poll_transcript(
            &mut self,
        ) -> node_webrtc_rust_speech::SpeechResult<
            Option<node_webrtc_rust_speech::pipeline::SttTranscript>,
        > {
            Ok(None)
        }
        async fn finalize_utterance(&mut self) -> node_webrtc_rust_speech::SpeechResult<()> {
            Ok(())
        }
    }

    struct HeldFactory {
        hold: StartHold,
    }

    impl node_webrtc_rust_speech::pipeline::VendorFactory for HeldFactory {
        fn create_stt(
            &self,
            _config: &node_webrtc_rust_speech::SttConfig,
        ) -> node_webrtc_rust_speech::SpeechResult<
            Box<dyn node_webrtc_rust_speech::pipeline::SttProvider>,
        > {
            Ok(Box::new(HeldStt {
                hold: Arc::clone(&self.hold),
            }))
        }
        fn create_tts(
            &self,
            config: &node_webrtc_rust_speech::config::TtsConfig,
        ) -> node_webrtc_rust_speech::SpeechResult<Box<dyn node_webrtc_rust_speech::TtsProvider>>
        {
            node_webrtc_rust_speech::pipeline::VendorFactory::create_tts(
                &node_webrtc_rust_vendor_mock::MockFactory,
                config,
            )
        }
    }

    /// An attached agent whose STT provider starts can be held (and failed) by the test.
    async fn held_agent() -> (Arc<super::JsVoiceAgent>, StartHold) {
        use node_webrtc_rust_speech::config::{SttVendor, TtsVendor};
        let hold: StartHold = Arc::new(std::sync::Mutex::new(None));
        let mut registry = node_webrtc_rust_speech::VendorRegistry::new();
        registry.register_stt(
            SttVendor::Mock,
            Arc::new(HeldFactory {
                hold: Arc::clone(&hold),
            }),
        );
        registry.register_tts(
            TtsVendor::Mock,
            Arc::new(node_webrtc_rust_vendor_mock::MockFactory),
        );
        let js = Arc::new(agent_with(Arc::new(registry)));
        js.inner
            .attach(
                Arc::new(|| Ok(None)),
                Arc::new(|_pcm: bytes::Bytes, _ms: u32| Ok(())),
            )
            .await
            .unwrap();
        (js, hold)
    }

    /// Feeds speech so the agent emits a `VadTriggered`.
    async fn feed_speech(js: &super::JsVoiceAgent) {
        let loud: Vec<u8> = (0..1920)
            .flat_map(|_| (i16::MAX / 3).to_le_bytes())
            .collect();
        for _ in 0..20 {
            js.inner
                .process_inbound_pcm(bytes::Bytes::from(loud.clone()), 20)
                .await
                .unwrap();
        }
    }

    /// Reads events until a `VadTriggered` (true) or `null` (false).
    async fn next_until_vad(js: &super::JsVoiceAgent) -> bool {
        use crate::speech::types::JsSpeechEventType;
        loop {
            match js.next_speech_event().await.unwrap() {
                Some(e) if matches!(e.event_type, JsSpeechEventType::VadTriggered) => return true,
                Some(_) => {}
                None => return false,
            }
        }
    }

    /// A `nextSpeechEvent` awaited while `start()` is in flight (after an earlier `stop()`)
    /// stays pending and then gets the new session's events; it does not resolve `null`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn next_speech_event_during_start_waits_for_the_new_session() {
        let (js, hold) = held_agent().await;
        js.start(None).await.unwrap();
        js.stop().await.unwrap();
        let (entered, go) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        *hold.lock().unwrap() = Some((Arc::clone(&entered), Arc::clone(&go), false));
        let starting = Arc::clone(&js);
        let start = tokio::spawn(async move { starting.start(None).await });
        entered.notified().await;
        let consuming = Arc::clone(&js);
        let consumer = tokio::spawn(async move { next_until_vad(&consuming).await });
        go.notify_one();
        start.await.unwrap().unwrap();
        feed_speech(&js).await;
        let found = tokio::time::timeout(std::time::Duration::from_secs(10), consumer)
            .await
            .expect("an event within 10 s")
            .unwrap();
        assert!(found, "nextSpeechEvent resolved null during start()");
        js.stop().await.unwrap();
    }

    /// A start that fails leaves the agent stopped: a pending `nextSpeechEvent` resolves `null`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failed_start_ends_a_pending_next_speech_event() {
        let (js, hold) = held_agent().await;
        let (entered, go) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        *hold.lock().unwrap() = Some((Arc::clone(&entered), Arc::clone(&go), true));
        let starting = Arc::clone(&js);
        let start = tokio::spawn(async move { starting.start(None).await });
        entered.notified().await;
        let consuming = Arc::clone(&js);
        let consumer = tokio::spawn(async move { next_until_vad(&consuming).await });
        go.notify_one();
        assert!(start.await.unwrap().is_err());
        assert!(!js.inner.is_running());
        let found = tokio::time::timeout(std::time::Duration::from_secs(10), consumer)
            .await
            .expect("nextSpeechEvent resolved after the failed start")
            .unwrap();
        assert!(!found, "no event after a failed start");
    }

    fn agent_with(registry: Arc<node_webrtc_rust_speech::VendorRegistry>) -> super::JsVoiceAgent {
        use node_webrtc_rust_speech::config::{
            SttConfig, SttVendor, TtsConfig, TtsVendor, VadConfig, VoiceAgentConfig,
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
            vad: VadConfig {
                enabled: true,
                threshold: 0.05,
                min_speech_duration_ms: 40,
                min_silence_duration_ms: 40,
                ..VadConfig::default()
            },
            ..Default::default()
        };
        let agent = node_webrtc_rust_speech::VoiceAgent::new(config, registry).unwrap();
        let bus_rx = agent.subscribe_events();
        let (events_tx, events_rx) = tokio::sync::mpsc::unbounded_channel();
        // The forwarder runs on the test runtime instead of the napi one.
        tokio::spawn(forward_events(
            bus_rx,
            events_tx,
            Arc::new(AtomicU64::new(0)),
        ));
        super::JsVoiceAgent {
            inner: agent,
            state: Arc::new(tokio::sync::Mutex::new(super::VoiceAgentState {
                callback_wired: false,
                outbound: None,
            })),
            events_rx: Arc::new(tokio::sync::Mutex::new(events_rx)),
            forwarder_init: std::sync::Mutex::new(None),
            events_lagged: Arc::new(AtomicU64::new(0)),
            stop_notify: Arc::new(tokio::sync::Notify::new()),
            stopped: std::sync::atomic::AtomicBool::new(false),
            lifecycle: tokio::sync::Mutex::new(()),
            starts_pending: AtomicU64::new(0),
            native_inbound: std::sync::Mutex::new(None),
            call_order: crate::speech::call_order::CallOrder::default(),
            shared_reply_order: crate::speech::call_order::CallOrder::default(),
            tts_config_order: crate::speech::call_order::CallOrder::default(),
            stop_entered_hook: Notify::new(),
            start_waiting_hook: Notify::new(),
        }
    }

    /// `start()` called while `stop()` runs waits for the stop (lifecycle lock of the agent).
    /// Afterwards the agent runs, so `next_speech_event` must keep delivering the new
    /// session's events instead of resolving `null` once the queue is empty.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn start_during_stop_keeps_next_speech_event_open() {
        use crate::speech::types::JsSpeechEventType;
        let js = Arc::new(mock_agent());
        js.inner
            .attach(
                Arc::new(|| Ok(None)),
                Arc::new(|_pcm: bytes::Bytes, _ms: u32| Ok(())),
            )
            .await
            .unwrap();
        js.start(None).await.unwrap();

        let (entered, go) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let (hook_entered, hook_go) = (Arc::clone(&entered), Arc::clone(&go));
        js.inner.set_stop_stt_actor_hook(Some(Arc::new(move || {
            let (entered, go) = (Arc::clone(&hook_entered), Arc::clone(&hook_go));
            Box::pin(async move {
                entered.notify_one();
                go.notified().await;
            })
        })));
        let stopping = Arc::clone(&js);
        let stop = tokio::spawn(async move { stopping.stop().await });
        entered.notified().await;
        js.inner.set_stop_stt_actor_hook(None);
        let starting = Arc::clone(&js);
        let start = tokio::spawn(async move { starting.start(None).await });
        // The start waits for the stop (wrapper lock, held around the native stop).
        js.start_waiting_hook.notified().await;
        go.notify_one();
        stop.await.unwrap().unwrap();
        start.await.unwrap().unwrap();
        assert!(js.inner.is_running());

        let feeding = Arc::clone(&js);
        let feed = tokio::spawn(async move {
            let loud: Vec<u8> = (0..1920)
                .flat_map(|_| (i16::MAX / 3).to_le_bytes())
                .collect();
            for _ in 0..20 {
                feeding
                    .inner
                    .process_inbound_pcm(bytes::Bytes::from(loud.clone()), 20)
                    .await
                    .unwrap();
            }
        });
        let found = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                match js.next_speech_event().await.unwrap() {
                    Some(e) if matches!(e.event_type, JsSpeechEventType::VadTriggered) => {
                        return true
                    }
                    Some(_) => {}
                    None => return false,
                }
            }
        })
        .await
        .expect("an event within 10 s");
        feed.await.unwrap();
        assert!(
            found,
            "next_speech_event resolved null while the new session runs"
        );
        js.stop().await.unwrap();
    }

    /// `stop()` enters first, `start()` second, but the native agent runs the start first and
    /// the stop second (the test holds the stop between its entry and its native call). The
    /// agent ends stopped, so `stopped` must say so.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    // The held `native_inbound` guard is the barrier that holds the stop.
    #[allow(clippy::await_holding_lock)]
    async fn stop_entered_before_start_but_run_after_it_leaves_the_flag_set() {
        let (js, _hold) = held_agent().await;
        // The stop waits right after its entry, before its native call.
        let slot = js.native_inbound.lock().unwrap();
        let stopping = Arc::clone(&js);
        let stop = tokio::spawn(async move { stopping.stop().await });
        // Forced order: the stop has entered before the start enters.
        js.stop_entered_hook.notified().await;
        js.start(None).await.unwrap();
        assert!(js.inner.is_running());
        drop(slot);
        stop.await.unwrap().unwrap();
        assert!(!js.inner.is_running(), "the stop ran last");
        assert!(
            js.stopped.load(Ordering::SeqCst),
            "the agent is stopped but `stopped` is false"
        );
    }

    /// Spawns `first_spawned` and lets it run until it waits, then spawns `second_spawned`: the
    /// call made first is spawned last, so only the call order can put it first.
    async fn run_swapped<A, B>(
        first_made: A,
        second_made: B,
    ) -> (napi::Result<()>, napi::Result<()>)
    where
        A: std::future::Future<Output = napi::Result<()>> + Send + 'static,
        B: std::future::Future<Output = napi::Result<()>> + Send + 'static,
    {
        let second = tokio::spawn(second_made);
        // Runs until `second_made` waits for its predecessor.
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        let first = tokio::spawn(first_made);
        (first.await.unwrap(), second.await.unwrap())
    }

    /// `setSharedReplyActive` and `setLanguageIdEnabled` wait for the earlier calls of their queue.
    #[tokio::test]
    async fn shared_reply_and_language_id_wait_for_earlier_calls() {
        async fn waits_for<F>(earlier: crate::speech::call_order::CallTurn, call: F)
        where
            F: std::future::Future<Output = napi::Result<()>> + Send + 'static,
        {
            let call = tokio::spawn(call);
            for _ in 0..50 {
                tokio::task::yield_now().await;
            }
            assert!(!call.is_finished(), "the call did not wait for its turn");
            drop(earlier);
            call.await.unwrap().unwrap();
        }
        let js = mock_agent();
        let earlier = js.shared_reply_order.ticket();
        waits_for(earlier, js.ordered_set_shared_reply_active(true)).await;
        let earlier = js.call_order.ticket();
        waits_for(earlier, js.ordered_set_language_id_enabled(false)).await;
    }

    /// A toggle that still waits for its turn does not hold up `setSharedReplyActive`.
    #[tokio::test]
    async fn shared_reply_does_not_wait_for_the_other_toggles() {
        let js = mock_agent();
        let _waiting_toggle = js.call_order.ticket();
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            js.ordered_set_shared_reply_active(true),
        )
        .await
        .expect("setSharedReplyActive waited for another toggle")
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unawaited_stt_toggles_apply_in_call_order() {
        let js = mock_agent();
        let f1 = js.ordered_set_stt_enabled(false);
        let f2 = js.ordered_set_stt_enabled(true);
        let (r1, r2) = run_swapped(f1, f2).await;
        r1.unwrap();
        r2.unwrap();
        assert!(js.inner.stt_enabled().await, "the second call must win");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unawaited_hold_then_cancel_leaves_no_hold() {
        use crate::speech::types::JsSttHoldMode;
        let (js, _hold) = held_agent().await;
        js.start(None).await.unwrap();
        let f1 = js.ordered_begin_stt_hold(crate::speech::types::JsBeginSttHoldOptions {
            mode: JsSttHoldMode::BufferReplay,
            max_buffer_ms: None,
        });
        let f2 = js.ordered_cancel_stt_hold();
        let (r1, r2) = run_swapped(f1, f2).await;
        r1.unwrap();
        r2.unwrap();
        assert!(
            js.ordered_cancel_stt_hold().await.is_err(),
            "no hold is left active"
        );
        js.stop().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_call_does_not_block_the_next() {
        let (js, _hold) = held_agent().await;
        js.start(None).await.unwrap();
        let f1 = js.ordered_cancel_stt_hold();
        let f2 = js.ordered_set_stt_enabled(false);
        let (r1, r2) = run_swapped(f1, f2).await;
        assert!(r1.is_err(), "cancel without a hold fails");
        r2.unwrap();
        assert!(!js.inner.stt_enabled().await);
        js.stop().await.unwrap();
    }

    fn js_stt(language: &str) -> crate::speech::types::JsSttConfig {
        crate::speech::types::JsSttConfig {
            provider: crate::speech::types::JsSttVendor::Mock,
            model: None,
            model_path: None,
            language: Some(language.into()),
            api_key: None,
            endpoint: None,
            transport: None,
        }
    }

    fn js_tts(voice: &str) -> crate::speech::types::JsTtsConfig {
        crate::speech::types::JsTtsConfig {
            provider: crate::speech::types::JsTtsVendor::Mock,
            model: None,
            model_path: None,
            voice: Some(voice.into()),
            api_key: None,
            endpoint: None,
            post_utterance_silence_ms: None,
            sentence_case: None,
            transport: None,
        }
    }

    /// Records the language of every STT provider the agent creates.
    struct RecordingFactory {
        languages: Arc<std::sync::Mutex<Vec<Option<String>>>>,
    }

    impl node_webrtc_rust_speech::pipeline::VendorFactory for RecordingFactory {
        fn create_stt(
            &self,
            config: &node_webrtc_rust_speech::SttConfig,
        ) -> node_webrtc_rust_speech::SpeechResult<
            Box<dyn node_webrtc_rust_speech::pipeline::SttProvider>,
        > {
            self.languages.lock().unwrap().push(config.language.clone());
            node_webrtc_rust_speech::pipeline::VendorFactory::create_stt(
                &node_webrtc_rust_vendor_mock::MockFactory,
                config,
            )
        }
        fn create_tts(
            &self,
            config: &node_webrtc_rust_speech::config::TtsConfig,
        ) -> node_webrtc_rust_speech::SpeechResult<Box<dyn node_webrtc_rust_speech::TtsProvider>>
        {
            node_webrtc_rust_speech::pipeline::VendorFactory::create_tts(
                &node_webrtc_rust_vendor_mock::MockFactory,
                config,
            )
        }
    }

    async fn attach_and_start(js: &super::JsVoiceAgent) {
        js.inner
            .attach(
                Arc::new(|| Ok(None)),
                Arc::new(|_pcm: bytes::Bytes, _ms: u32| Ok(())),
            )
            .await
            .unwrap();
        js.start(None).await.unwrap();
    }

    /// Two unawaited `updateStt` calls: the config of the call made last is the one in use.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unawaited_stt_updates_apply_in_call_order() {
        use node_webrtc_rust_speech::config::{SttVendor, TtsVendor};
        let languages = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut registry = node_webrtc_rust_speech::VendorRegistry::new();
        registry.register_stt(
            SttVendor::Mock,
            Arc::new(RecordingFactory {
                languages: Arc::clone(&languages),
            }),
        );
        registry.register_tts(
            TtsVendor::Mock,
            Arc::new(node_webrtc_rust_vendor_mock::MockFactory),
        );
        let js = agent_with(Arc::new(registry));
        attach_and_start(&js).await;
        languages.lock().unwrap().clear();
        let f1 = js.ordered_update_stt(js_stt("de"));
        let f2 = js.ordered_update_stt(js_stt("fr"));
        let (r1, r2) =
            tokio::time::timeout(std::time::Duration::from_secs(10), run_swapped(f1, f2))
                .await
                .expect("both updates end");
        r1.unwrap();
        r2.unwrap();
        let seen = languages.lock().unwrap().clone();
        assert_eq!(
            seen.last().cloned().flatten().as_deref(),
            Some("fr"),
            "the config of the last call is the one in use: {seen:?}"
        );
        js.stop().await.unwrap();
    }

    /// An `updateStt` whose provider is slow to start holds up no other call: only the queueing
    /// is in the turn, the wait for the vendor is not.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_slow_stt_update_does_not_hold_up_a_toggle() {
        let (js, hold) = held_agent().await;
        js.start(None).await.unwrap();
        let (entered, go) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        *hold.lock().unwrap() = Some((Arc::clone(&entered), Arc::clone(&go), false));
        let update = tokio::spawn(js.ordered_update_stt(js_stt("de")));
        tokio::time::timeout(std::time::Duration::from_secs(10), entered.notified())
            .await
            .expect("the new STT provider starts");
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            js.ordered_set_stt_enabled(false),
        )
        .await
        .expect("the toggle waited for the slow STT update")
        .unwrap();
        assert!(
            !update.is_finished(),
            "the update still waits for the vendor"
        );
        go.notify_one();
        update.await.unwrap().unwrap();
        js.stop().await.unwrap();
    }

    /// `releaseSttHold` called after `beginSttHold` runs after it, also when spawned first.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn release_waits_for_an_earlier_begin() {
        use crate::speech::types::{JsReleaseSttHoldOptions, JsSttHoldMode};
        let (js, _hold) = held_agent().await;
        js.start(None).await.unwrap();
        let f1 = js.ordered_begin_stt_hold(crate::speech::types::JsBeginSttHoldOptions {
            mode: JsSttHoldMode::BufferReplay,
            max_buffer_ms: None,
        });
        let release = js.ordered_release_stt_hold(JsReleaseSttHoldOptions { replay: false });
        let f2 = async move { release.await.map(|_| ()) };
        let (r1, r2) = run_swapped(f1, f2).await;
        r1.unwrap();
        r2.unwrap();
        js.stop().await.unwrap();
    }

    /// Two unawaited `updateTts` calls: the config of the call made last is the one applied.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unawaited_tts_updates_apply_in_call_order() {
        use node_webrtc_rust_speech::SpeechEventKind;
        let js = mock_agent();
        attach_and_start(&js).await;
        let mut rx = js.inner.subscribe_events();
        let f1 = js.ordered_update_tts(js_tts("v1"), None);
        let f2 = js.ordered_update_tts(js_tts("v2"), None);
        let (r1, r2) = run_swapped(f1, f2).await;
        r1.unwrap();
        r2.unwrap();
        // The next synthesis job applies the pending config.
        js.inner
            .send_text_to_tts_with_options(
                "x",
                node_webrtc_rust_speech::SendTextToTtsOptions {
                    non_blocking: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let voice = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let event = rx.recv().await.expect("event bus open");
                if event.kind == SpeechEventKind::TtsConfigUpdated {
                    return event.voice;
                }
            }
        })
        .await
        .expect("the config is applied");
        assert_eq!(voice.as_deref(), Some("v2"));
        js.stop().await.unwrap();
    }

    /// `updateTts({ cancelInflight: true })` takes its cut when it is called: a send called after
    /// it and before the update runs is kept.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn update_tts_cancel_keeps_a_later_send() {
        use crate::speech::types::JsUpdateTtsOptions;
        use node_webrtc_rust_speech::SpeechEventKind;
        let js = mock_agent();
        attach_and_start(&js).await;
        let mut rx = js.inner.subscribe_events();
        // Parks the synthesis worker once it holds the job, so the order of the send and the
        // update does not depend on which thread is faster.
        let (parked, go) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let (p, g) = (Arc::clone(&parked), Arc::clone(&go));
        js.inner.set_tts_pre_synthesis_hook(Some(Arc::new(move |_| {
            let (p, g) = (Arc::clone(&p), Arc::clone(&g));
            Box::pin(async move {
                p.notify_one();
                g.notified().await;
            })
        })));
        let update = js.ordered_update_tts(
            js_tts("v1"),
            Some(JsUpdateTtsOptions {
                cancel_inflight: Some(true),
            }),
        );
        let ticket = js.inner.reserve_tts_send_for_reply(Some("rc"));
        js.inner
            .send_text_to_tts_reserved(
                ticket,
                "cc",
                node_webrtc_rust_speech::SendTextToTtsOptions {
                    non_blocking: true,
                    reply_id: Some("rc".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), parked.notified())
            .await
            .expect("the worker holds the send");
        update.await.unwrap();
        go.notify_one();
        let interrupted = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let event = rx.recv().await.expect("event bus open");
                if event.kind == SpeechEventKind::AgentReplyEnd
                    && event.reply_id.as_deref() == Some("rc")
                {
                    return event.interrupted;
                }
            }
        })
        .await
        .expect("the reply ends");
        assert_ne!(interrupted, Some(true), "the later send was cancelled");
        js.stop().await.unwrap();
    }

    /// `replayLastUtterance` waits for the earlier calls of the toggle queue.
    #[tokio::test]
    async fn replay_waits_for_an_earlier_call() {
        let js = mock_agent();
        let earlier = js.call_order.ticket();
        let replay = tokio::spawn(js.ordered_replay_last_utterance());
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        assert!(
            !replay.is_finished(),
            "the replay did not wait for its turn"
        );
        drop(earlier);
        let result = tokio::time::timeout(std::time::Duration::from_secs(10), replay)
            .await
            .expect("the replay ends")
            .unwrap();
        assert!(
            result.is_err(),
            "an agent that is not running cannot replay"
        );
    }

    #[test]
    fn stream_end_messages_match() {
        assert!(is_stream_end("read failed: DataChannel is not opened"));
        assert!(is_stream_end("io: ErrClosedPipe"));
        assert!(is_stream_end("write on closed pipe"));
        assert!(!is_stream_end("opus decode failed"));
    }
}
