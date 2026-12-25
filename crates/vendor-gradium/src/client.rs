//! Gradium streaming TTS WebSocket client. One socket per synthesis.
//!
//! Flow (<https://docs.gradium.ai/api-reference/endpoint/tts-websocket.md>): the client sends
//! `setup` first, the server answers `ready`, the client sends `text` and `end_of_stream`, the
//! server answers `audio` frames (base64 48 kHz s16le mono for `output_format: "pcm"`) and a
//! final `end_of_stream`. An `error` frame is terminal. `text`, `log` and `flushed` frames carry
//! nothing this client needs and are skipped, as are WebSocket ping and pong frames.

use futures_util::{SinkExt, StreamExt};
use node_webrtc_rust_speech::error::{SpeechError, SpeechResult};
use node_webrtc_rust_speech::pcm::{duration_ms_from_stereo_48k, MonoToStereo48k};
use node_webrtc_rust_speech::pipeline::{TtsAudioChunk, TtsProgressiveSink};
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

use crate::matrix::{
    parse_server_frame, setup_message, text_message, tts_url, ServerFrame, CANCEL_POLL,
    CHUNK_IDLE_TIMEOUT, CONNECT_TIMEOUT, DEFAULT_BASE_URL, END_OF_STREAM_MESSAGE,
    FIRST_AUDIO_TIMEOUT, PCM_SAMPLE_RATE, READY_TIMEOUT,
};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

fn vendor_err(message: impl Into<String>) -> SpeechError {
    SpeechError::Vendor {
        vendor: "gradium".into(),
        message: message.into(),
    }
}

pub struct GradiumClient {
    api_key: Option<String>,
    base_url: String,
    last_transport: std::sync::Mutex<Option<String>>,
}

/// What a bounded read produced.
enum Next {
    Frame(String),
    Cancelled,
    TimedOut,
    Closed,
    Failed(String),
}

impl GradiumClient {
    /// `endpoint` replaces the default `https://api.gradium.ai` (pinned regions use the same
    /// routes on `eu.api.gradium.ai` / `us.api.gradium.ai`).
    pub fn with_endpoint(api_key: Option<String>, endpoint: Option<String>) -> Self {
        let base_url = endpoint
            .filter(|value| !value.is_empty())
            .map(|value| value.trim_end_matches('/').to_string())
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
        Self {
            api_key,
            base_url,
            last_transport: std::sync::Mutex::new(None),
        }
    }

    pub fn last_transport(&self) -> Option<String> {
        self.last_transport.lock().ok().and_then(|g| g.clone())
    }

    fn api_key(&self) -> SpeechResult<String> {
        self.api_key
            .clone()
            .filter(|key| !key.is_empty())
            .or_else(|| std::env::var("GRADIUM_API_KEY").ok())
            .filter(|key| !key.is_empty())
            .ok_or_else(|| SpeechError::Config("missing GRADIUM_API_KEY".into()))
    }

    async fn connect(&self, api_key: &str) -> SpeechResult<Socket> {
        let mut request = tts_url(&self.base_url)
            .into_client_request()
            .map_err(|err| vendor_err(err.to_string()))?;
        request.headers_mut().insert(
            "x-api-key",
            api_key
                .parse()
                .map_err(|_| vendor_err("invalid GRADIUM_API_KEY header value"))?,
        );
        let (ws, _) = tokio::time::timeout(CONNECT_TIMEOUT, connect_async(request))
            .await
            .map_err(|_| {
                vendor_err(format!(
                    "gradium tts websocket connect timed out after {} s",
                    CONNECT_TIMEOUT.as_secs()
                ))
            })?
            .map_err(|err| vendor_err(err.to_string()))?;
        if let Ok(mut guard) = self.last_transport.lock() {
            *guard = Some("ws".to_string());
        }
        Ok(ws)
    }

    /// One synthesis on its own socket. Every converted chunk goes to `sink` as it arrives; the
    /// return value is the same audio (48 kHz stereo s16le) as one chunk. A socket that closes
    /// before `end_of_stream` is an error, whatever audio arrived before it. A cancelled sink
    /// closes the socket and returns the audio so far.
    pub async fn synthesize(
        &self,
        text: &str,
        voice: &str,
        model: &str,
        sink: Option<&TtsProgressiveSink>,
    ) -> SpeechResult<Vec<TtsAudioChunk>> {
        let api_key = self.api_key()?;
        let mut ws = self.connect(&api_key).await?;
        let result = run_synthesis(&mut ws, text, voice, model, sink).await;
        // Best effort; a failed or slow close changes nothing for the caller.
        let _ = tokio::time::timeout(CANCEL_POLL, ws.send(Message::Close(None))).await;
        let stereo = result?;
        if stereo.is_empty() {
            // Cancelled before any audio (barge-in): not a failed reply.
            if sink.is_some_and(TtsProgressiveSink::is_cancelled) {
                return Ok(Vec::new());
            }
            return Err(vendor_err("gradium returned no audio"));
        }
        Ok(vec![chunk(stereo)])
    }
}

fn chunk(stereo: Vec<u8>) -> TtsAudioChunk {
    TtsAudioChunk {
        duration_ms: duration_ms_from_stereo_48k(stereo.len()),
        pcm: bytes::Bytes::from(stereo),
    }
}

async fn send_text(ws: &mut Socket, text: String) -> SpeechResult<()> {
    tokio::time::timeout(CONNECT_TIMEOUT, ws.send(Message::Text(text.into())))
        .await
        .map_err(|_| {
            vendor_err(format!(
                "gradium tts websocket send timed out after {} s",
                CONNECT_TIMEOUT.as_secs()
            ))
        })?
        .map_err(|err| vendor_err(err.to_string()))
}

/// The next text frame before `deadline`. Ping, pong, binary and raw frames are skipped without
/// moving the deadline. The wait wakes every [`CANCEL_POLL`] to look at the cancel flag.
async fn next_frame(ws: &mut Socket, deadline: Instant, sink: Option<&TtsProgressiveSink>) -> Next {
    loop {
        if sink.is_some_and(TtsProgressiveSink::is_cancelled) {
            return Next::Cancelled;
        }
        let now = Instant::now();
        if now >= deadline {
            return Next::TimedOut;
        }
        match tokio::time::timeout((deadline - now).min(CANCEL_POLL), ws.next()).await {
            Err(_) => continue,
            Ok(None) | Ok(Some(Ok(Message::Close(_)))) => return Next::Closed,
            Ok(Some(Err(err))) => return Next::Failed(err.to_string()),
            Ok(Some(Ok(Message::Text(raw)))) => return Next::Frame(raw.to_string()),
            Ok(Some(Ok(_))) => continue,
        }
    }
}

fn frame_error(frame: ServerFrame) -> Option<SpeechError> {
    match frame {
        ServerFrame::Error { code, message } => Some(vendor_err(match code {
            Some(code) => format!("{message} (code {code})"),
            None => message,
        })),
        _ => None,
    }
}

async fn run_synthesis(
    ws: &mut Socket,
    text: &str,
    voice: &str,
    model: &str,
    sink: Option<&TtsProgressiveSink>,
) -> SpeechResult<Vec<u8>> {
    send_text(ws, setup_message(model, voice)).await?;

    // `ready` (log and ping frames before it are skipped).
    let ready_deadline = Instant::now() + READY_TIMEOUT;
    loop {
        match next_frame(ws, ready_deadline, sink).await {
            Next::Cancelled => return Ok(Vec::new()),
            Next::TimedOut => {
                return Err(vendor_err(format!(
                    "gradium ready timed out after {} ms",
                    READY_TIMEOUT.as_millis()
                )))
            }
            Next::Closed => return Err(vendor_err("gradium ws closed before ready")),
            Next::Failed(err) => return Err(vendor_err(err)),
            Next::Frame(raw) => match parse_server_frame(&raw).map_err(vendor_err)? {
                ServerFrame::Ready => break,
                other => {
                    if let Some(err) = frame_error(other) {
                        return Err(err);
                    }
                }
            },
        }
    }

    send_text(ws, text_message(text)).await?;
    send_text(ws, END_OF_STREAM_MESSAGE.to_string()).await?;

    let mut up = MonoToStereo48k::new(PCM_SAMPLE_RATE)?;
    let mut stereo = Vec::new();
    let mut received = false;
    let mut deadline = Instant::now() + FIRST_AUDIO_TIMEOUT;
    loop {
        let raw = match next_frame(ws, deadline, sink).await {
            Next::Frame(raw) => raw,
            Next::Cancelled => return Ok(stereo),
            Next::TimedOut => {
                return Err(vendor_err(if received {
                    format!(
                        "gradium ws stalled after {} ms",
                        CHUNK_IDLE_TIMEOUT.as_millis()
                    )
                } else {
                    format!(
                        "gradium ws first audio timed out after {} ms",
                        FIRST_AUDIO_TIMEOUT.as_millis()
                    )
                }))
            }
            Next::Closed => return Err(vendor_err("gradium ws closed before end_of_stream")),
            Next::Failed(err) => return Err(vendor_err(err)),
        };
        match parse_server_frame(&raw).map_err(vendor_err)? {
            ServerFrame::Audio(mono) => {
                received = true;
                deadline = Instant::now() + CHUNK_IDLE_TIMEOUT;
                let out = up.push(&mono);
                if out.is_empty() {
                    continue;
                }
                stereo.extend_from_slice(&out);
                if let Some(sink) = sink {
                    let _ = sink.send(chunk(out));
                }
            }
            ServerFrame::EndOfStream => {
                let tail = up.finish();
                if !tail.is_empty() {
                    stereo.extend_from_slice(&tail);
                    if let Some(sink) = sink {
                        let _ = sink.send(chunk(tail));
                    }
                }
                return Ok(stereo);
            }
            other => {
                if let Some(err) = frame_error(other) {
                    return Err(err);
                }
            }
        }
    }
}
