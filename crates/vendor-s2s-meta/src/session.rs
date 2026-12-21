//! Socket engine for Meta Muse Realtime Voice. One reader task is the only reader and ends only
//! on a close frame, a read error or `close()`; sends go through a bounded queue (<= 1 s).
//!
//! The API key lives in the first frame body. It is never logged or put into an error: the URL
//! carries no key, `S2sSessionConfig` is never `{:?}`-formatted, and every server-supplied string
//! is scrubbed of the key before it leaves this module.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use node_webrtc_rust_speech::error::{SpeechError, SpeechResult};
use node_webrtc_rust_speech::s2s::{
    s2s_debug, PlaybackReport, S2sAudioFormat, S2sOutput, S2sProvider, S2sSessionConfig,
};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::protocol::{self, str_of, MapState};

const NAME: &str = "meta";
const WS_BOUND: Duration = Duration::from_secs(10);
const SEND_BOUND: Duration = Duration::from_secs(1);
const CLOSE_BOUND: Duration = Duration::from_secs(2);
const CMD_QUEUE: usize = 256;

type WsStream = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

fn vendor_error(message: impl Into<String>) -> SpeechError {
    SpeechError::Vendor {
        vendor: NAME.into(),
        message: message.into(),
    }
}

fn closed_error() -> SpeechError {
    vendor_error("meta s2s websocket closed")
}

fn scrub(key: &str, s: &str) -> String {
    if key.is_empty() {
        s.to_string()
    } else {
        s.replace(key, "<redacted>")
    }
}

/// One delegated tool call, in the order it arrived.
struct Pending {
    call_id: String,
    /// The answer value once the host submitted it.
    answer: Option<String>,
}

#[derive(Default)]
struct ToolState {
    calls: VecDeque<Pending>,
    /// The delegation step ended with `delegation.response.done` and no `output_text`.
    paused: bool,
    /// At least one output of this step was sent.
    sent: bool,
}

enum Command {
    Text(String),
    Close,
}

struct Shared {
    alive: AtomicBool,
    stop: Notify,
    fail: Mutex<Option<String>>,
    /// Open tool calls in arrival order plus the delegation step state.
    tools: Mutex<ToolState>,
    /// Audio emitted that no `report_playback{done:true}` covered yet.
    unplayed: Arc<AtomicBool>,
    /// Serialises answer flushing so frames leave in arrival order.
    flush: tokio::sync::Mutex<()>,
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

/// One Meta Muse Realtime Voice session.
pub struct MetaSession {
    model: String,
    base: String,
    api_key: String,
    inner: Mutex<Option<Arc<Inner>>>,
}

impl MetaSession {
    pub(crate) fn new(model: String, endpoint: Option<String>, api_key: String) -> Self {
        let base = protocol::ws_base(
            endpoint
                .as_deref()
                .filter(|e| !e.is_empty())
                .unwrap_or(protocol::DEFAULT_ENDPOINT),
        );
        Self {
            model,
            base,
            api_key,
            inner: Mutex::new(None),
        }
    }

    fn inner(&self) -> SpeechResult<Arc<Inner>> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| vendor_error("s2s session not open"))
    }

    async fn send_json(&self, inner: &Inner, v: Value) -> SpeechResult<()> {
        send_json(inner, v).await
    }

    /// Connects. Errors never contain the URL.
    async fn connect(&self) -> SpeechResult<WsStream> {
        let request = format!("{}{}", self.base, protocol::PATH)
            .into_client_request()
            .map_err(|_| vendor_error("invalid websocket url"))?;
        let _ = rustls::crypto::ring::default_provider().install_default();
        match tokio::time::timeout(WS_BOUND, tokio_tungstenite::connect_async(request)).await {
            Err(_) => Err(vendor_error("websocket connect timed out")),
            Ok(Err(WsError::Http(resp))) => {
                let status = resp.status().as_u16();
                Err(vendor_error(match status {
                    401 | 403 => format!(
                        "websocket upgrade rejected with status {status} (check META_MODEL_API_KEY)"
                    ),
                    _ => format!("websocket upgrade rejected with status {status}"),
                }))
            }
            Ok(Err(WsError::Io(_))) => Err(vendor_error("websocket connect failed: io error")),
            Ok(Err(WsError::Tls(_))) => Err(vendor_error("websocket connect failed: tls error")),
            Ok(Err(_)) => Err(vendor_error("websocket connect failed")),
            Ok(Ok((ws, _))) => Ok(ws),
        }
    }
}

async fn send_json(inner: &Inner, v: Value) -> SpeechResult<()> {
    if !inner.shared.alive.load(Ordering::SeqCst) {
        return Err(closed_error());
    }
    match inner
        .cmd_tx
        .send_timeout(Command::Text(v.to_string()), SEND_BOUND)
        .await
    {
        Ok(()) => Ok(()),
        Err(mpsc::error::SendTimeoutError::Timeout(_)) => {
            Err(vendor_error("meta s2s send stalled"))
        }
        Err(mpsc::error::SendTimeoutError::Closed(_)) => Err(closed_error()),
    }
}

struct ReaderCtx {
    cmd_tx: mpsc::Sender<Command>,
    key: String,
    ready: Option<oneshot::Sender<Result<(), String>>>,
    raw: bool,
    st: MapState,
}

/// Queues `delegation.response.create` without blocking. A full or closed queue is reported as a
/// non-fatal `send_stalled` error instead of being dropped silently.
fn queue_response_create(tx: &mpsc::Sender<Command>) -> Option<S2sOutput> {
    match tx.try_send(Command::Text(protocol::response_create_frame().to_string())) {
        Ok(()) => None,
        Err(e) => Some(S2sOutput::Error {
            code: Some("send_stalled".into()),
            message: match e {
                mpsc::error::TrySendError::Full(_) => {
                    "meta s2s send stalled: delegation.response.create not queued".into()
                }
                mpsc::error::TrySendError::Closed(_) => {
                    "meta s2s websocket closed: delegation.response.create not queued".into()
                }
            },
            fatal: false,
        }),
    }
}

fn handle_frame(shared: &Shared, ctx: &mut ReaderCtx, v: &Value) -> Vec<S2sOutput> {
    let mut out = Vec::new();
    if ctx.raw {
        out.push(S2sOutput::VendorEvent {
            json: scrub(&ctx.key, &protocol::redact(v)),
        });
    }
    if let Some((code, message)) = protocol::error_of(v) {
        let message = scrub(&ctx.key, &message);
        if let Some(tx) = ctx.ready.take() {
            let _ = tx.send(Err(message.clone()));
        }
        out.push(S2sOutput::Error {
            code,
            message,
            fatal: false,
        });
        return out;
    }
    if str_of(v, "type") == "delegation.response.done" {
        let status = v
            .pointer("/message/status")
            .and_then(Value::as_str)
            .unwrap_or("");
        let has_text = !v
            .pointer("/message/output_text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .is_empty();
        let mut t = shared.tools.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(status, "cancelled" | "superseded" | "failed") {
            let ids: Vec<String> = t.calls.drain(..).map(|c| c.call_id).collect();
            t.paused = false;
            t.sent = false;
            if !ids.is_empty() {
                out.push(S2sOutput::ToolCallCancelled { call_ids: ids });
            }
        } else if !has_text {
            t.paused = true;
            if t.calls.is_empty() && t.sent {
                t.paused = false;
                t.sent = false;
                // Never await in the reader: the create frame is queued without blocking.
                if let Some(e) = queue_response_create(&ctx.cmd_tx) {
                    out.push(e);
                }
            }
        }
    }
    if str_of(v, "type") == "session.created" {
        if let Some(tx) = ctx.ready.take() {
            let _ = tx.send(Ok(()));
        }
    }
    for mut o in protocol::map_event(v, &mut ctx.st) {
        if let S2sOutput::Error { message, .. } = &mut o {
            *message = scrub(&ctx.key, message);
        }
        if let S2sOutput::ToolCall { call_id, .. } = &o {
            shared
                .tools
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .calls
                .push_back(Pending {
                    call_id: call_id.clone(),
                    answer: None,
                });
        }
        out.push(o);
    }
    out
}

/// Close reason for the `Closed` output: 1013 is the documented rate limit.
fn close_reason(code: u16, reason: &str) -> String {
    if code == 1013 {
        "rate_limited".into()
    } else {
        format!("{code} {reason}")
    }
}

async fn reader_task(
    mut stream: futures_util::stream::SplitStream<WsStream>,
    shared: Arc<Shared>,
    out_tx: mpsc::UnboundedSender<S2sOutput>,
    mut ctx: ReaderCtx,
) {
    let mut reason = "connection lost".to_string();
    loop {
        let msg = tokio::select! {
            m = stream.next() => m,
            _ = shared.stop.notified() => { reason = "closed".into(); break; }
        };
        let text = match msg {
            Some(Ok(Message::Text(t))) => t.as_str().to_string(),
            Some(Ok(Message::Binary(b))) => match String::from_utf8(b.to_vec()) {
                Ok(t) => t,
                Err(_) => continue,
            },
            Some(Ok(Message::Close(frame))) => {
                reason = match frame {
                    Some(f) => close_reason(u16::from(f.code), &f.reason),
                    None => "closed".into(),
                };
                break;
            }
            Some(Ok(_)) => continue,
            Some(Err(_)) => {
                let _ = out_tx.send(S2sOutput::Error {
                    code: None,
                    message: "websocket read failed".into(),
                    fatal: true,
                });
                break;
            }
            None => break,
        };
        let Ok(v) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        for o in handle_frame(&shared, &mut ctx, &v) {
            let _ = out_tx.send(o);
        }
    }
    shared.alive.store(false, Ordering::SeqCst);
    let reason = scrub(&ctx.key, reason.trim());
    if let Some(tx) = ctx.ready.take() {
        let _ = tx.send(Err(format!(
            "websocket closed before session.created: {reason}"
        )));
    }
    let failure = shared.fail.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(message) = failure {
        let _ = out_tx.send(S2sOutput::Error {
            code: None,
            message,
            fatal: true,
        });
    }
    if !shared.closed_sent.swap(true, Ordering::SeqCst) {
        let _ = out_tx.send(S2sOutput::Closed { reason });
    }
}

async fn writer_task(
    mut sink: futures_util::stream::SplitSink<WsStream, Message>,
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
                            "meta s2s send stalled"
                        } else {
                            "meta s2s websocket write failed"
                        };
                        *shared.fail.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some(why.to_string());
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
impl S2sProvider for MetaSession {
    fn vendor_name(&self) -> &'static str {
        NAME
    }

    async fn open(&self, cfg: &S2sSessionConfig) -> SpeechResult<()> {
        if self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
        {
            return Err(vendor_error("meta s2s session already open"));
        }
        let ws = self.connect().await?;
        let (sink, stream) = ws.split();
        let shared = Arc::new(Shared {
            alive: AtomicBool::new(true),
            stop: Notify::new(),
            fail: Mutex::new(None),
            tools: Mutex::new(ToolState::default()),
            unplayed: Arc::new(AtomicBool::new(false)),
            flush: tokio::sync::Mutex::new(()),
            closed_sent: AtomicBool::new(false),
        });
        let (cmd_tx, cmd_rx) = mpsc::channel(CMD_QUEUE);
        let (out_tx, out_rx) = mpsc::unbounded_channel();
        let (ready_tx, ready_rx) = oneshot::channel();
        let ctx = ReaderCtx {
            cmd_tx: cmd_tx.clone(),
            key: self.api_key.clone(),
            ready: Some(ready_tx),
            raw: cfg.raw_vendor_events,
            st: MapState::new(cfg.user_transcripts, shared.unplayed.clone()),
        };
        let reader = tokio::spawn(reader_task(stream, shared.clone(), out_tx, ctx));
        let writer = tokio::spawn(writer_task(sink, cmd_rx, shared.clone()));
        let inner = Arc::new(Inner {
            cmd_tx,
            out_rx: tokio::sync::Mutex::new(out_rx),
            shared,
            reader: Mutex::new(Some(reader)),
            writer: Mutex::new(Some(writer)),
        });
        let voice = cfg
            .voice
            .as_deref()
            .filter(|v| !v.is_empty())
            .or_else(|| node_webrtc_rust_voice_catalog::default_s2s_voice("meta"))
            .unwrap_or("jade");
        let delegate = cfg
            .delegate_model
            .as_deref()
            .filter(|m| !m.is_empty())
            .or_else(|| node_webrtc_rust_voice_catalog::default_s2s_delegate_model("meta"))
            .unwrap_or("muse-ember-1.1");
        s2s_debug(NAME, "send", "handshake", "");
        let first = protocol::handshake_frame(&self.model, &self.api_key, cfg, voice, delegate);
        self.send_json(&inner, first).await?;
        match tokio::time::timeout(WS_BOUND, ready_rx).await {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(why))) => return Err(vendor_error(format!("handshake failed: {why}"))),
            Ok(Err(_)) => {
                return Err(vendor_error(
                    "meta s2s websocket closed before session.created",
                ))
            }
            Err(_) => return Err(vendor_error("meta s2s handshake timed out")),
        }
        *self.inner.lock().unwrap_or_else(|e| e.into_inner()) = Some(inner);
        Ok(())
    }

    fn input_format(&self) -> S2sAudioFormat {
        S2sAudioFormat {
            sample_rate: protocol::RATE,
        }
    }

    /// Muse drops the socket after about 2 minutes without client data.
    fn needs_continuous_input(&self) -> bool {
        true
    }

    async fn push_audio(&self, pcm: Bytes) -> SpeechResult<()> {
        let inner = self.inner()?;
        self.send_json(&inner, protocol::audio_frame(&pcm)).await
    }

    async fn next_output(&self, wait: Duration) -> SpeechResult<Option<S2sOutput>> {
        let inner = self.inner()?;
        let mut rx = inner.out_rx.lock().await;
        match tokio::time::timeout(wait, rx.recv()).await {
            Ok(Some(o)) => Ok(Some(o)),
            Ok(None) => Err(closed_error()),
            Err(_) => Ok(None),
        }
    }

    /// Answers leave in the order the calls arrived: an answer whose earlier calls are still open
    /// is held. After the last open call of a delegation is answered, one
    /// `delegation.response.create` follows.
    async fn submit_tool_result(
        &self,
        call_id: &str,
        output: &str,
        is_error: bool,
    ) -> SpeechResult<()> {
        let inner = self.inner()?;
        let value = protocol::tool_value(output, is_error);
        {
            let mut t = inner.shared.tools.lock().unwrap_or_else(|e| e.into_inner());
            match t.calls.iter_mut().find(|c| c.call_id == call_id) {
                Some(c) if c.answer.is_none() => c.answer = Some(value),
                Some(_) => {
                    return Err(vendor_error(format!(
                        "tool call {call_id} already answered"
                    )))
                }
                None => return Err(vendor_error(format!("unknown tool call id {call_id}"))),
            }
        }
        s2s_debug(NAME, "send", "tool_result", "");
        let _gate = inner.shared.flush.lock().await;
        loop {
            let next = {
                let t = inner.shared.tools.lock().unwrap_or_else(|e| e.into_inner());
                t.calls
                    .front()
                    .and_then(|c| c.answer.clone().map(|a| (c.call_id.clone(), a)))
            };
            let Some((id, answer)) = next else { break };
            send_json(&inner, protocol::tool_output_frame(&id, &answer)).await?;
            let mut t = inner.shared.tools.lock().unwrap_or_else(|e| e.into_inner());
            // A terminal delegation event may have dropped the queue meanwhile.
            if t.calls.front().map(|c| c.call_id == id).unwrap_or(false) {
                t.calls.pop_front();
                t.sent = true;
            }
        }
        // The step already paused and this was the last output: continue it.
        let create = {
            let mut t = inner.shared.tools.lock().unwrap_or_else(|e| e.into_inner());
            if t.calls.is_empty() && t.paused && t.sent {
                t.paused = false;
                t.sent = false;
                true
            } else {
                false
            }
        };
        if create {
            send_json(&inner, protocol::response_create_frame()).await?;
        }
        Ok(())
    }

    /// `done` covers the audio emitted so far: the agent finished playing it.
    async fn report_playback(&self, r: PlaybackReport) -> SpeechResult<()> {
        if r.done {
            if let Ok(inner) = self.inner() {
                inner.shared.unplayed.store(false, Ordering::SeqCst);
            }
        }
        Ok(())
    }

    async fn close(&self) -> SpeechResult<()> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner()).take();
        let Some(inner) = inner else { return Ok(()) };
        // No close event exists: closing the socket is the only way to end the session.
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
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_create_on_a_full_queue_reports_send_stalled() {
        let (tx, _rx) = mpsc::channel(1);
        assert!(queue_response_create(&tx).is_none());
        match queue_response_create(&tx) {
            Some(S2sOutput::Error { code, fatal, .. }) => {
                assert_eq!(code.as_deref(), Some("send_stalled"));
                assert!(!fatal);
            }
            other => panic!("expected send_stalled, got {other:?}"),
        }
    }

    #[test]
    fn response_create_on_a_closed_queue_reports_send_stalled() {
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        match queue_response_create(&tx) {
            Some(S2sOutput::Error { code, .. }) => {
                assert_eq!(code.as_deref(), Some("send_stalled"))
            }
            other => panic!("expected send_stalled, got {other:?}"),
        }
    }
}
