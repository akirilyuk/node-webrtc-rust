//! Inworld Realtime STT over the bidirectional WebSocket (BINARY audio protocol, manual turn
//! control). `endTurn` finalizes the open turn and keeps the session; `closeStream` ends it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::{Sink, SinkExt, StreamExt};
use node_webrtc_rust_speech::config::SttConfig;
use node_webrtc_rust_speech::error::{SpeechError, SpeechResult};
use node_webrtc_rust_speech::pipeline::{SttProvider, SttTranscript};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

use crate::matrix::{
    default_stt_model, first_message, parse_server_frame, stream_url, validate_stt_model,
    ServerFrame, CLOSE_DRAIN_BOUND, DEFAULT_BASE_URL, DISCONNECT_BOUND, FINALIZE_WAIT, WS_BOUND,
};

fn vendor_error(message: impl Into<String>) -> SpeechError {
    SpeechError::Vendor {
        vendor: "inworld".into(),
        message: message.into(),
    }
}

enum Command {
    Audio(Bytes),
    EndTurn,
}

/// Progress the socket task reports: finals seen (empty ones too) and whether it ended.
#[derive(Clone, Copy, Default)]
struct Progress {
    finals: u64,
    closed: bool,
}

struct Session {
    cmd_tx: mpsc::UnboundedSender<Command>,
    transcript_rx: mpsc::UnboundedReceiver<SttTranscript>,
    progress_rx: watch::Receiver<Progress>,
    task: tokio::task::JoinHandle<()>,
}

pub struct InworldStt {
    api_key: Option<String>,
    model: String,
    language: Option<String>,
    base_url: String,
    session: Option<Session>,
    /// Message of the last server `error` frame (never contains the key).
    error: Arc<Mutex<Option<String>>>,
    alive: Arc<AtomicBool>,
}

impl InworldStt {
    pub fn new(config: &SttConfig) -> SpeechResult<Self> {
        crate::matrix::check_stt_transport(config.transport)?;
        let model = config
            .model
            .clone()
            .unwrap_or_else(|| default_stt_model().to_string());
        validate_stt_model(&model).map_err(SpeechError::Config)?;
        Ok(Self {
            api_key: config
                .api_key
                .clone()
                .or_else(|| std::env::var("INWORLD_API_KEY").ok()),
            model,
            language: config.language.clone(),
            base_url: config
                .endpoint
                .clone()
                .filter(|e| !e.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_BASE_URL.to_string()),
            session: None,
            error: Arc::new(Mutex::new(None)),
            alive: Arc::new(AtomicBool::new(true)),
        })
    }

    fn api_key(&self) -> SpeechResult<String> {
        self.api_key
            .clone()
            .filter(|key| !key.is_empty())
            .ok_or_else(|| SpeechError::Config("missing INWORLD_API_KEY".into()))
    }

    /// The server's error if it sent one, else the generic closed-socket error.
    fn failure(&self) -> SpeechError {
        match self.error.lock().ok().and_then(|g| g.clone()) {
            Some(message) => vendor_error(message),
            None => vendor_error("inworld stt websocket closed"),
        }
    }

    fn recorded_error(&self) -> Option<SpeechError> {
        self.error
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .map(vendor_error)
    }
}

async fn send_bounded<S>(sink: &mut S, message: Message) -> SpeechResult<()>
where
    S: Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    match tokio::time::timeout(WS_BOUND, sink.send(message)).await {
        Err(_) => Err(vendor_error(format!(
            "inworld stt websocket send timed out after {} s",
            WS_BOUND.as_secs()
        ))),
        Ok(Err(err)) => Err(vendor_error(err.to_string())),
        Ok(Ok(())) => Ok(()),
    }
}

/// Applies one server text frame. Returns false when the session must end (error frame).
fn handle_text(
    text: &str,
    transcript_tx: &mpsc::UnboundedSender<SttTranscript>,
    progress_tx: &watch::Sender<Progress>,
    error: &Mutex<Option<String>>,
) -> bool {
    let frame = parse_server_frame(text);
    if let Some(transcript) = frame.transcript() {
        let _ = transcript_tx.send(transcript);
    }
    match frame {
        ServerFrame::Final(_) => {
            progress_tx.send_modify(|p| p.finals += 1);
            true
        }
        ServerFrame::Error { code, message } => {
            if let Ok(mut guard) = error.lock() {
                *guard = Some(format!("inworld stt error {code}: {message}"));
            }
            false
        }
        _ => true,
    }
}

async fn run_socket(
    ws: crate::stt::Socket,
    mut cmd_rx: mpsc::UnboundedReceiver<Command>,
    transcript_tx: mpsc::UnboundedSender<SttTranscript>,
    progress_tx: watch::Sender<Progress>,
    error: Arc<Mutex<Option<String>>>,
    alive: Arc<AtomicBool>,
) {
    let (mut ws_tx, mut ws_rx) = ws.split();
    let mut stop_requested = false;
    loop {
        tokio::select! {
            command = cmd_rx.recv() => {
                let message = match command {
                    None => { stop_requested = true; break }
                    Some(Command::Audio(chunk)) => Message::Binary(chunk),
                    Some(Command::EndTurn) => Message::Text(r#"{"endTurn":{}}"#.into()),
                };
                if send_bounded(&mut ws_tx, message).await.is_err() {
                    break;
                }
            }
            msg = ws_rx.next() => match msg {
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break,
                Some(Ok(Message::Text(text))) => {
                    if !handle_text(&text, &transcript_tx, &progress_tx, &error) {
                        break;
                    }
                }
                // Ping/Pong are answered by tungstenite; they must not end the session.
                Some(Ok(_)) => {}
            }
        }
    }
    if stop_requested
        && send_bounded(&mut ws_tx, Message::Text(r#"{"closeStream":{}}"#.into()))
            .await
            .is_ok()
    {
        // Documented: keep reading (finals, usage) until the server closes.
        let _ = tokio::time::timeout(CLOSE_DRAIN_BOUND, async {
            while let Some(Ok(msg)) = ws_rx.next().await {
                match msg {
                    Message::Text(text) => {
                        if !handle_text(&text, &transcript_tx, &progress_tx, &error) {
                            break;
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        })
        .await;
    }
    alive.store(false, Ordering::SeqCst);
    progress_tx.send_modify(|p| p.closed = true);
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Installs the `ring` rustls provider once per process (an already-installed one is kept).
fn ensure_crypto_provider() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

async fn connect(url: String, api_key: &str) -> SpeechResult<Socket> {
    ensure_crypto_provider();
    let mut request = url
        .into_client_request()
        .map_err(|err| vendor_error(err.to_string()))?;
    // The Portal key is already Base64: sent as-is, never re-encoded.
    request.headers_mut().insert(
        "Authorization",
        format!("Basic {api_key}")
            .parse()
            .map_err(|_| vendor_error("invalid auth header"))?,
    );
    let (ws, _) = tokio::time::timeout(WS_BOUND, tokio_tungstenite::connect_async(request))
        .await
        .map_err(|_| {
            vendor_error(format!(
                "inworld stt websocket connect timed out after {} s",
                WS_BOUND.as_secs()
            ))
        })?
        .map_err(|err| vendor_error(err.to_string()))?;
    Ok(ws)
}

#[async_trait]
impl SttProvider for InworldStt {
    fn vendor_name(&self) -> &'static str {
        "inworld"
    }

    fn last_transport(&self) -> Option<String> {
        self.session.as_ref().map(|_| "ws".to_string())
    }

    fn stream_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    fn finalize_wait_ms(&self) -> u64 {
        FINALIZE_WAIT.as_millis() as u64
    }

    async fn start(&mut self) -> SpeechResult<()> {
        self.stop().await?;
        let api_key = self.api_key()?;
        let mut ws = connect(stream_url(&self.base_url), &api_key).await?;
        send_bounded(
            &mut ws,
            Message::Text(first_message(&self.model, self.language.as_deref()).into()),
        )
        .await?;
        if let Ok(mut guard) = self.error.lock() {
            *guard = None;
        }
        self.alive.store(true, Ordering::SeqCst);
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (transcript_tx, transcript_rx) = mpsc::unbounded_channel();
        let (progress_tx, progress_rx) = watch::channel(Progress::default());
        let task = tokio::spawn(run_socket(
            ws,
            cmd_rx,
            transcript_tx,
            progress_tx,
            self.error.clone(),
            self.alive.clone(),
        ));
        self.session = Some(Session {
            cmd_tx,
            transcript_rx,
            progress_rx,
            task,
        });
        Ok(())
    }

    async fn stop(&mut self) -> SpeechResult<()> {
        if let Some(session) = self.session.take() {
            // Dropping the sender ends the task's loop, which then sends `closeStream`.
            let Session {
                cmd_tx, mut task, ..
            } = session;
            drop(cmd_tx);
            if tokio::time::timeout(DISCONNECT_BOUND, &mut task)
                .await
                .is_err()
            {
                task.abort();
            }
        }
        self.alive.store(false, Ordering::SeqCst);
        Ok(())
    }

    async fn push_audio(&mut self, pcm: Bytes) -> SpeechResult<()> {
        if let Some(err) = self.recorded_error() {
            return Err(err);
        }
        let Some(session) = &self.session else {
            return Ok(());
        };
        if pcm.is_empty() {
            return Ok(());
        }
        session
            .cmd_tx
            .send(Command::Audio(pcm))
            .map_err(|_| self.failure())
    }

    async fn poll_transcript(&mut self) -> SpeechResult<Option<SttTranscript>> {
        let Some(session) = self.session.as_mut() else {
            return Ok(None);
        };
        if let Ok(transcript) = session.transcript_rx.try_recv() {
            return Ok(Some(transcript));
        }
        match self.recorded_error() {
            Some(err) => Err(err),
            None => Ok(None),
        }
    }

    async fn finalize_utterance(&mut self) -> SpeechResult<()> {
        let Some(session) = &self.session else {
            return Ok(());
        };
        let mut progress = session.progress_rx.clone();
        let seen = progress.borrow().finals;
        if session.cmd_tx.send(Command::EndTurn).is_err() {
            return Err(self.failure());
        }
        // The next `isFinal` frame (empty turn included) or the socket closing ends the wait; an
        // unanswered `endTurn` is an empty turn after FINALIZE_WAIT.
        let _ = tokio::time::timeout(
            Duration::from_millis(FINALIZE_WAIT.as_millis() as u64),
            progress.wait_for(|p| p.finals > seen || p.closed),
        )
        .await;
        Ok(())
    }
}
