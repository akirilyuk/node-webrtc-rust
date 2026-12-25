//! Speechify Homer dictation STT over a WebSocket. Homer is one utterance per connection: the
//! socket opens lazily on the first `push_audio` of an utterance, `input.close` ends it and the
//! terminal `dictation.done` carries the final text. The next utterance opens a new socket.
//! Finals only: the `dictation.partial` preview is parsed but not forwarded (see
//! `emits_partials`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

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
    check_language, default_stt_model, done_transcript, error_message, parse_server_frame,
    stream_url, validate_stt_model, ServerFrame, CLOSE_BOUND, DEFAULT_BASE_URL, DISCONNECT_BOUND,
    FINALIZE_WAIT, MAX_FRAME_BYTES, WS_BOUND,
};

fn vendor_error(message: impl Into<String>) -> SpeechError {
    SpeechError::Vendor {
        vendor: "speechify".into(),
        message: message.into(),
    }
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

enum Command {
    Audio(Bytes),
    InputClose,
}

/// The socket of one utterance.
struct Utterance {
    cmd_tx: mpsc::UnboundedSender<Command>,
    /// True once the socket task has ended (done, error or close).
    closed_rx: watch::Receiver<bool>,
    task: tokio::task::JoinHandle<()>,
}

pub struct SpeechifyStt {
    api_key: Option<String>,
    model: String,
    base_url: String,
    started: bool,
    utterance: Option<Utterance>,
    /// Transcripts of every utterance; lives as long as the provider.
    transcript_tx: mpsc::UnboundedSender<SttTranscript>,
    transcript_rx: mpsc::UnboundedReceiver<SttTranscript>,
    /// Message of the last server `dictation.error` (never contains the key).
    error: Arc<Mutex<Option<String>>>,
    alive: Arc<AtomicBool>,
}

impl SpeechifyStt {
    pub fn new(config: &SttConfig) -> SpeechResult<Self> {
        crate::matrix::check_stt_transport(config.transport)?;
        check_language(config.language.as_deref()).map_err(SpeechError::Config)?;
        let model = config
            .model
            .clone()
            .unwrap_or_else(|| default_stt_model().to_string());
        validate_stt_model(&model).map_err(SpeechError::Config)?;
        let (transcript_tx, transcript_rx) = mpsc::unbounded_channel();
        Ok(Self {
            api_key: config
                .api_key
                .clone()
                .or_else(|| std::env::var("SPEECHIFY_API_KEY").ok()),
            model,
            base_url: config
                .endpoint
                .clone()
                .filter(|e| !e.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_BASE_URL.to_string()),
            started: false,
            utterance: None,
            transcript_tx,
            transcript_rx,
            error: Arc::new(Mutex::new(None)),
            alive: Arc::new(AtomicBool::new(true)),
        })
    }

    fn api_key(&self) -> SpeechResult<String> {
        self.api_key
            .clone()
            .filter(|key| !key.is_empty())
            .ok_or_else(|| SpeechError::Config("missing SPEECHIFY_API_KEY".into()))
    }

    /// Takes the recorded server error (reported once).
    fn take_error(&self) -> Option<SpeechError> {
        self.error
            .lock()
            .ok()
            .and_then(|mut g| g.take())
            .map(vendor_error)
    }

    /// Ends the utterance socket: waits a bounded time for the task, then aborts it, so no socket
    /// stays open.
    async fn drop_utterance(&mut self) {
        if let Some(Utterance {
            cmd_tx, mut task, ..
        }) = self.utterance.take()
        {
            drop(cmd_tx);
            if tokio::time::timeout(DISCONNECT_BOUND, &mut task)
                .await
                .is_err()
            {
                task.abort();
                let _ = task.await;
            }
        }
    }

    async fn open_utterance(&mut self) -> SpeechResult<()> {
        let api_key = self.api_key()?;
        let ws = connect(stream_url(&self.base_url, &self.model), &api_key).await?;
        if let Ok(mut guard) = self.error.lock() {
            *guard = None;
        }
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (closed_tx, closed_rx) = watch::channel(false);
        let task = tokio::spawn(run_socket(
            ws,
            cmd_rx,
            self.transcript_tx.clone(),
            closed_tx,
            self.error.clone(),
        ));
        self.utterance = Some(Utterance {
            cmd_tx,
            closed_rx,
            task,
        });
        Ok(())
    }
}

async fn send_bounded<S>(sink: &mut S, message: Message) -> SpeechResult<()>
where
    S: Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    match tokio::time::timeout(WS_BOUND, sink.send(message)).await {
        Err(_) => Err(vendor_error(format!(
            "speechify stt websocket send timed out after {} s",
            WS_BOUND.as_secs()
        ))),
        Ok(Err(err)) => Err(vendor_error(err.to_string())),
        Ok(Ok(())) => Ok(()),
    }
}

/// Applies one server text frame. Returns false when the utterance socket must end.
fn handle_text(
    text: &str,
    transcript_tx: &mpsc::UnboundedSender<SttTranscript>,
    error: &Mutex<Option<String>>,
) -> bool {
    match parse_server_frame(text) {
        // Not surfaced: Speechify sends the `dictation.partial` preview only for a long
        // dictation ("A short dictation may have no preview before it ends"), so a voice-agent
        // turn cannot rely on it and `emits_partials()` is false. Forwarding the occasional
        // preview would make that contract untrue.
        ServerFrame::Partial(_) => true,
        // Terminal: `closed` after `input.close`, or `idle` / `session_limit` / `shutdown`
        // unsolicited. Either way the final is emitted and the socket dropped.
        ServerFrame::Done {
            text, transcript, ..
        } => {
            if let Some(final_transcript) = done_transcript(&text, &transcript) {
                let _ = transcript_tx.send(final_transcript);
            }
            false
        }
        ServerFrame::Error { code, message } => {
            if let Ok(mut guard) = error.lock() {
                *guard = Some(error_message(&code, &message));
            }
            false
        }
        ServerFrame::Ignored => true,
    }
}

async fn run_socket(
    ws: Socket,
    mut cmd_rx: mpsc::UnboundedReceiver<Command>,
    transcript_tx: mpsc::UnboundedSender<SttTranscript>,
    closed_tx: watch::Sender<bool>,
    error: Arc<Mutex<Option<String>>>,
) {
    let (mut ws_tx, mut ws_rx) = ws.split();
    loop {
        tokio::select! {
            command = cmd_rx.recv() => {
                let message = match command {
                    None => {
                        // The provider dropped the sender: close the socket and end.
                        let _ = tokio::time::timeout(CLOSE_BOUND, ws_tx.send(Message::Close(None))).await;
                        break;
                    }
                    Some(Command::Audio(chunk)) => Message::Binary(chunk),
                    Some(Command::InputClose) => Message::Text(r#"{"type":"input.close"}"#.into()),
                };
                if send_bounded(&mut ws_tx, message).await.is_err() {
                    break;
                }
            }
            msg = ws_rx.next() => match msg {
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break,
                Some(Ok(Message::Text(text))) => {
                    if !handle_text(&text, &transcript_tx, &error) {
                        break;
                    }
                }
                // Ping/Pong and unknown frames are skipped: only a close or a terminal frame
                // ends the loop (reader-loop-ends-only-on-close).
                Some(Ok(_)) => {}
            }
        }
    }
    let _ = closed_tx.send(true);
}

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
    request.headers_mut().insert(
        "Authorization",
        format!("Bearer {api_key}")
            .parse()
            .map_err(|_| vendor_error("invalid auth header"))?,
    );
    let (ws, _) = tokio::time::timeout(WS_BOUND, tokio_tungstenite::connect_async(request))
        .await
        .map_err(|_| {
            vendor_error(format!(
                "speechify stt websocket connect timed out after {} s",
                WS_BOUND.as_secs()
            ))
        })?
        .map_err(|err| match err {
            tokio_tungstenite::tungstenite::Error::Http(resp) if resp.status() == 403 => {
                vendor_error(error_message(
                    "forbidden",
                    "websocket upgrade refused (HTTP 403)",
                ))
            }
            err => vendor_error(err.to_string()),
        })?;
    Ok(ws)
}

#[async_trait]
impl SttProvider for SpeechifyStt {
    fn vendor_name(&self) -> &'static str {
        "speechify"
    }

    fn last_transport(&self) -> Option<String> {
        self.started.then(|| "ws".to_string())
    }

    /// Finals only: the documented `dictation.partial` preview is not guaranteed for a short
    /// dictation (none arrived live for the 4.7 s fixture phrase), so it is not forwarded.
    fn emits_partials(&self) -> bool {
        false
    }

    /// No persistent stream: true from `start` until `stop`.
    fn stream_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    /// Outer cap the pipeline puts on `finalize_utterance`: the wait for `dictation.done` plus
    /// the socket teardown must fit inside it.
    fn finalize_wait_ms(&self) -> u64 {
        (FINALIZE_WAIT + DISCONNECT_BOUND).as_millis() as u64
    }

    /// Validates the config only; the socket opens on the first `push_audio` of an utterance.
    async fn start(&mut self) -> SpeechResult<()> {
        self.stop().await?;
        self.api_key()?;
        self.started = true;
        self.alive.store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn stop(&mut self) -> SpeechResult<()> {
        self.drop_utterance().await;
        self.started = false;
        self.alive.store(false, Ordering::SeqCst);
        Ok(())
    }

    async fn push_audio(&mut self, pcm: Bytes) -> SpeechResult<()> {
        if !self.started || pcm.is_empty() {
            return Ok(());
        }
        // A finished socket (unsolicited done, error, server close) is replaced; a recorded
        // error is reported once instead of silently dropping audio.
        if self
            .utterance
            .as_ref()
            .is_some_and(|u| *u.closed_rx.borrow())
        {
            self.drop_utterance().await;
            if let Some(err) = self.take_error() {
                return Err(err);
            }
        }
        if self.utterance.is_none() {
            self.open_utterance().await?;
        }
        let utterance = self.utterance.as_ref().expect("utterance just opened");
        let mut rest = pcm;
        while !rest.is_empty() {
            let chunk = rest.split_to(rest.len().min(MAX_FRAME_BYTES));
            if utterance.cmd_tx.send(Command::Audio(chunk)).is_err() {
                return Err(self
                    .take_error()
                    .unwrap_or_else(|| vendor_error("speechify stt websocket closed")));
            }
        }
        Ok(())
    }

    async fn poll_transcript(&mut self) -> SpeechResult<Option<SttTranscript>> {
        if let Ok(transcript) = self.transcript_rx.try_recv() {
            return Ok(Some(transcript));
        }
        match self.take_error() {
            Some(err) => Err(err),
            None => Ok(None),
        }
    }

    async fn finalize_utterance(&mut self) -> SpeechResult<()> {
        let Some(utterance) = &self.utterance else {
            return Ok(());
        };
        let mut closed = utterance.closed_rx.clone();
        // A send failure means the socket already ended; its transcripts / error are queued.
        let _ = utterance.cmd_tx.send(Command::InputClose);
        // `dictation.done` (or a close / error) ends the wait; no answer is an empty utterance
        // after FINALIZE_WAIT.
        let _ = tokio::time::timeout(FINALIZE_WAIT, closed.wait_for(|c| *c)).await;
        // One utterance per connection: the next one opens a new socket.
        self.drop_utterance().await;
        match self.take_error() {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}
