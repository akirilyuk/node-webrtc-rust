//! Mock Text to Dialogue socket for `eleven_v4*`. Doc:
//! <https://elevenlabs.io/docs/api-reference/text-to-dialogue/ttd-websocket>
#![cfg(feature = "live")]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use futures_util::{SinkExt, StreamExt};
use node_webrtc_rust_speech::config::{SpeechTransport, TtsConfig, TtsVendor};
use node_webrtc_rust_speech::error::SpeechError;
use node_webrtc_rust_speech::pipeline::{TtsProgressiveSink, VendorFactory};
use node_webrtc_rust_vendor_elevenlabs::ElevenLabsFactory;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

const BOUND: Duration = Duration::from_secs(10);
/// 10 ms of 48 kHz mono s16le.
const FRAME_BYTES: usize = 960;

#[derive(Default)]
struct Seen {
    uri: String,
    api_key_header: Option<String>,
    client: Vec<serde_json::Value>,
}

fn audio(fill: u8) -> Message {
    Message::Text(
        serde_json::json!({"audio": STANDARD.encode(vec![fill; FRAME_BYTES])})
            .to_string()
            .into(),
    )
}

#[allow(clippy::result_large_err)] // the handshake callback signature is fixed by tungstenite
/// Serves one connection: records the handshake and the four client messages, then sends
/// `replies`.
async fn start(replies: Vec<Message>) -> (String, Arc<Mutex<Seen>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Seen::default()));
    let seen_task = seen.clone();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let seen_cb = seen_task.clone();
        let mut ws = tokio_tungstenite::accept_hdr_async(stream, move |req: &_, resp| {
            let req: &tokio_tungstenite::tungstenite::handshake::server::Request = req;
            let mut seen = seen_cb.lock().unwrap();
            seen.uri = req.uri().to_string();
            seen.api_key_header = req
                .headers()
                .get("xi-api-key")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            Ok(resp)
        })
        .await
        .unwrap();
        while seen_task.lock().unwrap().client.len() < 4 {
            match ws.next().await {
                Some(Ok(Message::Text(raw))) => {
                    let value = serde_json::from_str(&raw).unwrap();
                    seen_task.lock().unwrap().client.push(value);
                }
                Some(Ok(_)) => continue,
                other => panic!("client messages missing: {other:?}"),
            }
        }
        for reply in replies {
            ws.send(reply).await.unwrap();
        }
        let _ = ws.close(None).await;
    });
    (endpoint, seen)
}

fn provider(
    endpoint: &str,
    model: &str,
) -> Box<dyn node_webrtc_rust_speech::pipeline::TtsProvider> {
    ElevenLabsFactory
        .create_tts(&TtsConfig {
            provider: TtsVendor::Elevenlabs,
            model: Some(model.into()),
            model_path: None,
            voice: Some("v1".into()),
            api_key: Some("test-key".into()),
            endpoint: Some(endpoint.into()),
            sentence_case: Default::default(),
            transport: Some(SpeechTransport::Websocket),
        })
        .unwrap()
}

#[tokio::test]
async fn v4_sends_the_documented_messages_and_returns_two_chunks() {
    let (endpoint, seen) = start(vec![
        audio(1),
        audio(2),
        Message::Text(r#"{"is_final_audio_for_turn":true}"#.into()),
        Message::Text(r#"{"is_final":true}"#.into()),
    ])
    .await;
    let tts = provider(&endpoint, "eleven_v4");
    let (tx, mut rx) = mpsc::unbounded_channel();
    let sink = TtsProgressiveSink::new(tx, Arc::new(std::sync::atomic::AtomicBool::new(false)));
    let chunks = tokio::time::timeout(BOUND, tts.synthesize_progressive("hello", Some(sink)))
        .await
        .expect("timed out")
        .expect("synthesis failed");

    assert_eq!(chunks.len(), 2);
    for chunk in &chunks {
        assert_eq!(chunk.pcm.len(), FRAME_BYTES * 2, "48 kHz stereo s16le");
        assert_eq!(chunk.duration_ms, 10);
    }
    assert_eq!(chunks.iter().map(|c| c.duration_ms).sum::<u32>(), 20);
    let mut sunk = 0;
    while rx.try_recv().is_ok() {
        sunk += 1;
    }
    assert_eq!(sunk, 2, "each audio message reaches the sink once");

    let seen = seen.lock().unwrap();
    assert!(
        seen.uri
            .starts_with("/v1/text-to-dialogue/stream-input?model_id=eleven_v4"),
        "{}",
        seen.uri
    );
    assert!(seen.uri.contains("output_format=pcm_48000"), "{}", seen.uri);
    assert_eq!(seen.api_key_header.as_deref(), Some("test-key"));
    assert_eq!(seen.client[0], serde_json::json!({"voices": ["v1"]}));
    assert_eq!(
        seen.client[1],
        serde_json::json!({"inputs": [{"text": "hello", "voice_id": "v1", "new_turn": false}]})
    );
    assert_eq!(seen.client[2], serde_json::json!({"flush": true}));
    assert_eq!(seen.client[3], serde_json::json!({"close_socket": true}));
    assert_eq!(tts.last_transport().as_deref(), Some("ws"));
}

#[tokio::test]
async fn v4_turbo_uses_its_model_id_and_plain_synthesize_uses_the_socket() {
    let (endpoint, seen) =
        start(vec![audio(3), Message::Text(r#"{"is_final":true}"#.into())]).await;
    let chunks = tokio::time::timeout(
        BOUND,
        provider(&endpoint, "eleven_v4_turbo").synthesize("hi"),
    )
    .await
    .expect("timed out")
    .expect("synthesis failed");
    assert_eq!(chunks.len(), 1);
    assert!(seen
        .lock()
        .unwrap()
        .uri
        .contains("model_id=eleven_v4_turbo"));
}

#[tokio::test]
async fn error_frame_becomes_an_error_with_its_message() {
    let (endpoint, _seen) = start(vec![Message::Text(
        r#"{"message":"voice not found","error":"invalid_voice","code":"1008"}"#.into(),
    )])
    .await;
    let err = tokio::time::timeout(BOUND, provider(&endpoint, "eleven_v4").synthesize("hello"))
        .await
        .expect("timed out")
        .expect_err("must fail");
    match err {
        SpeechError::Vendor { message, .. } => {
            assert!(message.contains("voice not found"), "{message}");
            assert!(!message.contains("test-key"));
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn close_without_audio_is_an_error() {
    let (endpoint, _seen) = start(vec![]).await;
    let result = tokio::time::timeout(BOUND, provider(&endpoint, "eleven_v4").synthesize("hello"))
        .await
        .expect("timed out");
    assert!(result.is_err());
}

#[test]
fn v4_with_http_transport_is_rejected_at_construction() {
    let result = ElevenLabsFactory.create_tts(&TtsConfig {
        provider: TtsVendor::Elevenlabs,
        model: Some("eleven_v4".into()),
        model_path: None,
        voice: None,
        api_key: Some("k".into()),
        endpoint: None,
        sentence_case: Default::default(),
        transport: Some(SpeechTransport::Http),
    });
    match result {
        Err(SpeechError::Config(message)) => {
            assert!(message.contains("Text to Dialogue"), "{message}")
        }
        Err(other) => panic!("expected a Config error, got {other:?}"),
        Ok(_) => panic!("http + eleven_v4 must be rejected"),
    }
}
