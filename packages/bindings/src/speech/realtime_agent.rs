//! Speech-to-speech (`RealtimeVoiceAgent`) NAPI bindings.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use napi::bindgen_prelude::*;
use napi_derive::napi;
use node_webrtc_rust_mixer::{Frame, FRAME_BYTES};
use node_webrtc_rust_speech::inbound_pump::{spawn_inbound_pump, InboundPumpHandles, InboundRead};
use node_webrtc_rust_speech::{
    ConversationItem, PcmWriter, RealtimeEvent, RealtimeEventKind, RealtimeVoiceAgent,
    RealtimeVoiceAgentConfig, S2sSessionConfig, S2sTool, S2sVendor, ToolResultSource,
};
use tokio::sync::{broadcast, mpsc};

use crate::media::{JsLocalAudioTrack, JsMediaStreamTrack};
use crate::mixer::JsMixGraph;
use crate::speech::registry::default_vendor_registry;
use crate::speech::types::speech_err;
use crate::speech::voice_agent::is_stream_end;

/// Poll slice of `pullEvent` between stop checks.
const PULL_SLICE: Duration = Duration::from_millis(250);

#[napi(string_enum)]
#[derive(Debug)]
pub enum JsS2sVendor {
    #[napi(value = "openai")]
    Openai,
    #[napi(value = "fishaudio")]
    Fishaudio,
    #[napi(value = "gemini")]
    Gemini,
    #[napi(value = "meta")]
    Meta,
    #[napi(value = "soniox")]
    Soniox,
    /// Test-only scripted provider; see the vendor-mock crate README.
    #[napi(value = "mock")]
    Mock,
}

impl From<JsS2sVendor> for S2sVendor {
    fn from(value: JsS2sVendor) -> Self {
        match value {
            JsS2sVendor::Openai => Self::Openai,
            JsS2sVendor::Fishaudio => Self::Fishaudio,
            JsS2sVendor::Gemini => Self::Gemini,
            JsS2sVendor::Meta => Self::Meta,
            JsS2sVendor::Soniox => Self::Soniox,
            JsS2sVendor::Mock => Self::Mock,
        }
    }
}

/// A function tool declared to the vendor; the host executes it.
#[napi(object, js_name = "JsS2sTool")]
#[derive(Debug, Clone)]
pub struct JsS2sTool {
    pub name: String,
    pub description: String,
    /// JSON Schema of the arguments, as a JSON string.
    pub parameters_json: String,
}

/// No `Debug`: carries `apiKey`.
#[napi(object)]
#[derive(Clone)]
pub struct JsRealtimeVoiceAgentConfig {
    pub vendor: JsS2sVendor,
    pub model: Option<String>,
    pub voice: Option<String>,
    pub instructions: Option<String>,
    pub language: Option<String>,
    pub tools: Option<Vec<JsS2sTool>>,
    pub api_key: Option<String>,
    pub endpoint: Option<String>,
    pub delegate_model: Option<String>,
    pub user_transcripts: Option<bool>,
    pub tool_timeout_ms: Option<u32>,
    pub post_speech_silence_ms: Option<u32>,
    pub debug: Option<bool>,
    pub raw_vendor_events: Option<bool>,
    pub conversation_max_items: Option<u32>,
}

/// Converts the JS config. An unparsable `parametersJson` is an error naming the tool.
pub(crate) fn realtime_config_from_js(
    js: JsRealtimeVoiceAgentConfig,
) -> Result<RealtimeVoiceAgentConfig> {
    let mut tools = Vec::new();
    for tool in js.tools.unwrap_or_default() {
        let parameters: serde_json::Value =
            serde_json::from_str(&tool.parameters_json).map_err(|e| {
                Error::from_reason(format!(
                    "invalid parametersJson for tool '{}': {e}",
                    tool.name
                ))
            })?;
        tools.push(S2sTool {
            name: tool.name,
            description: tool.description,
            parameters,
        });
    }
    let session = S2sSessionConfig {
        vendor: js.vendor.into(),
        model: js.model,
        voice: js.voice,
        instructions: js.instructions,
        language: js.language,
        tools,
        api_key: js.api_key,
        endpoint: js.endpoint,
        delegate_model: js.delegate_model,
        user_transcripts: js.user_transcripts.unwrap_or(true),
        raw_vendor_events: js.raw_vendor_events.unwrap_or(false),
        tool_timeout_ms: None,
    };
    let mut cfg = RealtimeVoiceAgentConfig::new(session);
    if let Some(v) = js.tool_timeout_ms {
        cfg.tool_timeout_ms = u64::from(v);
    }
    if let Some(v) = js.post_speech_silence_ms {
        cfg.post_speech_silence_ms = v;
    }
    if let Some(v) = js.conversation_max_items {
        cfg.conversation_max_items = v as usize;
    }
    cfg.debug = js.debug.unwrap_or(false);
    cfg.raw_vendor_events = js.raw_vendor_events.unwrap_or(false);
    Ok(cfg)
}

/// One history item. `kind` is `user`, `agent` or `tool_call`. For `tool_call`,
/// `startedAtMs` is the call time and `endedAtMs` the answer time.
#[napi(object)]
#[derive(Debug, Clone, Default)]
pub struct JsConversationItem {
    pub kind: String,
    pub id: String,
    pub text: Option<String>,
    pub heard_text: Option<String>,
    pub interrupted: Option<bool>,
    pub played_ms: Option<u32>,
    pub text_source: Option<String>,
    pub call_id: Option<String>,
    pub name: Option<String>,
    pub arguments: Option<String>,
    pub output: Option<String>,
    pub is_error: Option<bool>,
    pub source: Option<String>,
    pub cancelled: Option<bool>,
    pub started_at_ms: i64,
    pub ended_at_ms: Option<i64>,
}

fn ms(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

fn text_source_str(s: node_webrtc_rust_speech::TextSource) -> String {
    match s {
        node_webrtc_rust_speech::TextSource::VendorFinal => "vendor_final",
        node_webrtc_rust_speech::TextSource::AssembledDeltas => "assembled_deltas",
    }
    .to_string()
}

pub(crate) fn conversation_item_to_js(item: ConversationItem) -> JsConversationItem {
    match item {
        ConversationItem::User {
            id,
            text,
            started_at_ms,
            ended_at_ms,
            text_source,
        } => JsConversationItem {
            kind: "user".into(),
            id,
            text: Some(text),
            text_source: Some(text_source_str(text_source)),
            started_at_ms: ms(started_at_ms),
            ended_at_ms: Some(ms(ended_at_ms)),
            ..Default::default()
        },
        ConversationItem::Agent {
            id,
            text,
            heard_text,
            interrupted,
            played_ms,
            started_at_ms,
            ended_at_ms,
            text_source,
        } => JsConversationItem {
            kind: "agent".into(),
            id,
            text: Some(text),
            heard_text,
            interrupted: Some(interrupted),
            played_ms: Some(played_ms),
            text_source: Some(text_source_str(text_source)),
            started_at_ms: ms(started_at_ms),
            ended_at_ms: Some(ms(ended_at_ms)),
            ..Default::default()
        },
        ConversationItem::ToolCall {
            id,
            call_id,
            name,
            arguments,
            output,
            is_error,
            source,
            cancelled,
            called_at_ms,
            answered_at_ms,
        } => JsConversationItem {
            kind: "tool_call".into(),
            id,
            call_id: Some(call_id),
            name: Some(name),
            arguments: Some(arguments),
            output,
            is_error: Some(is_error),
            source,
            cancelled: Some(cancelled),
            started_at_ms: ms(called_at_ms),
            ended_at_ms: answered_at_ms.map(ms),
            ..Default::default()
        },
    }
}

/// One event. `type` is the snake_case event kind; only the fields that belong to it are set.
#[napi(object)]
#[derive(Debug, Clone, Default)]
pub struct JsRealtimeEvent {
    #[napi(js_name = "type")]
    pub event_type: String,
    pub text: Option<String>,
    pub is_final: Option<bool>,
    pub call_id: Option<String>,
    pub name: Option<String>,
    pub arguments: Option<String>,
    pub output: Option<String>,
    pub is_error: Option<bool>,
    pub duration_ms: Option<i64>,
    pub source: Option<String>,
    pub call_ids: Option<Vec<String>>,
    pub played_ms: Option<u32>,
    pub interrupted: Option<bool>,
    pub item: Option<JsConversationItem>,
    pub json: Option<String>,
    pub code: Option<String>,
    pub error: Option<String>,
    /// `error` only: the session cannot continue.
    pub fatal: Option<bool>,
    pub reason: Option<String>,
}

pub(crate) fn realtime_event_to_js(ev: RealtimeEvent) -> JsRealtimeEvent {
    let event_type = serde_json::to_value(ev.kind)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default();
    JsRealtimeEvent {
        event_type,
        text: ev.text,
        is_final: ev.is_final.then_some(true),
        call_id: ev.call_id,
        name: ev.name,
        arguments: ev.arguments,
        output: ev.output,
        is_error: ev.is_error.then_some(true),
        duration_ms: ev.duration_ms.map(ms),
        source: ev.source,
        call_ids: (!ev.call_ids.is_empty()).then_some(ev.call_ids),
        played_ms: ev.played_ms,
        interrupted: ev.interrupted.then_some(true),
        item: ev.item.map(conversation_item_to_js),
        json: ev.json,
        code: ev.code,
        error: ev.error,
        fatal: ev.fatal.then_some(true),
        reason: ev.reason,
    }
}

/// Moves every bus event into `tx` in order. The bus holds 1024 events, so this must keep
/// reading; it runs natively, so a stalled JS thread cannot make it lag.
pub(crate) async fn forward_realtime_events(
    mut rx: broadcast::Receiver<RealtimeEvent>,
    tx: mpsc::UnboundedSender<RealtimeEvent>,
    lagged: Arc<AtomicU64>,
    closed_forwarded: Arc<AtomicBool>,
) {
    loop {
        match rx.recv().await {
            Ok(event) => {
                let is_closed = event.kind == RealtimeEventKind::Closed;
                if tx.send(event).is_err() {
                    break;
                }
                // Only after the event is queued: `pull_event` may end once it sees this.
                if is_closed {
                    closed_forwarded.store(true, Ordering::SeqCst);
                }
            }
            Err(broadcast::error::RecvError::Lagged(n)) => {
                lagged.fetch_add(n, Ordering::Relaxed);
                eprintln!("[s2s] realtime events lagged: {n} dropped before the JS forwarder");
            }
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
}

/// `host` (default) or `handler`. `timeout` is set by the agent only.
fn parse_tool_result_source(source: Option<&str>) -> Result<ToolResultSource> {
    match source {
        None | Some("host") => Ok(ToolResultSource::Host),
        Some("handler") => Ok(ToolResultSource::Handler),
        Some(other) => Err(Error::from_reason(format!(
            "invalid tool result source '{other}' (expected 'host' or 'handler')"
        ))),
    }
}

/// The writer cannot change once the session runs.
fn check_attach_allowed(starting: bool, started: bool) -> Result<()> {
    if starting || started {
        return Err(Error::from_reason("attach before start"));
    }
    Ok(())
}

/// Waits for the next event. When `ended()` fires on a timeout slice, the queue is drained once
/// more first, so an event that arrived just before the check (the final `closed`) is returned
/// and only the following call yields `None`.
async fn next_event(
    rx: &mut mpsc::UnboundedReceiver<RealtimeEvent>,
    slice: Duration,
    ended: impl Fn() -> bool,
) -> Option<RealtimeEvent> {
    loop {
        if let Ok(event) = tokio::time::timeout(slice, rx.recv()).await {
            return event;
        }
        if ended() {
            return rx.try_recv().ok();
        }
    }
}

/// Writes agent frames into `outbound_track`.
fn pcm_writer_for(outbound_track: &JsLocalAudioTrack) -> PcmWriter {
    let track = outbound_track.inner();
    // Live Arc so `setWriteSampleTee` after attach still receives agent frames.
    let write_tee = outbound_track.write_tee_handle();
    let tts_sink = outbound_track.tts_sink_handle();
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
}

/// Speech-to-speech session. It starts on one peer connection and can move to another one.
#[napi]
pub struct JsRealtimeVoiceAgent {
    inner: Arc<RealtimeVoiceAgent>,
    /// Set first thing in `start`, so an `attach` that races a slow start is rejected too.
    starting: AtomicBool,
    started: AtomicBool,
    stopped: AtomicBool,
    /// Events forwarded from the broadcast bus; drained by `pull_event`.
    events_rx: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<RealtimeEvent>>>,
    /// Bus receiver and sender half, consumed by the forwarder spawned on the first `start`.
    forwarder_init: std::sync::Mutex<
        Option<(
            broadcast::Receiver<RealtimeEvent>,
            mpsc::UnboundedSender<RealtimeEvent>,
        )>,
    >,
    /// Broadcast events lost before the forwarder (never expected: the forwarder is native).
    events_lagged: Arc<AtomicU64>,
    /// Set once a `closed` event is in `events_rx`. Ends `pull_event` after the queue drains.
    closed_forwarded: Arc<AtomicBool>,
    native_inbound: std::sync::Mutex<Option<InboundPumpHandles>>,
}

impl Drop for JsRealtimeVoiceAgent {
    fn drop(&mut self) {
        self.abort_native_inbound();
    }
}

impl JsRealtimeVoiceAgent {
    fn abort_native_inbound(&self) {
        if let Ok(mut slot) = self.native_inbound.lock() {
            if let Some(handles) = slot.take() {
                handles.abort();
            }
        }
    }
}

#[napi]
impl JsRealtimeVoiceAgent {
    #[napi(constructor)]
    pub fn new(config: JsRealtimeVoiceAgentConfig) -> Result<Self> {
        let cfg = realtime_config_from_js(config)?;
        let inner = Arc::new(RealtimeVoiceAgent::new(cfg, default_vendor_registry()));
        let bus_rx = inner.subscribe_events();
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        Ok(Self {
            inner,
            starting: AtomicBool::new(false),
            started: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            events_rx: Arc::new(tokio::sync::Mutex::new(events_rx)),
            forwarder_init: std::sync::Mutex::new(Some((bus_rx, events_tx))),
            events_lagged: Arc::new(AtomicU64::new(0)),
            closed_forwarded: Arc::new(AtomicBool::new(false)),
            native_inbound: std::sync::Mutex::new(None),
        })
    }

    /// Attaches the outbound local audio track the agent speaks into.
    #[napi]
    pub fn attach(&self, outbound_track: &JsLocalAudioTrack) -> Result<()> {
        check_attach_allowed(
            self.starting.load(Ordering::SeqCst),
            self.started.load(Ordering::SeqCst),
        )?;
        self.inner.attach(pcm_writer_for(outbound_track));
        Ok(())
    }

    #[napi]
    pub async fn start(&self) -> Result<()> {
        self.starting.store(true, Ordering::SeqCst);
        self.stopped.store(false, Ordering::SeqCst);
        // Spawned here (not in the constructor, which may run outside the runtime).
        let init = self.forwarder_init.lock().ok().and_then(|mut g| g.take());
        if let Some((rx, tx)) = init {
            napi::bindgen_prelude::spawn(forward_realtime_events(
                rx,
                tx,
                Arc::clone(&self.events_lagged),
                Arc::clone(&self.closed_forwarded),
            ));
        }
        if let Err(e) = self.inner.start().await {
            // A failed start leaves the agent unstarted, so `attach` is allowed again.
            self.starting.store(false, Ordering::SeqCst);
            return Err(speech_err(e));
        }
        self.started.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// Takes the agent off its connection: ends the native inbound loop and stops writing to the
    /// outbound track. The provider session stays open, and agent audio that was not played yet
    /// is held for `resume`.
    #[napi]
    pub fn detach_media(&self) {
        // The abort may take effect later; frames of the old loop are refused by their epoch.
        self.abort_native_inbound();
        self.inner.detach_media();
    }

    /// Continues a running, detached agent on a new outbound track. Throws when the agent is not
    /// running or not detached. Call `startNativeInbound` (or push frames) for the new inbound
    /// track afterwards.
    #[napi]
    pub fn resume(&self, outbound_track: &JsLocalAudioTrack) -> Result<()> {
        self.inner
            .resume_media(pcm_writer_for(outbound_track))
            .map_err(speech_err)
    }

    /// Runs the inbound PCM loop natively: reads `track`, pushes frames into `mix_graph` for
    /// `participant_id` (unless globally muted), notifies the track's read tee and feeds the
    /// agent. Call when `start` begins (not after it resolves): frames read while the provider
    /// session opens are held natively and sent first once it is open. After `detachMedia` it can
    /// be called again for the next track.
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
        // `abort` ends a loop only at its next wait; the epoch keeps an ended loop from acting on
        // the connection that replaced it.
        let epoch = self.inner.media_epoch();
        let read_agent = Arc::clone(&self.inner);
        let tee_agent = Arc::clone(&self.inner);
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
                if tee_agent.media_epoch() != epoch {
                    return;
                }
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
            move |pcm, dur, _concealed| {
                let agent = Arc::clone(&process_agent);
                async move {
                    agent
                        .process_inbound_pcm_at(epoch, pcm, dur)
                        .await
                        .map_err(|e| e.to_string())
                }
            },
            move || read_agent.accepts_inbound() && read_agent.media_epoch() == epoch,
            napi::bindgen_prelude::spawn,
        ));
        Ok(())
    }

    /// Next event, in order. Resolves `null` once the session is stopped or closed and the
    /// queue is drained. Use from one consumer only.
    #[napi]
    pub async fn pull_event(&self) -> Result<Option<JsRealtimeEvent>> {
        let mut rx = self.events_rx.lock().await;
        // Not `is_running()`: that turns false when `stop` begins, up to 2 s before `closed`.
        let ended = || {
            self.closed_forwarded.load(Ordering::SeqCst)
                || (self.stopped.load(Ordering::SeqCst) && !self.started.load(Ordering::SeqCst))
        };
        Ok(next_event(&mut rx, PULL_SLICE, ended)
            .await
            .map(realtime_event_to_js))
    }

    #[napi]
    pub async fn submit_tool_result(
        &self,
        call_id: String,
        output: String,
        is_error: Option<bool>,
        source: Option<String>,
    ) -> Result<()> {
        let source = parse_tool_result_source(source.as_deref())?;
        self.inner
            .submit_tool_result_from(&call_id, &output, is_error.unwrap_or(false), source)
            .await
            .map_err(speech_err)
    }

    /// Snapshot of the conversation log (open items included), in start order.
    #[napi]
    pub fn conversation(&self) -> Vec<JsConversationItem> {
        self.inner
            .conversation()
            .into_iter()
            .map(conversation_item_to_js)
            .collect()
    }

    #[napi]
    pub async fn stop(&self) -> Result<()> {
        self.abort_native_inbound();
        let result = self.inner.stop().await.map_err(speech_err);
        self.stopped.store(true, Ordering::SeqCst);
        result
    }

    /// Pushes one inbound frame (48 kHz stereo s16le) into the agent. For the JS inbound loop
    /// only (a wrapped `readSample`, `NWR_NATIVE_INBOUND=0` or a JS-only mixer); the native
    /// loop of `startNativeInbound` feeds the agent itself. Frames pushed before the provider
    /// session is open (before or during `start`) are held, up to 5 s with the oldest dropped,
    /// and sent first once it opens. Frames pushed while detached are ignored. Rejects after
    /// `stop` or once the session is closed.
    #[napi]
    pub async fn push_inbound_pcm(&self, data: Buffer, duration_ms: u32) -> Result<()> {
        self.inner
            .process_inbound_pcm(Bytes::copy_from_slice(data.as_ref()), duration_ms)
            .await
            .map_err(speech_err)
    }

    #[napi]
    pub fn is_running(&self) -> bool {
        self.inner.is_running()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> JsRealtimeVoiceAgentConfig {
        JsRealtimeVoiceAgentConfig {
            vendor: JsS2sVendor::Openai,
            model: Some("gpt-realtime".into()),
            voice: None,
            instructions: None,
            language: None,
            tools: None,
            api_key: Some("sk-test".into()),
            endpoint: None,
            delegate_model: None,
            user_transcripts: None,
            tool_timeout_ms: None,
            post_speech_silence_ms: None,
            debug: None,
            raw_vendor_events: None,
            conversation_max_items: None,
        }
    }

    #[test]
    fn invalid_parameters_json_is_an_error_naming_the_tool() {
        let mut cfg = base();
        cfg.tools = Some(vec![JsS2sTool {
            name: "lookup".into(),
            description: "d".into(),
            parameters_json: "{not json".into(),
        }]);
        let Err(err) = realtime_config_from_js(cfg) else {
            panic!("invalid parametersJson must fail");
        };
        assert!(err.reason.contains("lookup"), "{}", err.reason);
        assert!(!err.reason.contains("sk-test"));
    }

    #[test]
    fn tools_and_defaults_are_mapped() {
        let mut cfg = base();
        cfg.tools = Some(vec![JsS2sTool {
            name: "lookup".into(),
            description: "find".into(),
            parameters_json: r#"{"type":"object","properties":{}}"#.into(),
        }]);
        cfg.tool_timeout_ms = Some(5000);
        cfg.raw_vendor_events = Some(true);
        let out = realtime_config_from_js(cfg).unwrap();
        assert_eq!(out.session.tools.len(), 1);
        assert_eq!(out.session.tools[0].name, "lookup");
        assert_eq!(out.session.tools[0].parameters["type"], "object");
        assert_eq!(out.session.vendor, S2sVendor::Openai);
        assert!(out.session.user_transcripts);
        assert_eq!(out.tool_timeout_ms, 5000);
        assert!(out.raw_vendor_events && out.session.raw_vendor_events);
        assert_eq!(out.conversation_max_items, 2000);
    }

    fn ev(n: usize) -> RealtimeEvent {
        let mut e = RealtimeEvent::new(node_webrtc_rust_speech::RealtimeEventKind::Usage);
        e.text = Some(n.to_string());
        e
    }

    #[tokio::test]
    async fn forwarder_delivers_every_event_in_order_and_counts_lag() {
        let (btx, brx) = broadcast::channel(4);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let lagged = Arc::new(AtomicU64::new(0));
        for i in 0..3 {
            btx.send(ev(i)).unwrap();
        }
        drop(btx);
        forward_realtime_events(brx, tx, Arc::clone(&lagged), Arc::default()).await;
        for i in 0..3 {
            assert_eq!(rx.recv().await.unwrap().text, Some(i.to_string()));
        }
        assert!(rx.recv().await.is_none());
        assert_eq!(lagged.load(Ordering::Relaxed), 0);

        let (btx, brx) = broadcast::channel(4);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let lagged = Arc::new(AtomicU64::new(0));
        for i in 0..6 {
            btx.send(ev(i)).unwrap();
        }
        drop(btx);
        forward_realtime_events(brx, tx, Arc::clone(&lagged), Arc::default()).await;
        assert_eq!(lagged.load(Ordering::Relaxed), 2);
        for i in 2..6 {
            assert_eq!(rx.recv().await.unwrap().text, Some(i.to_string()));
        }
        assert!(rx.recv().await.is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pull_event_resolves_null_after_stop() {
        let agent = JsRealtimeVoiceAgent::new(base()).unwrap();
        agent.stop().await.unwrap();
        let out = tokio::time::timeout(Duration::from_secs(2), agent.pull_event()).await;
        assert!(matches!(out, Ok(Ok(None))));
    }

    #[test]
    fn attach_after_start_is_an_error() {
        let Err(err) = check_attach_allowed(false, true) else {
            panic!("attach after start must fail");
        };
        assert!(err.reason.contains("attach before start"));
        assert!(check_attach_allowed(false, false).is_ok());
    }

    #[test]
    fn attach_while_start_is_in_flight_is_an_error() {
        let Err(err) = check_attach_allowed(true, false) else {
            panic!("attach while starting must fail");
        };
        assert!(err.reason.contains("attach before start"));
    }

    #[tokio::test]
    async fn queued_closed_is_returned_before_the_end_check_yields_none() {
        use node_webrtc_rust_speech::RealtimeEventKind;
        let (tx, mut rx) = mpsc::unbounded_channel();
        // The event lands right before the end check runs.
        let ended = || {
            tx.send(RealtimeEvent::new(RealtimeEventKind::Closed))
                .unwrap();
            true
        };
        let first = next_event(&mut rx, Duration::from_millis(10), ended).await;
        assert_eq!(first.map(|e| e.kind), Some(RealtimeEventKind::Closed));
        let second = next_event(&mut rx, Duration::from_millis(10), || true).await;
        assert!(second.is_none());
    }

    #[test]
    fn event_maps_kind_and_item() {
        use node_webrtc_rust_speech::RealtimeEventKind;
        let mut ev = RealtimeEvent::new(RealtimeEventKind::ToolCall);
        ev.call_id = Some("c1".into());
        let js = realtime_event_to_js(ev);
        assert_eq!(js.event_type, "tool_call");
        assert_eq!(js.call_id.as_deref(), Some("c1"));
        assert!(js.fatal.is_none() && js.call_ids.is_none());
    }

    #[tokio::test]
    async fn forwarder_marks_closed_only_after_it_is_queued() {
        let (btx, brx) = broadcast::channel(4);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let flag = Arc::new(AtomicBool::new(false));
        btx.send(ev(1)).unwrap();
        btx.send(RealtimeEvent::new(RealtimeEventKind::Closed))
            .unwrap();
        drop(btx);
        forward_realtime_events(brx, tx, Arc::default(), Arc::clone(&flag)).await;
        assert!(flag.load(Ordering::SeqCst));
        assert_eq!(rx.try_recv().unwrap().kind, RealtimeEventKind::Usage);
        assert_eq!(rx.try_recv().unwrap().kind, RealtimeEventKind::Closed);
    }

    #[tokio::test]
    async fn pull_does_not_end_while_stop_is_still_closing() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            tx.send(RealtimeEvent::new(RealtimeEventKind::Closed))
                .unwrap();
        });
        // `closed_forwarded` is still false, so the end check never fires.
        let got = next_event(&mut rx, Duration::from_millis(10), || false).await;
        assert_eq!(got.map(|e| e.kind), Some(RealtimeEventKind::Closed));
    }

    #[test]
    fn tool_result_source_accepts_host_and_handler_only() {
        assert_eq!(
            parse_tool_result_source(None).unwrap(),
            ToolResultSource::Host
        );
        assert_eq!(
            parse_tool_result_source(Some("handler")).unwrap(),
            ToolResultSource::Handler
        );
        let Err(err) = parse_tool_result_source(Some("timeout")) else {
            panic!("timeout must be rejected");
        };
        assert!(err.reason.contains("timeout"));
    }
}
