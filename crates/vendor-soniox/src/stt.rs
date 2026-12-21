//! Soniox real-time STT over the WebSocket (`FinalizeMode::Deferred`).
//!
//! - Final tokens arrive once and are appended; the non-final tokens of a response replace the
//!   previous non-final set. Every change is shown as a `Partial` (finals so far + non-final).
//! - The pipeline's `request_finalize` sends the documented `finalize` message. The `<fin>` token
//!   closes the utterance: one `Final` with the final tokens, then `FinalizeDone` for the oldest
//!   pending finalize. The `<end>` and `<fin>` marker tokens are never part of the text.
//! - A finalize the server never answers is closed after `FINALIZE_WAIT` so the marker count
//!   stays aligned with the requests.
//! - A `keepalive` goes out after 10 s without a sent frame (the server ends an idle stream).
//!
//! Transcript text and the key are never logged or put into an error message.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::{Sink, SinkExt, StreamExt};
use node_webrtc_rust_speech::config::SttConfig;
use node_webrtc_rust_speech::error::{SpeechError, SpeechResult};
use node_webrtc_rust_speech::pipeline::{FinalizeMode, SttOutput, SttProvider, SttTranscript};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

use crate::matrix::{
    default_stt_model, parse_server_frame, start_message, stream_url, validate_stt_model,
    ServerFrame, Token, CLOSE_DRAIN_BOUND, DEFAULT_BASE_URL, DISCONNECT_BOUND, FINALIZE_MESSAGE,
    FINALIZE_WAIT, KEEPALIVE_AFTER, KEEPALIVE_MESSAGE, MAX_AUDIO_MESSAGE_BYTES, WS_BOUND,
};

fn vendor_error(message: impl Into<String>) -> SpeechError {
    SpeechError::Vendor {
        vendor: "soniox".into(),
        message: message.into(),
    }
}

enum Command {
    Audio(Bytes),
    Finalize,
}

enum Item {
    Output(SttOutput),
    /// A vendor error, surfaced as `Err` from the next poll.
    Failure(String),
}

#[derive(Default)]
struct State {
    queue: VecDeque<Item>,
    /// Finalizes requested and not yet answered, oldest first.
    pending: VecDeque<Instant>,
    /// Final tokens of the utterance in progress.
    final_text: String,
    /// Non-final tokens of the latest response.
    nonfinal_text: String,
    alive: bool,
}

impl State {
    fn combined(&self) -> String {
        format!("{}{}", self.final_text, self.nonfinal_text)
            .trim()
            .to_string()
    }

    fn transcript(&mut self, transcript: SttTranscript) {
        self.queue
            .push_back(Item::Output(SttOutput::Transcript(transcript)));
    }

    /// Closes the oldest pending finalize: the final text (when non-empty) as one `Final`, then
    /// the marker. Without a pending finalize only the `Final` goes out.
    fn answer(&mut self) -> bool {
        let answered = self.pending.pop_front().is_some();
        self.flush_final();
        if answered {
            self.queue.push_back(Item::Output(SttOutput::FinalizeDone));
        }
        answered
    }

    fn flush_final(&mut self) {
        let text = self.final_text.trim().to_string();
        self.final_text.clear();
        self.nonfinal_text.clear();
        if !text.is_empty() {
            self.transcript(SttTranscript::Final(text));
        }
    }

    fn expire(&mut self, now: Instant) {
        while self
            .pending
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) >= FINALIZE_WAIT)
        {
            self.answer();
        }
    }

    /// The connection ended. Something was lost when a finalize is pending or text is waiting;
    /// an idle close is silent.
    fn lost(&mut self, message: String) {
        self.alive = false;
        if self.pending.is_empty() && self.final_text.trim().is_empty() {
            return;
        }
        self.queue.push_back(Item::Failure(message));
        if self.pending.is_empty() {
            self.final_text.clear();
            self.nonfinal_text.clear();
            return;
        }
        while self.answer() {}
    }

    fn apply_tokens(&mut self, tokens: Vec<Token>) {
        let before = self.combined();
        self.nonfinal_text = tokens
            .iter()
            .filter(|t| !t.is_final)
            .map(|t| t.text.as_str())
            .collect();
        for token in tokens.into_iter().filter(|t| t.is_final) {
            match token.text.as_str() {
                "<fin>" => {
                    self.answer();
                }
                "<end>" => {}
                text => self.final_text.push_str(text),
            }
        }
        let after = self.combined();
        if !after.is_empty() && after != before {
            self.transcript(SttTranscript::Partial(after));
        }
    }
}

type Shared = Arc<Mutex<State>>;

fn lock(shared: &Shared) -> MutexGuard<'_, State> {
    shared.lock().unwrap_or_else(|e| e.into_inner())
}

struct Session {
    cmd_tx: mpsc::UnboundedSender<Command>,
    task: tokio::task::JoinHandle<()>,
}

pub struct SonioxStt {
    api_key: Option<String>,
    model: String,
    language: Option<String>,
    base_url: String,
    session: Option<Session>,
    shared: Shared,
}

impl SonioxStt {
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
                .or_else(|| std::env::var("SONIOX_API_KEY").ok()),
            model,
            language: config.language.clone(),
            base_url: config
                .endpoint
                .clone()
                .filter(|e| !e.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_BASE_URL.to_string()),
            session: None,
            shared: Arc::new(Mutex::new(State {
                alive: true,
                ..State::default()
            })),
        })
    }

    fn api_key(&self) -> SpeechResult<String> {
        self.api_key
            .clone()
            .filter(|key| !key.is_empty())
            .ok_or_else(|| SpeechError::Config("missing SONIOX_API_KEY".into()))
    }
}

async fn send_bounded<S>(sink: &mut S, message: Message) -> SpeechResult<()>
where
    S: Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    match tokio::time::timeout(WS_BOUND, sink.send(message)).await {
        Err(_) => Err(vendor_error(format!(
            "soniox stt websocket send timed out after {} s",
            WS_BOUND.as_secs()
        ))),
        Ok(Err(err)) => Err(vendor_error(err.to_string())),
        Ok(Ok(())) => Ok(()),
    }
}

/// Applies one server text frame. Returns false when the stream is over (error or `finished`).
fn handle_text(text: &str, shared: &Shared) -> bool {
    match parse_server_frame(text) {
        ServerFrame::Tokens(tokens) => {
            lock(shared).apply_tokens(tokens);
            true
        }
        ServerFrame::Error {
            code,
            error_type,
            message,
        } => {
            let mut state = lock(shared);
            state.alive = false;
            state.queue.push_back(Item::Failure(format!(
                "soniox stt error {code} {error_type}: {message}"
            )));
            while state.answer() {}
            false
        }
        ServerFrame::Finished => false,
        ServerFrame::Ignored => true,
    }
}

async fn run_socket(ws: Socket, mut cmd_rx: mpsc::UnboundedReceiver<Command>, shared: Shared) {
    let (mut ws_tx, mut ws_rx) = ws.split();
    let mut stop_requested = false;
    let mut last_sent = Instant::now();
    loop {
        tokio::select! {
            command = cmd_rx.recv() => {
                let Some(command) = command else { stop_requested = true; break };
                let result = match command {
                    Command::Audio(pcm) => {
                        let mut result = Ok(());
                        for chunk in pcm.chunks(MAX_AUDIO_MESSAGE_BYTES) {
                            result = send_bounded(
                                &mut ws_tx,
                                Message::Binary(Bytes::copy_from_slice(chunk)),
                            )
                            .await;
                            if result.is_err() {
                                break;
                            }
                        }
                        result
                    }
                    Command::Finalize => {
                        send_bounded(&mut ws_tx, Message::Text(FINALIZE_MESSAGE.into())).await
                    }
                };
                if result.is_err() {
                    break;
                }
                last_sent = Instant::now();
            }
            _ = tokio::time::sleep_until(last_sent + KEEPALIVE_AFTER) => {
                if send_bounded(&mut ws_tx, Message::Text(KEEPALIVE_MESSAGE.into())).await.is_err() {
                    break;
                }
                last_sent = Instant::now();
            }
            msg = ws_rx.next() => match msg {
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break,
                Some(Ok(Message::Text(text))) => {
                    if !handle_text(&text, &shared) {
                        break;
                    }
                }
                // Ping/Pong are answered by tungstenite; they must not end the session.
                Some(Ok(_)) => {}
            }
        }
    }
    if stop_requested
        && send_bounded(&mut ws_tx, Message::Text(String::new().into()))
            .await
            .is_ok()
    {
        // Documented: an empty text frame ends the stream; read until `finished`.
        let _ = tokio::time::timeout(CLOSE_DRAIN_BOUND, async {
            while let Some(Ok(msg)) = ws_rx.next().await {
                match msg {
                    Message::Text(text) => {
                        if !handle_text(&text, &shared) {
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
    let mut state = lock(&shared);
    if stop_requested {
        state.alive = false;
    } else {
        state.lost("soniox stt websocket closed".into());
    }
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
                "soniox stt websocket connect timed out after {} s",
                WS_BOUND.as_secs()
            ))
        })?
        .map_err(|err| vendor_error(err.to_string()))?;
    Ok(ws)
}

#[async_trait]
impl SttProvider for SonioxStt {
    fn vendor_name(&self) -> &'static str {
        "soniox"
    }

    fn last_transport(&self) -> Option<String> {
        self.session.as_ref().map(|_| "ws".to_string())
    }

    fn finalize_mode(&self) -> FinalizeMode {
        FinalizeMode::Deferred
    }

    fn stream_alive(&self) -> bool {
        lock(&self.shared).alive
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
            Message::Text(start_message(&self.model, self.language.as_deref()).into()),
        )
        .await?;
        *lock(&self.shared) = State {
            alive: true,
            ..State::default()
        };
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(run_socket(ws, cmd_rx, self.shared.clone()));
        self.session = Some(Session { cmd_tx, task });
        Ok(())
    }

    async fn stop(&mut self) -> SpeechResult<()> {
        if let Some(session) = self.session.take() {
            // Dropping the sender ends the task's loop, which then sends the empty end frame.
            let Session { cmd_tx, mut task } = session;
            drop(cmd_tx);
            if tokio::time::timeout(DISCONNECT_BOUND, &mut task)
                .await
                .is_err()
            {
                task.abort();
            }
            // Also covers an aborted task, which never reaches its own alive update.
            lock(&self.shared).alive = false;
        }
        Ok(())
    }

    async fn push_audio(&mut self, pcm: Bytes) -> SpeechResult<()> {
        let Some(session) = &self.session else {
            return Ok(());
        };
        if pcm.is_empty() || !lock(&self.shared).alive {
            return Ok(());
        }
        let _ = session.cmd_tx.send(Command::Audio(pcm));
        Ok(())
    }

    async fn poll_transcript(&mut self) -> SpeechResult<Option<SttTranscript>> {
        let mut state = lock(&self.shared);
        state.expire(Instant::now());
        loop {
            match state.queue.pop_front() {
                None => return Ok(None),
                Some(Item::Failure(message)) => return Err(vendor_error(message)),
                Some(Item::Output(SttOutput::Transcript(t))) => return Ok(Some(t)),
                Some(Item::Output(SttOutput::FinalizeDone)) => {}
            }
        }
    }

    async fn poll_output(&mut self) -> SpeechResult<Option<SttOutput>> {
        let mut state = lock(&self.shared);
        state.expire(Instant::now());
        match state.queue.pop_front() {
            None => Ok(None),
            Some(Item::Failure(message)) => Err(vendor_error(message)),
            Some(Item::Output(output)) => Ok(Some(output)),
        }
    }

    fn discard_queued_transcripts(&mut self) -> usize {
        let mut state = lock(&self.shared);
        let before = state.queue.len();
        state
            .queue
            .retain(|item| !matches!(item, Item::Output(SttOutput::Transcript(_))));
        before - state.queue.len()
    }

    async fn request_finalize(&mut self) -> SpeechResult<()> {
        let closed = || vendor_error("soniox stt stream closed");
        let Some(session) = &self.session else {
            return Err(closed());
        };
        let mut state = lock(&self.shared);
        if !state.alive {
            return Err(closed());
        }
        state.pending.push_back(Instant::now());
        if session.cmd_tx.send(Command::Finalize).is_err() {
            state.answer();
            return Err(closed());
        }
        Ok(())
    }
}
