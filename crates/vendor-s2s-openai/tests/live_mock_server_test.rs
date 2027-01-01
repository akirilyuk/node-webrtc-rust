//! Local mock OpenAI Live server. Guards the handshake (URL, bearer), the exact `session.start`
//! body, two turns across a server Ping, the absence of interruption events, the delegated
//! tool-result flow, an error event mid-response, `session.closed`, a bounded `close()`, a 401,
//! `AgentSpeakingEnd` while Live keeps streaming silent output audio, and one speaking span
//! across a pause inside an answer. The last tests drive a `RealtimeVoiceAgent` and check the
//! transcript finals nwr derives from the deltas.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use node_webrtc_rust_speech::error::SpeechError;
use node_webrtc_rust_speech::realtime_agent::{RealtimeVoiceAgent, RealtimeVoiceAgentConfig};
use node_webrtc_rust_speech::realtime_conversation::ConversationItem;
use node_webrtc_rust_speech::realtime_events::RealtimeEventKind;
use node_webrtc_rust_speech::registry::VendorRegistry;
use node_webrtc_rust_speech::s2s::{
    S2sFactory, S2sOutput, S2sProvider, S2sSessionConfig, S2sSpeaker, S2sTool, S2sVendor,
};
use node_webrtc_rust_vendor_s2s_openai::OpenAiS2sFactory;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::Message;

const KEY: &str = "test-secret-key";
const MODEL: &str = "gpt-live-1.2";
const BOUND: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Seen {
    authorization: Vec<String>,
    uris: Vec<String>,
}

struct Mock {
    endpoint: String,
    seen: Arc<Mutex<Seen>>,
}

type Ws = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

#[allow(clippy::result_large_err)] // the handshake callback signature is fixed by tungstenite
async fn start<F, Fut>(behave: F) -> Mock
where
    F: Fn(Ws) -> Fut + Send + Sync + 'static,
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
                    let ws = tokio_tungstenite::accept_hdr_async(stream, move |req: &_, resp| {
                        let req: &tokio_tungstenite::tungstenite::handshake::server::Request = req;
                        let mut s = seen.lock().unwrap();
                        s.uris.push(req.uri().to_string());
                        if let Some(v) = req.headers().get("authorization") {
                            s.authorization
                                .push(v.to_str().unwrap_or_default().to_string());
                        }
                        Ok(resp)
                    })
                    .await
                    .unwrap();
                    behave(ws).await;
                });
            }
        });
    }
    Mock { endpoint, seen }
}

fn cfg(endpoint: &str) -> S2sSessionConfig {
    let mut c = S2sSessionConfig::new(S2sVendor::Openai);
    c.model = Some(MODEL.into());
    c.api_key = Some(KEY.into());
    c.endpoint = Some(endpoint.into());
    c.instructions = Some("be brief".into());
    c.delegate_model = Some("gpt-6.3-astra".into());
    c
}

async fn open(cfg: &S2sSessionConfig) -> Arc<dyn S2sProvider> {
    let p = OpenAiS2sFactory.create(cfg).unwrap();
    p.open(cfg).await.unwrap();
    p
}

async fn send(ws: &mut Ws, v: Value) {
    ws.send(Message::Text(v.to_string().into())).await.unwrap();
}

async fn recv(ws: &mut Ws) -> Value {
    loop {
        match tokio::time::timeout(BOUND, ws.next()).await.unwrap() {
            Some(Ok(Message::Text(t))) => return serde_json::from_str(t.as_str()).unwrap(),
            Some(Ok(_)) => {}
            other => panic!("mock server: no text frame: {other:?}"),
        }
    }
}

/// Reads the client's `session.start`, answers `session.started`, returns the start body.
async fn handshake(ws: &mut Ws) -> Value {
    let start = recv(ws).await;
    send(
        ws,
        json!({"type": "session.started", "event_id": "e0", "session": {"id": "sess_1"}}),
    )
    .await;
    start
}

fn audio(bytes: &[u8]) -> Value {
    use base64::Engine as _;
    json!({"type": "session.output_audio.delta",
           "delta": base64::engine::general_purpose::STANDARD.encode(bytes)})
}

fn call_event(delegation: &str, call_id: &str) -> Value {
    json!({"type": "response.event", "event_id": "e5", "delegation_id": delegation,
           "event": {"type": "response.output_item.done", "output_index": 0,
                     "item": {"type": "function_call", "call_id": call_id, "name": "lookup",
                              "arguments": "{\"q\":\"x\"}"}}})
}

fn nested(delegation: &str, kind: &str) -> Value {
    json!({"type": "response.event", "delegation_id": delegation, "event": {"type": kind,
           "response": {"id": "resp_1"}}})
}

async fn next(p: &Arc<dyn S2sProvider>) -> S2sOutput {
    let started = Instant::now();
    loop {
        if let Some(o) = p.next_output(Duration::from_millis(100)).await.unwrap() {
            return o;
        }
        assert!(started.elapsed() < BOUND, "no output in time");
    }
}

fn pcm(bytes: &[u8]) -> bytes::Bytes {
    bytes::Bytes::copy_from_slice(bytes)
}

fn audio_out(bytes: &[u8]) -> S2sOutput {
    S2sOutput::Audio {
        pcm: pcm(bytes),
        sample_rate: 24000,
        output_index: None,
    }
}

#[tokio::test]
async fn handshake_url_bearer_and_session_start_bodies() {
    let starts: Arc<Mutex<Vec<Value>>> = Arc::default();
    let u = starts.clone();
    let mock = start(move |mut ws| {
        let u = u.clone();
        async move {
            let s = handshake(&mut ws).await;
            u.lock().unwrap().push(s);
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    })
    .await;

    let c = cfg(&mock.endpoint);
    let p1 = open(&c).await;
    assert!(!p1.emits_response_end());
    assert!(!p1.emits_transcript_finals());
    // No delegate model set: the catalog default is used.
    let mut with_tools = cfg(&mock.endpoint);
    with_tools.delegate_model = None;
    with_tools.voice = Some("marin".into());
    with_tools.tools = vec![S2sTool {
        name: "lookup".into(),
        description: "Look it up".into(),
        parameters: json!({"type": "object", "properties": {"q": {"type": "string"}}}),
    }];
    let _p2 = open(&with_tools).await;
    let started = Instant::now();
    while starts.lock().unwrap().len() < 2 {
        assert!(started.elapsed() < BOUND, "starts not seen");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    {
        let seen = mock.seen.lock().unwrap();
        assert_eq!(seen.uris, vec!["/v1/live/sessions", "/v1/live/sessions"]);
        assert!(seen
            .authorization
            .iter()
            .all(|a| a == "Bearer test-secret-key"));
    }
    let starts = starts.lock().unwrap();
    let plain = json!({"type": "session.start", "session": {
        "model": "gpt-live-1.2", "instructions": "be brief",
        "audio": {"format": {"type": "audio/pcm", "rate": 24000}},
        "delegation": {"type": "responses", "responses": {"model": "gpt-6.3-astra"}}}});
    let full = json!({"type": "session.start", "session": {
        "model": "gpt-live-1.2", "instructions": "be brief",
        "audio": {"format": {"type": "audio/pcm", "rate": 24000},
                  "output": {"voice": "marin"}},
        "delegation": {"type": "responses", "responses": {
            "model": "gpt-6-luna", "tool_choice": "auto",
            "tools": [{"type": "function", "name": "lookup", "description": "Look it up",
                       "parameters": {"type": "object",
                                      "properties": {"q": {"type": "string"}}}}]}}}});
    assert!(starts.contains(&plain), "plain start missing: {starts:?}");
    assert!(starts.contains(&full), "full start missing: {starts:?}");
}

#[tokio::test]
async fn two_turns_with_ping_in_between_arrive_in_order() {
    let mock = start(|mut ws| async move {
        handshake(&mut ws).await;
        for i in 0..2u8 {
            send(&mut ws, audio(&[i, 1, 2, 3])).await;
            send(
                &mut ws,
                json!({"type": "session.output_transcript.delta", "delta": "He", "start_ms": 0,
                       "end_ms": 10}),
            )
            .await;
            send(
                &mut ws,
                json!({"type": "session.input_transcript.delta", "delta": "hi", "start_ms": 0,
                       "end_ms": 10}),
            )
            .await;
            send(
                &mut ws,
                json!({"type": "session.usage.updated", "usage": {"seconds": 3 + i},
                       "context_window": {"usage_ratio": 0.5}}),
            )
            .await;
            ws.send(Message::Ping(vec![1].into())).await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    for i in 0..2u8 {
        assert_eq!(next(&p).await, audio_out(&[i, 1, 2, 3]));
        assert_eq!(
            next(&p).await,
            S2sOutput::TimedTranscript {
                speaker: S2sSpeaker::Agent,
                text: "He".into(),
                start_ms: Some(0),
                end_ms: Some(10)
            }
        );
        assert_eq!(
            next(&p).await,
            S2sOutput::TimedTranscript {
                speaker: S2sSpeaker::User,
                text: "hi".into(),
                start_ms: Some(0),
                end_ms: Some(10)
            }
        );
        assert_eq!(
            next(&p).await,
            S2sOutput::Usage {
                json: format!(
                    r#"{{"context_window":{{"usage_ratio":0.5}},"usage":{{"seconds":{}}}}}"#,
                    3 + i
                )
            }
        );
    }
}

#[tokio::test]
async fn input_audio_is_appended_and_barge_in_events_are_not_invented() {
    let got: Arc<Mutex<Option<Value>>> = Arc::default();
    let g = got.clone();
    let mock = start(move |mut ws| {
        let g = g.clone();
        async move {
            handshake(&mut ws).await;
            // Not Live events: the adapter must neither interrupt nor end a response on them.
            send(
                &mut ws,
                json!({"type": "input_audio_buffer.speech_started"}),
            )
            .await;
            send(
                &mut ws,
                json!({"type": "response.done", "response": {"status": "completed"}}),
            )
            .await;
            send(&mut ws, audio(&[7, 7])).await;
            *g.lock().unwrap() = Some(recv(&mut ws).await);
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    assert_eq!(next(&p).await, audio_out(&[7, 7]));
    p.push_audio(pcm(&[1, 2, 3, 4])).await.unwrap();
    let started = Instant::now();
    while got.lock().unwrap().is_none() {
        assert!(started.elapsed() < BOUND, "append not seen");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        got.lock().unwrap().clone().unwrap(),
        json!({"type": "session.input_audio.append", "audio": "AQIDBA=="})
    );
}

#[tokio::test]
async fn function_call_result_sends_function_call_output_then_response_create() {
    let got: Arc<Mutex<Vec<Value>>> = Arc::default();
    let g = got.clone();
    let mock = start(move |mut ws| {
        let g = g.clone();
        async move {
            handshake(&mut ws).await;
            send(&mut ws, nested("d1", "response.created")).await;
            send(&mut ws, call_event("d1", "call_1")).await;
            send(&mut ws, nested("d1", "response.completed")).await;
            let first = recv(&mut ws).await;
            let second = recv(&mut ws).await;
            g.lock().unwrap().extend([first, second]);
            send(&mut ws, audio(&[4, 4])).await;
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    assert_eq!(
        next(&p).await,
        S2sOutput::ToolCall {
            call_id: "call_1".into(),
            name: "lookup".into(),
            arguments: "{\"q\":\"x\"}".into()
        }
    );
    assert!(p.submit_tool_result("nope", "x", false).await.is_err());
    p.submit_tool_result("call_1", "{\"ok\":true}", false)
        .await
        .unwrap();
    assert_eq!(next(&p).await, audio_out(&[4, 4]));
    assert_eq!(
        *got.lock().unwrap(),
        vec![
            json!({"type": "response.item.create", "item": {
                "type": "function_call_output", "call_id": "call_1", "output": "{\"ok\":true}"}}),
            json!({"type": "response.create"}),
        ]
    );
}

#[tokio::test]
async fn one_response_create_after_the_last_of_two_calls() {
    let got: Arc<Mutex<Vec<Value>>> = Arc::default();
    let g = got.clone();
    let mock = start(move |mut ws| {
        let g = g.clone();
        async move {
            handshake(&mut ws).await;
            send(&mut ws, nested("d1", "response.created")).await;
            send(&mut ws, call_event("d1", "call_1")).await;
            send(&mut ws, call_event("d1", "call_2")).await;
            send(&mut ws, nested("d1", "response.completed")).await;
            while let Ok(Some(Ok(Message::Text(t)))) =
                tokio::time::timeout(Duration::from_millis(800), ws.next()).await
            {
                g.lock()
                    .unwrap()
                    .push(serde_json::from_str(t.as_str()).unwrap());
            }
        }
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    assert!(matches!(next(&p).await, S2sOutput::ToolCall { .. }));
    assert!(matches!(next(&p).await, S2sOutput::ToolCall { .. }));
    p.submit_tool_result("call_1", "a", false).await.unwrap();
    p.submit_tool_result("call_2", "b", true).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let types: Vec<String> = got
        .lock()
        .unwrap()
        .iter()
        .map(|v| v["type"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        types,
        [
            "response.item.create",
            "response.item.create",
            "response.create"
        ]
    );
    assert_eq!(
        got.lock().unwrap()[1]["item"]["output"],
        json!(r#"{"error":"b"}"#)
    );
}

#[tokio::test]
async fn response_create_waits_for_the_open_response_to_end() {
    let got: Arc<Mutex<Vec<Value>>> = Arc::default();
    let g = got.clone();
    let mock = start(move |mut ws| {
        let g = g.clone();
        async move {
            handshake(&mut ws).await;
            send(&mut ws, nested("d1", "response.created")).await;
            send(&mut ws, call_event("d1", "call_1")).await;
            // The result arrives while the response is still open.
            let item = recv(&mut ws).await;
            g.lock().unwrap().push(item);
            assert!(
                no_frame(&mut ws, 300).await,
                "response.create sent too early"
            );
            send(&mut ws, nested("d1", "response.completed")).await;
            let create = recv(&mut ws).await;
            g.lock().unwrap().push(create);
        }
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    assert!(matches!(next(&p).await, S2sOutput::ToolCall { .. }));
    p.submit_tool_result("call_1", "a", false).await.unwrap();
    let started = Instant::now();
    while got.lock().unwrap().len() < 2 {
        assert!(started.elapsed() < BOUND, "response.create not seen");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(got.lock().unwrap()[1], json!({"type": "response.create"}));
}

#[tokio::test]
async fn two_delegations_one_response_create_after_all_calls() {
    let got: Arc<Mutex<Vec<Value>>> = Arc::default();
    let g = got.clone();
    let mock = start(move |mut ws| {
        let g = g.clone();
        async move {
            handshake(&mut ws).await;
            send(&mut ws, nested("d1", "response.created")).await;
            send(&mut ws, call_event("d1", "call_1")).await;
            send(&mut ws, nested("d1", "response.completed")).await;
            send(&mut ws, nested("d2", "response.created")).await;
            send(&mut ws, call_event("d2", "call_2")).await;
            send(&mut ws, nested("d2", "response.completed")).await;
            while let Ok(Some(Ok(Message::Text(t)))) =
                tokio::time::timeout(Duration::from_millis(800), ws.next()).await
            {
                g.lock()
                    .unwrap()
                    .push(serde_json::from_str(t.as_str()).unwrap());
            }
        }
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    assert!(matches!(next(&p).await, S2sOutput::ToolCall { .. }));
    assert!(matches!(next(&p).await, S2sOutput::ToolCall { .. }));
    p.submit_tool_result("call_1", "a", false).await.unwrap();
    // call_2 is still pending in the other delegation: no response.create yet.
    tokio::time::sleep(Duration::from_millis(300)).await;
    p.submit_tool_result("call_2", "b", false).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let types: Vec<String> = got
        .lock()
        .unwrap()
        .iter()
        .map(|v| v["type"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        types,
        [
            "response.item.create",
            "response.item.create",
            "response.create"
        ]
    );
}

#[tokio::test]
async fn stale_create_due_does_not_send_a_second_response_create() {
    let got: Arc<Mutex<Vec<Value>>> = Arc::default();
    let g = got.clone();
    let mock = start(move |mut ws| {
        let g = g.clone();
        async move {
            handshake(&mut ws).await;
            send(&mut ws, nested("d1", "response.created")).await;
            send(&mut ws, call_event("d1", "c1")).await;
            // c1 is answered while d1 is open: create_due is set.
            let first = recv(&mut ws).await;
            g.lock().unwrap().push(first);
            send(&mut ws, nested("d2", "response.created")).await;
            send(&mut ws, call_event("d2", "c2")).await;
            // d1 completes while c2 is pending: nothing is sent.
            send(&mut ws, nested("d1", "response.completed")).await;
            send(&mut ws, nested("d2", "response.completed")).await;
            let mut d3_sent = false;
            while let Ok(Some(Ok(Message::Text(t)))) =
                tokio::time::timeout(Duration::from_millis(1500), ws.next()).await
            {
                let v: Value = serde_json::from_str(t.as_str()).unwrap();
                let is_create = v["type"] == "response.create";
                g.lock().unwrap().push(v);
                if is_create && !d3_sent {
                    d3_sent = true;
                    send(&mut ws, nested("d3", "response.created")).await;
                    send(&mut ws, nested("d3", "response.completed")).await;
                }
            }
        }
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    assert!(matches!(next(&p).await, S2sOutput::ToolCall { .. }));
    p.submit_tool_result("c1", "a", false).await.unwrap();
    assert!(matches!(next(&p).await, S2sOutput::ToolCall { .. }));
    tokio::time::sleep(Duration::from_millis(300)).await;
    p.submit_tool_result("c2", "b", false).await.unwrap();
    tokio::time::sleep(Duration::from_millis(2200)).await;
    let creates = got
        .lock()
        .unwrap()
        .iter()
        .filter(|v| v["type"] == "response.create")
        .count();
    assert_eq!(creates, 1, "frames: {:?}", got.lock().unwrap());
}

async fn no_frame(ws: &mut Ws, ms: u64) -> bool {
    tokio::time::timeout(Duration::from_millis(ms), ws.next())
        .await
        .is_err()
}

#[tokio::test]
async fn error_event_mid_response_is_reported_and_the_loop_continues() {
    let mock = start(|mut ws| async move {
        handshake(&mut ws).await;
        send(&mut ws, audio(&[1, 1])).await;
        send(
            &mut ws,
            json!({"type": "error", "event_id": "e9", "error": {
                "type": "invalid_request_error", "code": "invalid_value",
                "message": "bad value", "param": null, "client_event_id": null}}),
        )
        .await;
        send(&mut ws, audio(&[2, 2])).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    assert_eq!(next(&p).await, audio_out(&[1, 1]));
    assert_eq!(
        next(&p).await,
        S2sOutput::Error {
            code: Some("invalid_value".into()),
            message: "bad value".into(),
            fatal: false
        }
    );
    assert_eq!(next(&p).await, audio_out(&[2, 2]));
}

#[tokio::test]
async fn error_before_session_started_fails_open_without_the_key() {
    let mock = start(|mut ws| async move {
        let _ = recv(&mut ws).await;
        send(
            &mut ws,
            json!({"type": "error", "error": {"type": "invalid_request_error",
                   "code": "invalid_value", "message": "bad model"}}),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
    })
    .await;
    let c = cfg(&mock.endpoint);
    let p = OpenAiS2sFactory.create(&c).unwrap();
    let err = p.open(&c).await.unwrap_err().to_string();
    assert!(err.contains("bad model"), "{err}");
    assert!(!err.contains(KEY), "{err}");
}

#[tokio::test]
async fn session_closed_yields_one_closed_then_errors() {
    let mock = start(|mut ws| async move {
        handshake(&mut ws).await;
        send(&mut ws, audio(&[1, 1])).await;
        send(
            &mut ws,
            json!({"type": "session.closed", "reason": "expired", "usage": {"seconds": 9}}),
        )
        .await;
        ws.close(Some(CloseFrame {
            code: CloseCode::Normal,
            reason: "bye".into(),
        }))
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    assert_eq!(next(&p).await, audio_out(&[1, 1]));
    assert_eq!(
        next(&p).await,
        S2sOutput::Usage {
            json: r#"{"usage":{"seconds":9}}"#.into()
        }
    );
    assert_eq!(
        next(&p).await,
        S2sOutput::Closed {
            reason: "expired".into()
        }
    );
    // The socket close that follows does not produce a second Closed.
    let started = Instant::now();
    loop {
        match p.next_output(Duration::from_millis(100)).await {
            Ok(Some(o)) => panic!("unexpected output after Closed: {o:?}"),
            Ok(None) => {}
            Err(_) => break,
        }
        assert!(started.elapsed() < BOUND, "output channel never closed");
    }
    let err = p.push_audio(pcm(&[0, 0])).await.unwrap_err();
    match err {
        SpeechError::Vendor { vendor, message } => {
            assert_eq!(vendor, "openai");
            assert_eq!(message, "openai s2s websocket closed");
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[tokio::test]
async fn socket_close_without_session_closed_yields_closed() {
    let mock = start(|mut ws| async move {
        handshake(&mut ws).await;
        send(&mut ws, audio(&[1, 1])).await;
        ws.close(Some(CloseFrame {
            code: CloseCode::Away,
            reason: "bye".into(),
        }))
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    assert_eq!(next(&p).await, audio_out(&[1, 1]));
    assert_eq!(
        next(&p).await,
        S2sOutput::Closed {
            reason: "1001 bye".into()
        }
    );
    assert!(p.push_audio(pcm(&[0, 0])).await.is_err());
}

#[tokio::test]
async fn close_sends_session_close_and_returns_within_the_bound_on_a_silent_server() {
    let got: Arc<Mutex<Option<Value>>> = Arc::default();
    let g = got.clone();
    let mock = start(move |mut ws| {
        let g = g.clone();
        async move {
            handshake(&mut ws).await;
            // Reads `session.close`, then never answers.
            *g.lock().unwrap() = Some(recv(&mut ws).await);
            tokio::time::sleep(Duration::from_secs(8)).await;
            drop(ws);
        }
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    let started = Instant::now();
    p.close().await.unwrap();
    assert!(
        started.elapsed() <= Duration::from_millis(2500),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(
        got.lock().unwrap().clone(),
        Some(json!({"type": "session.close"}))
    );
}

#[tokio::test]
#[allow(clippy::result_large_err)] // the handshake callback signature is fixed by tungstenite
async fn upgrade_401_is_an_error_without_the_key() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let _ = tokio_tungstenite::accept_hdr_async(stream, |_req: &_, _resp| {
                    let mut r = tokio_tungstenite::tungstenite::http::Response::new(Some(
                        "denied".to_string(),
                    ));
                    *r.status_mut() =
                        tokio_tungstenite::tungstenite::http::StatusCode::UNAUTHORIZED;
                    Err(r)
                })
                .await;
            });
        }
    });
    let c = cfg(&endpoint);
    let p = OpenAiS2sFactory.create(&c).unwrap();
    let err = p.open(&c).await.unwrap_err().to_string();
    assert!(err.contains("401"), "{err}");
    assert!(!err.contains(KEY), "{err}");
}

/// 100 ms of 24 kHz mono s16le.
const DELTA_100MS: usize = 4800;

/// What a `RealtimeVoiceAgent` did while the mock streamed a delta plan.
struct Outcome {
    starts: u32,
    /// First `AgentSpeakingStart`, from the end of `start()` (about when the mock answered
    /// `session.started` and began streaming).
    first_start_at: Option<Duration>,
    ends: u32,
    ended_at: Option<Duration>,
    frames: u32,
    voiced: u32,
    agent_items: u32,
}

/// Streams `plan` (true = voiced 100 ms delta, false = all-zero 100 ms delta) at real-time
/// pace into a real `RealtimeVoiceAgent`, listening until 1 s after the last
/// `AgentSpeakingEnd` (silence keeps streaming) or 6 s.
async fn run_agent(plan: Vec<bool>) -> Outcome {
    let mock = start(move |mut ws| {
        let plan = plan.clone();
        async move {
            handshake(&mut ws).await;
            let silent = vec![0u8; DELTA_100MS];
            let voiced: Vec<u8> = (0..DELTA_100MS / 2)
                .flat_map(|i| (((i % 48) as i16 - 24) * 400).to_le_bytes())
                .collect();
            for v in plan {
                send(&mut ws, audio(if v { &voiced } else { &silent })).await;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    })
    .await;
    let mut registry = VendorRegistry::new();
    registry.register_s2s(S2sVendor::Openai, Arc::new(OpenAiS2sFactory));
    let agent = Arc::new(RealtimeVoiceAgent::new(
        RealtimeVoiceAgentConfig::new(cfg(&mock.endpoint)),
        Arc::new(registry),
    ));
    let written = Arc::new(Mutex::new((0u32, 0u32)));
    let w = written.clone();
    agent.attach(Arc::new(move |pcm: bytes::Bytes, _ms: u32| {
        let mut w = w.lock().unwrap();
        w.0 += 1;
        if pcm.iter().any(|b| *b != 0) {
            w.1 += 1;
        }
        Ok(())
    }));
    let mut events = agent.subscribe_events();
    agent.start().await.unwrap();
    let started = Instant::now();
    let (mut starts, mut ends, mut agent_items) = (0, 0, 0);
    let mut ended_at = None;
    let mut first_start_at = None;
    while started.elapsed() < Duration::from_secs(6)
        && ended_at.is_none_or(|t: Duration| started.elapsed() < t + Duration::from_secs(1))
    {
        let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(200), events.recv()).await
        else {
            continue;
        };
        match ev.kind {
            RealtimeEventKind::AgentSpeakingStart => {
                starts += 1;
                first_start_at.get_or_insert(started.elapsed());
            }
            RealtimeEventKind::AgentSpeakingEnd => {
                ends += 1;
                ended_at = Some(started.elapsed());
            }
            RealtimeEventKind::ConversationItem
                if matches!(ev.item, Some(ConversationItem::Agent { .. })) =>
            {
                agent_items += 1
            }
            _ => {}
        }
    }
    agent.stop().await.unwrap();
    let (frames, voiced) = *written.lock().unwrap();
    Outcome {
        starts,
        first_start_at,
        ends,
        ended_at,
        frames,
        voiced,
        agent_items,
    }
}

/// Live streams `session.output_audio.delta` for the whole session, digital silence included
/// (seen live: 60 s of deltas for 4 s of speech). The adapter must stop forwarding silence after
/// the hangover so the agent's playback queue drains and `AgentSpeakingEnd` fires while silence
/// keeps streaming.
#[tokio::test]
async fn silent_output_audio_is_dropped_so_agent_speaking_ends_while_live_keeps_streaming() {
    // 0.5 s silence, 0.5 s speech, then silence for 4 s.
    let plan = [vec![false; 5], vec![true; 5], vec![false; 40]].concat();
    let o = run_agent(plan).await;
    let ended_at = o
        .ended_at
        .expect("no AgentSpeakingEnd while Live streamed silence");
    assert_eq!((o.starts, o.ends), (1, 1), "one speaking span");
    // The silence streamed before the answer is dropped (the hangover starts expired), so the
    // span starts with the first voiced delta at 0.5 s, not with the leading silence.
    let first_start = o.first_start_at.expect("no AgentSpeakingStart");
    assert!(
        first_start >= Duration::from_millis(400),
        "AgentSpeakingStart at {first_start:?}, before the first voiced delta"
    );
    // Speech arrives at 0.5–1.0 s; the end follows the 600 ms hangover and the 250 ms
    // post-speech silence, well before the mock's silence stops at 5 s.
    assert!(
        ended_at < Duration::from_millis(2500),
        "ended at {ended_at:?}"
    );
    // 500 ms of speech is 25 frames of 20 ms; the resampler tail may touch one or two more.
    assert!((25..=27).contains(&o.voiced), "voiced frames {}", o.voiced);
    // Speech, the hangover, gap fill and the post-speech silence stay under 2 s; playing the
    // streamed silence would write over 200 frames by now.
    assert!(
        o.frames < 100,
        "silent deltas were played: {} frames",
        o.frames
    );
}

/// A 500 ms pause inside an answer is under the 600 ms hangover, so the answer stays one
/// speaking span and one agent conversation item.
///
/// Why 500 ms and not 400 ms: with silence dropped (hangover 0) the agent's drain after the last
/// voiced delta is longer than the pause itself. Its output pump flushes the resampler carry only
/// after `next_output` has been idle for 250 ms; that padded tail frame reaches the writer about
/// 250 ms after the last delta and restarts the 250 ms post-speech silence. The writer reaches
/// `AgentSpeakingEnd` only ~520 ms after the last voiced delta arrived, and the next one arrives
/// 100 ms + pause later, so a 400 ms pause never splits even without the hangover. 500 ms splits
/// at hangover 0 (the guard) and does not split at 600 (the fix).
#[tokio::test]
async fn pause_inside_an_answer_keeps_one_speaking_span() {
    // 0.5 s leading silence, 0.5 s speech, 0.5 s silence, 0.5 s speech, then silence for 4 s.
    let plan = [
        vec![false; 5],
        vec![true; 5],
        vec![false; 5],
        vec![true; 5],
        vec![false; 40],
    ]
    .concat();
    let o = run_agent(plan).await;
    assert!(o.ended_at.is_some(), "no AgentSpeakingEnd");
    assert_eq!((o.starts, o.ends), (1, 1), "one speaking span");
    assert_eq!(o.agent_items, 1, "one agent conversation item");
    assert!((50..=54).contains(&o.voiced), "voiced frames {}", o.voiced);
}

fn said(speaker: &str, delta: &str, start_ms: u64) -> Value {
    json!({"type": format!("session.{speaker}_transcript.delta"), "event_id": "event_transcript",
           "delta": delta, "start_ms": start_ms, "end_ms": start_ms + 200})
}

/// 100 ms of voiced agent audio.
fn voiced() -> Value {
    let pcm: Vec<u8> = (0..DELTA_100MS / 2)
        .flat_map(|i| (((i % 48) as i16 - 24) * 400).to_le_bytes())
        .collect();
    audio(&pcm)
}

enum Step {
    Send(Value),
    Wait(u64),
}

/// Streams `script` into a `RealtimeVoiceAgent`, stops it after `run`, and returns every
/// transcript final, tool call, conversation item and `Closed` in order.
async fn story(script: Vec<Step>, run: Duration) -> Vec<(RealtimeEventKind, String)> {
    let script = Arc::new(Mutex::new(Some(script)));
    let mock = start(move |mut ws| {
        let script = script.lock().unwrap().take().unwrap();
        async move {
            handshake(&mut ws).await;
            for step in script {
                match step {
                    Step::Send(v) => send(&mut ws, v).await,
                    Step::Wait(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
                }
            }
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
    })
    .await;
    let mut registry = VendorRegistry::new();
    registry.register_s2s(S2sVendor::Openai, Arc::new(OpenAiS2sFactory));
    let agent = RealtimeVoiceAgent::new(
        RealtimeVoiceAgentConfig::new(cfg(&mock.endpoint)),
        Arc::new(registry),
    );
    agent.attach(Arc::new(|_, _| Ok(())));
    let mut events = agent.subscribe_events();
    agent.start().await.unwrap();
    tokio::time::sleep(run).await;
    agent.stop().await.unwrap();
    let mut out = Vec::new();
    while let Ok(ev) = events.try_recv() {
        let text = match (&ev.kind, &ev.item) {
            (RealtimeEventKind::UserTranscriptFinal, _)
            | (RealtimeEventKind::AgentTranscriptFinal, _) => ev.text.unwrap(),
            (RealtimeEventKind::ToolCall, _) => ev.name.unwrap(),
            (RealtimeEventKind::Closed, _) => String::new(),
            (_, Some(ConversationItem::User { text, .. })) => format!("user: {text}"),
            (_, Some(ConversationItem::Agent { text, .. })) => format!("agent: {text}"),
            _ => continue,
        };
        out.push((ev.kind, text));
    }
    out
}

fn events(expected: &[(RealtimeEventKind, &str)]) -> Vec<(RealtimeEventKind, String)> {
    expected.iter().map(|(k, t)| (*k, t.to_string())).collect()
}

/// Timeline seen live (run 51918106647): the answer starts at 4400 ms, before the caller's last
/// words at 4600 and 4800 ms.
#[tokio::test]
async fn overlapping_question_and_answer_give_one_final_per_side() {
    use RealtimeEventKind as K;
    use Step::{Send, Wait};
    let got = story(
        vec![
            Send(said("input", "What is", 1000)),
            Send(said("input", " the the", 4000)),
            Send(said("output", "It", 4400)),
            Wait(100),
            Send(said("input", " weather", 4600)),
            Send(said("output", " is ", 4600)),
            Send(voiced()),
            Send(said("input", " today?", 4800)),
            Send(said("output", " sunny.", 4800)),
        ],
        Duration::from_millis(1500),
    )
    .await;
    assert_eq!(
        got,
        events(&[
            (K::UserTranscriptFinal, "What is the the weather today?"),
            (K::ConversationItem, "user: What is the the weather today?"),
            (K::AgentTranscriptFinal, "It is  sunny."),
            (K::ConversationItem, "agent: It is  sunny."),
            (K::Closed, ""),
        ])
    );
}

#[tokio::test]
async fn delegated_tool_call_follows_the_user_final() {
    use RealtimeEventKind as K;
    let got = story(
        vec![
            Step::Send(said("input", "What time is it?", 1000)),
            Step::Send(nested("d1", "response.created")),
            Step::Send(call_event("d1", "c1")),
        ],
        // The agent holds the call for 400 ms after the user's last words.
        Duration::from_millis(1000),
    )
    .await;
    assert_eq!(
        got[..3],
        events(&[
            (K::UserTranscriptFinal, "What time is it?"),
            (K::ConversationItem, "user: What time is it?"),
            (K::ToolCall, "lookup"),
        ])
    );
    let finals = got.iter().filter(|(k, _)| *k == K::UserTranscriptFinal);
    assert_eq!(finals.count(), 1, "{got:?}");
}

#[tokio::test]
async fn hang_up_mid_reply_still_yields_both_finals_before_closed() {
    use RealtimeEventKind as K;
    let mut script = vec![
        Step::Send(said("input", "Tell me a story", 1000)),
        Step::Send(said("output", "Once upon", 3000)),
    ];
    script.extend((0..20).map(|_| Step::Send(voiced())));
    let got = story(script, Duration::from_millis(500)).await;
    assert_eq!(
        got,
        events(&[
            (K::UserTranscriptFinal, "Tell me a story"),
            (K::ConversationItem, "user: Tell me a story"),
            (K::AgentTranscriptFinal, "Once upon"),
            (K::ConversationItem, "agent: Once upon"),
            (K::Closed, ""),
        ])
    );
}

#[tokio::test]
async fn question_during_the_playback_drain_is_a_turn_of_its_own() {
    use RealtimeEventKind as K;
    use Step::{Send, Wait};
    let got = story(
        vec![
            Send(said("input", "What time is it?", 1000)),
            Send(said("output", "Noon.", 3000)),
            Send(voiced()),
            Send(voiced()),
            Wait(100),
            Send(said("input", "And", 3200)),
            Wait(1200),
            Send(said("input", " tomorrow?", 3600)),
            Send(said("output", "Noon too.", 6000)),
            Send(voiced()),
        ],
        Duration::from_millis(2800),
    )
    .await;
    assert_eq!(
        got,
        events(&[
            (K::UserTranscriptFinal, "What time is it?"),
            (K::ConversationItem, "user: What time is it?"),
            (K::AgentTranscriptFinal, "Noon."),
            (K::ConversationItem, "agent: Noon."),
            (K::UserTranscriptFinal, "And tomorrow?"),
            (K::ConversationItem, "user: And tomorrow?"),
            (K::AgentTranscriptFinal, "Noon too."),
            (K::ConversationItem, "agent: Noon too."),
            (K::Closed, ""),
        ])
    );
}
