//! Local mock Inworld streaming server. Guards the handshake header (key sent as-is), the first
//! frame, binary audio, interim/final handling, the `endTurn` finalize (answered and unanswered)
//! and a server error frame that reaches the next push without the key.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use node_webrtc_rust_speech::config::{SttConfig, SttVendor};
use node_webrtc_rust_speech::error::SpeechError;
use node_webrtc_rust_speech::pipeline::{SttProvider, SttTranscript, VendorFactory};
use node_webrtc_rust_vendor_inworld::InworldFactory;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

const BOUND: Duration = Duration::from_secs(10);
const KEY: &str = "test-secret-key";

#[derive(Default)]
struct Seen {
    authorization: Vec<String>,
    uris: Vec<String>,
    binary: usize,
    texts: Vec<String>,
}

struct Mock {
    endpoint: String,
    seen: Arc<Mutex<Seen>>,
}

type Ws = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

#[allow(clippy::result_large_err)] // the handshake callback signature is fixed by tungstenite
async fn start<F, Fut>(behave: F) -> Mock
where
    F: Fn(Ws, Arc<Mutex<Seen>>) -> Fut + Send + Sync + 'static,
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
                        if let Some(value) = req.headers().get("authorization") {
                            seen.authorization
                                .push(value.to_str().unwrap_or_default().to_string());
                        }
                        Ok(resp)
                    })
                    .await
                    .unwrap();
                    behave(ws, seen).await;
                });
            }
        });
    }
    Mock { endpoint, seen }
}

fn stt(endpoint: &str, language: Option<&str>) -> Box<dyn SttProvider> {
    InworldFactory
        .create_stt(&SttConfig {
            provider: SttVendor::Inworld,
            model: None,
            model_path: None,
            language: language.map(str::to_string),
            api_key: Some(KEY.into()),
            endpoint: Some(endpoint.to_string()),
            transport: None,
        })
        .unwrap()
}

fn transcription(text: &str, is_final: bool) -> Message {
    Message::Text(
        serde_json::json!({"result": {"transcription": {"transcript": text, "isFinal": is_final}}})
            .to_string()
            .into(),
    )
}

async fn next_transcript(provider: &mut dyn SttProvider) -> SttTranscript {
    tokio::time::timeout(BOUND, async {
        loop {
            if let Some(t) = provider.poll_transcript().await.unwrap() {
                return t;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("no transcript in time")
}

/// Interim "he" on the first audio frame of a turn; with `answer_end_turn` a final "hello" on
/// `endTurn`.
async fn turn_server(
    mut ws: Ws,
    seen: Arc<Mutex<Seen>>,
    answer_end_turn: bool,
    between_turns: bool,
) {
    let mut audio_in_turn = false;
    while let Some(Ok(msg)) = ws.next().await {
        match msg {
            Message::Binary(_) => {
                seen.lock().unwrap().binary += 1;
                if !audio_in_turn {
                    audio_in_turn = true;
                    ws.send(transcription("he", false)).await.unwrap();
                }
            }
            Message::Text(text) => {
                seen.lock().unwrap().texts.push(text.to_string());
                if text.contains("endTurn") {
                    audio_in_turn = false;
                    if answer_end_turn {
                        ws.send(transcription("hello", true)).await.unwrap();
                        if between_turns {
                            ws.send(Message::Ping(Bytes::new())).await.unwrap();
                            ws.send(Message::Text(r#"{"result":{"speechStopped":{}}}"#.into()))
                                .await
                                .unwrap();
                        }
                    }
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
}

#[tokio::test]
async fn handshake_header_and_first_frame_with_language() {
    let mock = start(|ws, seen| turn_server(ws, seen, true, false)).await;
    let mut provider = stt(&mock.endpoint, Some("de"));
    provider.start().await.unwrap();
    provider
        .push_audio(Bytes::from_static(&[1u8; 640]))
        .await
        .unwrap();
    assert_eq!(
        next_transcript(provider.as_mut()).await,
        SttTranscript::Partial("he".into())
    );
    {
        let seen = mock.seen.lock().unwrap();
        assert_eq!(seen.authorization, vec![format!("Basic {KEY}")]);
        assert_eq!(
            seen.uris[0], "/stt/v1/transcribe:streamBidirectional",
            "path"
        );
        let first: serde_json::Value = serde_json::from_str(&seen.texts[0]).unwrap();
        assert_eq!(
            first,
            serde_json::json!({
                "transcribeConfig": {
                    "modelId": "inworld/inworld-stt-1.5",
                    "audioEncoding": "LINEAR16",
                    "sampleRateHertz": 16000,
                    "numberOfChannels": 1,
                    "language": "de",
                    "inworldSttV1Config": {"vadThreshold": 0},
                },
                "audioProtocol": "BINARY",
            })
        );
        assert_eq!(seen.binary, 1, "audio goes out as binary frames");
    }
    provider.stop().await.unwrap();
}

#[tokio::test]
async fn first_frame_has_no_language_when_unset() {
    let mock = start(|ws, seen| turn_server(ws, seen, true, false)).await;
    let mut provider = stt(&mock.endpoint, None);
    provider.start().await.unwrap();
    provider
        .push_audio(Bytes::from_static(&[1u8; 640]))
        .await
        .unwrap();
    let _ = next_transcript(provider.as_mut()).await;
    {
        let seen = mock.seen.lock().unwrap();
        let first: serde_json::Value = serde_json::from_str(&seen.texts[0]).unwrap();
        assert!(first["transcribeConfig"].get("language").is_none());
    }
    provider.stop().await.unwrap();
}

#[tokio::test]
async fn interim_then_final_on_end_turn() {
    let mock = start(|ws, seen| turn_server(ws, seen, true, false)).await;
    let mut provider = stt(&mock.endpoint, None);
    provider.start().await.unwrap();
    assert_eq!(provider.last_transport().as_deref(), Some("ws"));
    provider
        .push_audio(Bytes::from_static(&[1u8; 640]))
        .await
        .unwrap();
    assert_eq!(
        next_transcript(provider.as_mut()).await,
        SttTranscript::Partial("he".into())
    );
    tokio::time::timeout(BOUND, provider.finalize_utterance())
        .await
        .expect("finalize hung")
        .unwrap();
    assert_eq!(
        next_transcript(provider.as_mut()).await,
        SttTranscript::Final("hello".into())
    );
    provider.stop().await.unwrap();
    // `stop` sends the documented closeStream.
    tokio::time::timeout(BOUND, async {
        loop {
            if mock
                .seen
                .lock()
                .unwrap()
                .texts
                .iter()
                .any(|t| t.contains("closeStream"))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("no closeStream seen");
}

#[tokio::test]
async fn two_turns_survive_a_ping_and_an_ignored_frame_between_them() {
    let mock = start(|ws, seen| turn_server(ws, seen, true, true)).await;
    let mut provider = stt(&mock.endpoint, None);
    provider.start().await.unwrap();
    for _ in 0..2 {
        provider
            .push_audio(Bytes::from_static(&[1u8; 640]))
            .await
            .unwrap();
        assert_eq!(
            next_transcript(provider.as_mut()).await,
            SttTranscript::Partial("he".into())
        );
        tokio::time::timeout(BOUND, provider.finalize_utterance())
            .await
            .expect("finalize hung")
            .unwrap();
        assert_eq!(
            next_transcript(provider.as_mut()).await,
            SttTranscript::Final("hello".into())
        );
    }
    assert!(provider.stream_alive());
    {
        let seen = mock.seen.lock().unwrap();
        assert_eq!(seen.binary, 2);
        assert_eq!(
            seen.texts.iter().filter(|t| t.contains("endTurn")).count(),
            2
        );
    }
    provider.stop().await.unwrap();
}

#[tokio::test]
async fn unanswered_end_turn_returns_within_five_seconds() {
    let mock = start(|ws, seen| turn_server(ws, seen, false, false)).await;
    let mut provider = stt(&mock.endpoint, None);
    provider.start().await.unwrap();
    provider
        .push_audio(Bytes::from_static(&[1u8; 640]))
        .await
        .unwrap();
    let started = Instant::now();
    provider.finalize_utterance().await.unwrap();
    let waited = started.elapsed();
    assert!(
        waited >= Duration::from_millis(4500) && waited <= Duration::from_millis(5500),
        "waited {waited:?}"
    );
    // No final arrived: only the interim is queued.
    assert_eq!(
        next_transcript(provider.as_mut()).await,
        SttTranscript::Partial("he".into())
    );
    assert!(provider.poll_transcript().await.unwrap().is_none());
    provider.stop().await.unwrap();
}

#[tokio::test]
async fn error_frame_reaches_the_next_push_without_the_key() {
    let mock = start(|mut ws, _seen| async move {
        while let Some(Ok(msg)) = ws.next().await {
            if matches!(msg, Message::Binary(_)) {
                ws.send(Message::Text(
                    r#"{"error":{"code":16,"message":"unauthenticated"}}"#.into(),
                ))
                .await
                .unwrap();
                break;
            }
        }
        let _ = ws.close(None).await;
    })
    .await;
    let mut provider = stt(&mock.endpoint, None);
    provider.start().await.unwrap();
    let err = tokio::time::timeout(BOUND, async {
        loop {
            match provider.push_audio(Bytes::from_static(&[1u8; 640])).await {
                Ok(()) => tokio::time::sleep(Duration::from_millis(10)).await,
                Err(err) => return err,
            }
        }
    })
    .await
    .expect("the error frame was never reported");
    match err {
        SpeechError::Vendor { vendor, message } => {
            assert_eq!(vendor, "inworld");
            assert!(
                message.contains("16") && message.contains("unauthenticated"),
                "{message}"
            );
            assert!(!message.contains(KEY));
        }
        other => panic!("{other:?}"),
    }
    assert!(provider.poll_transcript().await.is_err());
    assert!(!provider.stream_alive());
}

#[tokio::test]
async fn stop_returns_even_when_the_server_never_answers_the_close() {
    let mock = start(|ws, _seen| async move {
        let _ws = ws;
        std::future::pending::<()>().await;
    })
    .await;
    let mut provider = stt(&mock.endpoint, None);
    provider.start().await.unwrap();
    tokio::time::timeout(BOUND, provider.stop())
        .await
        .expect("stop hung")
        .unwrap();
    assert!(!provider.stream_alive());
}

#[test]
fn factory_has_no_tts() {
    use node_webrtc_rust_speech::config::{SentenceCase, TtsConfig, TtsVendor};
    let result = InworldFactory.create_tts(&TtsConfig {
        provider: TtsVendor::Mock,
        model: None,
        model_path: None,
        voice: None,
        api_key: None,
        endpoint: None,
        transport: None,
        sentence_case: SentenceCase::default(),
    });
    match result {
        Err(SpeechError::Config(message)) => assert_eq!(message, "inworld has no TTS in nwr"),
        other => panic!("expected a Config error, got {:?}", other.err()),
    }
}
