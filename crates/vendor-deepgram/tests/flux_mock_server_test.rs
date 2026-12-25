//! Mock-server tests for the Deepgram Flux STT provider (`/v2/listen`). Run with `--features live`.
//!
//! The mock plays the server by hand and answers only after it read the client frame it
//! answers, so ordering comes from the protocol, not from sleeps.
#![cfg(feature = "live")]

use std::future::Future;
use std::time::Duration;

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use node_webrtc_rust_speech::config::{SttConfig, SttVendor};
use node_webrtc_rust_speech::pipeline::{
    FinalizeMode, SttOutput, SttProvider, SttTranscript, VendorFactory,
};
use node_webrtc_rust_vendor_deepgram::{flux_websocket_url_at, DeepgramFactory};
use serde_json::json;
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{accept_hdr_async, WebSocketStream};

type Ws = WebSocketStream<TcpStream>;

const FRAME: usize = 640;

async fn within<T>(fut: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), fut)
        .await
        .expect("step did not finish within 10 s")
}

/// Starts the provider against a mock server; returns the provider, the socket and the request
/// path + query the provider connected with.
async fn start(model: &str, language: Option<&str>) -> (Box<dyn SttProvider>, Ws, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let accept = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut uri = String::new();
        #[allow(clippy::result_large_err)]
        let ws = accept_hdr_async(stream, |req: &Request, resp: Response| {
            uri = req.uri().to_string();
            Ok(resp)
        })
        .await
        .unwrap();
        (ws, uri)
    });
    let mut stt = DeepgramFactory
        .create_stt(&SttConfig {
            provider: SttVendor::Deepgram,
            model: Some(model.into()),
            model_path: None,
            language: language.map(str::to_string),
            api_key: Some("test-key".into()),
            endpoint: Some(endpoint),
            transport: None,
        })
        .unwrap();
    within(stt.start()).await.unwrap();
    let (ws, uri) = within(accept).await.unwrap();
    (stt, ws, uri)
}

async fn send(ws: &mut Ws, value: serde_json::Value) {
    ws.send(Message::Text(value.to_string().into()))
        .await
        .unwrap();
}

fn turn(event: &str, transcript: &str) -> serde_json::Value {
    json!({"type": "TurnInfo", "event": event, "transcript": transcript})
}

/// Reads client frames until a text message; returns it.
async fn read_text(ws: &mut Ws) -> String {
    loop {
        if let Message::Text(t) = within(ws.next()).await.expect("socket closed").unwrap() {
            return t.to_string();
        }
    }
}

async fn collect(stt: &mut dyn SttProvider, done: impl Fn(&[SttOutput]) -> bool) -> Vec<SttOutput> {
    let mut seen = Vec::new();
    within(async {
        while !done(&seen) {
            match stt.poll_output().await.unwrap() {
                Some(o) => seen.push(o),
                None => tokio::time::sleep(Duration::from_millis(5)).await,
            }
        }
    })
    .await;
    seen
}

fn has_done(outputs: &[SttOutput]) -> bool {
    outputs.iter().any(|o| matches!(o, SttOutput::FinalizeDone))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_model_connects_on_v2_with_language_hint() {
    let (mut stt, _ws, uri) = start("flux-general-multi-v1.5", Some("de")).await;
    assert_eq!(
        uri,
        "/v2/listen?model=flux-general-multi-v1.5&encoding=linear16&sample_rate=16000&language_hint=de"
    );
    assert_eq!(stt.finalize_mode(), FinalizeMode::Deferred);
    stt.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn en_model_never_sends_language_hint() {
    let (mut stt, _ws, uri) = start("flux-general-en-v1.5", Some("de")).await;
    assert_eq!(
        uri,
        "/v2/listen?model=flux-general-en-v1.5&encoding=linear16&sample_rate=16000"
    );
    stt.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn update_is_partial_and_end_of_turn_is_final_then_finalize_done() {
    let (mut stt, mut ws, _) = start("flux-general-en-v1.5", None).await;
    for _ in 0..10 {
        stt.push_audio(Bytes::from(vec![1u8; FRAME])).await.unwrap();
    }
    send(&mut ws, turn("Update", "hel")).await;
    let seen = collect(stt.as_mut(), |s| !s.is_empty()).await;
    assert!(matches!(
        &seen[0],
        SttOutput::Transcript(SttTranscript::Partial(t)) if t == "hel"
    ));

    stt.request_finalize().await.unwrap();
    // Exactly the documented ForceEndTurn message.
    assert_eq!(read_text(&mut ws).await, r#"{"type":"ForceEndTurn"}"#);
    send(&mut ws, turn("EndOfTurn", "hello")).await;
    let after = collect(stt.as_mut(), has_done).await;
    // The turn text is shown as a partial first, then the one final, then the marker.
    assert_eq!(after.len(), 3, "{after:?}");
    assert!(matches!(
        &after[1],
        SttOutput::Transcript(SttTranscript::Final(t)) if t == "hello"
    ));
    assert!(matches!(&after[2], SttOutput::FinalizeDone));
    stt.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn warning_while_finalize_is_pending_closes_it() {
    let (mut stt, mut ws, _) = start("flux-general-en-v1.5", None).await;
    stt.request_finalize().await.unwrap();
    assert_eq!(read_text(&mut ws).await, r#"{"type":"ForceEndTurn"}"#);
    send(
        &mut ws,
        json!({"type": "Warning", "code": "NO_OPEN_TURN", "description": "no open turn"}),
    )
    .await;
    let seen = collect(stt.as_mut(), has_done).await;
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(matches!(&seen[0], SttOutput::FinalizeDone));
    stt.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn end_of_turn_without_finalize_waits_for_the_agent() {
    let (mut stt, mut ws, _) = start("flux-general-en-v1.5", None).await;
    send(&mut ws, turn("EndOfTurn", "hello there")).await;
    let seen = collect(stt.as_mut(), |s| !s.is_empty()).await;
    assert!(seen
        .iter()
        .all(|o| !matches!(o, SttOutput::Transcript(SttTranscript::Final(_)))));
    assert!(
        stt.poll_output().await.unwrap().is_none(),
        "EndOfTurn without a finalize must not emit more than the partial"
    );
    stt.request_finalize().await.unwrap();
    assert_eq!(read_text(&mut ws).await, r#"{"type":"ForceEndTurn"}"#);
    send(&mut ws, json!({"type": "Warning", "code": "NO_OPEN_TURN"})).await;
    let after = collect(stt.as_mut(), has_done).await;
    assert_eq!(after.len(), 2, "{after:?}");
    assert!(matches!(
        &after[0],
        SttOutput::Transcript(SttTranscript::Final(t)) if t == "hello there"
    ));
    assert!(matches!(&after[1], SttOutput::FinalizeDone));
    stt.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn error_is_fatal_and_closes_pending_finalize() {
    let (mut stt, mut ws, _) = start("flux-general-en-v1.5", None).await;
    stt.request_finalize().await.unwrap();
    assert_eq!(read_text(&mut ws).await, r#"{"type":"ForceEndTurn"}"#);
    send(
        &mut ws,
        json!({"type": "Error", "code": "X", "description": "d"}),
    )
    .await;
    let first = within(async {
        loop {
            match stt.poll_output().await {
                Ok(None) => tokio::time::sleep(Duration::from_millis(5)).await,
                other => return other,
            }
        }
    })
    .await;
    assert!(first.is_err(), "expected Err first, got {first:?}");
    assert!(matches!(
        stt.poll_output().await,
        Ok(Some(SttOutput::FinalizeDone))
    ));
    assert!(!stt.stream_alive());
    stt.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_sends_close_stream() {
    let (mut stt, mut ws, _) = start("flux-general-en-v1.5", None).await;
    stt.stop().await.unwrap();
    assert_eq!(read_text(&mut ws).await, r#"{"type":"CloseStream"}"#);
}

#[test]
fn factory_picks_flux_only_for_flux_models() {
    let cfg = |model: &str| SttConfig {
        provider: SttVendor::Deepgram,
        model: Some(model.into()),
        model_path: None,
        language: None,
        api_key: Some("k".into()),
        endpoint: None,
        transport: None,
    };
    // Flux and v1 providers both report `deepgram`; the URL builders are what differs, and each
    // rejects the other family.
    assert!(DeepgramFactory
        .create_stt(&cfg("flux-general-en-v1.5"))
        .is_ok());
    assert!(DeepgramFactory.create_stt(&cfg("nova-3")).is_ok());
    assert!(flux_websocket_url_at(None, "nova-3", None).is_err());
    assert!(
        node_webrtc_rust_vendor_deepgram::listen_websocket_url("flux-general-en", None).is_err()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ping_between_turn_updates_does_not_end_the_reader() {
    let (mut stt, mut ws, _) = start("flux-general-en-v1.5", None).await;
    send(&mut ws, turn("Update", "hel")).await;
    let seen = collect(stt.as_mut(), |s| !s.is_empty()).await;
    assert!(matches!(
        &seen[0],
        SttOutput::Transcript(SttTranscript::Partial(t)) if t == "hel"
    ));

    // A non-text frame mid-turn must be skipped, not end the reader.
    ws.send(Message::Ping(Bytes::from_static(b"keepalive")))
        .await
        .unwrap();
    assert!(stt.stream_alive());

    stt.request_finalize().await.unwrap();
    assert_eq!(read_text(&mut ws).await, r#"{"type":"ForceEndTurn"}"#);
    send(&mut ws, turn("EndOfTurn", "hello")).await;
    let after = collect(stt.as_mut(), has_done).await;
    assert!(
        after.iter().any(|o| matches!(
            o,
            SttOutput::Transcript(SttTranscript::Final(t)) if t == "hello"
        )),
        "{after:?}"
    );
    assert!(stt.stream_alive(), "a Ping must not end the reader");

    // A second turn works on the same socket.
    send(&mut ws, turn("Update", "wor")).await;
    ws.send(Message::Ping(Bytes::new())).await.unwrap();
    stt.request_finalize().await.unwrap();
    assert_eq!(read_text(&mut ws).await, r#"{"type":"ForceEndTurn"}"#);
    send(&mut ws, turn("EndOfTurn", "world")).await;
    let second = collect(stt.as_mut(), has_done).await;
    assert!(
        second.iter().any(|o| matches!(
            o,
            SttOutput::Transcript(SttTranscript::Final(t)) if t == "world"
        )),
        "{second:?}"
    );
    assert!(stt.stream_alive());
    stt.stop().await.unwrap();
}
