//! OpenAI Live (GPT-Live) protocol over WebSocket: `wss://api.openai.com/v1/live/sessions`.
//!
//! Message shapes follow the published Live reference and guides (see the commit body). The
//! socket reader task is the only reader; it ends on a close frame, a read error or `close()`.
//! The key is never logged or put into an error message.
//!
//! Live has no user-speech, cancel, truncate or response-end event, so this adapter emits no
//! `Interrupted` and no `ResponseEnd` (`emits_response_end()` is `false`). Barge-in is handled
//! by the server; the agent ends an item when its playback drains. Live streams output audio for
//! the whole session, digital silence included. All-zero `session.output_audio.delta` chunks are
//! forwarded for up to `HANGOVER_MS` after the last voiced chunk (so a pause inside an answer
//! keeps one speaking span) and dropped after that until the next voiced chunk; otherwise the
//! playback queue never drains.
//!
//! Transcripts are deltas only: "Transcript deltas have no item ID or event that marks a completed
//! conversational turn, so your application decides how to group them for display" (Live
//! conversations guide). `emits_transcript_finals()` is therefore `false` and the agent derives one
//! final per turn from its own grouping (rules: `realtime_conversation` in the speech crate). Each
//! fragment carries the documented `start_ms` / `end_ms`, because the guide says to "use them
//! instead of packet arrival times to organize the transcript".
//!
//! After the agent's text ended, a pause of 1000 ms on that timeline separates the caller's next
//! turn from the previous one (`NEW_TURN_PAUSE_MS`). That pause is our heuristic, not an OpenAI
//! boundary, and its evidence is one recorded speaker whose longest pause inside a phrase was
//! 600 ms. Known limits: words the caller says over the agent's speech, or sooner after it, join the
//! previous user turn, and the user final comes at the end of the agent turn or at a tool call.
//!
//! Function tools: nwr always sends `delegation.type:"responses"`, because the default client
//! delegation expects the client to answer delegation requests with commentary. The server then
//! sends `response.event {delegation_id, event:{type:"response.output_item.done", item:{type:
//! "function_call", call_id, name, arguments}}}`; each answer is a `response.item.create`
//! `function_call_output`, and one `response.create` follows once the delegation has no open
//! call (and no response in progress).

use std::collections::{HashMap, HashSet};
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
    s2s_debug, S2sAudioFormat, S2sOutput, S2sProvider, S2sSessionConfig, S2sSpeaker,
};
use serde_json::{json, Map, Value};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;

use crate::realtime::{redact, spawn_deferred_send, Command, DEFAULT_ENDPOINT};
use crate::ws::{closed_error, connect, vendor_error, ws_base, CLOSE_BOUND, SEND_BOUND, WS_BOUND};

const NAME: &str = "openai";
const CMD_QUEUE: usize = 256;
const INPUT_RATE: u32 = 24000;
/// Digital silence forwarded after the last voiced output chunk before silence is dropped.
const HANGOVER_MS: u32 = 600;

/// `wss://api.openai.com/v1/live/sessions` (no query string); `endpoint` replaces the host.
fn live_url(endpoint: Option<&str>) -> String {
    format!(
        "{}/v1/live/sessions",
        ws_base(endpoint.unwrap_or(DEFAULT_ENDPOINT))
    )
}

/// Open function calls of one delegated response.
#[derive(Default)]
struct Delegation {
    calls: HashSet<String>,
    /// Nested `response.created` seen and no terminal lifecycle event yet.
    response_open: bool,
}

#[derive(Default)]
struct Calls {
    by_delegation: HashMap<String, Delegation>,
    /// call id -> delegation id. Its size is the number of pending calls across all delegations.
    owner: HashMap<String, String>,
    /// All results are in but a response is still open: send one `response.create` when the
    /// last open response ends.
    create_due: bool,
}

impl Calls {
    /// Drops delegations with no open call whose response has ended.
    fn prune(&mut self) {
        self.by_delegation
            .retain(|_, d| d.response_open || !d.calls.is_empty());
    }

    fn any_response_open(&self) -> bool {
        self.by_delegation.values().any(|d| d.response_open)
    }
}

struct Shared {
    alive: AtomicBool,
    stop: Notify,
    fail: Mutex<Option<String>>,
    calls: Mutex<Calls>,
    closed_sent: AtomicBool,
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

/// One Live session.
pub struct LiveSession {
    url: String,
    api_key: String,
    model: String,
    delegate_model: String,
    inner: Mutex<Option<Arc<Inner>>>,
}

impl LiveSession {
    pub fn new(model: &str, delegate_model: &str, endpoint: Option<&str>, api_key: String) -> Self {
        Self {
            url: live_url(endpoint),
            api_key,
            model: model.to_string(),
            delegate_model: delegate_model.to_string(),
            inner: Mutex::new(None),
        }
    }

    fn inner(&self) -> SpeechResult<Arc<Inner>> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| vendor_error(NAME, "s2s session not open"))
    }

    async fn send_json(&self, inner: &Inner, v: Value) -> SpeechResult<()> {
        let kind = v.get("type").and_then(Value::as_str).unwrap_or("?");
        if kind != "session.input_audio.append" {
            s2s_debug(NAME, "send", kind, "");
        }
        if !inner.shared.alive.load(Ordering::SeqCst) {
            return Err(closed_error(NAME));
        }
        match inner
            .cmd_tx
            .send_timeout(Command::Text(v.to_string()), SEND_BOUND)
            .await
        {
            Ok(()) => Ok(()),
            Err(mpsc::error::SendTimeoutError::Timeout(_)) => {
                Err(vendor_error(NAME, format!("{NAME} s2s send stalled")))
            }
            Err(mpsc::error::SendTimeoutError::Closed(_)) => Err(closed_error(NAME)),
        }
    }
}

/// The first client message. `delegation` is always `responses` (see the module docs).
fn session_start(model: &str, delegate_model: &str, cfg: &S2sSessionConfig) -> Value {
    let mut audio = Map::new();
    audio.insert(
        "format".into(),
        json!({"type": "audio/pcm", "rate": INPUT_RATE}),
    );
    if let Some(voice) = cfg.voice.as_deref().filter(|v| !v.is_empty()) {
        audio.insert("output".into(), json!({"voice": voice}));
    }
    let mut responses = Map::new();
    responses.insert("model".into(), json!(delegate_model));
    if !cfg.tools.is_empty() {
        let tools: Vec<Value> = cfg
            .tools
            .iter()
            .map(|t| {
                json!({"type": "function", "name": t.name, "description": t.description,
                       "parameters": t.parameters})
            })
            .collect();
        responses.insert("tools".into(), Value::Array(tools));
        responses.insert("tool_choice".into(), json!("auto"));
    }
    let mut session = Map::new();
    session.insert("model".into(), json!(model));
    if let Some(i) = cfg.instructions.as_deref().filter(|i| !i.is_empty()) {
        session.insert("instructions".into(), json!(i));
    }
    session.insert("audio".into(), Value::Object(audio));
    session.insert(
        "delegation".into(),
        json!({"type": "responses", "responses": responses}),
    );
    json!({"type": "session.start", "session": session})
}

struct ReaderState {
    cmd_tx: mpsc::Sender<Command>,
    out_tx: mpsc::UnboundedSender<S2sOutput>,
    ready: Option<oneshot::Sender<Result<(), String>>>,
    raw: bool,
    user_transcripts: bool,
    /// Digital silence received since the last voiced output chunk. Starts past the hangover,
    /// so the silence Live streams before the first answer is dropped.
    silent_ms: u32,
}

fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

/// Handles the nested Responses event of a `response.event` envelope.
fn handle_response_event(
    shared: &Shared,
    st: &ReaderState,
    delegation_id: &str,
    event: &Value,
    out: &mut Vec<S2sOutput>,
) {
    match str_of(event, "type") {
        "response.created" => {
            let mut c = shared.calls.lock().unwrap_or_else(|e| e.into_inner());
            c.by_delegation
                .entry(delegation_id.to_string())
                .or_default()
                .response_open = true;
        }
        "response.output_item.done" => {
            let item = event.get("item").unwrap_or(&Value::Null);
            if str_of(item, "type") != "function_call" {
                return;
            }
            let call_id = str_of(item, "call_id").to_string();
            {
                let mut c = shared.calls.lock().unwrap_or_else(|e| e.into_inner());
                c.owner.insert(call_id.clone(), delegation_id.to_string());
                c.by_delegation
                    .entry(delegation_id.to_string())
                    .or_default()
                    .calls
                    .insert(call_id.clone());
            }
            out.push(S2sOutput::ToolCall {
                call_id,
                name: str_of(item, "name").to_string(),
                arguments: str_of(item, "arguments").to_string(),
            });
        }
        "response.completed" | "response.failed" | "response.incomplete" => {
            let due = {
                let mut c = shared.calls.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(d) = c.by_delegation.get_mut(delegation_id) {
                    d.response_open = false;
                }
                c.prune();
                c.owner.is_empty() && !c.any_response_open() && std::mem::take(&mut c.create_due)
            };
            if due {
                send_response_create(st);
            }
        }
        _ => {}
    }
}

fn send_response_create(st: &ReaderState) {
    let create = json!({"type": "response.create"}).to_string();
    s2s_debug(NAME, "send", "response.create", "");
    spawn_deferred_send(NAME, st.cmd_tx.clone(), st.out_tx.clone(), create);
}

/// True when every s16le sample is zero (an empty delta counts as silence).
fn is_digital_silence(pcm: &[u8]) -> bool {
    pcm.iter().all(|b| *b == 0)
}

/// One `session.*_transcript.delta` with its documented `start_ms` / `end_ms`.
fn transcript(speaker: S2sSpeaker, v: &Value) -> S2sOutput {
    S2sOutput::TimedTranscript {
        speaker,
        text: str_of(v, "delta").to_string(),
        start_ms: v.get("start_ms").and_then(Value::as_u64),
        end_ms: v.get("end_ms").and_then(Value::as_u64),
    }
}

/// Maps one server event to ordered outputs.
fn handle_event(shared: &Shared, st: &mut ReaderState, v: &Value) -> Vec<S2sOutput> {
    let mut out = Vec::new();
    if st.raw {
        out.push(S2sOutput::VendorEvent { json: redact(v) });
    }
    match str_of(v, "type") {
        "session.started" => {
            if let Some(tx) = st.ready.take() {
                let _ = tx.send(Ok(()));
            }
        }
        "session.output_audio.delta" => match B64.decode(str_of(v, "delta")) {
            // Live streams output audio for the whole session, digital silence included. Silence
            // is forwarded for `HANGOVER_MS` after voiced audio (a pause inside an answer) and
            // dropped after that: otherwise the playback queue never drains and the agent never
            // reaches `AgentSpeakingEnd` (Live has no response-end event).
            Ok(pcm) => {
                if is_digital_silence(&pcm) {
                    let ms = (pcm.len() as u64 / 2 * 1000 / u64::from(INPUT_RATE)) as u32;
                    st.silent_ms = st.silent_ms.saturating_add(ms);
                } else {
                    st.silent_ms = 0;
                }
                if st.silent_ms <= HANGOVER_MS {
                    out.push(S2sOutput::Audio {
                        pcm: Bytes::from(pcm),
                        sample_rate: INPUT_RATE,
                        output_index: None,
                    });
                }
            }
            Err(_) => out.push(S2sOutput::Error {
                code: None,
                message: "undecodable audio delta".into(),
                fatal: false,
            }),
        },
        "session.output_transcript.delta" => out.push(transcript(S2sSpeaker::Agent, v)),
        "session.input_transcript.delta" => {
            if st.user_transcripts {
                out.push(transcript(S2sSpeaker::User, v));
            }
        }
        "response.event" => {
            if let Some(event) = v.get("event") {
                handle_response_event(shared, st, str_of(v, "delegation_id"), event, &mut out);
            }
        }
        "session.usage.updated" => {
            let mut u = Map::new();
            u.insert(
                "usage".into(),
                v.get("usage").cloned().unwrap_or(Value::Null),
            );
            if let Some(w) = v.get("context_window").filter(|w| !w.is_null()) {
                u.insert("context_window".into(), w.clone());
            }
            out.push(S2sOutput::Usage {
                json: Value::Object(u).to_string(),
            });
        }
        "session.closed" => {
            shared.alive.store(false, Ordering::SeqCst);
            shared.closed_sent.store(true, Ordering::SeqCst);
            if let Some(usage) = v.get("usage").filter(|u| !u.is_null()) {
                out.push(S2sOutput::Usage {
                    json: json!({"usage": usage}).to_string(),
                });
            }
            out.push(S2sOutput::Closed {
                reason: str_of(v, "reason").to_string(),
            });
        }
        "error" => {
            let e = v.get("error").unwrap_or(&Value::Null);
            let message = str_of(e, "message").to_string();
            if let Some(tx) = st.ready.take() {
                let _ = tx.send(Err(message.clone()));
            }
            out.push(S2sOutput::Error {
                code: e.get("code").and_then(Value::as_str).map(str::to_string),
                message,
                fatal: false,
            });
        }
        _ => {}
    }
    out
}

async fn reader_task(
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
                s2s_debug(NAME, "recv", str_of(&v, "type"), "");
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
    if let Some(tx) = st.ready.take() {
        let _ = tx.send(Err("websocket closed before session.started".into()));
    }
    let failure = shared.fail.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(message) = failure {
        let _ = out_tx.send(S2sOutput::Error {
            code: None,
            message,
            fatal: true,
        });
    }
    // A `session.closed` already reported the reason.
    if !shared.closed_sent.swap(true, Ordering::SeqCst) {
        let _ = out_tx.send(S2sOutput::Closed {
            reason: reason.trim().to_string(),
        });
    }
}

async fn writer_task(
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
                            format!("{NAME} s2s send stalled")
                        } else {
                            format!("{NAME} s2s websocket write failed")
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
impl S2sProvider for LiveSession {
    fn vendor_name(&self) -> &'static str {
        NAME
    }

    /// Live has no transcript-done event.
    fn emits_transcript_finals(&self) -> bool {
        false
    }

    /// Live has no response-end event.
    fn emits_response_end(&self) -> bool {
        false
    }

    async fn open(&self, cfg: &S2sSessionConfig) -> SpeechResult<()> {
        if self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
        {
            return Err(vendor_error(
                NAME,
                format!("{NAME} s2s session already open"),
            ));
        }
        let ws = connect(NAME, &self.url, "authorization", &self.api_key, |_| None).await?;
        let (sink, stream) = ws.split();
        let shared = Arc::new(Shared {
            alive: AtomicBool::new(true),
            stop: Notify::new(),
            fail: Mutex::new(None),
            calls: Mutex::new(Calls::default()),
            closed_sent: AtomicBool::new(false),
        });
        let (cmd_tx, cmd_rx) = mpsc::channel(CMD_QUEUE);
        let (out_tx, out_rx) = mpsc::unbounded_channel();
        let (ready_tx, ready_rx) = oneshot::channel();
        let st = ReaderState {
            cmd_tx: cmd_tx.clone(),
            out_tx: out_tx.clone(),
            ready: Some(ready_tx),
            raw: cfg.raw_vendor_events,
            user_transcripts: cfg.user_transcripts,
            silent_ms: HANGOVER_MS + 1,
        };
        let reader = tokio::spawn(reader_task(stream, shared.clone(), out_tx, st));
        let writer = tokio::spawn(writer_task(sink, cmd_rx, shared.clone()));
        let inner = Arc::new(Inner {
            cmd_tx,
            out_rx: tokio::sync::Mutex::new(out_rx),
            shared,
            reader: Mutex::new(Some(reader)),
            writer: Mutex::new(Some(writer)),
        });
        self.send_json(
            &inner,
            session_start(&self.model, &self.delegate_model, cfg),
        )
        .await?;
        match tokio::time::timeout(WS_BOUND, ready_rx).await {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(why))) => {
                return Err(vendor_error(NAME, format!("session.start failed: {why}")))
            }
            Ok(Err(_)) => {
                return Err(vendor_error(
                    NAME,
                    format!("{NAME} s2s websocket closed before session.started"),
                ))
            }
            Err(_) => {
                return Err(vendor_error(
                    NAME,
                    format!("{NAME} s2s session.started timed out"),
                ))
            }
        }
        *self.inner.lock().unwrap_or_else(|e| e.into_inner()) = Some(inner);
        Ok(())
    }

    fn input_format(&self) -> S2sAudioFormat {
        S2sAudioFormat {
            sample_rate: INPUT_RATE,
        }
    }

    /// The guide says to stream input audio continuously (there is no commit).
    fn needs_continuous_input(&self) -> bool {
        true
    }

    async fn push_audio(&self, pcm: Bytes) -> SpeechResult<()> {
        let inner = self.inner()?;
        let v = json!({"type": "session.input_audio.append", "audio": B64.encode(&pcm)});
        self.send_json(&inner, v).await
    }

    async fn next_output(&self, wait: Duration) -> SpeechResult<Option<S2sOutput>> {
        let inner = self.inner()?;
        let mut rx = inner.out_rx.lock().await;
        match tokio::time::timeout(wait, rx.recv()).await {
            Ok(Some(o)) => Ok(Some(o)),
            Ok(None) => Err(closed_error(NAME)),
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
        let known = inner
            .shared
            .calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .owner
            .contains_key(call_id);
        if !known {
            return Err(vendor_error(
                NAME,
                format!("unknown tool call id {call_id}"),
            ));
        }
        let output = if is_error {
            json!({"error": output}).to_string()
        } else {
            output.to_string()
        };
        let item = json!({"type": "response.item.create",
            "item": {"type": "function_call_output", "call_id": call_id, "output": output}});
        self.send_json(&inner, item).await?;
        let send_now = {
            let mut c = inner.shared.calls.lock().unwrap_or_else(|e| e.into_inner());
            let Some(delegation_id) = c.owner.remove(call_id) else {
                return Ok(());
            };
            if let Some(d) = c.by_delegation.get_mut(&delegation_id) {
                d.calls.remove(call_id);
            }
            c.prune();
            // One `response.create` after every pending call (all delegations) has a result.
            if !c.owner.is_empty() {
                false
            } else if c.any_response_open() {
                c.create_due = true;
                false
            } else {
                // Clear a stale due flag: this response.create covers it.
                c.create_due = false;
                true
            }
        };
        if send_now {
            self.send_json(&inner, json!({"type": "response.create"}))
                .await?;
        }
        Ok(())
    }

    async fn close(&self) -> SpeechResult<()> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner()).take();
        let Some(inner) = inner else { return Ok(()) };
        // `session.close`, then read until the server's `session.closed` / socket close.
        let _ = inner
            .cmd_tx
            .try_send(Command::Text(json!({"type": "session.close"}).to_string()));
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
