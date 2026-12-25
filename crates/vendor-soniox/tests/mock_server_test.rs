//! Local mock Soniox real-time server. Guards the handshake header, the start frame, token
//! handling (partial, final on `<fin>`, `<end>` never in the text), `finalize`, an error frame,
//! the keepalive after 10 s idle, and two turns that survive control frames in between.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use node_webrtc_rust_speech::config::{SttConfig, SttVendor};
use node_webrtc_rust_speech::error::SpeechError;
use node_webrtc_rust_speech::pipeline::{
    FinalizeMode, SttOutput, SttProvider, SttTranscript, VendorFactory,
};
use node_webrtc_rust_vendor_soniox::SonioxFactory;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

const BOUND: Duration = Duration::from_secs(10);
const KEY: &str = "test-secret-key";
const STUCK_SEND_CHUNKS: usize = 32;
/// Per turn: the first half is sent final, the second half non-final, then final at `finalize`.
const WORDS: [(&str, &str); 2] = [("Hel", "lo"), ("Wor", "ld")];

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
    SonioxFactory
        .create_stt(&SttConfig {
            provider: SttVendor::Soniox,
            model: None,
            model_path: None,
            language: language.map(str::to_string),
            api_key: Some(KEY.into()),
            endpoint: Some(endpoint.to_string()),
            transport: None,
        })
        .unwrap()
}

fn tokens(list: &[(&str, bool)]) -> Message {
    let tokens: Vec<_> = list
        .iter()
        .map(|(text, is_final)| serde_json::json!({"text": text, "is_final": is_final}))
        .collect();
    Message::Text(serde_json::json!({"tokens": tokens}).to_string().into())
}

async fn next_output(provider: &mut dyn SttProvider) -> SttOutput {
    tokio::time::timeout(BOUND, async {
        loop {
            if let Some(o) = provider.poll_output().await.unwrap() {
                return o;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("no output in time")
}

fn partial(text: &str) -> SttOutput {
    SttOutput::Transcript(SttTranscript::Partial(text.into()))
}

fn final_(text: &str) -> SttOutput {
    SttOutput::Transcript(SttTranscript::Final(text.into()))
}

/// Waits (real time) until a frame text matching `pred` was seen.
async fn wait_text(mock: &Mock, pred: impl Fn(&str) -> bool) {
    let started = Instant::now();
    loop {
        if mock.seen.lock().unwrap().texts.iter().any(|t| pred(t)) {
            return;
        }
        assert!(started.elapsed() < Duration::from_secs(5), "frame not seen");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Turn script: the first audio frame of a turn gets `<first final><second non-final>`;
/// `finalize` gets `<second final>` plus `<fin>`. `control_after_fin` adds a Ping and an
/// unrelated empty-token frame after each `<fin>`; `with_end` adds an `<end>` token.
async fn turn_server(mut ws: Ws, seen: Arc<Mutex<Seen>>, control_after_fin: bool, with_end: bool) {
    let mut turn = 0;
    let mut audio_in_turn = false;
    while let Some(Ok(msg)) = ws.next().await {
        match msg {
            Message::Binary(_) => {
                seen.lock().unwrap().binary += 1;
                if !audio_in_turn {
                    audio_in_turn = true;
                    let (a, b) = WORDS[turn.min(1)];
                    ws.send(tokens(&[(a, true), (b, false)])).await.unwrap();
                }
            }
            Message::Text(text) => {
                seen.lock().unwrap().texts.push(text.to_string());
                if text.contains("finalize") {
                    let (_, b) = WORDS[turn.min(1)];
                    let mut list = vec![(b, true)];
                    if with_end {
                        list.push(("<end>", true));
                    }
                    list.push(("<fin>", true));
                    ws.send(tokens(&list)).await.unwrap();
                    if control_after_fin {
                        ws.send(Message::Ping(Bytes::new())).await.unwrap();
                        ws.send(Message::Text(
                            r#"{"tokens":[],"final_audio_proc_ms":0,"total_audio_proc_ms":0}"#
                                .into(),
                        ))
                        .await
                        .unwrap();
                    }
                    audio_in_turn = false;
                    turn += 1;
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
}

#[tokio::test]
async fn handshake_header_and_start_frame_with_and_without_language() {
    for language in [Some("de"), None] {
        let mock = start(|ws, seen| turn_server(ws, seen, false, false)).await;
        let mut provider = stt(&mock.endpoint, language);
        provider.start().await.unwrap();
        provider
            .push_audio(Bytes::from_static(&[1u8; 640]))
            .await
            .unwrap();
        assert_eq!(next_output(provider.as_mut()).await, partial("Hello"));
        {
            let seen = mock.seen.lock().unwrap();
            assert_eq!(seen.authorization, vec![format!("Bearer {KEY}")]);
            assert_eq!(seen.uris[0], "/transcribe-websocket");
            let first: serde_json::Value = serde_json::from_str(&seen.texts[0]).unwrap();
            let mut expected = serde_json::json!({
                "model": "stt-rt-v6",
                "audio_format": "pcm_s16le",
                "sample_rate": 16000,
                "num_channels": 1,
            });
            if let Some(language) = language {
                expected["language_hints"] = serde_json::json!([language]);
            }
            assert_eq!(first, expected);
            assert!(first.get("api_key").is_none());
            assert_eq!(seen.binary, 1, "audio goes out as binary frames");
        }
        provider.stop().await.unwrap();
    }
}

#[tokio::test]
async fn partial_then_final_and_marker_on_finalize() {
    let mock = start(|ws, seen| turn_server(ws, seen, false, false)).await;
    let mut provider = stt(&mock.endpoint, None);
    assert_eq!(provider.finalize_mode(), FinalizeMode::Deferred);
    provider.start().await.unwrap();
    assert_eq!(provider.last_transport().as_deref(), Some("ws"));
    provider
        .push_audio(Bytes::from_static(&[1u8; 640]))
        .await
        .unwrap();
    assert_eq!(next_output(provider.as_mut()).await, partial("Hello"));
    provider.request_finalize().await.unwrap();
    assert_eq!(next_output(provider.as_mut()).await, final_("Hello"));
    assert_eq!(
        next_output(provider.as_mut()).await,
        SttOutput::FinalizeDone
    );
    wait_text(&mock, |t| t == r#"{"type":"finalize"}"#).await;
    provider.stop().await.unwrap();
    assert!(!provider.stream_alive());
}

#[tokio::test]
async fn end_token_never_appears_in_the_text() {
    let mock = start(|ws, seen| turn_server(ws, seen, false, true)).await;
    let mut provider = stt(&mock.endpoint, None);
    provider.start().await.unwrap();
    provider
        .push_audio(Bytes::from_static(&[1u8; 640]))
        .await
        .unwrap();
    assert_eq!(next_output(provider.as_mut()).await, partial("Hello"));
    provider.request_finalize().await.unwrap();
    assert_eq!(next_output(provider.as_mut()).await, final_("Hello"));
    assert_eq!(
        next_output(provider.as_mut()).await,
        SttOutput::FinalizeDone
    );
    provider.stop().await.unwrap();
}

#[tokio::test]
async fn two_turns_survive_a_ping_and_a_keepalive_reply_between_them() {
    let mock = start(|ws, seen| turn_server(ws, seen, true, false)).await;
    let mut provider = stt(&mock.endpoint, None);
    provider.start().await.unwrap();
    for (partial_text, final_text) in [("Hello", "Hello"), ("World", "World")] {
        provider
            .push_audio(Bytes::from_static(&[1u8; 640]))
            .await
            .unwrap();
        assert_eq!(next_output(provider.as_mut()).await, partial(partial_text));
        provider.request_finalize().await.unwrap();
        assert_eq!(next_output(provider.as_mut()).await, final_(final_text));
        assert_eq!(
            next_output(provider.as_mut()).await,
            SttOutput::FinalizeDone
        );
        // Let the Ping and the empty-token frame of this turn reach the reader.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            provider.stream_alive(),
            "stream ended after a control frame"
        );
    }
    let finalizes = mock
        .seen
        .lock()
        .unwrap()
        .texts
        .iter()
        .filter(|t| t.as_str() == r#"{"type":"finalize"}"#)
        .count();
    assert_eq!(finalizes, 2);
    provider.stop().await.unwrap();
}

#[tokio::test]
async fn error_frame_is_surfaced_and_answers_the_pending_finalize() {
    let mock = start(|mut ws, _seen| async move {
        while let Some(Ok(msg)) = ws.next().await {
            if matches!(&msg, Message::Text(t) if t.contains("finalize")) {
                ws.send(Message::Text(
                    r#"{"tokens":[],"error_code":401,"error_type":"unauthenticated","error_message":"bad key"}"#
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
    let mut provider = stt(&mock.endpoint, None);
    provider.start().await.unwrap();
    provider
        .push_audio(Bytes::from_static(&[1u8; 640]))
        .await
        .unwrap();
    provider.request_finalize().await.unwrap();
    let err = tokio::time::timeout(BOUND, async {
        loop {
            match provider.poll_output().await {
                Err(err) => return err,
                Ok(_) => tokio::time::sleep(Duration::from_millis(5)).await,
            }
        }
    })
    .await
    .expect("the error frame was never reported");
    match err {
        SpeechError::Vendor { vendor, message } => {
            assert_eq!(vendor, "soniox");
            assert!(
                message.contains("401") && message.contains("unauthenticated"),
                "{message}"
            );
            assert!(!message.contains(KEY));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        next_output(provider.as_mut()).await,
        SttOutput::FinalizeDone
    );
    assert!(!provider.stream_alive());
}

#[tokio::test]
async fn keepalive_goes_out_after_ten_seconds_idle() {
    let mock = start(|ws, seen| turn_server(ws, seen, false, false)).await;
    let mut provider = stt(&mock.endpoint, None);
    provider.start().await.unwrap();
    wait_text(&mock, |t| t.contains("audio_format")).await;
    tokio::time::pause();
    assert!(!mock
        .seen
        .lock()
        .unwrap()
        .texts
        .iter()
        .any(|t| t.contains("keepalive")));
    tokio::time::advance(Duration::from_secs(11)).await;
    wait_text(&mock, |t| t == r#"{"type":"keepalive"}"#).await;
    assert!(provider.stream_alive());
    provider.stop().await.unwrap();
}

#[tokio::test]
async fn stop_returns_and_leaves_the_stream_dead_even_when_the_server_never_answers() {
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

#[tokio::test]
async fn stop_aborts_a_task_stuck_in_a_send_and_leaves_the_stream_dead() {
    // The server never reads, so the socket buffers fill and the task blocks in `send_bounded`.
    let mock = start(|ws, _seen| async move {
        let _ws = ws;
        std::future::pending::<()>().await;
    })
    .await;
    let mut provider = stt(&mock.endpoint, None);
    provider.start().await.unwrap();
    for _ in 0..STUCK_SEND_CHUNKS {
        provider
            .push_audio(Bytes::from(vec![1u8; 2_097_144]))
            .await
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let started = Instant::now();
    tokio::time::timeout(BOUND, provider.stop())
        .await
        .expect("stop hung")
        .unwrap();
    assert!(
        started.elapsed() >= Duration::from_secs(3),
        "stop did not hit the abort branch: {:?}",
        started.elapsed()
    );
    assert!(!provider.stream_alive());
}

#[tokio::test]
async fn finalize_without_fin_is_closed_after_five_seconds() {
    let mock = start(|mut ws, seen| async move {
        while let Some(Ok(msg)) = ws.next().await {
            if let Message::Text(text) = msg {
                seen.lock().unwrap().texts.push(text.to_string());
            }
        }
    })
    .await;
    let mut provider = stt(&mock.endpoint, None);
    provider.start().await.unwrap();
    provider
        .push_audio(Bytes::from_static(&[1u8; 640]))
        .await
        .unwrap();
    provider.request_finalize().await.unwrap();
    wait_text(&mock, |t| t == r#"{"type":"finalize"}"#).await;
    assert_eq!(provider.poll_output().await.unwrap(), None);
    tokio::time::pause();
    tokio::time::advance(Duration::from_millis(5001)).await;
    assert_eq!(
        provider.poll_output().await.unwrap(),
        Some(SttOutput::FinalizeDone)
    );
    provider.stop().await.unwrap();
}

#[tokio::test]
async fn socket_close_mid_finalize_reports_closed_and_answers_marker() {
    let mock = start(|mut ws, _seen| async move {
        while let Some(Ok(msg)) = ws.next().await {
            if matches!(&msg, Message::Text(t) if t.contains("finalize")) {
                ws.send(tokens(&[("Hel", true)])).await.unwrap();
                break;
            }
        }
        let _ = ws.close(None).await;
    })
    .await;
    let mut provider = stt(&mock.endpoint, None);
    provider.start().await.unwrap();
    provider
        .push_audio(Bytes::from_static(&[1u8; 640]))
        .await
        .unwrap();
    provider.request_finalize().await.unwrap();
    let err = tokio::time::timeout(BOUND, async {
        loop {
            match provider.poll_output().await {
                Err(err) => return err,
                Ok(_) => tokio::time::sleep(Duration::from_millis(5)).await,
            }
        }
    })
    .await
    .expect("the close was never reported");
    match err {
        SpeechError::Vendor { message, .. } => {
            assert!(message.contains("soniox stt websocket closed"), "{message}")
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(next_output(provider.as_mut()).await, final_("Hel"));
    assert_eq!(
        next_output(provider.as_mut()).await,
        SttOutput::FinalizeDone
    );
    assert!(!provider.stream_alive());
    assert!(provider.request_finalize().await.is_err());
}

#[test]
fn factory_has_no_tts() {
    use node_webrtc_rust_speech::config::{SentenceCase, TtsConfig, TtsVendor};
    let result = SonioxFactory.create_tts(&TtsConfig {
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
        Err(SpeechError::Config(message)) => assert_eq!(message, "soniox has no TTS in nwr"),
        other => panic!("expected a Config error, got {:?}", other.err()),
    }
}
