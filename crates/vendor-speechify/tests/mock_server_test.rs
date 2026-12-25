//! Local mock Speechify dictation server. Guards the handshake (path, query, bearer), the lazy
//! socket per utterance, final handling (the documented partial is not surfaced), `input.close` finalize (answered and
//! unanswered), the English-only config error, an error frame, an unsolicited `done`, and that two
//! utterances in a row survive a Ping between them and leave no socket open after `stop`.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use node_webrtc_rust_speech::config::{SttConfig, SttVendor};
use node_webrtc_rust_speech::error::SpeechError;
use node_webrtc_rust_speech::pipeline::{SttProvider, SttTranscript, VendorFactory};
use node_webrtc_rust_vendor_speechify::SpeechifyFactory;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

const BOUND: Duration = Duration::from_secs(10);
const KEY: &str = "test-secret-key";

#[derive(Default)]
struct Seen {
    authorization: Vec<String>,
    uris: Vec<String>,
    /// Connections accepted so far.
    connections: usize,
    /// Connections whose socket is still open on the server side.
    open: usize,
    binary: usize,
    /// Length of every binary frame, in arrival order.
    binary_lens: Vec<usize>,
    texts: Vec<String>,
}

struct Mock {
    endpoint: String,
    seen: Arc<Mutex<Seen>>,
}

type Ws = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

/// `behave(ws, seen, connection_index)`; `connection_index` starts at 1.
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
                        if let Some(value) = req.headers().get("authorization") {
                            seen.authorization
                                .push(value.to_str().unwrap_or_default().to_string());
                        }
                        Ok(resp)
                    })
                    .await
                    .unwrap();
                    let index = {
                        let mut guard = seen.lock().unwrap();
                        guard.connections += 1;
                        guard.open += 1;
                        guard.connections
                    };
                    behave(ws, seen.clone(), index).await;
                    seen.lock().unwrap().open -= 1;
                });
            }
        });
    }
    Mock { endpoint, seen }
}

fn stt(endpoint: &str, language: Option<&str>) -> Result<Box<dyn SttProvider>, SpeechError> {
    SpeechifyFactory.create_stt(&SttConfig {
        provider: SttVendor::Speechify,
        model: None,
        model_path: None,
        language: language.map(str::to_string),
        api_key: Some(KEY.into()),
        endpoint: Some(endpoint.to_string()),
        transport: None,
    })
}

fn partial(text: &str) -> Message {
    Message::Text(
        serde_json::json!({"type": "dictation.partial", "text": text, "chunks": []})
            .to_string()
            .into(),
    )
}

fn done(reason: &str, text: &str, transcript: &str) -> Message {
    Message::Text(
        serde_json::json!({
            "type": "dictation.done",
            "reason": reason,
            "text": text,
            "transcript": transcript,
            "audio_duration_ms": 1000,
            "request_id": "r1",
        })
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

async fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(BOUND, async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

/// Per connection: a partial "hel" on the first audio frame; on `input.close` the done frame
/// ("Hello, world." / "hello world") and a normal close. With `ping_on_connection`, a Ping goes out
/// right after the partial of that connection.
async fn utterance_server(
    mut ws: Ws,
    seen: Arc<Mutex<Seen>>,
    index: usize,
    ping_on_connection: Option<usize>,
) {
    let mut audio_seen = false;
    while let Some(Ok(msg)) = ws.next().await {
        match msg {
            Message::Binary(data) => {
                {
                    let mut seen = seen.lock().unwrap();
                    seen.binary += 1;
                    seen.binary_lens.push(data.len());
                }
                if !audio_seen {
                    audio_seen = true;
                    ws.send(partial("hel")).await.unwrap();
                    if ping_on_connection == Some(index) {
                        ws.send(Message::Ping(Bytes::new())).await.unwrap();
                        ws.send(Message::Text(
                            r#"{"type":"dictation.speech_started","offset_ms":10}"#.into(),
                        ))
                        .await
                        .unwrap();
                    }
                }
            }
            Message::Text(text) => {
                seen.lock().unwrap().texts.push(text.to_string());
                if text.contains("input.close") {
                    ws.send(done("closed", "Hello, world.", "hello world"))
                        .await
                        .unwrap();
                    let _ = ws.close(None).await;
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
}

#[allow(clippy::result_large_err)] // the handshake callback signature is fixed by tungstenite
#[tokio::test]
async fn upgrade_refused_with_403_names_homer_access() {
    use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Response};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let result = tokio_tungstenite::accept_hdr_async(
                    stream,
                    |_req: &_, _resp: Response| -> Result<Response, ErrorResponse> {
                        let mut refusal = ErrorResponse::new(Some("forbidden".to_string()));
                        *refusal.status_mut() =
                            tokio_tungstenite::tungstenite::http::StatusCode::FORBIDDEN;
                        Err(refusal)
                    },
                )
                .await;
                assert!(result.is_err());
            });
        }
    });
    let mut provider = stt(&endpoint, None).unwrap();
    let err = match provider.start().await {
        Err(err) => err,
        Ok(()) => provider
            .push_audio(Bytes::from_static(&[1u8; 640]))
            .await
            .expect_err("a refused upgrade must fail"),
    };
    let text = err.to_string();
    assert!(text.contains("needs Homer access"), "{text}");
    assert!(!text.contains(KEY), "{text}");
}

#[tokio::test]
async fn handshake_path_query_and_bearer() {
    let mock = start(|ws, seen, i| utterance_server(ws, seen, i, None)).await;
    let mut provider = stt(&mock.endpoint, Some("en-US")).unwrap();
    provider.start().await.unwrap();
    provider
        .push_audio(Bytes::from_static(&[1u8; 640]))
        .await
        .unwrap();
    wait_until("the first audio frame", || {
        mock.seen.lock().unwrap().binary == 1
    })
    .await;
    {
        let seen = mock.seen.lock().unwrap();
        assert_eq!(seen.authorization, vec![format!("Bearer {KEY}")]);
        assert_eq!(
            seen.uris[0],
            "/v1/audio/dictation/ws?model=homer-1.0&input_format=pcm_16000"
        );
        assert_eq!(seen.binary, 1, "audio goes out as binary frames");
    }
    provider.stop().await.unwrap();
}

#[tokio::test]
async fn no_connection_before_the_first_audio() {
    let mock = start(|ws, seen, i| utterance_server(ws, seen, i, None)).await;
    let mut provider = stt(&mock.endpoint, None).unwrap();
    provider.start().await.unwrap();
    assert!(provider.stream_alive());
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(mock.seen.lock().unwrap().connections, 0);
    // Nothing was pushed: finalize has nothing to close.
    tokio::time::timeout(BOUND, provider.finalize_utterance())
        .await
        .expect("finalize hung")
        .unwrap();
    assert_eq!(mock.seen.lock().unwrap().connections, 0);
    provider.stop().await.unwrap();
}

#[tokio::test]
async fn documented_partial_is_not_surfaced_and_final_comes_on_input_close() {
    // The mock sends the documented `dictation.partial` on the first audio frame. Speechify
    // sends it only for a long dictation, so the adapter reports `emits_partials() == false`
    // and must not forward it (the live contract checks partials == emits_partials()).
    let mock = start(|ws, seen, i| utterance_server(ws, seen, i, None)).await;
    let mut provider = stt(&mock.endpoint, None).unwrap();
    provider.start().await.unwrap();
    assert!(!provider.emits_partials());
    provider
        .push_audio(Bytes::from_static(&[1u8; 640]))
        .await
        .unwrap();
    wait_until("the first audio frame", || {
        mock.seen.lock().unwrap().binary == 1
    })
    .await;
    // The partial goes out right after the mock reads the frame; give it time to arrive.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        provider.poll_transcript().await.unwrap(),
        None,
        "the dictation.partial preview must not be surfaced"
    );
    tokio::time::timeout(BOUND, provider.finalize_utterance())
        .await
        .expect("finalize hung")
        .unwrap();
    assert_eq!(
        next_transcript(provider.as_mut()).await,
        SttTranscript::Final("Hello, world.".into())
    );
    assert_eq!(provider.last_transport().as_deref(), Some("ws"));
    assert!(mock
        .seen
        .lock()
        .unwrap()
        .texts
        .iter()
        .any(|t| t == r#"{"type":"input.close"}"#));
    provider.stop().await.unwrap();
}

#[tokio::test]
async fn push_larger_than_256_kib_goes_out_as_two_binary_frames() {
    let mock = start(|ws, seen, i| utterance_server(ws, seen, i, None)).await;
    let mut provider = stt(&mock.endpoint, None).unwrap();
    provider.start().await.unwrap();
    provider
        .push_audio(Bytes::from(vec![1u8; 256 * 1024 + 2]))
        .await
        .unwrap();
    tokio::time::timeout(BOUND, provider.finalize_utterance())
        .await
        .expect("finalize hung")
        .unwrap();
    assert_eq!(
        next_transcript(provider.as_mut()).await,
        SttTranscript::Final("Hello, world.".into())
    );
    {
        let seen = mock.seen.lock().unwrap();
        assert_eq!(seen.binary_lens, vec![262_144, 2]);
        assert_eq!(seen.connections, 1);
    }
    provider.stop().await.unwrap();
}

#[tokio::test]
async fn next_utterance_opens_a_second_connection() {
    let mock = start(|ws, seen, i| utterance_server(ws, seen, i, None)).await;
    let mut provider = stt(&mock.endpoint, None).unwrap();
    provider.start().await.unwrap();
    for _ in 0..2 {
        provider
            .push_audio(Bytes::from_static(&[1u8; 640]))
            .await
            .unwrap();
        provider.finalize_utterance().await.unwrap();
    }
    assert_eq!(mock.seen.lock().unwrap().connections, 2);
    provider.stop().await.unwrap();
}

#[tokio::test]
async fn two_utterances_survive_a_ping_between_them() {
    // Utterance 1 is plain; utterance 2's connection gets a Ping (and an ignored frame) before
    // its done.
    let mock = start(|ws, seen, i| utterance_server(ws, seen, i, Some(2))).await;
    let mut provider = stt(&mock.endpoint, None).unwrap();
    provider.start().await.unwrap();
    for _ in 0..2 {
        provider
            .push_audio(Bytes::from_static(&[1u8; 640]))
            .await
            .unwrap();
        tokio::time::timeout(BOUND, provider.finalize_utterance())
            .await
            .expect("finalize hung")
            .unwrap();
        assert_eq!(
            next_transcript(provider.as_mut()).await,
            SttTranscript::Final("Hello, world.".into())
        );
    }
    assert!(provider.stream_alive());
    {
        let seen = mock.seen.lock().unwrap();
        assert_eq!(seen.connections, 2);
        assert_eq!(seen.binary, 2);
    }
    provider.stop().await.unwrap();
    assert!(!provider.stream_alive());
    wait_until("every socket closed after stop", || {
        mock.seen.lock().unwrap().open == 0
    })
    .await;
}

#[tokio::test]
async fn stop_closes_an_open_utterance_socket() {
    let mock = start(|ws, seen, i| utterance_server(ws, seen, i, None)).await;
    let mut provider = stt(&mock.endpoint, None).unwrap();
    provider.start().await.unwrap();
    provider
        .push_audio(Bytes::from_static(&[1u8; 640]))
        .await
        .unwrap();
    wait_until("the utterance socket", || {
        mock.seen.lock().unwrap().open == 1
    })
    .await;
    tokio::time::timeout(BOUND, provider.stop())
        .await
        .expect("stop hung")
        .unwrap();
    assert!(!provider.stream_alive());
    wait_until("the socket closed", || mock.seen.lock().unwrap().open == 0).await;
}

#[tokio::test]
async fn stop_returns_even_when_the_server_never_reads() {
    let mock = start(|ws, _seen, _i| async move {
        let _ws = ws;
        std::future::pending::<()>().await;
    })
    .await;
    let mut provider = stt(&mock.endpoint, None).unwrap();
    provider.start().await.unwrap();
    provider
        .push_audio(Bytes::from_static(&[1u8; 640]))
        .await
        .unwrap();
    wait_until("the utterance socket", || {
        mock.seen.lock().unwrap().connections == 1
    })
    .await;
    tokio::time::timeout(BOUND, provider.stop())
        .await
        .expect("stop hung")
        .unwrap();
    assert!(!provider.stream_alive());
}

#[test]
fn language_other_than_english_is_a_config_error() {
    match stt("http://127.0.0.1:9", Some("de")) {
        Err(SpeechError::Config(message)) => {
            assert_eq!(message, "Speechify Homer is English only")
        }
        other => panic!("expected a Config error, got {:?}", other.err()),
    }
}

#[tokio::test]
async fn error_frame_surfaces_with_its_code_and_without_the_key() {
    let mock = start(|mut ws, _seen, _i| async move {
        while let Some(Ok(msg)) = ws.next().await {
            if matches!(&msg, Message::Text(t) if t.contains("input.close")) {
                ws.send(Message::Text(
                    r#"{"type":"dictation.error","error":{"code":"forbidden","message":"no access"},"request_id":"r"}"#
                        .into(),
                ))
                .await
                .unwrap();
                break;
            }
        }
        let _ = ws.close(None).await;
    })
    .await;
    let mut provider = stt(&mock.endpoint, None).unwrap();
    provider.start().await.unwrap();
    provider
        .push_audio(Bytes::from_static(&[1u8; 640]))
        .await
        .unwrap();
    let err = tokio::time::timeout(BOUND, provider.finalize_utterance())
        .await
        .expect("finalize hung")
        .unwrap_err();
    match err {
        SpeechError::Vendor { vendor, message } => {
            assert_eq!(vendor, "speechify");
            assert!(
                message.contains("forbidden") && message.contains("no access"),
                "{message}"
            );
            assert!(message.contains("needs Homer access"), "{message}");
            assert!(!message.contains(KEY));
        }
        other => panic!("{other:?}"),
    }
    assert!(provider.poll_transcript().await.unwrap().is_none());
}

#[tokio::test]
async fn unsolicited_done_emits_its_final_and_the_next_audio_reconnects() {
    let mock = start(|mut ws, _seen, _i| async move {
        while let Some(Ok(msg)) = ws.next().await {
            if matches!(msg, Message::Binary(_)) {
                ws.send(done("idle", "Hi there.", "hi there"))
                    .await
                    .unwrap();
                break;
            }
        }
        let _ = ws.close(None).await;
    })
    .await;
    let mut provider = stt(&mock.endpoint, None).unwrap();
    provider.start().await.unwrap();
    provider
        .push_audio(Bytes::from_static(&[1u8; 640]))
        .await
        .unwrap();
    assert_eq!(
        next_transcript(provider.as_mut()).await,
        SttTranscript::Final("Hi there.".into())
    );
    // The socket is gone; the next audio opens a new one without an error.
    wait_until("the first socket closed", || {
        mock.seen.lock().unwrap().open == 0
    })
    .await;
    provider
        .push_audio(Bytes::from_static(&[1u8; 640]))
        .await
        .unwrap();
    assert_eq!(mock.seen.lock().unwrap().connections, 2);
    provider.stop().await.unwrap();
}

#[tokio::test]
async fn done_that_never_arrives_returns_within_seven_seconds_without_a_final() {
    let mock = start(|mut ws, _seen, _i| async move {
        // Reads everything, never answers input.close.
        while let Some(Ok(_)) = ws.next().await {}
    })
    .await;
    let mut provider = stt(&mock.endpoint, None).unwrap();
    provider.start().await.unwrap();
    provider
        .push_audio(Bytes::from_static(&[1u8; 640]))
        .await
        .unwrap();
    let started = Instant::now();
    provider.finalize_utterance().await.unwrap();
    let waited = started.elapsed();
    assert!(
        waited >= Duration::from_millis(6500) && waited <= Duration::from_millis(8500),
        "waited {waited:?}"
    );
    assert!(provider.poll_transcript().await.unwrap().is_none());
    provider.stop().await.unwrap();
    wait_until("the socket closed", || mock.seen.lock().unwrap().open == 0).await;
}

#[test]
fn factory_has_no_tts() {
    use node_webrtc_rust_speech::config::{SentenceCase, TtsConfig, TtsVendor};
    let result = SpeechifyFactory.create_tts(&TtsConfig {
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
        Err(SpeechError::Config(message)) => assert_eq!(message, "speechify has no TTS in nwr"),
        other => panic!("expected a Config error, got {:?}", other.err()),
    }
}
