//! Socket engine for Soniox Omnio. One reader task is the only reader and ends only on a close
//! frame, a read error or `close()`; sends go through a bounded queue (<= 1 s).
//!
//! The API key travels only in the `Authorization: Bearer` header. It is never logged or put
//! into an error: the URL carries no key, `S2sSessionConfig` is never `{:?}`-formatted, and every
//! server-supplied string is scrubbed of the key before it leaves this module.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::protocol::{self, str_of, MapState};

const NAME: &str = "soniox";
const WS_BOUND: Duration = Duration::from_secs(10);
const SEND_BOUND: Duration = Duration::from_secs(1);
/// `close()` waits this long for `interaction_ended` after `stop`, then closes the socket.
const STOP_WAIT: Duration = Duration::from_millis(1500);
const CLOSE_FRAME_WAIT: Duration = Duration::from_millis(300);
const CMD_QUEUE: usize = 256;

type WsStream = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

fn vendor_error(message: impl Into<String>) -> SpeechError {
    SpeechError::Vendor {
        vendor: NAME.into(),
        message: message.into(),
    }
}

fn closed_error() -> SpeechError {
    vendor_error("soniox s2s websocket closed")
}

fn scrub(key: &str, s: &str) -> String {
    if key.is_empty() {
        s.to_string()
    } else {
        s.replace(key, "<redacted>")
    }
}

enum Command {
    Text(String),
    Binary(Vec<u8>),
    Close,
}

struct Shared {
    alive: AtomicBool,
    stop: Notify,
    fail: Mutex<Option<String>>,
    /// Tool calls the server sent and the host has not answered (or the server cancelled).
    tools: Mutex<HashSet<String>>,
    closed_sent: AtomicBool,
    /// `interaction_ended` arrived.
    ended: AtomicBool,
    ended_notify: Notify,
    /// Audio bytes shorter than 20 ms carried to the next push.
    carry: tokio::sync::Mutex<Vec<u8>>,
}

struct Inner {
    cmd_tx: mpsc::Sender<Command>,
    /// Weak, so the output channel closes when the reader ends (`next_output` then errors).
    out_tx: mpsc::WeakUnboundedSender<S2sOutput>,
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

/// One Soniox Omnio interaction.
pub struct SonioxSession {
    model: String,
    base: String,
    api_key: String,
    inner: Mutex<Option<Arc<Inner>>>,
}

impl SonioxSession {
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

    /// Connects. Errors never contain the URL or the key.
    async fn connect(&self) -> SpeechResult<WsStream> {
        let mut request = format!("{}{}", self.base, protocol::PATH)
            .into_client_request()
            .map_err(|_| vendor_error("invalid websocket url"))?;
        let mut auth = HeaderValue::from_str(&format!("Bearer {}", self.api_key))
            .map_err(|_| vendor_error("SONIOX_API_KEY is not a valid header value"))?;
        auth.set_sensitive(true);
        request.headers_mut().insert("Authorization", auth);
        let _ = rustls::crypto::ring::default_provider().install_default();
        match tokio::time::timeout(WS_BOUND, tokio_tungstenite::connect_async(request)).await {
            Err(_) => Err(vendor_error("websocket connect timed out")),
            Ok(Err(WsError::Http(resp))) => {
                let status = resp.status().as_u16();
                Err(vendor_error(match status {
                    401 | 403 => format!(
                        "websocket upgrade rejected with status {status} (check SONIOX_API_KEY)"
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

async fn send_cmd(inner: &Inner, cmd: Command) -> SpeechResult<()> {
    if !inner.shared.alive.load(Ordering::SeqCst) {
        return Err(closed_error());
    }
    match inner.cmd_tx.send_timeout(cmd, SEND_BOUND).await {
        Ok(()) => Ok(()),
        Err(mpsc::error::SendTimeoutError::Timeout(_)) => {
            Err(vendor_error("soniox s2s send stalled"))
        }
        Err(mpsc::error::SendTimeoutError::Closed(_)) => Err(closed_error()),
    }
}

async fn send_json(inner: &Inner, v: Value) -> SpeechResult<()> {
    send_cmd(inner, Command::Text(v.to_string())).await
}

struct ReaderCtx {
    key: String,
    ready: Option<oneshot::Sender<Result<(), String>>>,
    ready_seen: bool,
    raw: bool,
    st: MapState,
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
            // Before `interaction_ready` the interaction was never created.
            fatal: !ctx.ready_seen,
        });
        return out;
    }
    match str_of(v, "type") {
        "interaction_ready" => {
            ctx.ready_seen = true;
            if let Some(tx) = ctx.ready.take() {
                let _ = tx.send(Ok(()));
            }
        }
        "interaction_ended" => {
            let reason = str_of(v, "reason");
            let message = scrub(&ctx.key, str_of(v, "message"));
            let text = if message.is_empty() {
                reason.to_string()
            } else {
                format!("{reason}: {message}")
            };
            if let Some(tx) = ctx.ready.take() {
                let _ = tx.send(Err(format!("interaction ended before ready: {text}")));
            }
            shared.alive.store(false, Ordering::SeqCst);
            shared.ended.store(true, Ordering::SeqCst);
            shared.ended_notify.notify_waiters();
            if !shared.closed_sent.swap(true, Ordering::SeqCst) {
                out.push(S2sOutput::Closed { reason: text });
            }
            return out;
        }
        _ => {}
    }
    for mut o in protocol::map_event(v, &mut ctx.st) {
        match &mut o {
            S2sOutput::Error { message, .. } => *message = scrub(&ctx.key, message),
            S2sOutput::ToolCall { call_id, .. } => {
                shared
                    .tools
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(call_id.clone());
            }
            S2sOutput::ToolCallCancelled { call_ids } => {
                let mut t = shared.tools.lock().unwrap_or_else(|e| e.into_inner());
                for id in call_ids.iter() {
                    t.remove(id);
                }
            }
            _ => {}
        }
        out.push(o);
    }
    out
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
            Some(Ok(Message::Close(frame))) => {
                reason = match frame {
                    Some(f) => format!("{} {}", u16::from(f.code), f.reason),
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
    shared.ended.store(true, Ordering::SeqCst);
    shared.ended_notify.notify_waiters();
    let reason = scrub(&ctx.key, reason.trim());
    if let Some(tx) = ctx.ready.take() {
        let _ = tx.send(Err(format!(
            "websocket closed before interaction_ready: {reason}"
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
        let msg = match cmd {
            Command::Text(t) => Message::Text(t.into()),
            Command::Binary(b) => Message::Binary(b.into()),
            Command::Close => {
                let _ = tokio::time::timeout(SEND_BOUND, sink.send(Message::Close(None))).await;
                return;
            }
        };
        match tokio::time::timeout(SEND_BOUND, sink.send(msg)).await {
            Ok(Ok(())) => {}
            other => {
                let why = if other.is_err() {
                    "soniox s2s send stalled"
                } else {
                    "soniox s2s websocket write failed"
                };
                *shared.fail.lock().unwrap_or_else(|e| e.into_inner()) = Some(why.to_string());
                shared.alive.store(false, Ordering::SeqCst);
                shared.stop.notify_one();
                return;
            }
        }
    }
}

#[async_trait]
impl S2sProvider for SonioxSession {
    fn vendor_name(&self) -> &'static str {
        NAME
    }

    async fn open(&self, cfg: &S2sSessionConfig) -> SpeechResult<()> {
        let voice = protocol::voice_or_default(cfg)?;
        let instructions = protocol::require_instructions(cfg)?;
        if self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
        {
            return Err(vendor_error("soniox s2s session already open"));
        }
        let ws = self.connect().await?;
        let (sink, stream) = ws.split();
        let shared = Arc::new(Shared {
            alive: AtomicBool::new(true),
            stop: Notify::new(),
            fail: Mutex::new(None),
            tools: Mutex::new(HashSet::new()),
            closed_sent: AtomicBool::new(false),
            ended: AtomicBool::new(false),
            ended_notify: Notify::new(),
            carry: tokio::sync::Mutex::new(Vec::new()),
        });
        let (cmd_tx, cmd_rx) = mpsc::channel(CMD_QUEUE);
        let (out_tx, out_rx) = mpsc::unbounded_channel();
        let (ready_tx, ready_rx) = oneshot::channel();
        let ctx = ReaderCtx {
            key: self.api_key.clone(),
            ready: Some(ready_tx),
            ready_seen: false,
            raw: cfg.raw_vendor_events,
            st: MapState::new(cfg.user_transcripts),
        };
        let weak_out_tx = out_tx.downgrade();
        let reader = tokio::spawn(reader_task(stream, shared.clone(), out_tx, ctx));
        let writer = tokio::spawn(writer_task(sink, cmd_rx, shared.clone()));
        let inner = Arc::new(Inner {
            cmd_tx,
            out_tx: weak_out_tx,
            out_rx: tokio::sync::Mutex::new(out_rx),
            shared,
            reader: Mutex::new(Some(reader)),
            writer: Mutex::new(Some(writer)),
        });
        s2s_debug(NAME, "send", "create", "");
        let create = protocol::create_frame(&self.model, cfg, voice, instructions);
        send_json(&inner, create).await?;
        match tokio::time::timeout(WS_BOUND, ready_rx).await {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(why))) => return Err(vendor_error(format!("handshake failed: {why}"))),
            Ok(Err(_)) => {
                return Err(vendor_error(
                    "soniox s2s websocket closed before interaction_ready",
                ))
            }
            Err(_) => return Err(vendor_error("soniox s2s handshake timed out")),
        }
        *self.inner.lock().unwrap_or_else(|e| e.into_inner()) = Some(inner);
        Ok(())
    }

    fn input_format(&self) -> S2sAudioFormat {
        S2sAudioFormat {
            sample_rate: protocol::RATE,
        }
    }

    /// The docs ask clients to keep streaming audio, including silence.
    fn needs_continuous_input(&self) -> bool {
        true
    }

    async fn push_audio(&self, pcm: Bytes) -> SpeechResult<()> {
        let inner = self.inner()?;
        let frames = {
            let mut carry = inner.shared.carry.lock().await;
            protocol::split_audio(&mut carry, &pcm)
        };
        for f in frames {
            debug_assert!(f.len() <= protocol::MAX_AUDIO_MESSAGE);
            send_cmd(&inner, Command::Binary(f)).await?;
        }
        if !inner.shared.alive.load(Ordering::SeqCst) {
            return Err(closed_error());
        }
        Ok(())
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

    async fn submit_tool_result(
        &self,
        call_id: &str,
        output: &str,
        is_error: bool,
    ) -> SpeechResult<()> {
        let inner = self.inner()?;
        // The server ignores an answer after `tool_cancel`; refuse it here with a named error.
        let known = inner
            .shared
            .tools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(call_id);
        if !known {
            return Err(vendor_error(format!(
                "unknown or cancelled tool call id {call_id}"
            )));
        }
        s2s_debug(NAME, "send", "tool_result", "");
        let (frame, notice) = protocol::tool_result_frame(call_id, output, is_error);
        if let Some(message) = notice {
            if let Some(tx) = inner.out_tx.upgrade() {
                let _ = tx.send(S2sOutput::Error {
                    code: Some("tool_result_too_large".into()),
                    message,
                    fatal: false,
                });
            }
        }
        send_json(&inner, frame).await
    }

    /// `position` is mandatory: without it Omnio assumes nothing was heard.
    async fn report_playback(&self, r: PlaybackReport) -> SpeechResult<()> {
        let inner = self.inner()?;
        send_json(
            &inner,
            protocol::position_frame(r.output_index, r.played_ms, r.done),
        )
        .await
    }

    /// Sends `stop`, waits up to 1.5 s for `interaction_ended`, then closes the socket.
    async fn close(&self) -> SpeechResult<()> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner()).take();
        let Some(inner) = inner else { return Ok(()) };
        let started = Instant::now();
        if inner.shared.alive.load(Ordering::SeqCst) {
            let _ = inner
                .cmd_tx
                .try_send(Command::Text(protocol::stop_frame().to_string()));
        }
        let wait = async {
            loop {
                let notified = inner.shared.ended_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if inner.shared.ended.load(Ordering::SeqCst) {
                    break;
                }
                notified.await;
            }
        };
        let _ = tokio::time::timeout(STOP_WAIT, wait).await;
        let _ = inner.cmd_tx.try_send(Command::Close);
        let writer = inner
            .writer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(mut writer) = writer {
            let left = (STOP_WAIT + CLOSE_FRAME_WAIT).saturating_sub(started.elapsed());
            if tokio::time::timeout(left, &mut writer).await.is_err() {
                writer.abort();
            }
        }
        inner.shared.alive.store(false, Ordering::SeqCst);
        // Dropping `inner` aborts the reader.
        Ok(())
    }
}
