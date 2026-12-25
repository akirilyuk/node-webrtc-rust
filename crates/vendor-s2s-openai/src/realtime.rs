//! OpenAI Realtime GA protocol over WebSocket, profile-driven so the Fish Audio adapter can reuse
//! it. The socket reader task is the only reader; it ends on a close frame, a read error or
//! `close()`. Message shapes follow the published Realtime guide and client/server event
//! references (see the commit body).
//!
//! The key is never logged or put into an error message.

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use node_webrtc_rust_speech::error::SpeechResult;
use node_webrtc_rust_speech::s2s::{
    s2s_debug, PlaybackReport, S2sAudioFormat, S2sOutput, S2sProvider, S2sSessionConfig,
};
use serde_json::{json, Map, Value};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;

use crate::ws::{closed_error, connect, vendor_error, ws_base, CLOSE_BOUND, SEND_BOUND, WS_BOUND};

pub(crate) const DEFAULT_ENDPOINT: &str = "wss://api.openai.com";
const CMD_QUEUE: usize = 256;

/// Per-vendor differences of the Realtime GA protocol.
#[derive(Clone)]
pub struct RealtimeGaProfile {
    /// Full websocket URL including `?model=`.
    pub url: String,
    /// Header that carries `Bearer <key>`.
    pub auth_header: &'static str,
    pub vendor_name: &'static str,
    /// Input PCM rate (the guide: PCM is 24 kHz only).
    pub input_rate: u32,
    /// Validates `cfg.voice` before the session starts.
    pub voice_check: fn(&str) -> SpeechResult<()>,
    /// Send `response.create` after the last pending tool result (OpenAI true, Fish false).
    pub send_response_create_after_tool: bool,
    /// Send `conversation.item.truncate` after an interruption (OpenAI true, Fish false).
    pub truncate_on_interrupt: bool,
    /// Extra fields merged into the `session` object of `session.update`.
    pub extra_session: Map<String, Value>,
    /// `audio.input.transcription.model` (OpenAI `gpt-transcribe`). `None` sends only the
    /// language (Fish), as `{}` when no language is set.
    pub transcription_model: Option<&'static str>,
    /// The provider needs a continuous input stream (silence included).
    pub needs_continuous_input: bool,
    /// Maps an HTTP status at the websocket upgrade to a message.
    pub status_message: fn(u16) -> Option<&'static str>,
}

fn no_status_message(_: u16) -> Option<&'static str> {
    None
}

fn any_voice(_: &str) -> SpeechResult<()> {
    Ok(())
}

/// `wss://api.openai.com/v1/realtime?model=<model>`; `endpoint` (tests) replaces the host and
/// may use `http`/`https`/`ws`/`wss`.
pub fn openai_profile(model: &str, endpoint: Option<&str>) -> RealtimeGaProfile {
    let base = ws_base(endpoint.unwrap_or(DEFAULT_ENDPOINT));
    RealtimeGaProfile {
        url: format!("{base}/v1/realtime?model={model}"),
        auth_header: "authorization",
        vendor_name: "openai",
        input_rate: 24000,
        voice_check: any_voice,
        send_response_create_after_tool: true,
        truncate_on_interrupt: true,
        extra_session: Map::new(),
        transcription_model: Some("gpt-transcribe"),
        needs_continuous_input: false,
        status_message: no_status_message,
    }
}

pub(crate) enum Command {
    Text(String),
    Close,
}

/// Assistant audio item received so far.
#[derive(Clone)]
struct AudioItem {
    item_id: String,
    content_index: i64,
    /// Received audio duration (24 kHz s16 mono: bytes / 48).
    received_ms: u64,
}

#[derive(Default)]
struct Truncate {
    /// Assistant audio items in arrival order, until the agent reports playback done. The front
    /// item is the one playing.
    items: VecDeque<AudioItem>,
    /// Ids of the items that were queued when the user started speaking over them.
    interrupted: Option<Vec<String>>,
}

/// The item that was playing after `played_ms` of cumulative playback over `items` (arrival
/// order) and the ms played within it. Played ms beyond an item's received ms carry into the
/// next item; the last item takes the remainder, clamped to its received ms (the server errors
/// when `audio_end_ms` exceeds the audio it sent).
fn truncate_target(items: &[AudioItem], played_ms: u64) -> Option<(AudioItem, u64)> {
    let mut left = played_ms;
    for (i, item) in items.iter().enumerate() {
        if left >= item.received_ms && i + 1 < items.len() {
            left -= item.received_ms;
            continue;
        }
        return Some((item.clone(), left.min(item.received_ms)));
    }
    None
}

/// Rounding slack when deciding that an item was fully played.
const PLAYED_TOLERANCE_MS: u64 = 20;

/// Pops the front items that `played_ms` of cumulative playback fully covers (within
/// `PLAYED_TOLERANCE_MS`, so a rounding shortfall does not leave a stale item behind).
fn pop_played(items: &mut VecDeque<AudioItem>, played_ms: u64) {
    let mut left = played_ms;
    while let Some(front) = items.front() {
        if front.received_ms > left + PLAYED_TOLERANCE_MS {
            break;
        }
        left = left.saturating_sub(front.received_ms);
        items.pop_front();
    }
}

struct Shared {
    alive: AtomicBool,
    stop: Notify,
    fail: Mutex<Option<String>>,
    pending_calls: Mutex<HashSet<String>>,
    /// A response is in progress (between its first event and `response.done`).
    response_open: AtomicBool,
    /// All tool results are in but the response is still open: send `response.create` at its
    /// `response.done`.
    create_due: AtomicBool,
    truncate: Mutex<Truncate>,
}

struct Inner {
    cmd_tx: mpsc::Sender<Command>,
    out_rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<S2sOutput>>,
    shared: Arc<Shared>,
    reader: Mutex<Option<JoinHandle<()>>>,
    writer: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        for h in [&self.reader, &self.writer] {
            if let Some(h) = h.lock().unwrap_or_else(|e| e.into_inner()).take() {
                h.abort();
            }
        }
    }
}

/// One Realtime GA session.
pub struct RealtimeGaSession {
    profile: RealtimeGaProfile,
    api_key: String,
    inner: Mutex<Option<Arc<Inner>>>,
}

impl RealtimeGaSession {
    pub fn new(profile: RealtimeGaProfile, api_key: String) -> Self {
        Self {
            profile,
            api_key,
            inner: Mutex::new(None),
        }
    }

    fn inner(&self) -> SpeechResult<Arc<Inner>> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| vendor_error(self.profile.vendor_name, "s2s session not open"))
    }

    async fn send_text(&self, inner: &Inner, text: String) -> SpeechResult<()> {
        let name = self.profile.vendor_name;
        if !inner.shared.alive.load(Ordering::SeqCst) {
            return Err(closed_error(name));
        }
        match inner
            .cmd_tx
            .send_timeout(Command::Text(text), SEND_BOUND)
            .await
        {
            Ok(()) => Ok(()),
            Err(mpsc::error::SendTimeoutError::Timeout(_)) => {
                Err(vendor_error(name, format!("{name} s2s send stalled")))
            }
            Err(mpsc::error::SendTimeoutError::Closed(_)) => Err(closed_error(name)),
        }
    }

    async fn send_json(&self, inner: &Inner, v: Value) -> SpeechResult<()> {
        let kind = v.get("type").and_then(Value::as_str).unwrap_or("?");
        if kind != "input_audio_buffer.append" {
            s2s_debug(self.profile.vendor_name, "send", kind, "");
        }
        self.send_text(inner, v.to_string()).await
    }
}

/// The `session.update` event (`session.type:"realtime"`, PCM 24 kHz, semantic VAD).
fn session_update(profile: &RealtimeGaProfile, cfg: &S2sSessionConfig) -> Value {
    let mut input = Map::new();
    input.insert(
        "format".into(),
        json!({"type": "audio/pcm", "rate": profile.input_rate}),
    );
    if cfg.user_transcripts {
        let lang = cfg.language.as_deref().filter(|l| !l.is_empty());
        match profile.transcription_model {
            Some(model) => {
                let mut t = Map::new();
                t.insert("model".into(), json!(model));
                if let Some(lang) = lang {
                    t.insert("languages".into(), json!([lang]));
                }
                input.insert("transcription".into(), Value::Object(t));
            }
            // Fish: the object takes one optional field, `language`; `{}` turns transcripts on.
            None => {
                let t = match lang {
                    Some(lang) => json!({"language": lang}),
                    None => json!({}),
                };
                input.insert("transcription".into(), t);
            }
        }
    }
    input.insert(
        "turn_detection".into(),
        json!({"type": "semantic_vad", "create_response": true, "interrupt_response": true}),
    );
    let mut audio = Map::new();
    audio.insert("input".into(), Value::Object(input));
    if let Some(voice) = cfg.voice.as_deref().filter(|v| !v.is_empty()) {
        audio.insert("output".into(), json!({"voice": voice}));
    }
    let mut session = Map::new();
    session.insert("type".into(), json!("realtime"));
    if let Some(i) = cfg.instructions.as_deref().filter(|i| !i.is_empty()) {
        session.insert("instructions".into(), json!(i));
    }
    if !cfg.tools.is_empty() {
        let tools: Vec<Value> = cfg
            .tools
            .iter()
            .map(|t| {
                json!({"type": "function", "name": t.name, "description": t.description,
                       "parameters": t.parameters})
            })
            .collect();
        session.insert("tools".into(), Value::Array(tools));
    }
    session.insert("audio".into(), Value::Object(audio));
    for (k, v) in &profile.extra_session {
        session.insert(k.clone(), v.clone());
    }
    json!({"type": "session.update", "session": session})
}

/// Replaces base64 audio payloads with `"<N bytes>"` for `raw_vendor_events`.
pub(crate) fn redact(v: &Value) -> String {
    let mut v = v.clone();
    if let Some(o) = v.as_object_mut() {
        for key in ["delta", "audio"] {
            let is_audio = matches!(
                o.get("type").and_then(Value::as_str),
                Some(
                    "response.output_audio.delta"
                        | "input_audio_buffer.append"
                        | "session.output_audio.delta"
                        | "session.input_audio.append"
                )
            );
            if is_audio {
                if let Some(s) = o.get(key).and_then(Value::as_str) {
                    let n = s.len() / 4 * 3;
                    o.insert(key.into(), json!(format!("<{n} bytes>")));
                }
            }
        }
    }
    v.to_string()
}

/// Sends a reader-originated command (never dropped on a full queue): a task waits up to
/// `SEND_BOUND`, and a stalled queue ends the session with a fatal `send_stalled` error, since the
/// backend would otherwise wait for the message forever.
pub(crate) fn spawn_deferred_send(
    vendor: &'static str,
    cmd_tx: mpsc::Sender<Command>,
    out_tx: mpsc::UnboundedSender<S2sOutput>,
    text: String,
) {
    tokio::spawn(async move {
        match cmd_tx.send_timeout(Command::Text(text), SEND_BOUND).await {
            Ok(()) => {}
            Err(mpsc::error::SendTimeoutError::Timeout(_)) => {
                let _ = out_tx.send(S2sOutput::Error {
                    code: Some("send_stalled".into()),
                    message: format!("{vendor} s2s send stalled"),
                    fatal: true,
                });
            }
            Err(mpsc::error::SendTimeoutError::Closed(_)) => {}
        }
    });
}

struct ReaderState {
    vendor_name: &'static str,
    cmd_tx: mpsc::Sender<Command>,
    out_tx: mpsc::UnboundedSender<S2sOutput>,
    last_output_index: Option<u32>,
    ready: Option<oneshot::Sender<()>>,
    raw: bool,
}

fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

/// Maps one server event to ordered outputs.
fn handle_event(shared: &Shared, st: &mut ReaderState, v: &Value) -> Vec<S2sOutput> {
    let mut out = Vec::new();
    let kind = str_of(v, "type");
    if st.raw {
        out.push(S2sOutput::VendorEvent { json: redact(v) });
    }
    match kind {
        "session.created" => {
            if let Some(tx) = st.ready.take() {
                let _ = tx.send(());
            }
        }
        "response.output_audio.delta" => {
            let Ok(pcm) = B64.decode(str_of(v, "delta")) else {
                out.push(S2sOutput::Error {
                    code: None,
                    message: "undecodable audio delta".into(),
                    fatal: false,
                });
                return out;
            };
            shared.response_open.store(true, Ordering::SeqCst);
            let idx = v
                .get("output_index")
                .and_then(Value::as_u64)
                .map(|n| n as u32);
            st.last_output_index = idx;
            let content = v.get("content_index").and_then(Value::as_i64).unwrap_or(0);
            let item_id = str_of(v, "item_id");
            let ms = pcm.len() as u64 / 48;
            let mut t = shared.truncate.lock().unwrap_or_else(|e| e.into_inner());
            match t.items.back_mut() {
                Some(item) if item.item_id == item_id => item.received_ms += ms,
                _ => t.items.push_back(AudioItem {
                    item_id: item_id.to_string(),
                    content_index: content,
                    received_ms: ms,
                }),
            }
            drop(t);
            out.push(S2sOutput::Audio {
                pcm: Bytes::from(pcm),
                sample_rate: 24000,
                output_index: idx,
            });
        }
        "response.created" => shared.response_open.store(true, Ordering::SeqCst),
        "response.output_audio_transcript.delta" => {
            shared.response_open.store(true, Ordering::SeqCst);
            out.push(S2sOutput::AgentTranscript {
                text: str_of(v, "delta").to_string(),
                is_final: false,
            });
        }
        "response.output_audio_transcript.done" => out.push(S2sOutput::AgentTranscript {
            text: str_of(v, "transcript").to_string(),
            is_final: true,
        }),
        "conversation.item.input_audio_transcription.delta" => {
            out.push(S2sOutput::UserTranscript {
                text: str_of(v, "delta").to_string(),
                is_final: false,
            })
        }
        "conversation.item.input_audio_transcription.completed" => {
            out.push(S2sOutput::UserTranscript {
                text: str_of(v, "transcript").to_string(),
                is_final: true,
            })
        }
        "input_audio_buffer.speech_started" => {
            // Audio of the last item may still be playing after `response.done`, so this is not
            // gated on an open response. Once interrupted, further speech_started is ignored
            // until the agent's playback report arrives.
            let mut t = shared.truncate.lock().unwrap_or_else(|e| e.into_inner());
            if t.interrupted.is_none() && !t.items.is_empty() {
                // Marked even when the vendor ignores truncate, so one item gives one
                // Interrupted; only the truncate send is gated (in `report_playback`).
                t.interrupted = Some(t.items.iter().map(|i| i.item_id.clone()).collect());
                out.push(S2sOutput::Interrupted {
                    output_index: st.last_output_index,
                });
            }
        }
        "response.function_call_arguments.done" => {
            shared.response_open.store(true, Ordering::SeqCst);
            let call_id = str_of(v, "call_id").to_string();
            shared
                .pending_calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(call_id.clone());
            out.push(S2sOutput::ToolCall {
                call_id,
                name: str_of(v, "name").to_string(),
                arguments: str_of(v, "arguments").to_string(),
            });
        }
        "response.done" => {
            shared.response_open.store(false, Ordering::SeqCst);
            let resp = v.get("response").unwrap_or(&Value::Null);
            let status = resp
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("completed")
                .to_string();
            out.push(S2sOutput::ResponseEnd { status });
            if let Some(usage) = resp.get("usage").filter(|u| !u.is_null()) {
                out.push(S2sOutput::Usage {
                    json: usage.to_string(),
                });
            }
            let none_pending = shared
                .pending_calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty();
            if none_pending && shared.create_due.swap(false, Ordering::SeqCst) {
                let create = json!({"type": "response.create"}).to_string();
                s2s_debug(st.vendor_name, "send", "response.create", "");
                spawn_deferred_send(st.vendor_name, st.cmd_tx.clone(), st.out_tx.clone(), create);
            }
        }
        "error" => {
            let e = v.get("error").unwrap_or(&Value::Null);
            out.push(S2sOutput::Error {
                code: e.get("code").and_then(Value::as_str).map(str::to_string),
                message: str_of(e, "message").to_string(),
                fatal: false,
            });
        }
        _ => {}
    }
    out
}

async fn reader_task(
    name: &'static str,
    mut stream: futures_util::stream::SplitStream<crate::ws::WsStream>,
    shared: Arc<Shared>,
    out_tx: mpsc::UnboundedSender<S2sOutput>,
    mut st: ReaderState,
) {
    let mut reason = "connection lost".to_string();
    loop {
        let msg = tokio::select! {
            m = stream.next() => m,
            _ = shared.stop.notified() => { reason = "closed".into(); break; }
        };
        match msg {
            Some(Ok(Message::Text(t))) => {
                let Ok(v) = serde_json::from_str::<Value>(t.as_str()) else {
                    continue;
                };
                s2s_debug(name, "recv", str_of(&v, "type"), "");
                for o in handle_event(&shared, &mut st, &v) {
                    let _ = out_tx.send(o);
                }
            }
            Some(Ok(Message::Close(frame))) => {
                reason = match frame {
                    Some(f) => format!("{} {}", u16::from(f.code), f.reason),
                    None => "closed".into(),
                };
                break;
            }
            Some(Ok(_)) => {}
            Some(Err(e)) => {
                let _ = out_tx.send(S2sOutput::Error {
                    code: None,
                    message: format!("websocket read failed: {e}"),
                    fatal: true,
                });
                break;
            }
            None => break,
        }
    }
    shared.alive.store(false, Ordering::SeqCst);
    let failure = shared.fail.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(message) = failure {
        let _ = out_tx.send(S2sOutput::Error {
            code: None,
            message,
            fatal: true,
        });
    }
    let _ = out_tx.send(S2sOutput::Closed {
        reason: reason.trim().to_string(),
    });
}

async fn writer_task(
    name: &'static str,
    mut sink: futures_util::stream::SplitSink<crate::ws::WsStream, Message>,
    mut rx: mpsc::Receiver<Command>,
    shared: Arc<Shared>,
) {
    while let Some(cmd) = rx.recv().await {
        match cmd {
            Command::Text(t) => {
                match tokio::time::timeout(SEND_BOUND, sink.send(Message::Text(t.into()))).await {
                    Ok(Ok(())) => {}
                    other => {
                        let why = if other.is_err() {
                            format!("{name} s2s send stalled")
                        } else {
                            format!("{name} s2s websocket write failed")
                        };
                        *shared.fail.lock().unwrap_or_else(|e| e.into_inner()) = Some(why);
                        shared.alive.store(false, Ordering::SeqCst);
                        shared.stop.notify_one();
                        return;
                    }
                }
            }
            Command::Close => {
                let _ = tokio::time::timeout(SEND_BOUND, sink.send(Message::Close(None))).await;
                return;
            }
        }
    }
}

#[async_trait]
impl S2sProvider for RealtimeGaSession {
    fn vendor_name(&self) -> &'static str {
        self.profile.vendor_name
    }

    async fn open(&self, cfg: &S2sSessionConfig) -> SpeechResult<()> {
        let name = self.profile.vendor_name;
        if self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
        {
            return Err(vendor_error(
                name,
                format!("{name} s2s session already open"),
            ));
        }
        if let Some(voice) = cfg.voice.as_deref().filter(|v| !v.is_empty()) {
            (self.profile.voice_check)(voice)?;
        }
        let ws = connect(
            name,
            &self.profile.url,
            self.profile.auth_header,
            &self.api_key,
            self.profile.status_message,
        )
        .await?;
        let (sink, stream) = ws.split();
        let shared = Arc::new(Shared {
            alive: AtomicBool::new(true),
            stop: Notify::new(),
            fail: Mutex::new(None),
            pending_calls: Mutex::new(HashSet::new()),
            response_open: AtomicBool::new(false),
            create_due: AtomicBool::new(false),
            truncate: Mutex::new(Truncate::default()),
        });
        let (cmd_tx, cmd_rx) = mpsc::channel(CMD_QUEUE);
        let (out_tx, out_rx) = mpsc::unbounded_channel();
        let (ready_tx, ready_rx) = oneshot::channel();
        let st = ReaderState {
            vendor_name: name,
            cmd_tx: cmd_tx.clone(),
            out_tx: out_tx.clone(),
            last_output_index: None,
            ready: Some(ready_tx),
            raw: cfg.raw_vendor_events,
        };
        let reader = tokio::spawn(reader_task(name, stream, shared.clone(), out_tx, st));
        let writer = tokio::spawn(writer_task(name, sink, cmd_rx, shared.clone()));
        let inner = Arc::new(Inner {
            cmd_tx,
            out_rx: tokio::sync::Mutex::new(out_rx),
            shared,
            reader: Mutex::new(Some(reader)),
            writer: Mutex::new(Some(writer)),
        });
        match tokio::time::timeout(WS_BOUND, ready_rx).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => {
                return Err(vendor_error(
                    name,
                    format!("{name} s2s websocket closed before session.created"),
                ))
            }
            Err(_) => {
                return Err(vendor_error(
                    name,
                    format!("{name} s2s session.created timed out"),
                ))
            }
        }
        self.send_json(&inner, session_update(&self.profile, cfg))
            .await?;
        *self.inner.lock().unwrap_or_else(|e| e.into_inner()) = Some(inner);
        Ok(())
    }

    fn input_format(&self) -> S2sAudioFormat {
        S2sAudioFormat {
            sample_rate: self.profile.input_rate,
        }
    }

    fn needs_continuous_input(&self) -> bool {
        self.profile.needs_continuous_input
    }

    async fn push_audio(&self, pcm: Bytes) -> SpeechResult<()> {
        let inner = self.inner()?;
        let v = json!({"type": "input_audio_buffer.append", "audio": B64.encode(&pcm)});
        self.send_json(&inner, v).await
    }

    async fn next_output(&self, wait: Duration) -> SpeechResult<Option<S2sOutput>> {
        let inner = self.inner()?;
        let mut rx = inner.out_rx.lock().await;
        match tokio::time::timeout(wait, rx.recv()).await {
            Ok(Some(o)) => Ok(Some(o)),
            Ok(None) => Err(closed_error(self.profile.vendor_name)),
            Err(_) => Ok(None),
        }
    }

    async fn submit_tool_result(
        &self,
        call_id: &str,
        output: &str,
        is_error: bool,
    ) -> SpeechResult<()> {
        let inner = self.inner()?;
        let output = if is_error {
            json!({"error": output}).to_string()
        } else {
            output.to_string()
        };
        let item = json!({"type": "conversation.item.create",
            "item": {"type": "function_call_output", "call_id": call_id, "output": output}});
        self.send_json(&inner, item).await?;
        let (removed, none_left) = {
            let mut p = inner
                .shared
                .pending_calls
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            (p.remove(call_id), p.is_empty())
        };
        if removed && none_left && self.profile.send_response_create_after_tool {
            let shared = &inner.shared;
            let mut send_now = !shared.response_open.load(Ordering::SeqCst);
            if !send_now {
                shared.create_due.store(true, Ordering::SeqCst);
                // `response.done` may have landed between the check and the store.
                send_now = !shared.response_open.load(Ordering::SeqCst)
                    && shared.create_due.swap(false, Ordering::SeqCst);
            }
            if send_now {
                // A stale due flag (set by an earlier, split answer) must not fire again.
                shared.create_due.store(false, Ordering::SeqCst);
                self.send_json(&inner, json!({"type": "response.create"}))
                    .await?;
            }
        }
        Ok(())
    }

    async fn report_playback(&self, r: PlaybackReport) -> SpeechResult<()> {
        if !r.done {
            return Ok(());
        }
        let inner = self.inner()?;
        let target = {
            let mut t = inner
                .shared
                .truncate
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match t.interrupted.take() {
                // Interrupted: truncate the item that was playing, then forget the items that
                // were queued then. A newer item that arrived after the interruption stays.
                Some(ids) => {
                    let queued: Vec<AudioItem> = t
                        .items
                        .iter()
                        .filter(|i| ids.contains(&i.item_id))
                        .cloned()
                        .collect();
                    t.items.retain(|i| !ids.contains(&i.item_id));
                    truncate_target(&queued, u64::from(r.played_ms))
                }
                // Natural end: pop only the items that `played_ms` fully covers; an item still
                // playing stays (a later barge-in truncates it).
                None => {
                    pop_played(&mut t.items, u64::from(r.played_ms));
                    None
                }
            }
        };
        let Some((item, end)) = target else {
            return Ok(());
        };
        if !self.profile.truncate_on_interrupt {
            return Ok(());
        }
        let v = json!({"type": "conversation.item.truncate", "item_id": item.item_id,
            "content_index": item.content_index, "audio_end_ms": end});
        self.send_json(&inner, v).await
    }

    async fn close(&self) -> SpeechResult<()> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner()).take();
        let Some(inner) = inner else { return Ok(()) };
        let _ = inner.cmd_tx.try_send(Command::Close);
        let reader = inner
            .reader
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(mut reader) = reader {
            if tokio::time::timeout(CLOSE_BOUND, &mut reader)
                .await
                .is_err()
            {
                reader.abort();
            }
        }
        inner.shared.alive.store(false, Ordering::SeqCst);
        // `Inner::drop` aborts the writer.
        Ok(())
    }
}
