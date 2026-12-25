//! Deepgram Flux live STT provider (`/v2/listen`, `FinalizeMode::Deferred`).
//!
//! Flux is turn based: `TurnInfo` events carry the transcript of the turn in progress.
//! <https://developers.deepgram.com/reference/speech-to-text/listen-flux>
//!
//! - `Update`, `StartOfTurn`, `TurnResumed`, `EagerEndOfTurn` with a transcript: a `Partial`
//!   (the turn so far; later turns are appended).
//! - `EndOfTurn`: the transcript closes the turn. The agent owns the end of the utterance
//!   (Deferred contract, see `stt_deferred`), so the text is delivered as the one `Final`
//!   together with the `FinalizeDone` of a pending finalize; an `EndOfTurn` without a pending
//!   finalize waits for the next one.
//! - `request_finalize` sends the documented `ForceEndTurn`. With no open turn Flux answers a
//!   `Warning`, which closes the finalize with what the provider has. A finalize that gets no
//!   answer is closed after [`FLUX_FINALIZE_WAIT_MS`].
//! - `Error` is fatal: the connection is treated as lost.
//!
//! Transcript text is never logged or put into an error message.
#![cfg_attr(not(feature = "live"), allow(dead_code))]

use async_trait::async_trait;
use bytes::Bytes;
use node_webrtc_rust_speech::config::SttConfig;
use node_webrtc_rust_speech::error::{SpeechError, SpeechResult};
use node_webrtc_rust_speech::pipeline::{FinalizeMode, SttOutput, SttProvider, SttTranscript};
use node_webrtc_rust_speech::stt_deferred::DeferredFinals;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

use crate::matrix::{
    default_listen_model, flux_websocket_url_at, is_flux_model, resolve_stt_transport, FluxMessage,
};

#[cfg(feature = "live")]
use crate::matrix::{parse_flux_message, FLUX_CLOSE_STREAM, FLUX_FORCE_END_TURN};
#[cfg(feature = "live")]
use futures_util::{SinkExt, StreamExt};
#[cfg(feature = "live")]
use tokio_tungstenite::tungstenite::Message;

/// Longest wait for the answer (`EndOfTurn` or `Warning`) to one `ForceEndTurn`.
pub const FLUX_FINALIZE_WAIT_MS: u64 = 5_000;
/// Longest wait for the socket to close after `CloseStream`.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

enum Outbound {
    Audio(Bytes),
    ForceEndTurn,
    Close,
}

struct State {
    alive: bool,
    outbound: Option<mpsc::UnboundedSender<Outbound>>,
    finals: DeferredFinals,
}

pub(crate) struct FluxShared {
    state: Mutex<State>,
}

impl FluxShared {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(State {
                alive: false,
                outbound: None,
                finals: DeferredFinals::new(),
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn on_message(&self, message: FluxMessage) {
        match message {
            FluxMessage::TurnUpdate { transcript } => {
                let mut st = self.lock();
                if st.alive {
                    st.finals.interim(&transcript);
                }
            }
            FluxMessage::EndOfTurn { transcript } => {
                let mut st = self.lock();
                if !st.alive {
                    return;
                }
                st.finals.segment(&transcript);
                if st.finals.pending() > 0 {
                    st.finals.answer();
                }
            }
            FluxMessage::Warning { code } => {
                let mut st = self.lock();
                eprintln!("deepgram flux warning code={code}");
                if st.alive && st.finals.pending() > 0 {
                    st.finals.answer();
                }
            }
            FluxMessage::Error { code } => {
                self.connection_lost(format!("deepgram flux error code={code}"));
            }
            FluxMessage::Ignored => {}
        }
    }

    pub(crate) fn connection_lost(&self, message: String) {
        let mut st = self.lock();
        if !st.alive {
            return;
        }
        st.alive = false;
        st.outbound = None;
        st.finals.lost(message);
    }
}

pub struct DeepgramFluxStt {
    api_key: Option<String>,
    model: String,
    language: Option<String>,
    endpoint: Option<String>,
    shared: Arc<FluxShared>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    sender: Option<tokio::task::JoinHandle<()>>,
    running: bool,
    last_transport: Mutex<Option<String>>,
}

impl DeepgramFluxStt {
    pub fn new(config: &SttConfig) -> SpeechResult<Self> {
        resolve_stt_transport(config.transport)?;
        let model = config
            .model
            .clone()
            .unwrap_or_else(|| default_listen_model().to_string());
        crate::matrix::validate_listen_model(&model).map_err(SpeechError::Config)?;
        if !is_flux_model(&model) {
            return Err(SpeechError::Config(format!(
                "deepgram model `{model}` is not a Flux model"
            )));
        }
        Ok(Self {
            api_key: config
                .api_key
                .clone()
                .or_else(|| std::env::var("DEEPGRAM_API_KEY").ok()),
            model,
            language: config.language.clone(),
            endpoint: config.endpoint.clone(),
            shared: Arc::new(FluxShared::new()),
            tasks: Vec::new(),
            sender: None,
            running: false,
            last_transport: Mutex::new(None),
        })
    }

    fn api_key(&self) -> SpeechResult<String> {
        self.api_key
            .clone()
            .filter(|key| !key.is_empty())
            .or_else(|| std::env::var("DEEPGRAM_API_KEY").ok())
            .filter(|key| !key.is_empty())
            .ok_or_else(|| SpeechError::Config("missing DEEPGRAM_API_KEY".into()))
    }

    fn abort_tasks(&mut self) {
        for task in self.tasks.drain(..) {
            task.abort();
        }
        if let Some(task) = self.sender.take() {
            task.abort();
        }
    }
}

#[async_trait]
impl SttProvider for DeepgramFluxStt {
    fn vendor_name(&self) -> &'static str {
        "deepgram"
    }

    fn last_transport(&self) -> Option<String> {
        self.last_transport.lock().ok().and_then(|g| g.clone())
    }

    fn finalize_mode(&self) -> FinalizeMode {
        FinalizeMode::Deferred
    }

    fn stream_alive(&self) -> bool {
        !self.running || self.shared.lock().alive
    }

    fn finalize_wait_ms(&self) -> u64 {
        FLUX_FINALIZE_WAIT_MS
    }

    async fn start(&mut self) -> SpeechResult<()> {
        #[cfg(feature = "live")]
        {
            let api_key = self.api_key()?;
            let url = flux_websocket_url_at(
                self.endpoint.as_deref(),
                &self.model,
                self.language.as_deref(),
            )
            .map_err(SpeechError::Config)?;

            self.abort_tasks();
            let ws = crate::ws_connect::connect(url, &api_key, "stt").await?;
            if let Ok(mut guard) = self.last_transport.lock() {
                *guard = Some("ws".into());
            }
            let (mut ws_tx, mut ws_rx) = ws.split();
            let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<Outbound>();
            {
                let mut st = self.shared.lock();
                st.alive = true;
                st.outbound = Some(outbound_tx);
                st.finals.clear();
            }

            let reader_shared = self.shared.clone();
            let reader = tokio::spawn(async move {
                loop {
                    match ws_rx.next().await {
                        Some(Ok(Message::Text(text))) => {
                            if let Some(message) = parse_flux_message(&text) {
                                reader_shared.on_message(message);
                            }
                        }
                        Some(Ok(Message::Close(_))) | None => {
                            reader_shared.connection_lost("deepgram flux socket closed".into());
                            return;
                        }
                        Some(Ok(_)) => {}
                        Some(Err(err)) => {
                            reader_shared.connection_lost(format!(
                                "deepgram flux socket read failed: {err}"
                            ));
                            return;
                        }
                    }
                }
            });

            let sender_shared = self.shared.clone();
            let sender = tokio::spawn(async move {
                while let Some(outbound) = outbound_rx.recv().await {
                    let message = match outbound {
                        Outbound::Audio(chunk) => Message::Binary(chunk),
                        Outbound::ForceEndTurn => Message::Text(FLUX_FORCE_END_TURN.into()),
                        Outbound::Close => {
                            let _ = ws_tx.send(Message::Text(FLUX_CLOSE_STREAM.into())).await;
                            let _ = ws_tx.send(Message::Close(None)).await;
                            return;
                        }
                    };
                    if ws_tx.send(message).await.is_err() {
                        sender_shared.connection_lost("deepgram flux socket send failed".into());
                        return;
                    }
                }
                let _ = ws_tx.send(Message::Close(None)).await;
            });
            self.tasks = vec![reader];
            self.sender = Some(sender);
            self.running = true;
            return Ok(());
        }

        #[cfg(not(feature = "live"))]
        {
            let _ = (self.api_key()?, &self.endpoint, &self.language);
            let _ = flux_websocket_url_at(None, &self.model, None);
            Err(SpeechError::Vendor {
                vendor: "deepgram".into(),
                message: "live Deepgram STT requires `--features live` on vendor-deepgram".into(),
            })
        }
    }

    async fn stop(&mut self) -> SpeechResult<()> {
        self.running = false;
        let outbound = {
            let mut st = self.shared.lock();
            st.alive = false;
            st.finals.clear();
            st.outbound.take()
        };
        if let Some(tx) = outbound {
            let _ = tx.send(Outbound::Close);
        }
        if let Some(sender) = self.sender.take() {
            // Bounded: CloseStream is best effort, the socket is dropped either way.
            if tokio::time::timeout(CLOSE_TIMEOUT, sender).await.is_err() {
                // The timed-out handle is dropped inside `timeout`; the task ends with the
                // socket below.
            }
        }
        self.abort_tasks();
        Ok(())
    }

    async fn push_audio(&mut self, pcm: Bytes) -> SpeechResult<()> {
        if !self.running {
            return Ok(());
        }
        let st = self.shared.lock();
        if let Some(tx) = &st.outbound {
            let _ = tx.send(Outbound::Audio(pcm));
        }
        Ok(())
    }

    async fn poll_transcript(&mut self) -> SpeechResult<Option<SttTranscript>> {
        let mut st = self.shared.lock();
        st.finals
            .expire(Instant::now(), Duration::from_millis(FLUX_FINALIZE_WAIT_MS));
        st.finals.next_transcript()
    }

    async fn poll_output(&mut self) -> SpeechResult<Option<SttOutput>> {
        let mut st = self.shared.lock();
        st.finals
            .expire(Instant::now(), Duration::from_millis(FLUX_FINALIZE_WAIT_MS));
        st.finals.next_output()
    }

    fn discard_queued_transcripts(&mut self) -> usize {
        self.shared.lock().finals.discard_transcripts()
    }

    async fn request_finalize(&mut self) -> SpeechResult<()> {
        if !self.running {
            return Err(SpeechError::Stt("deepgram flux stream closed".into()));
        }
        let mut st = self.shared.lock();
        if !st.alive {
            return Err(SpeechError::Stt("deepgram flux stream closed".into()));
        }
        st.finals.request(Instant::now());
        let sent = st
            .outbound
            .as_ref()
            .is_some_and(|tx| tx.send(Outbound::ForceEndTurn).is_ok());
        if !sent {
            st.finals.answer();
            return Err(SpeechError::Stt("deepgram flux stream closed".into()));
        }
        Ok(())
    }
}
