//! Local mock Gradium TTS server. Guards the handshake (path, `x-api-key`), the `setup` frame,
//! the order setup -> ready -> text -> end_of_stream, 48 kHz stereo output, an error frame, one
//! socket per synthesis, control frames between audio frames, a socket that closes early and a
//! server that never answers `ready`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use futures_util::{SinkExt, StreamExt};
use node_webrtc_rust_speech::config::{TtsConfig, TtsVendor};
use node_webrtc_rust_speech::error::SpeechError;
use node_webrtc_rust_speech::pipeline::{
    TtsAudioChunk, TtsProgressiveSink, TtsProvider, VendorFactory,
};
use node_webrtc_rust_vendor_gradium::GradiumFactory;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

const BOUND: Duration = Duration::from_secs(10);
const KEY: &str = "test-secret-key";
/// One documented `pcm` frame: 3840 samples (80 ms) of 48 kHz s16le mono.
const FRAME_SAMPLES: usize = 3840;

#[derive(Default)]
struct Seen {
    uris: Vec<String>,
    api_keys: Vec<String>,
    connections: usize,
    /// Text frames received, in order, per connection.
    messages: Vec<Vec<String>>,
}

struct Mock {
    endpoint: String,
    seen: Arc<Mutex<Seen>>,
}

impl Mock {
    fn connections(&self) -> usize {
        self.seen.lock().unwrap().connections
    }
}

type Ws = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

#[allow(clippy::result_large_err)] // the handshake callback signature is fixed by tungstenite
async fn start<F, Fut>(behave: F) -> Mock
where
    F: Fn(Ws, Arc<Mutex<Seen>>, usize) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Seen::default()));
    let behave = Arc::new(behave);
    {
        let seen = seen.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let seen = seen.clone();
                let behave = behave.clone();
                tokio::spawn(async move {
                    let record = seen.clone();
                    let ws = tokio_tungstenite::accept_hdr_async(stream, move |req: &_, resp| {
                        let req: &tokio_tungstenite::tungstenite::handshake::server::Request = req;
                        let mut seen = record.lock().unwrap();
                        seen.uris.push(req.uri().to_string());
                        if let Some(value) = req.headers().get("x-api-key") {
                            seen.api_keys
                                .push(value.to_str().unwrap_or_default().to_string());
                        }
                        seen.connections += 1;
                        seen.messages.push(Vec::new());
                        Ok(resp)
                    })
                    .await
                    .unwrap();
                    let index = seen.lock().unwrap().connections - 1;
                    behave(ws, seen, index).await;
                });
            }
        });
    }
    Mock { endpoint, seen }
}

fn tts(
    endpoint: &str,
    voice: Option<&str>,
    model: Option<&str>,
) -> Result<Box<dyn TtsProvider>, SpeechError> {
    GradiumFactory.create_tts(&TtsConfig {
        provider: TtsVendor::Gradium,
        model: model.map(str::to_string),
        model_path: None,
        voice: voice.map(str::to_string),
        api_key: Some(KEY.into()),
        endpoint: Some(endpoint.to_string()),
        sentence_case: Default::default(),
        transport: None,
    })
}

fn ready() -> Message {
    Message::Text(
        serde_json::json!({
            "type": "ready", "request_id": "r1", "model_name": "default",
            "sample_rate": 48000, "frame_size": FRAME_SAMPLES
        })
        .to_string()
        .into(),
    )
}

fn audio_frame(seed: i16) -> Message {
    let mono: Vec<u8> = (0..FRAME_SAMPLES)
        .flat_map(|i| (seed.wrapping_add((i % 50) as i16)).to_le_bytes())
        .collect();
    Message::Text(
        serde_json::json!({
            "type": "audio", "audio": STANDARD.encode(mono),
            "start_s": 0.0, "stop_s": 0.08, "stream_id": 1
        })
        .to_string()
        .into(),
    )
}

fn end_of_stream() -> Message {
    Message::Text(r#"{"type":"end_of_stream"}"#.into())
}

fn log_frame() -> Message {
    Message::Text(r#"{"type":"log","message":"hello"}"#.into())
}

/// Reads the next text frame and records it for connection `index`.
async fn read_text(ws: &mut Ws, seen: &Arc<Mutex<Seen>>, index: usize) -> String {
    loop {
        match tokio::time::timeout(BOUND, ws.next())
            .await
            .expect("client frame in time")
        {
            Some(Ok(Message::Text(text))) => {
                let text = text.to_string();
                seen.lock().unwrap().messages[index].push(text.clone());
                return text;
            }
            Some(Ok(_)) => continue,
            other => panic!("expected a text frame, got {other:?}"),
        }
    }
}

/// setup -> ready -> text -> end_of_stream, then `reply` runs on the open socket.
async fn serve<F, Fut>(mut ws: Ws, seen: Arc<Mutex<Seen>>, index: usize, reply: F)
where
    F: FnOnce(Ws) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let setup = read_text(&mut ws, &seen, index).await;
    assert!(setup.contains(r#""type":"setup""#), "first frame: {setup}");
    // Nothing may arrive before `ready`.
    assert!(
        tokio::time::timeout(Duration::from_millis(150), ws.next())
            .await
            .is_err(),
        "client sent a frame before ready"
    );
    ws.send(ready()).await.unwrap();
    read_text(&mut ws, &seen, index).await;
    read_text(&mut ws, &seen, index).await;
    reply(ws).await;
}

async fn synth(provider: &dyn TtsProvider, text: &str) -> (Vec<TtsAudioChunk>, Vec<TtsAudioChunk>) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let sink = TtsProgressiveSink::new(tx, Default::default());
    let chunks = tokio::time::timeout(BOUND, provider.synthesize_progressive(text, Some(sink)))
        .await
        .expect("synthesis in time")
        .expect("synthesis");
    let mut sunk = Vec::new();
    while let Ok(chunk) = rx.try_recv() {
        sunk.push(chunk);
    }
    (chunks, sunk)
}

fn total_ms(chunks: &[TtsAudioChunk]) -> u64 {
    chunks.iter().map(|c| u64::from(c.duration_ms)).sum()
}

fn total_bytes(chunks: &[TtsAudioChunk]) -> usize {
    chunks.iter().map(|c| c.pcm.len()).sum()
}

async fn two_frames_then_end(mut ws: Ws) {
    ws.send(audio_frame(100)).await.unwrap();
    ws.send(audio_frame(200)).await.unwrap();
    ws.send(end_of_stream()).await.unwrap();
}

#[tokio::test]
async fn path_and_api_key_header() {
    let mock = start(|ws, seen, index| serve(ws, seen, index, two_frames_then_end)).await;
    let provider = tts(&mock.endpoint, Some("voice-1"), None).unwrap();
    synth(provider.as_ref(), "Hello, world.").await;
    let seen = mock.seen.lock().unwrap();
    assert_eq!(seen.uris, vec!["/api/speech/tts".to_string()]);
    assert_eq!(seen.api_keys, vec![KEY.to_string()]);
    drop(seen);
    assert_eq!(provider.last_transport().as_deref(), Some("ws"));
}

#[tokio::test]
async fn setup_is_exact_and_text_follows_ready() {
    let mock = start(|ws, seen, index| serve(ws, seen, index, two_frames_then_end)).await;
    let provider = tts(&mock.endpoint, Some("voice-1"), None).unwrap();
    synth(provider.as_ref(), "Hello, world.").await;
    let messages = mock.seen.lock().unwrap().messages[0].clone();
    assert_eq!(messages.len(), 3, "{messages:?}");
    let setup: serde_json::Value = serde_json::from_str(&messages[0]).unwrap();
    assert_eq!(
        setup,
        serde_json::json!({
            "type": "setup", "model_name": "default", "voice_id": "voice-1", "output_format": "pcm"
        })
    );
    let text: serde_json::Value = serde_json::from_str(&messages[1]).unwrap();
    assert_eq!(
        text,
        serde_json::json!({"type": "text", "text": "Hello, world."})
    );
    assert_eq!(messages[2], r#"{"type":"end_of_stream"}"#);
}

#[tokio::test]
async fn two_audio_frames_are_160_ms_of_48k_stereo() {
    let mock = start(|ws, seen, index| serve(ws, seen, index, two_frames_then_end)).await;
    let provider = tts(&mock.endpoint, Some("voice-1"), None).unwrap();
    let (chunks, sunk) = synth(provider.as_ref(), "Hello").await;
    // 160 ms x 192 bytes per ms of 48 kHz stereo s16le.
    assert_eq!(total_bytes(&chunks), 160 * 192);
    assert_eq!(total_ms(&chunks), 160);
    assert_eq!(sunk.len(), 2, "one sink chunk per audio frame");
    assert_eq!(total_bytes(&sunk), total_bytes(&chunks));
    // Stereo: both channels carry the same sample.
    let pcm = &chunks[0].pcm;
    assert_eq!(pcm[0..2], pcm[2..4]);
}

#[tokio::test]
async fn missing_voice_is_a_config_error_before_connecting() {
    let mock = start(|ws, seen, index| serve(ws, seen, index, two_frames_then_end)).await;
    for voice in [None, Some("")] {
        match tts(&mock.endpoint, voice, None) {
            Err(SpeechError::Config(message)) => {
                assert_eq!(message, "gradium needs a voice id (GET /api/voices)");
            }
            Err(other) => panic!("{other:?}"),
            Ok(_) => panic!("created without a voice"),
        }
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(mock.connections(), 0);
}

#[tokio::test]
async fn error_frame_surfaces_the_message_not_the_key() {
    let mock = start(|ws, seen, index| {
        serve(ws, seen, index, |mut ws| async move {
            ws.send(Message::Text(
                r#"{"type":"error","message":"invalid api key","code":1008}"#.into(),
            ))
            .await
            .unwrap();
        })
    })
    .await;
    let provider = tts(&mock.endpoint, Some("voice-1"), None).unwrap();
    let err = provider.synthesize("Hello").await.unwrap_err().to_string();
    assert!(err.contains("invalid api key"), "{err}");
    assert!(err.contains("1008"), "{err}");
    assert!(!err.contains(KEY), "{err}");
}

#[tokio::test]
async fn unknown_model_is_a_config_error() {
    match tts(
        "http://127.0.0.1:9",
        Some("voice-1"),
        Some("full-duplex-tts"),
    ) {
        Err(SpeechError::Config(message)) => assert!(message.contains("full-duplex-tts")),
        Err(other) => panic!("{other:?}"),
        Ok(_) => panic!("created with an unknown model"),
    }
    assert!(tts(
        "http://127.0.0.1:9",
        Some("voice-1"),
        Some("gradium-tts-beta-202611")
    )
    .is_ok());
}

#[tokio::test]
async fn two_syntheses_back_to_back_each_open_their_own_socket() {
    let mock = start(|ws, seen, index| serve(ws, seen, index, two_frames_then_end)).await;
    let provider = tts(&mock.endpoint, Some("voice-1"), None).unwrap();
    for _ in 0..2 {
        let (chunks, _) = synth(provider.as_ref(), "Hello").await;
        assert_eq!(total_ms(&chunks), 160);
    }
    assert_eq!(mock.connections(), 2);
    let seen = mock.seen.lock().unwrap();
    assert_eq!(seen.api_keys.len(), 2);
    assert!(
        seen.messages.iter().all(|m| m.len() == 3),
        "{:?}",
        seen.messages
    );
}

#[tokio::test]
async fn ping_and_log_frames_between_audio_do_not_end_the_read_loop() {
    let mock = start(|ws, seen, index| {
        serve(ws, seen, index, |mut ws| async move {
            ws.send(log_frame()).await.unwrap();
            ws.send(audio_frame(100)).await.unwrap();
            ws.send(Message::Ping(vec![1, 2].into())).await.unwrap();
            ws.send(log_frame()).await.unwrap();
            ws.send(Message::Text(
                r#"{"type":"text","text":"Hello","start_s":0,"stop_s":0.1}"#.into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(r#"{"type":"flushed"}"#.into()))
                .await
                .unwrap();
            ws.send(audio_frame(200)).await.unwrap();
            ws.send(end_of_stream()).await.unwrap();
        })
    })
    .await;
    let provider = tts(&mock.endpoint, Some("voice-1"), None).unwrap();
    let (chunks, _) = synth(provider.as_ref(), "Hello").await;
    assert_eq!(total_ms(&chunks), 160);
}

#[tokio::test]
async fn log_and_ping_before_ready_are_skipped() {
    let mock = start(|mut ws, seen, index| async move {
        read_text(&mut ws, &seen, index).await;
        ws.send(Message::Ping(vec![9].into())).await.unwrap();
        ws.send(log_frame()).await.unwrap();
        ws.send(ready()).await.unwrap();
        read_text(&mut ws, &seen, index).await;
        read_text(&mut ws, &seen, index).await;
        two_frames_then_end(ws).await;
    })
    .await;
    let provider = tts(&mock.endpoint, Some("voice-1"), None).unwrap();
    let (chunks, _) = synth(provider.as_ref(), "Hello").await;
    assert_eq!(total_ms(&chunks), 160);
}

/// Decision: a socket that closes before `end_of_stream` is an error, not a shorter success,
/// whatever audio arrived (the Cartesia pattern: `closed before done`).
#[tokio::test]
async fn close_after_one_audio_frame_without_end_of_stream_is_an_error() {
    let mock = start(|ws, seen, index| {
        serve(ws, seen, index, |mut ws| async move {
            ws.send(audio_frame(100)).await.unwrap();
            ws.send(Message::Close(None)).await.unwrap();
        })
    })
    .await;
    let provider = tts(&mock.endpoint, Some("voice-1"), None).unwrap();
    let err = tokio::time::timeout(BOUND, provider.synthesize("Hello"))
        .await
        .expect("returns")
        .unwrap_err()
        .to_string();
    assert!(err.contains("closed before end_of_stream"), "{err}");
}

#[tokio::test]
async fn end_of_stream_without_audio_is_an_error() {
    let mock = start(|ws, seen, index| {
        serve(ws, seen, index, |mut ws| async move {
            ws.send(end_of_stream()).await.unwrap();
        })
    })
    .await;
    let provider = tts(&mock.endpoint, Some("voice-1"), None).unwrap();
    let err = provider.synthesize("Hello").await.unwrap_err().to_string();
    assert!(err.contains("no audio"), "{err}");
}

#[tokio::test]
async fn cancelled_sink_stops_the_synthesis_and_closes_the_socket() {
    let mock = start(|ws, seen, index| {
        serve(ws, seen, index, |mut ws| async move {
            ws.send(audio_frame(100)).await.unwrap();
            // Never ends: the client has to stop on its own.
            tokio::time::sleep(BOUND).await;
        })
    })
    .await;
    let provider = tts(&mock.endpoint, Some("voice-1"), None).unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sink = TtsProgressiveSink::new(tx, cancel.clone());
    let task =
        tokio::spawn(async move { provider.synthesize_progressive("Hello", Some(sink)).await });
    let first = tokio::time::timeout(BOUND, rx.recv())
        .await
        .unwrap()
        .expect("first chunk");
    assert_eq!(first.duration_ms, 80);
    cancel.store(true, std::sync::atomic::Ordering::SeqCst);
    let chunks = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("cancel returns promptly")
        .unwrap()
        .expect("cancel is not an error");
    assert_eq!(total_ms(&chunks), 80);
}

/// A server that completes the handshake and reads `setup` but never sends `ready`: the call
/// returns an error at the 10 s ready bound (virtual time, advanced past it).
#[tokio::test]
async fn server_that_never_sends_ready_errors_within_the_bound() {
    let (got_setup_tx, got_setup_rx) = tokio::sync::oneshot::channel::<()>();
    let got_setup_tx = Arc::new(Mutex::new(Some(got_setup_tx)));
    let mock = start(move |mut ws, seen, index| {
        let got_setup_tx = got_setup_tx.clone();
        async move {
            read_text(&mut ws, &seen, index).await;
            if let Some(tx) = got_setup_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            std::future::pending::<()>().await;
        }
    })
    .await;
    let provider = tts(&mock.endpoint, Some("voice-1"), None).unwrap();
    let task = tokio::spawn(async move { provider.synthesize("Hello").await });
    got_setup_rx.await.unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_millis(10_100)).await;
    let err = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("returned once the ready bound passed")
        .unwrap()
        .unwrap_err()
        .to_string();
    assert!(err.contains("ready timed out after 10000 ms"), "{err}");
}

/// A barge-in while waiting for `ready` (no audio yet) is an empty Ok, not a failed reply, and
/// the socket is closed.
#[tokio::test]
async fn cancel_before_ready_is_ok_and_empty() {
    let (closed_tx, closed_rx) = tokio::sync::oneshot::channel::<()>();
    let closed_tx = Arc::new(Mutex::new(Some(closed_tx)));
    let mock = start(move |mut ws, seen, index| {
        let closed_tx = closed_tx.clone();
        async move {
            read_text(&mut ws, &seen, index).await;
            // Never sends ready; waits for the client to close the socket.
            while let Some(Ok(msg)) = ws.next().await {
                if matches!(msg, Message::Close(_)) {
                    break;
                }
            }
            if let Some(tx) = closed_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
        }
    })
    .await;
    let provider = tts(&mock.endpoint, Some("voice-1"), None).unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sink = TtsProgressiveSink::new(tx, cancel.clone());
    let task =
        tokio::spawn(async move { provider.synthesize_progressive("Hello", Some(sink)).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    cancel.store(true, std::sync::atomic::Ordering::SeqCst);
    let chunks = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("cancel returns promptly")
        .unwrap()
        .expect("cancel before audio is not an error");
    assert_eq!(total_ms(&chunks), 0);
    tokio::time::timeout(Duration::from_secs(2), closed_rx)
        .await
        .expect("mock saw the close")
        .unwrap();
}
