//! Local mock OpenAI Realtime GA server. Guards the handshake (URL, bearer), the exact
//! `session.update` body, two turns across a server Ping, barge-in plus the truncate event, the
//! tool-result flow, an error event mid-response, a server close, a bounded `close()` and a 401.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use node_webrtc_rust_speech::error::SpeechError;
use node_webrtc_rust_speech::s2s::{
    PlaybackReport, S2sFactory, S2sOutput, S2sProvider, S2sSessionConfig, S2sTool, S2sVendor,
};
use node_webrtc_rust_vendor_s2s_openai::OpenAiS2sFactory;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::Message;

const KEY: &str = "test-secret-key";
const MODEL: &str = "gpt-realtime-2.1";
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

/// `session.created`, then reads and returns the client's `session.update`.
async fn handshake(ws: &mut Ws) -> Value {
    send(
        ws,
        json!({"type": "session.created", "event_id": "e0", "session": {"type": "realtime"}}),
    )
    .await;
    recv(ws).await
}

fn audio(item: &str, output_index: u32, bytes: &[u8]) -> Value {
    use base64::Engine as _;
    json!({"type": "response.output_audio.delta", "response_id": "r1", "item_id": item,
           "output_index": output_index, "content_index": 0,
           "delta": base64::engine::general_purpose::STANDARD.encode(bytes)})
}

fn done(status: &str) -> Value {
    json!({"type": "response.done", "response": {"status": status}})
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

fn audio_out(bytes: &[u8], idx: u32) -> S2sOutput {
    S2sOutput::Audio {
        pcm: pcm(bytes),
        sample_rate: 24000,
        output_index: Some(idx),
    }
}

#[tokio::test]
async fn handshake_url_bearer_and_session_update_bodies() {
    let updates: Arc<Mutex<Vec<Value>>> = Arc::default();
    let u = updates.clone();
    let mock = start(move |mut ws| {
        let u = u.clone();
        async move {
            let update = handshake(&mut ws).await;
            u.lock().unwrap().push(update);
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    })
    .await;

    let c = cfg(&mock.endpoint);
    let _p1 = open(&c).await;
    let mut with_tools = cfg(&mock.endpoint);
    with_tools.voice = Some("marin".into());
    with_tools.language = Some("en".into());
    with_tools.tools = vec![S2sTool {
        name: "lookup".into(),
        description: "Look it up".into(),
        parameters: json!({"type": "object", "properties": {"q": {"type": "string"}}}),
    }];
    let _p2 = open(&with_tools).await;
    let started = Instant::now();
    while updates.lock().unwrap().len() < 2 {
        assert!(started.elapsed() < BOUND, "updates not seen");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    {
        let seen = mock.seen.lock().unwrap();
        assert_eq!(seen.uris.len(), 2);
        assert!(seen
            .uris
            .iter()
            .all(|u| u == "/v1/realtime?model=gpt-realtime-2.1"));
        assert!(seen
            .authorization
            .iter()
            .all(|a| a == "Bearer test-secret-key"));
    }
    let input = |transcription: Value| {
        json!({"format": {"type": "audio/pcm", "rate": 24000},
               "transcription": transcription,
               "turn_detection": {"type": "semantic_vad", "create_response": true,
                                  "interrupt_response": true}})
    };
    let updates = updates.lock().unwrap();
    let plain = json!({"type": "session.update", "session": {
        "type": "realtime", "instructions": "be brief",
        "audio": {"input": input(json!({"model": "gpt-transcribe"}))}}});
    let full = json!({"type": "session.update", "session": {
        "type": "realtime", "instructions": "be brief",
        "tools": [{"type": "function", "name": "lookup", "description": "Look it up",
                   "parameters": {"type": "object", "properties": {"q": {"type": "string"}}}}],
        "audio": {"input": input(json!({"model": "gpt-transcribe", "languages": ["en"]})),
                  "output": {"voice": "marin"}}}});
    assert!(
        updates.contains(&plain),
        "plain update missing: {updates:?}"
    );
    assert!(updates.contains(&full), "full update missing: {updates:?}");
}

#[tokio::test]
async fn two_turns_with_ping_in_between_arrive_in_order() {
    let mock = start(|mut ws| async move {
        handshake(&mut ws).await;
        for (i, word) in ["Hello", "World"].into_iter().enumerate() {
            send(&mut ws, audio("item_a", 0, &[i as u8, 1, 2, 3])).await;
            send(
                &mut ws,
                json!({"type": "response.output_audio_transcript.delta", "delta": &word[..2]}),
            )
            .await;
            send(
                &mut ws,
                json!({"type": "response.output_audio_transcript.done", "transcript": word}),
            )
            .await;
            send(
                &mut ws,
                json!({"type": "conversation.item.input_audio_transcription.completed",
                       "item_id": "u1", "transcript": "hi there"}),
            )
            .await;
            send(
                &mut ws,
                json!({"type": "response.done",
                       "response": {"status": "completed", "usage": {"total_tokens": 7}}}),
            )
            .await;
            ws.send(Message::Ping(vec![1].into())).await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    for (i, word) in ["Hello", "World"].into_iter().enumerate() {
        assert_eq!(next(&p).await, audio_out(&[i as u8, 1, 2, 3], 0));
        assert_eq!(
            next(&p).await,
            S2sOutput::AgentTranscript {
                text: word[..2].into(),
                is_final: false
            }
        );
        assert_eq!(
            next(&p).await,
            S2sOutput::AgentTranscript {
                text: word.into(),
                is_final: true
            }
        );
        assert_eq!(
            next(&p).await,
            S2sOutput::UserTranscript {
                text: "hi there".into(),
                is_final: true
            }
        );
        assert_eq!(
            next(&p).await,
            S2sOutput::ResponseEnd {
                status: "completed".into()
            }
        );
        assert_eq!(
            next(&p).await,
            S2sOutput::Usage {
                json: r#"{"total_tokens":7}"#.into()
            }
        );
    }
}

#[tokio::test]
async fn speech_started_mid_response_interrupts_and_truncates_after_playback_report() {
    let truncate: Arc<Mutex<Option<Value>>> = Arc::default();
    let t = truncate.clone();
    let mock = start(move |mut ws| {
        let t = t.clone();
        async move {
            handshake(&mut ws).await;
            // Not interrupting: no response is active yet.
            send(&mut ws, json!({"type": "input_audio_buffer.speech_started",
                                 "item_id": "u0", "audio_start_ms": 5}))
                .await;
            send(&mut ws, audio("item_1", 0, &vec![9u8; 400 * 48])).await;
            send(&mut ws, json!({"type": "input_audio_buffer.speech_started",
                                 "item_id": "u1", "audio_start_ms": 900}))
                .await;
            send(&mut ws, json!({"type": "response.done", "response":
                {"status": "cancelled", "status_details": {"type": "cancelled", "reason": "turn_detected"}}}))
                .await;
            *t.lock().unwrap() = Some(recv(&mut ws).await);
        }
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    assert_eq!(next(&p).await, audio_out(&vec![9u8; 400 * 48], 0));
    assert_eq!(
        next(&p).await,
        S2sOutput::Interrupted {
            output_index: Some(0)
        }
    );
    assert_eq!(
        next(&p).await,
        S2sOutput::ResponseEnd {
            status: "cancelled".into()
        }
    );
    p.report_playback(PlaybackReport {
        output_index: 0,
        played_ms: 300,
        done: true,
    })
    .await
    .unwrap();
    let started = Instant::now();
    while truncate.lock().unwrap().is_none() {
        assert!(started.elapsed() < BOUND, "truncate not seen");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        truncate.lock().unwrap().clone().unwrap(),
        json!({"type": "conversation.item.truncate", "item_id": "item_1",
               "content_index": 0, "audio_end_ms": 300})
    );
}

#[tokio::test]
async fn tool_call_result_sends_function_call_output_then_response_create() {
    let got: Arc<Mutex<Vec<Value>>> = Arc::default();
    let g = got.clone();
    let mock = start(move |mut ws| {
        let g = g.clone();
        async move {
            handshake(&mut ws).await;
            send(
                &mut ws,
                json!({"type": "response.function_call_arguments.done",
                "item_id": "fc1", "call_id": "call_1", "name": "lookup",
                "arguments": "{\"q\":\"x\"}", "output_index": 0, "response_id": "r1"}),
            )
            .await;
            send(&mut ws, done("completed")).await;
            let first = recv(&mut ws).await;
            let second = recv(&mut ws).await;
            g.lock().unwrap().extend([first, second]);
            send(&mut ws, audio("item_2", 0, &[4, 4])).await;
            send(&mut ws, done("completed")).await;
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
    assert_eq!(
        next(&p).await,
        S2sOutput::ResponseEnd {
            status: "completed".into()
        }
    );
    p.submit_tool_result("call_1", "{\"ok\":true}", false)
        .await
        .unwrap();
    assert_eq!(next(&p).await, audio_out(&[4, 4], 0));
    assert_eq!(
        next(&p).await,
        S2sOutput::ResponseEnd {
            status: "completed".into()
        }
    );
    assert_eq!(
        *got.lock().unwrap(),
        vec![
            json!({"type": "conversation.item.create", "item": {
                "type": "function_call_output", "call_id": "call_1", "output": "{\"ok\":true}"}}),
            json!({"type": "response.create"}),
        ]
    );
}

#[tokio::test]
async fn error_event_mid_response_is_reported_and_the_loop_continues() {
    let mock = start(|mut ws| async move {
        handshake(&mut ws).await;
        send(&mut ws, audio("item_1", 0, &[1, 1])).await;
        send(
            &mut ws,
            json!({"type": "error", "event_id": "e9", "error": {
            "type": "invalid_request_error", "code": "invalid_value",
            "message": "bad value", "param": null, "event_id": null}}),
        )
        .await;
        send(&mut ws, audio("item_1", 0, &[2, 2])).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    assert_eq!(next(&p).await, audio_out(&[1, 1], 0));
    assert_eq!(
        next(&p).await,
        S2sOutput::Error {
            code: Some("invalid_value".into()),
            message: "bad value".into(),
            fatal: false
        }
    );
    assert_eq!(next(&p).await, audio_out(&[2, 2], 0));
}

#[tokio::test]
async fn server_close_mid_response_yields_closed_then_errors() {
    let mock = start(|mut ws| async move {
        handshake(&mut ws).await;
        send(&mut ws, audio("item_1", 0, &[1, 1])).await;
        ws.send(Message::Close(Some(CloseFrame {
            code: CloseCode::Away,
            reason: "bye".into(),
        })))
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    assert_eq!(next(&p).await, audio_out(&[1, 1], 0));
    assert_eq!(
        next(&p).await,
        S2sOutput::Closed {
            reason: "1001 bye".into()
        }
    );
    let err = p.push_audio(pcm(&[0, 0])).await.unwrap_err();
    match err {
        SpeechError::Vendor { vendor, message } => {
            assert_eq!(vendor, "openai");
            assert_eq!(message, "openai s2s websocket closed");
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert!(p.next_output(Duration::from_millis(50)).await.is_err());
}

#[tokio::test]
async fn close_against_a_silent_server_returns_within_the_bound() {
    let mock = start(|mut ws| async move {
        handshake(&mut ws).await;
        // Never reads again and never answers the close frame.
        tokio::time::sleep(Duration::from_secs(8)).await;
        drop(ws);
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

#[test]
fn factory_rejects_unknown_live_and_non_openai_models() {
    let mut c = S2sSessionConfig::new(S2sVendor::Openai);
    c.api_key = Some(KEY.into());
    c.model = Some("gpt-realtime-nope".into());
    assert!(OpenAiS2sFactory.create(&c).is_err());
    c.model = Some("gpt-live-9.9".into());
    assert!(OpenAiS2sFactory.create(&c).is_err());
    c.model = Some("gpt-live-1.2".into());
    assert!(OpenAiS2sFactory.create(&c).is_ok());
    c.model = Some(MODEL.into());
    assert!(OpenAiS2sFactory.create(&c).is_ok());
    c.vendor = S2sVendor::Gemini;
    assert!(OpenAiS2sFactory.create(&c).is_err());
}

async fn no_frame(ws: &mut Ws, ms: u64) -> bool {
    tokio::time::timeout(Duration::from_millis(ms), ws.next())
        .await
        .is_err()
}

#[test]
fn factory_validates_voice_against_catalog() {
    let mut c = S2sSessionConfig::new(S2sVendor::Openai);
    c.api_key = Some(KEY.into());
    c.model = Some(MODEL.into());
    c.voice = Some("aabha".into());
    assert!(matches!(
        OpenAiS2sFactory.create(&c),
        Err(SpeechError::Config(_))
    ));
    c.voice = Some("marin".into());
    assert!(OpenAiS2sFactory.create(&c).is_ok());
    c.voice = None;
    assert!(OpenAiS2sFactory.create(&c).is_ok());
}

fn call(id: &str) -> Value {
    json!({"type": "response.function_call_arguments.done", "item_id": format!("fc_{id}"),
           "call_id": id, "name": "lookup", "arguments": "{}", "output_index": 0,
           "response_id": "r1"})
}

fn output_frame(id: &str) -> Value {
    json!({"type": "conversation.item.create", "item": {
        "type": "function_call_output", "call_id": id, "output": "ok"}})
}

#[tokio::test]
async fn tool_result_before_response_done_defers_response_create() {
    let log: Arc<Mutex<Vec<Value>>> = Arc::default();
    let early: Arc<Mutex<Option<bool>>> = Arc::default();
    let (l, e) = (log.clone(), early.clone());
    let mock = start(move |mut ws| {
        let (l, e) = (l.clone(), e.clone());
        async move {
            handshake(&mut ws).await;
            send(&mut ws, call("call_1")).await;
            let f = recv(&mut ws).await;
            l.lock().unwrap().push(f);
            let r = no_frame(&mut ws, 200).await;
            *e.lock().unwrap() = Some(r);
            send(&mut ws, done("completed")).await;
            let f = recv(&mut ws).await;
            l.lock().unwrap().push(f);
        }
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    assert!(matches!(next(&p).await, S2sOutput::ToolCall { .. }));
    p.submit_tool_result("call_1", "ok", false).await.unwrap();
    let started = Instant::now();
    while log.lock().unwrap().len() < 2 {
        assert!(started.elapsed() < BOUND, "frames not seen");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        *early.lock().unwrap(),
        Some(true),
        "response.create sent early"
    );
    assert_eq!(
        *log.lock().unwrap(),
        vec![output_frame("call_1"), json!({"type": "response.create"})]
    );
}

#[tokio::test]
async fn two_parallel_calls_send_one_response_create() {
    let log: Arc<Mutex<Vec<Value>>> = Arc::default();
    let early: Arc<Mutex<Option<bool>>> = Arc::default();
    let late: Arc<Mutex<Option<bool>>> = Arc::default();
    let (l, e, la) = (log.clone(), early.clone(), late.clone());
    let mock = start(move |mut ws| {
        let (l, e, la) = (l.clone(), e.clone(), la.clone());
        async move {
            handshake(&mut ws).await;
            send(&mut ws, call("call_1")).await;
            send(&mut ws, call("call_2")).await;
            let f = recv(&mut ws).await;
            l.lock().unwrap().push(f);
            let f = recv(&mut ws).await;
            l.lock().unwrap().push(f);
            let r = no_frame(&mut ws, 200).await;
            *e.lock().unwrap() = Some(r);
            send(&mut ws, done("completed")).await;
            let f = recv(&mut ws).await;
            l.lock().unwrap().push(f);
            let r = no_frame(&mut ws, 300).await;
            *la.lock().unwrap() = Some(r);
        }
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    for _ in 0..2 {
        assert!(matches!(next(&p).await, S2sOutput::ToolCall { .. }));
    }
    p.submit_tool_result("call_1", "ok", false).await.unwrap();
    p.submit_tool_result("call_2", "ok", false).await.unwrap();
    let started = Instant::now();
    while late.lock().unwrap().is_none() {
        assert!(started.elapsed() < BOUND, "frames not seen");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(*early.lock().unwrap(), Some(true));
    assert_eq!(*late.lock().unwrap(), Some(true), "second response.create");
    assert_eq!(
        *log.lock().unwrap(),
        vec![
            output_frame("call_1"),
            output_frame("call_2"),
            json!({"type": "response.create"})
        ]
    );
}

/// Server sends `chunks` audio deltas of 200 ms for `item_1`, optionally `response.done`, then
/// `speech_started`; stores the next client frame (if any within 500 ms).
async fn barge_in_server(chunks: usize, with_done: bool, got: Arc<Mutex<Option<Value>>>) -> Mock {
    start(move |mut ws| {
        let got = got.clone();
        async move {
            handshake(&mut ws).await;
            for _ in 0..chunks {
                send(&mut ws, audio("item_1", 0, &vec![3u8; 200 * 48])).await;
            }
            if with_done {
                send(&mut ws, done("completed")).await;
            }
            send(
                &mut ws,
                json!({"type": "input_audio_buffer.speech_started",
                                 "item_id": "u1", "audio_start_ms": 900}),
            )
            .await;
            if let Ok(Some(Ok(Message::Text(t)))) =
                tokio::time::timeout(Duration::from_millis(1500), ws.next()).await
            {
                *got.lock().unwrap() = Some(serde_json::from_str(t.as_str()).unwrap());
            }
        }
    })
    .await
}

async fn wait_some(got: &Arc<Mutex<Option<Value>>>) -> Value {
    let started = Instant::now();
    loop {
        if let Some(v) = got.lock().unwrap().clone() {
            return v;
        }
        assert!(started.elapsed() < BOUND, "truncate not seen");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn truncate_frame(end: u64) -> Value {
    json!({"type": "conversation.item.truncate", "item_id": "item_1",
           "content_index": 0, "audio_end_ms": end})
}

#[tokio::test]
async fn barge_in_after_response_done_interrupts_and_truncates() {
    let got: Arc<Mutex<Option<Value>>> = Arc::default();
    let mock = barge_in_server(2, true, got.clone()).await;
    let p = open(&cfg(&mock.endpoint)).await;
    assert!(matches!(next(&p).await, S2sOutput::Audio { .. }));
    assert!(matches!(next(&p).await, S2sOutput::Audio { .. }));
    assert_eq!(
        next(&p).await,
        S2sOutput::ResponseEnd {
            status: "completed".into()
        }
    );
    assert_eq!(
        next(&p).await,
        S2sOutput::Interrupted {
            output_index: Some(0)
        }
    );
    p.report_playback(PlaybackReport {
        output_index: 0,
        played_ms: 300,
        done: true,
    })
    .await
    .unwrap();
    assert_eq!(wait_some(&got).await, truncate_frame(300));
}

#[tokio::test]
async fn truncate_is_clamped_to_received_audio() {
    let got: Arc<Mutex<Option<Value>>> = Arc::default();
    let mock = barge_in_server(1, true, got.clone()).await;
    let p = open(&cfg(&mock.endpoint)).await;
    assert!(matches!(next(&p).await, S2sOutput::Audio { .. }));
    assert!(matches!(next(&p).await, S2sOutput::ResponseEnd { .. }));
    assert!(matches!(next(&p).await, S2sOutput::Interrupted { .. }));
    p.report_playback(PlaybackReport {
        output_index: 0,
        played_ms: 220,
        done: true,
    })
    .await
    .unwrap();
    assert_eq!(wait_some(&got).await, truncate_frame(200));
}

#[tokio::test]
async fn natural_end_report_sends_no_truncate() {
    let got: Arc<Mutex<Option<Value>>> = Arc::default();
    let g = got.clone();
    let mock = start(move |mut ws| {
        let g = g.clone();
        async move {
            handshake(&mut ws).await;
            send(&mut ws, audio("item_1", 0, &vec![3u8; 200 * 48])).await;
            send(&mut ws, done("completed")).await;
            tokio::time::sleep(Duration::from_millis(500)).await;
            send(
                &mut ws,
                json!({"type": "input_audio_buffer.speech_started",
                                 "item_id": "u1", "audio_start_ms": 900}),
            )
            .await;
            if let Ok(Some(Ok(Message::Text(t)))) =
                tokio::time::timeout(Duration::from_millis(500), ws.next()).await
            {
                *g.lock().unwrap() = Some(serde_json::from_str(t.as_str()).unwrap());
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    assert!(matches!(next(&p).await, S2sOutput::Audio { .. }));
    assert!(matches!(next(&p).await, S2sOutput::ResponseEnd { .. }));
    p.report_playback(PlaybackReport {
        output_index: 0,
        played_ms: 200,
        done: true,
    })
    .await
    .unwrap();
    // Playback already finished: a later speech_started interrupts nothing.
    assert!(p
        .next_output(Duration::from_millis(1200))
        .await
        .unwrap()
        .is_none());
    assert!(got.lock().unwrap().is_none());
}

/// item_1 then item_2 (400 ms each, same output index), then `speech_started`; stores every
/// client frame that follows within 700 ms.
async fn two_items_server(got: Arc<Mutex<Vec<Value>>>) -> Mock {
    start(move |mut ws| {
        let got = got.clone();
        async move {
            handshake(&mut ws).await;
            send(&mut ws, audio("item_1", 0, &vec![3u8; 400 * 48])).await;
            send(&mut ws, done("completed")).await;
            send(&mut ws, audio("item_2", 0, &vec![4u8; 400 * 48])).await;
            send(&mut ws, done("completed")).await;
            send(
                &mut ws,
                json!({"type": "input_audio_buffer.speech_started",
                       "item_id": "u1", "audio_start_ms": 900}),
            )
            .await;
            while let Ok(Some(Ok(Message::Text(t)))) =
                tokio::time::timeout(Duration::from_millis(700), ws.next()).await
            {
                got.lock()
                    .unwrap()
                    .push(serde_json::from_str(t.as_str()).unwrap());
            }
        }
    })
    .await
}

async fn truncates_for_played(played_ms: u32) -> Vec<Value> {
    let got: Arc<Mutex<Vec<Value>>> = Arc::default();
    let mock = two_items_server(got.clone()).await;
    let p = open(&cfg(&mock.endpoint)).await;
    loop {
        if matches!(next(&p).await, S2sOutput::Interrupted { .. }) {
            break;
        }
    }
    p.report_playback(PlaybackReport {
        output_index: 0,
        played_ms,
        done: true,
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(900)).await;
    let frames = got.lock().unwrap().clone();
    frames
        .into_iter()
        .filter(|f| f["type"] == "conversation.item.truncate")
        .collect()
}

#[tokio::test]
async fn truncate_targets_playing_item_when_next_response_arrived() {
    // 500 ms played: item_1 (400 ms) is fully played, item_2 played 100 ms.
    assert_eq!(
        truncates_for_played(500).await,
        vec![
            json!({"type": "conversation.item.truncate", "item_id": "item_2",
                    "content_index": 0, "audio_end_ms": 100})
        ]
    );
    // 300 ms played: still inside item_1.
    assert_eq!(
        truncates_for_played(300).await,
        vec![
            json!({"type": "conversation.item.truncate", "item_id": "item_1",
                    "content_index": 0, "audio_end_ms": 300})
        ]
    );
}

#[tokio::test]
async fn natural_done_keeps_item_still_playing() {
    let got: Arc<Mutex<Vec<Value>>> = Arc::default();
    let g = got.clone();
    let mock = start(move |mut ws| {
        let g = g.clone();
        async move {
            handshake(&mut ws).await;
            send(&mut ws, audio("item_1", 0, &vec![3u8; 400 * 48])).await;
            send(&mut ws, done("completed")).await;
            send(&mut ws, audio("item_2", 0, &vec![4u8; 400 * 48])).await;
            send(&mut ws, done("completed")).await;
            tokio::time::sleep(Duration::from_millis(600)).await;
            send(
                &mut ws,
                json!({"type": "input_audio_buffer.speech_started",
                       "item_id": "u1", "audio_start_ms": 900}),
            )
            .await;
            while let Ok(Some(Ok(Message::Text(t)))) =
                tokio::time::timeout(Duration::from_millis(1200), ws.next()).await
            {
                g.lock()
                    .unwrap()
                    .push(serde_json::from_str(t.as_str()).unwrap());
            }
        }
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    for _ in 0..4 {
        next(&p).await;
    }
    // Natural done after 400 ms played: item_1 is fully played, item_2 still plays.
    p.report_playback(PlaybackReport {
        output_index: 0,
        played_ms: 400,
        done: true,
    })
    .await
    .unwrap();
    loop {
        if matches!(next(&p).await, S2sOutput::Interrupted { .. }) {
            break;
        }
    }
    p.report_playback(PlaybackReport {
        output_index: 0,
        played_ms: 100,
        done: true,
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let truncates: Vec<Value> = got
        .lock()
        .unwrap()
        .iter()
        .filter(|f| f["type"] == "conversation.item.truncate")
        .cloned()
        .collect();
    assert_eq!(
        truncates,
        vec![
            json!({"type": "conversation.item.truncate", "item_id": "item_2",
                    "content_index": 0, "audio_end_ms": 100})
        ]
    );
}

#[tokio::test]
async fn parallel_calls_split_by_response_done_send_one_response_create() {
    let got: Arc<Mutex<Vec<Value>>> = Arc::default();
    let g = got.clone();
    let mock = start(move |mut ws| {
        let g = g.clone();
        async move {
            handshake(&mut ws).await;
            send(&mut ws, call("call_a")).await;
            // A is answered while the response is open.
            let first = recv(&mut ws).await;
            g.lock().unwrap().push(first);
            send(&mut ws, call("call_b")).await;
            send(&mut ws, done("completed")).await;
            while let Ok(Some(Ok(Message::Text(t)))) =
                tokio::time::timeout(Duration::from_millis(1500), ws.next()).await
            {
                let v: Value = serde_json::from_str(t.as_str()).unwrap();
                let is_create = v["type"] == "response.create";
                g.lock().unwrap().push(v);
                if is_create {
                    send(&mut ws, audio("item_x", 0, &[1, 2, 3, 4])).await;
                    send(&mut ws, done("completed")).await;
                }
            }
        }
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    assert!(matches!(next(&p).await, S2sOutput::ToolCall { .. }));
    p.submit_tool_result("call_a", "a", false).await.unwrap();
    assert!(matches!(next(&p).await, S2sOutput::ToolCall { .. }));
    assert!(matches!(next(&p).await, S2sOutput::ResponseEnd { .. }));
    p.submit_tool_result("call_b", "b", false).await.unwrap();
    tokio::time::sleep(Duration::from_millis(2200)).await;
    let creates = got
        .lock()
        .unwrap()
        .iter()
        .filter(|v| v["type"] == "response.create")
        .count();
    assert_eq!(creates, 1, "frames: {:?}", got.lock().unwrap());
}

#[tokio::test]
async fn natural_done_within_tolerance_pops_the_item() {
    let mock = start(move |mut ws| async move {
        handshake(&mut ws).await;
        send(&mut ws, audio("item_1", 0, &vec![3u8; 400 * 48])).await;
        send(&mut ws, done("completed")).await;
        tokio::time::sleep(Duration::from_millis(600)).await;
        send(
            &mut ws,
            json!({"type": "input_audio_buffer.speech_started",
                   "item_id": "u1", "audio_start_ms": 900}),
        )
        .await;
        tokio::time::sleep(Duration::from_secs(2)).await;
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    assert!(matches!(next(&p).await, S2sOutput::Audio { .. }));
    assert!(matches!(next(&p).await, S2sOutput::ResponseEnd { .. }));
    // 390 of 400 ms: a rounding shortfall still counts as fully played.
    p.report_playback(PlaybackReport {
        output_index: 0,
        played_ms: 390,
        done: true,
    })
    .await
    .unwrap();
    assert!(
        p.next_output(Duration::from_millis(1200))
            .await
            .unwrap()
            .is_none(),
        "speech_started with nothing playing must not interrupt"
    );
}
