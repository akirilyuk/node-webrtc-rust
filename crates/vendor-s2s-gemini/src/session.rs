//! Shared socket engine for both Gemini protocols. One reader task is the only reader and ends
//! only on a close frame, a read error or `close()`; sends go through a bounded queue (<= 1 s).
//!
//! The API key is never logged or put into an error: for BidiGenerateContent it is a URL query
//! parameter, so the URL is never printed, `S2sSessionConfig` is never `{:?}`-formatted, and every
//! server-supplied string is scrubbed of the key before it leaves this module.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use node_webrtc_rust_speech::error::{SpeechError, SpeechResult};
use node_webrtc_rust_speech::s2s::{
    s2s_debug, S2sAudioFormat, S2sOutput, S2sProvider, S2sSessionConfig,
};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::speech_gate::SpeechGate;

pub(crate) const NAME: &str = "gemini";
const WS_BOUND: Duration = Duration::from_secs(10);
const SEND_BOUND: Duration = Duration::from_secs(1);
const CLOSE_BOUND: Duration = Duration::from_secs(2);
const CMD_QUEUE: usize = 256;

type WsStream = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

pub(crate) fn vendor_error(message: impl Into<String>) -> SpeechError {
    SpeechError::Vendor {
        vendor: NAME.into(),
        message: message.into(),
    }
}

fn closed_error() -> SpeechError {
    vendor_error("gemini s2s websocket closed")
}

pub(crate) fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

/// Turns `endpoint` (`http`/`https`/`ws`/`wss`) into a `ws`/`wss` base without a trailing slash.
pub(crate) fn ws_base(endpoint: &str) -> String {
    let base = endpoint.trim_end_matches('/');
    if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        base.to_string()
    }
}

/// Sample rate from an `audio/pcm;rate=NNNNN` mime type.
pub(crate) fn rate_of(mime: &str) -> Option<u32> {
    mime.split(';')
        .find_map(|p| p.trim().strip_prefix("rate="))
        .and_then(|r| r.parse().ok())
}

/// Replaces every base64 payload (`data`) with `"<N bytes>"` for `raw_vendor_events`.
pub(crate) fn redact(v: &Value) -> String {
    fn walk(v: &mut Value) {
        match v {
            Value::Object(o) => {
                for (k, val) in o.iter_mut() {
                    if k == "data" {
                        if let Some(s) = val.as_str() {
                            *val = json!(format!("<{} bytes>", s.len() / 4 * 3));
                            continue;
                        }
                    }
                    walk(val);
                }
            }
            Value::Array(a) => a.iter_mut().for_each(walk),
            _ => {}
        }
    }
    let mut v = v.clone();
    walk(&mut v);
    v.to_string()
}

/// One open Live Interactions transcript.
pub(crate) struct Transcript {
    /// `source` is `user` (else `model`).
    pub is_user: bool,
    /// The deltas that are not `interim`, joined.
    pub text: String,
}

/// Mutable per-session state the protocol modules read while mapping frames.
pub(crate) struct ProtoState {
    pub user_transcripts: bool,
    /// Live Interactions: open transcripts by id.
    pub transcripts: HashMap<String, Transcript>,
    /// Live Interactions: sample rate of the open output audio stream.
    pub out_rate: u32,
    /// Live Interactions: drops the silence between two stretches of agent speech.
    pub gate: SpeechGate,
}

/// What differs between BidiGenerateContent and Live Interactions.
pub(crate) trait Protocol: Send + Sync {
    fn input_rate(&self) -> u32;
    fn emits_response_end(&self) -> bool;
    fn emits_transcript_finals(&self) -> bool;
    /// WebSocket URL. Bidi carries the key in it: never log it.
    fn url(&self) -> String;
    /// Optional `(header name, value)` for the upgrade request.
    fn auth_header(&self) -> Option<(&'static str, String)>;
    /// First client frame.
    fn setup(&self, cfg: &S2sSessionConfig) -> Value;
    /// True for the frame that ends the handshake.
    fn is_ready(&self, v: &Value) -> bool;
    /// `(code, message)` when `v` is an error frame.
    fn error_of(&self, v: &Value) -> Option<(Option<String>, String)>;
    fn audio_frame(&self, pcm: &[u8]) -> Value;
    fn tool_result_frame(&self, call_id: &str, name: &str, output: &str, is_error: bool) -> Value;
    /// Client frame sent before the socket close, if the protocol has one.
    fn close_frame(&self) -> Option<Value>;
    fn handle(&self, v: &Value, st: &mut ProtoState) -> Vec<S2sOutput>;
}

enum Command {
    Text(String),
    Close,
}

struct Shared {
    alive: AtomicBool,
    stop: Notify,
    fail: Mutex<Option<String>>,
    /// Open tool calls: call id -> function name.
    calls: Mutex<HashMap<String, String>>,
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

/// One Gemini Live session (either protocol).
pub struct GeminiSession {
    proto: Arc<dyn Protocol>,
    api_key: String,
    inner: Mutex<Option<Arc<Inner>>>,
}

impl GeminiSession {
    pub(crate) fn new(proto: Box<dyn Protocol>, api_key: String) -> Self {
        Self {
            proto: Arc::from(proto),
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
                Err(vendor_error("gemini s2s send stalled"))
            }
            Err(mpsc::error::SendTimeoutError::Closed(_)) => Err(closed_error()),
        }
    }

    /// Connects with the protocol's URL and optional header. Errors never contain the URL.
    async fn connect(&self) -> SpeechResult<WsStream> {
        let mut request = self
            .proto
            .url()
            .into_client_request()
            .map_err(|_| vendor_error("invalid websocket url"))?;
        if let Some((name, value)) = self.proto.auth_header() {
            let name = name
                .parse::<tokio_tungstenite::tungstenite::http::HeaderName>()
                .map_err(|_| vendor_error("invalid auth header name"))?;
            let value = value
                .parse()
                .map_err(|_| vendor_error("api key is not a valid header value"))?;
            request.headers_mut().insert(name, value);
        }
        let _ = rustls::crypto::ring::default_provider().install_default();
        match tokio::time::timeout(WS_BOUND, tokio_tungstenite::connect_async(request)).await {
            Err(_) => Err(vendor_error("websocket connect timed out")),
            Ok(Err(WsError::Http(resp))) => {
                let status = resp.status().as_u16();
                Err(vendor_error(match status {
                    401 | 403 => format!(
                        "websocket upgrade rejected with status {status} (check GEMINI_API_KEY)"
                    ),
                    _ => format!("websocket upgrade rejected with status {status}"),
                }))
            }
            // Only the error class: other variants may echo the URL (and with it the key).
            Ok(Err(WsError::Io(_))) => Err(vendor_error("websocket connect failed: io error")),
            Ok(Err(WsError::Tls(_))) => Err(vendor_error("websocket connect failed: tls error")),
            Ok(Err(_)) => Err(vendor_error("websocket connect failed")),
            Ok(Ok((ws, _))) => Ok(ws),
        }
    }
}

fn scrub(key: &str, s: &str) -> String {
    if key.is_empty() {
        s.to_string()
    } else {
        s.replace(key, "<redacted>")
    }
}

struct ReaderCtx {
    proto: Arc<dyn Protocol>,
    key: String,
    ready: Option<oneshot::Sender<Result<(), String>>>,
    raw: bool,
    st: ProtoState,
}

fn handle_frame(shared: &Shared, ctx: &mut ReaderCtx, v: &Value) -> Vec<S2sOutput> {
    let mut out = Vec::new();
    if ctx.raw {
        out.push(S2sOutput::VendorEvent {
            json: scrub(&ctx.key, &redact(v)),
        });
    }
    if let Some((code, message)) = ctx.proto.error_of(v) {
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
    if ctx.ready.is_some() && ctx.proto.is_ready(v) {
        if let Some(tx) = ctx.ready.take() {
            let _ = tx.send(Ok(()));
        }
    }
    for mut o in ctx.proto.handle(v, &mut ctx.st) {
        if let S2sOutput::Error { message, .. } = &mut o {
            *message = scrub(&ctx.key, message);
            if let Some(tx) = ctx.ready.take() {
                let _ = tx.send(Err(message.clone()));
            }
        }
        match &o {
            S2sOutput::ToolCall { call_id, name, .. } => {
                shared
                    .calls
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(call_id.clone(), name.clone());
            }
            S2sOutput::ToolCallCancelled { call_ids } => {
                let mut c = shared.calls.lock().unwrap_or_else(|e| e.into_inner());
                for id in call_ids {
                    c.remove(id);
                }
            }
            S2sOutput::Closed { .. } => {
                shared.alive.store(false, Ordering::SeqCst);
                shared.closed_sent.store(true, Ordering::SeqCst);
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
            // Bidi sends JSON in binary frames as well.
            Some(Ok(Message::Binary(b))) => match String::from_utf8(b.to_vec()) {
                Ok(t) => t,
                Err(_) => continue,
            },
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
    let reason = scrub(&ctx.key, reason.trim());
    if let Some(tx) = ctx.ready.take() {
        let _ = tx.send(Err(format!("websocket closed before setup: {reason}")));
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
                            "gemini s2s send stalled"
                        } else {
                            "gemini s2s websocket write failed"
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
impl S2sProvider for GeminiSession {
    fn vendor_name(&self) -> &'static str {
        NAME
    }

    fn emits_response_end(&self) -> bool {
        self.proto.emits_response_end()
    }

    fn emits_transcript_finals(&self) -> bool {
        self.proto.emits_transcript_finals()
    }

    async fn open(&self, cfg: &S2sSessionConfig) -> SpeechResult<()> {
        if self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
        {
            return Err(vendor_error("gemini s2s session already open"));
        }
        let ws = self.connect().await?;
        let (sink, stream) = ws.split();
        let shared = Arc::new(Shared {
            alive: AtomicBool::new(true),
            stop: Notify::new(),
            fail: Mutex::new(None),
            calls: Mutex::new(HashMap::new()),
            closed_sent: AtomicBool::new(false),
        });
        let (cmd_tx, cmd_rx) = mpsc::channel(CMD_QUEUE);
        let (out_tx, out_rx) = mpsc::unbounded_channel();
        let (ready_tx, ready_rx) = oneshot::channel();
        let ctx = ReaderCtx {
            proto: self.proto.clone(),
            key: self.api_key.clone(),
            ready: Some(ready_tx),
            raw: cfg.raw_vendor_events,
            st: ProtoState {
                user_transcripts: cfg.user_transcripts,
                transcripts: HashMap::new(),
                out_rate: 24000,
                gate: SpeechGate::default(),
            },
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
        s2s_debug(NAME, "send", "setup", "");
        self.send_json(&inner, self.proto.setup(cfg)).await?;
        match tokio::time::timeout(WS_BOUND, ready_rx).await {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(why))) => return Err(vendor_error(format!("setup failed: {why}"))),
            Ok(Err(_)) => return Err(vendor_error("gemini s2s websocket closed before setup")),
            Err(_) => return Err(vendor_error("gemini s2s setup timed out")),
        }
        *self.inner.lock().unwrap_or_else(|e| e.into_inner()) = Some(inner);
        Ok(())
    }

    fn input_format(&self) -> S2sAudioFormat {
        S2sAudioFormat {
            sample_rate: self.proto.input_rate(),
        }
    }

    /// Both protocols close an idle session (Bidi after 120 s; Duplex expects continuous audio).
    fn needs_continuous_input(&self) -> bool {
        true
    }

    async fn push_audio(&self, pcm: Bytes) -> SpeechResult<()> {
        let inner = self.inner()?;
        self.send_json(&inner, self.proto.audio_frame(&pcm)).await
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
        let name = inner
            .shared
            .calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(call_id)
            .cloned();
        let Some(name) = name else {
            return Err(vendor_error(format!("unknown tool call id {call_id}")));
        };
        s2s_debug(NAME, "send", "tool_result", "");
        self.send_json(
            &inner,
            self.proto
                .tool_result_frame(call_id, &name, output, is_error),
        )
        .await?;
        inner
            .shared
            .calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(call_id);
        Ok(())
    }

    async fn close(&self) -> SpeechResult<()> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner()).take();
        let Some(inner) = inner else { return Ok(()) };
        if let Some(f) = self.proto.close_frame() {
            let _ = inner.cmd_tx.try_send(Command::Text(f.to_string()));
        }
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

/// Decodes a base64 audio chunk or reports an undecodable one.
pub(crate) fn audio_output(b64: &str, rate: u32) -> S2sOutput {
    match B64.decode(b64) {
        Ok(pcm) => S2sOutput::Audio {
            pcm: Bytes::from(pcm),
            sample_rate: rate,
            output_index: None,
        },
        Err(_) => S2sOutput::Error {
            code: None,
            message: "undecodable audio chunk".into(),
            fatal: false,
        },
    }
}

/// Parsed tool output as a JSON value, or the raw string when it is not JSON.
pub(crate) fn parse_output(output: &str) -> Value {
    serde_json::from_str(output).unwrap_or_else(|_| Value::String(output.to_string()))
}

/// Percent-encodes everything outside the URL unreserved set.
pub(crate) fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_of_parses_the_mime_type() {
        assert_eq!(rate_of("audio/pcm;rate=24000"), Some(24000));
        assert_eq!(rate_of("audio/pcm"), None);
    }

    #[test]
    fn redact_replaces_nested_data() {
        let v = json!({"a": {"parts": [{"inlineData": {"data": "AAAAAAAA", "mimeType": "x"}}]}});
        assert!(redact(&v).contains("<6 bytes>"));
        assert!(!redact(&v).contains("AAAAAAAA"));
    }

    #[test]
    fn url_encode_escapes_reserved() {
        assert_eq!(url_encode("a-b_c.d~E1"), "a-b_c.d~E1");
        assert_eq!(url_encode("a&b=c"), "a%26b%3Dc");
    }
}
