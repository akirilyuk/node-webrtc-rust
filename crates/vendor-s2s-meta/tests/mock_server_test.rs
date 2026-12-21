//! Local mock Meta Muse Realtime Voice server.
//!
//! Covers: the exact first frame (key in the body, never in URL or header), `session.created`,
//! the audio frame, ordered output mapping, two turns with a Ping between, barge-in (audio dropped
//! until the next `response.created`), the delegated tool round trip (answers in arrival order,
//! exactly one `delegation.response.create`), an error mid-response, a server close mid-response
//! (1013 -> `rate_limited`), a bounded `close()` against a silent server, auth failures without
//! the key in the message, `safety_violation` and the key scrub of raw events.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use node_webrtc_rust_speech::error::SpeechError;
use node_webrtc_rust_speech::s2s::{
    S2sFactory, S2sOutput, S2sProvider, S2sSessionConfig, S2sTool, S2sVendor,
};
use node_webrtc_rust_vendor_s2s_meta::MetaS2sFactory;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::Message;

const KEY: &str = "test-secret-key";
const MODEL: &str = "muse-realtime-voice-1.0";
const BOUND: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Seen {
    uris: Vec<String>,
    headers: Vec<String>,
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
                        for (name, value) in req.headers() {
                            s.headers.push(format!(
                                "{}: {}",
                                name,
                                value.to_str().unwrap_or_default()
                            ));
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
    let mut c = S2sSessionConfig::new(S2sVendor::Meta);
    c.model = Some(MODEL.into());
    c.api_key = Some(KEY.into());
    c.endpoint = Some(endpoint.into());
    c.instructions = Some("be brief".into());
    c
}

async fn open(cfg: &S2sSessionConfig) -> Arc<dyn S2sProvider> {
    let p = MetaS2sFactory.create(cfg).unwrap();
    p.open(cfg).await.unwrap();
    p
}

/// A server event in the documented envelope.
fn ev(kind: &str, message: Value) -> Value {
    let mut m = message.as_object().cloned().unwrap_or_default();
    m.insert("type".into(), json!(kind));
    json!({"event_id": "evt_srv", "type": kind, "message": m})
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

/// Reads the first frame, answers `session.created`, returns the first frame.
async fn handshake(ws: &mut Ws) -> Value {
    let first = recv(ws).await;
    send(ws, ev("session.created", json!({}))).await;
    first
}

/// Checks the envelope of a client frame and returns `(type, message)`.
fn unwrap_client(frame: &Value) -> (String, Value) {
    let id = frame["event_id"].as_str().expect("event_id");
    assert!(id.starts_with("evt_"), "{id}");
    let kind = frame["type"].as_str().expect("type").to_string();
    assert_eq!(frame["message"]["type"], json!(kind), "{frame}");
    (kind, frame["message"].clone())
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

fn b64(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn pcm(bytes: &[u8]) -> Bytes {
    Bytes::copy_from_slice(bytes)
}

fn audio_out(b: &[u8]) -> S2sOutput {
    S2sOutput::Audio {
        pcm: pcm(b),
        sample_rate: 24000,
        output_index: None,
    }
}

fn delta(b: &[u8]) -> Value {
    ev("response.output_audio.delta", json!({"delta": b64(b)}))
}

/// Server loop that records every client text frame.
fn recorder() -> (
    Arc<Mutex<Vec<Value>>>,
    impl Fn(Ws) -> futures_util::future::BoxFuture<'static, ()>,
) {
    let frames = Arc::new(Mutex::new(Vec::new()));
    let f = frames.clone();
    let behave = move |mut ws: Ws| {
        let f = f.clone();
        Box::pin(async move {
            let first = handshake(&mut ws).await;
            f.lock().unwrap().push(first);
            while let Some(Ok(m)) = ws.next().await {
                if let Message::Text(t) = m {
                    f.lock()
                        .unwrap()
                        .push(serde_json::from_str(t.as_str()).unwrap());
                }
            }
        }) as futures_util::future::BoxFuture<'static, ()>
    };
    (frames, behave)
}

// (a) handshake + exact first frames

#[tokio::test]
async fn handshake_first_frame_key_in_body_only_and_audio_frame() {
    let (frames, behave) = recorder();
    let mock = start(behave).await;
    let mut c = cfg(&mock.endpoint);
    c.voice = Some("rain".into());
    c.tools = vec![S2sTool {
        name: "get_time".into(),
        description: "Returns the time".into(),
        parameters: json!({"type": "object", "properties": {}}),
    }];
    let p = open(&c).await;
    p.push_audio(pcm(&[1, 2, 3, 4])).await.unwrap();
    let start = Instant::now();
    while frames.lock().unwrap().len() < 2 {
        assert!(start.elapsed() < BOUND);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let sent = frames.lock().unwrap().clone();
    let format = json!({"type": "audio/pcm", "rate": 24000});
    assert_eq!(
        sent[0],
        json!({
            "model": "muse-realtime-voice-1.0",
            "authorization": {"access_token": KEY},
            "session": {
                "instructions": "be brief",
                "audio": {
                    "input": {
                        "format": format,
                        "turn_detection": {
                            "create_response": true,
                            "vad_settings": {"type": "native_vad", "endpointing_delay_ms": 400}
                        }
                    },
                    "output": {"format": format, "voice": "rain"}
                },
                "delegation": {"type": "RESPONSES", "responses": {
                    "model": "muse-ember-1.1",
                    "tools": [{"type": "function", "name": "get_time",
                               "description": "Returns the time",
                               "parameters": {"type": "object", "properties": {}}}]
                }}
            }
        })
    );
    let (kind, message) = unwrap_client(&sent[1]);
    assert_eq!(kind, "input_audio_buffer.append");
    assert_eq!(
        message,
        json!({"type": "input_audio_buffer.append", "audio": b64(&[1, 2, 3, 4])})
    );
    {
        let s = mock.seen.lock().unwrap();
        assert_eq!(s.uris, vec!["/v1/voice/realtime".to_string()]);
        let all = s.headers.join("\n").to_lowercase();
        assert!(
            !all.contains(KEY) && !all.contains("authorization"),
            "{all}"
        );
    }
    assert_eq!(p.input_format().sample_rate, 24000);
    assert!(p.needs_continuous_input());
    assert!(p.emits_response_end());
    p.close().await.unwrap();
}

#[tokio::test]
async fn no_tools_omits_delegation_and_defaults_voice_and_delegate_model() {
    let (frames, behave) = recorder();
    let mock = start(behave).await;
    let mut c = cfg(&mock.endpoint);
    c.instructions = None;
    c.delegate_model = Some("muse-ember-1.0".into());
    let p = open(&c).await;
    let first = frames.lock().unwrap().first().cloned();
    let first = match first {
        Some(f) => f,
        None => {
            tokio::time::sleep(Duration::from_millis(100)).await;
            frames.lock().unwrap()[0].clone()
        }
    };
    assert!(first["session"].get("delegation").is_none(), "{first}");
    assert!(first["session"].get("instructions").is_none());
    assert_eq!(first["session"]["audio"]["output"]["voice"], "jade");
    p.close().await.unwrap();
    // A delegate model given with tools wins over the catalog default.
    let (frames, behave) = recorder();
    let mock = start(behave).await;
    let mut c = cfg(&mock.endpoint);
    c.delegate_model = Some("muse-ember-1.0".into());
    c.tools = vec![S2sTool {
        name: "t".into(),
        description: "d".into(),
        parameters: json!({"type": "object"}),
    }];
    let p = open(&c).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        frames.lock().unwrap()[0]["session"]["delegation"]["responses"]["model"],
        "muse-ember-1.0"
    );
    p.close().await.unwrap();
}

#[tokio::test]
async fn output_events_map_in_order() {
    let mock = start(|mut ws| async move {
        handshake(&mut ws).await;
        send(&mut ws, ev("response.created", json!({}))).await;
        send(&mut ws, delta(&[9, 8, 7, 6])).await;
        send(
            &mut ws,
            ev(
                "conversation.item.input_audio_transcription.completed",
                json!({"transcript": "hello"}),
            ),
        )
        .await;
        send(
            &mut ws,
            ev(
                "response.output_audio_transcript.done",
                json!({"transcript": "hi there"}),
            ),
        )
        .await;
        send(&mut ws, ev("conversation.item.added", json!({}))).await; // unknown: ignored
        send(&mut ws, ev("response.done", json!({"status": "completed"}))).await;
        let _ = ws.next().await;
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    assert_eq!(next(&p).await, audio_out(&[9, 8, 7, 6]));
    assert_eq!(
        next(&p).await,
        S2sOutput::UserTranscript {
            text: "hello".into(),
            is_final: true
        }
    );
    assert_eq!(
        next(&p).await,
        S2sOutput::AgentTranscript {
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
    p.close().await.unwrap();
}

#[tokio::test]
async fn user_transcripts_off_suppresses_them() {
    let mock = start(|mut ws| async move {
        handshake(&mut ws).await;
        send(
            &mut ws,
            ev(
                "conversation.item.input_audio_transcription.completed",
                json!({"transcript": "hello"}),
            ),
        )
        .await;
        send(&mut ws, ev("response.done", json!({"status": "completed"}))).await;
        let _ = ws.next().await;
    })
    .await;
    let mut c = cfg(&mock.endpoint);
    c.user_transcripts = false;
    let p = open(&c).await;
    assert!(matches!(next(&p).await, S2sOutput::ResponseEnd { .. }));
    p.close().await.unwrap();
}

// (b) two turns with a Ping between

#[tokio::test]
async fn two_turns_with_ping_between() {
    let mock = start(|mut ws| async move {
        handshake(&mut ws).await;
        send(&mut ws, ev("response.created", json!({}))).await;
        send(&mut ws, delta(&[1, 1])).await;
        send(
            &mut ws,
            ev(
                "response.output_audio_transcript.done",
                json!({"transcript": "one"}),
            ),
        )
        .await;
        send(&mut ws, ev("response.done", json!({"status": "completed"}))).await;
        ws.send(Message::Ping(vec![1, 2].into())).await.unwrap();
        send(&mut ws, ev("response.created", json!({}))).await;
        send(&mut ws, delta(&[2, 2])).await;
        send(
            &mut ws,
            ev(
                "response.output_audio_transcript.done",
                json!({"transcript": "two"}),
            ),
        )
        .await;
        send(&mut ws, ev("response.done", json!({"status": "completed"}))).await;
        while let Some(Ok(_)) = ws.next().await {}
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    let mut got = Vec::new();
    for _ in 0..6 {
        got.push(next(&p).await);
    }
    let text = |t: &str| S2sOutput::AgentTranscript {
        text: t.into(),
        is_final: true,
    };
    let end = S2sOutput::ResponseEnd {
        status: "completed".into(),
    };
    assert_eq!(
        got,
        vec![
            audio_out(&[1, 1]),
            text("one"),
            end.clone(),
            audio_out(&[2, 2]),
            text("two"),
            end
        ]
    );
    p.close().await.unwrap();
}

// (c) interruption

#[tokio::test]
async fn barge_in_drops_audio_until_the_next_response_created() {
    let mock = start(|mut ws| async move {
        handshake(&mut ws).await;
        // speech_started with no active response: not an interruption.
        send(&mut ws, ev("input_audio_buffer.speech_started", json!({}))).await;
        send(&mut ws, ev("response.created", json!({}))).await;
        send(&mut ws, delta(&[1, 1])).await;
        send(&mut ws, ev("input_audio_buffer.speech_started", json!({}))).await;
        send(&mut ws, delta(&[2, 2])).await; // before the next response.created: dropped
        send(&mut ws, ev("response.done", json!({"status": "cancelled"}))).await;
        send(&mut ws, delta(&[3, 3])).await; // still dropped
        send(&mut ws, ev("response.created", json!({}))).await;
        send(&mut ws, delta(&[4, 4])).await;
        send(&mut ws, ev("response.done", json!({"status": "completed"}))).await;
        let _ = ws.next().await;
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    let mut got = Vec::new();
    for _ in 0..5 {
        got.push(next(&p).await);
    }
    assert_eq!(
        got,
        vec![
            audio_out(&[1, 1]),
            S2sOutput::Interrupted { output_index: None },
            S2sOutput::ResponseEnd {
                status: "cancelled".into()
            },
            audio_out(&[4, 4]),
            S2sOutput::ResponseEnd {
                status: "completed".into()
            },
        ]
    );
    p.close().await.unwrap();
}

// (d) tool round trip

fn tool_call(delegation: &str, call: &str, name: &str, args: &str) -> Value {
    ev(
        "delegation.tool_call",
        json!({"delegation_id": delegation, "call_id": call, "name": name, "arguments": args}),
    )
}

#[tokio::test]
async fn two_tool_calls_answered_out_of_order_go_out_in_arrival_order_then_one_response_create() {
    let (frames, behave) = {
        let frames = Arc::new(Mutex::new(Vec::new()));
        let f = frames.clone();
        let behave = move |mut ws: Ws| {
            let f = f.clone();
            Box::pin(async move {
                handshake(&mut ws).await;
                send(
                    &mut ws,
                    tool_call("d1", "c1", "get_time", "{\"tz\":\"utc\"}"),
                )
                .await;
                send(&mut ws, tool_call("d1", "c2", "get_date", "{}")).await;
                send(
                    &mut ws,
                    ev("delegation.response.done", json!({"status": "completed"})),
                )
                .await;
                while let Some(Ok(m)) = ws.next().await {
                    if let Message::Text(t) = m {
                        let v: Value = serde_json::from_str(t.as_str()).unwrap();
                        f.lock().unwrap().push(v);
                    }
                }
            }) as futures_util::future::BoxFuture<'static, ()>
        };
        (frames, behave)
    };
    let mock = start(behave).await;
    let mut c = cfg(&mock.endpoint);
    c.tools = vec![S2sTool {
        name: "get_time".into(),
        description: "t".into(),
        parameters: json!({"type": "object"}),
    }];
    let p = open(&c).await;
    assert_eq!(
        next(&p).await,
        S2sOutput::ToolCall {
            call_id: "c1".into(),
            name: "get_time".into(),
            arguments: "{\"tz\":\"utc\"}".into()
        }
    );
    assert_eq!(
        next(&p).await,
        S2sOutput::ToolCall {
            call_id: "c2".into(),
            name: "get_date".into(),
            arguments: "{}".into()
        }
    );
    // The later call is answered first (as an error): held, nothing goes out.
    p.submit_tool_result("c2", "no calendar", true)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(frames.lock().unwrap().is_empty(), "held answer was sent");
    p.submit_tool_result("c1", "12:00", false).await.unwrap();
    let start = Instant::now();
    while frames.lock().unwrap().len() < 3 {
        assert!(start.elapsed() < BOUND);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(250)).await;
    let sent = frames.lock().unwrap().clone();
    assert_eq!(sent.len(), 3, "exactly one response.create: {sent:?}");
    let (k0, m0) = unwrap_client(&sent[0]);
    assert_eq!(k0, "delegation.item.create");
    assert_eq!(
        m0,
        json!({"type": "delegation.item.create", "item": {
            "type": "function_call_output", "call_id": "c1",
            "output": {"type": "text", "value": "12:00"}}})
    );
    let (k1, m1) = unwrap_client(&sent[1]);
    assert_eq!(k1, "delegation.item.create");
    assert_eq!(
        m1,
        json!({"type": "delegation.item.create", "item": {
            "type": "function_call_output", "call_id": "c2",
            "output": {"type": "text", "value": "error: no calendar"}}})
    );
    let (k2, m2) = unwrap_client(&sent[2]);
    assert_eq!(k2, "delegation.response.create");
    assert_eq!(m2, json!({"type": "delegation.response.create"}));
    p.close().await.unwrap();
}

#[tokio::test]
async fn unknown_and_repeated_call_ids_are_errors() {
    let mock = start(|mut ws| async move {
        handshake(&mut ws).await;
        send(&mut ws, tool_call("d1", "c1", "get_time", "{}")).await;
        while let Some(Ok(_)) = ws.next().await {}
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    assert!(matches!(next(&p).await, S2sOutput::ToolCall { .. }));
    assert!(p.submit_tool_result("nope", "x", false).await.is_err());
    p.submit_tool_result("c1", "ok", false).await.unwrap();
    assert!(p.submit_tool_result("c1", "again", false).await.is_err());
    p.close().await.unwrap();
}

// Delegation step pausing, terminal delegations and the playback tail.

type Frames = Arc<Mutex<Vec<Value>>>;

/// Server that records client frames and sends whatever the test pushes into the returned channel.
fn controlled() -> (
    Frames,
    tokio::sync::mpsc::UnboundedSender<Value>,
    impl Fn(Ws) -> futures_util::future::BoxFuture<'static, ()>,
) {
    let frames: Frames = Arc::new(Mutex::new(Vec::new()));
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let rx = Arc::new(Mutex::new(Some(rx)));
    let f = frames.clone();
    let behave = move |mut ws: Ws| {
        let f = f.clone();
        let rx = rx.lock().unwrap().take();
        Box::pin(async move {
            handshake(&mut ws).await;
            let mut rx = rx.expect("one connection");
            loop {
                tokio::select! {
                    v = rx.recv() => match v {
                        Some(v) => send(&mut ws, v).await,
                        None => break,
                    },
                    m = ws.next() => match m {
                        Some(Ok(Message::Text(t))) => {
                            f.lock().unwrap().push(serde_json::from_str(t.as_str()).unwrap());
                        }
                        Some(Ok(_)) => {}
                        _ => break,
                    },
                }
            }
        }) as futures_util::future::BoxFuture<'static, ()>
    };
    (frames, tx, behave)
}

fn types(frames: &Frames) -> Vec<String> {
    frames
        .lock()
        .unwrap()
        .iter()
        .map(|f| f["type"].as_str().unwrap_or("").to_string())
        .collect()
}

async fn settle() {
    tokio::time::sleep(Duration::from_millis(250)).await;
}

fn done(status: &str, text: Option<&str>) -> Value {
    let mut m = json!({"status": status});
    if let Some(t) = text {
        m["output_text"] = json!(t);
    }
    ev("delegation.response.done", m)
}

#[tokio::test]
async fn response_create_waits_for_delegation_response_done() {
    let (frames, tx, behave) = controlled();
    let mock = start(behave).await;
    let p = open(&cfg(&mock.endpoint)).await;
    tx.send(tool_call("d1", "c1", "get_time", "{}")).unwrap();
    assert!(matches!(next(&p).await, S2sOutput::ToolCall { .. }));
    p.submit_tool_result("c1", "12:00", false).await.unwrap();
    settle().await;
    assert_eq!(
        types(&frames),
        vec!["delegation.item.create"],
        "no create yet"
    );
    tx.send(done("completed", None)).unwrap();
    settle().await;
    assert_eq!(
        types(&frames),
        vec!["delegation.item.create", "delegation.response.create"]
    );
    p.close().await.unwrap();
}

#[tokio::test]
async fn response_done_before_answer_sends_create_after_last_output() {
    let (frames, tx, behave) = controlled();
    let mock = start(behave).await;
    let p = open(&cfg(&mock.endpoint)).await;
    tx.send(tool_call("d1", "c1", "a", "{}")).unwrap();
    tx.send(tool_call("d1", "c2", "b", "{}")).unwrap();
    tx.send(done("completed", None)).unwrap();
    assert!(matches!(next(&p).await, S2sOutput::ToolCall { .. }));
    assert!(matches!(next(&p).await, S2sOutput::ToolCall { .. }));
    p.submit_tool_result("c1", "1", false).await.unwrap();
    settle().await;
    assert_eq!(types(&frames), vec!["delegation.item.create"]);
    p.submit_tool_result("c2", "2", false).await.unwrap();
    settle().await;
    assert_eq!(
        types(&frames),
        vec![
            "delegation.item.create",
            "delegation.item.create",
            "delegation.response.create"
        ]
    );
    p.close().await.unwrap();
}

#[tokio::test]
async fn terminal_delegation_done_sends_no_create() {
    let (frames, tx, behave) = controlled();
    let mock = start(behave).await;
    let p = open(&cfg(&mock.endpoint)).await;
    tx.send(tool_call("d1", "c1", "a", "{}")).unwrap();
    assert!(matches!(next(&p).await, S2sOutput::ToolCall { .. }));
    p.submit_tool_result("c1", "1", false).await.unwrap();
    tx.send(done("failed", None)).unwrap();
    settle().await;
    assert_eq!(types(&frames), vec!["delegation.item.create"]);
    // A later answer-only step with text also sends no create.
    tx.send(done("completed", Some("the answer"))).unwrap();
    settle().await;
    assert_eq!(types(&frames), vec!["delegation.item.create"]);
    p.close().await.unwrap();
}

#[tokio::test]
async fn terminal_delegation_done_cancels_queued_calls() {
    let (frames, tx, behave) = controlled();
    let mock = start(behave).await;
    let p = open(&cfg(&mock.endpoint)).await;
    tx.send(tool_call("d1", "c1", "a", "{}")).unwrap();
    tx.send(tool_call("d1", "c2", "b", "{}")).unwrap();
    tx.send(done("superseded", None)).unwrap();
    assert!(matches!(next(&p).await, S2sOutput::ToolCall { .. }));
    assert!(matches!(next(&p).await, S2sOutput::ToolCall { .. }));
    assert_eq!(
        next(&p).await,
        S2sOutput::ToolCallCancelled {
            call_ids: vec!["c1".into(), "c2".into()]
        }
    );
    assert!(p.submit_tool_result("c1", "x", false).await.is_err());
    settle().await;
    assert!(types(&frames).is_empty(), "{:?}", types(&frames));
    p.close().await.unwrap();
}

#[tokio::test]
async fn speech_started_after_response_done_with_unplayed_audio_interrupts() {
    let (_frames, tx, behave) = controlled();
    let mock = start(behave).await;
    let p = open(&cfg(&mock.endpoint)).await;
    tx.send(ev("response.created", json!({}))).unwrap();
    tx.send(delta(&[1, 1])).unwrap();
    tx.send(ev("response.done", json!({"status": "completed"})))
        .unwrap();
    tx.send(ev("input_audio_buffer.speech_started", json!({})))
        .unwrap();
    tx.send(ev("response.created", json!({}))).unwrap();
    tx.send(delta(&[2, 2])).unwrap();
    let mut got = Vec::new();
    for _ in 0..4 {
        got.push(next(&p).await);
    }
    assert_eq!(
        got,
        vec![
            audio_out(&[1, 1]),
            S2sOutput::ResponseEnd {
                status: "completed".into()
            },
            S2sOutput::Interrupted { output_index: None },
            // No response was active at speech_started, so the next audio is not dropped.
            audio_out(&[2, 2]),
        ]
    );
    p.close().await.unwrap();
}

#[tokio::test]
async fn speech_started_after_playback_done_report_does_not_interrupt() {
    let (_frames, tx, behave) = controlled();
    let mock = start(behave).await;
    let p = open(&cfg(&mock.endpoint)).await;
    tx.send(ev("response.created", json!({}))).unwrap();
    tx.send(delta(&[1, 1])).unwrap();
    tx.send(ev("response.done", json!({"status": "completed"})))
        .unwrap();
    assert_eq!(next(&p).await, audio_out(&[1, 1]));
    assert!(matches!(next(&p).await, S2sOutput::ResponseEnd { .. }));
    p.report_playback(node_webrtc_rust_speech::s2s::PlaybackReport {
        output_index: 0,
        played_ms: 20,
        done: true,
    })
    .await
    .unwrap();
    tx.send(ev("input_audio_buffer.speech_started", json!({})))
        .unwrap();
    tx.send(ev("response.created", json!({}))).unwrap();
    tx.send(delta(&[3, 3])).unwrap();
    // The next output is the new audio: no Interrupted came before it.
    assert_eq!(next(&p).await, audio_out(&[3, 3]));
    p.close().await.unwrap();
}

#[tokio::test]
async fn response_done_without_status_is_unknown() {
    let (_frames, tx, behave) = controlled();
    let mock = start(behave).await;
    let p = open(&cfg(&mock.endpoint)).await;
    tx.send(ev("response.done", json!({}))).unwrap();
    assert_eq!(
        next(&p).await,
        S2sOutput::ResponseEnd {
            status: "unknown".into()
        }
    );
    p.close().await.unwrap();
}

// (e) error mid-response continues; safety_violation

#[tokio::test]
async fn error_mid_response_continues_and_safety_violation_is_non_fatal() {
    let mock = start(|mut ws| async move {
        handshake(&mut ws).await;
        send(&mut ws, ev("response.created", json!({}))).await;
        send(&mut ws, delta(&[1, 1])).await;
        send(
            &mut ws,
            json!({"event_id": "evt_srv", "type": "error", "message": {"type": "error",
                "error": {"type": "rate_limit_error", "message": "slow down",
                          "event_id": "evt_x"}}}),
        )
        .await;
        send(
            &mut ws,
            ev("safety_violation", json!({"violation_type": "RESPONSE"})),
        )
        .await;
        send(&mut ws, delta(&[2, 2])).await;
        send(&mut ws, ev("response.done", json!({"status": "completed"}))).await;
        let _ = ws.next().await;
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    assert_eq!(next(&p).await, audio_out(&[1, 1]));
    assert_eq!(
        next(&p).await,
        S2sOutput::Error {
            code: Some("rate_limit_error".into()),
            message: "slow down".into(),
            fatal: false
        }
    );
    assert_eq!(
        next(&p).await,
        S2sOutput::Error {
            code: Some("safety_violation".into()),
            message: "safety violation: RESPONSE".into(),
            fatal: false
        }
    );
    assert_eq!(next(&p).await, audio_out(&[2, 2]));
    assert!(matches!(next(&p).await, S2sOutput::ResponseEnd { .. }));
    p.close().await.unwrap();
}

// (f) server close mid-response

async fn assert_closed_error(p: &Arc<dyn S2sProvider>) {
    let err = loop {
        match p.push_audio(pcm(&[0, 0])).await {
            Err(e) => break e,
            Ok(()) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    };
    match err {
        SpeechError::Vendor { vendor, message } => {
            assert_eq!(vendor, "meta");
            assert_eq!(message, "meta s2s websocket closed");
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn server_close_mid_response_yields_closed_then_errors() {
    let mock = start(|mut ws| async move {
        handshake(&mut ws).await;
        send(&mut ws, ev("response.created", json!({}))).await;
        send(&mut ws, delta(&[3, 3])).await;
        let _ = ws
            .close(Some(CloseFrame {
                code: CloseCode::Error,
                reason: "server error".into(),
            }))
            .await;
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    assert_eq!(next(&p).await, audio_out(&[3, 3]));
    match next(&p).await {
        S2sOutput::Closed { reason } => assert!(reason.contains("1011"), "{reason}"),
        other => panic!("{other:?}"),
    }
    assert_closed_error(&p).await;
}

#[tokio::test]
async fn close_1013_is_rate_limited() {
    let mock = start(|mut ws| async move {
        handshake(&mut ws).await;
        let _ = ws
            .close(Some(CloseFrame {
                code: CloseCode::Again,
                reason: "slow down".into(),
            }))
            .await;
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    assert_eq!(
        next(&p).await,
        S2sOutput::Closed {
            reason: "rate_limited".into()
        }
    );
    assert_closed_error(&p).await;
}

// (g) close() against a silent server

#[tokio::test]
async fn close_against_a_silent_server_returns_within_the_bound() {
    let mock = start(|mut ws| async move {
        handshake(&mut ws).await;
        // Never answers the client's close.
        tokio::time::sleep(Duration::from_secs(30)).await;
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    let t = Instant::now();
    p.close().await.unwrap();
    assert!(
        t.elapsed() < Duration::from_millis(2500),
        "{:?}",
        t.elapsed()
    );
}

// (h) auth failure without the key in the error

async fn reject_with(status: u16) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            let mut buf = [0u8; 2048];
            let _ = s.read(&mut buf).await;
            let _ = s
                .write_all(
                    format!(
                        "HTTP/1.1 {status} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .await;
        }
    });
    endpoint
}

#[tokio::test]
async fn upgrade_401_is_an_error_without_the_key() {
    let endpoint = reject_with(401).await;
    let c = cfg(&endpoint);
    let p = MetaS2sFactory.create(&c).unwrap();
    let err = p.open(&c).await.unwrap_err().to_string();
    assert!(err.contains("401"), "{err}");
    assert!(!err.contains(KEY), "{err}");
}

#[tokio::test]
async fn handshake_error_event_then_close_1008_fails_open_without_the_key() {
    let mock = start(|mut ws| async move {
        let first = recv(&mut ws).await;
        assert_eq!(first["authorization"]["access_token"], KEY);
        send(
            &mut ws,
            json!({"event_id": "evt_srv", "type": "error", "message": {"type": "error",
                "error": {"type": "invalid_request_error",
                          "message": format!("invalid access token {KEY}"),
                          "event_id": "evt_x"}}}),
        )
        .await;
        let _ = ws
            .close(Some(CloseFrame {
                code: CloseCode::Policy,
                reason: format!("handshake failed for {KEY}").into(),
            }))
            .await;
    })
    .await;
    let c = cfg(&mock.endpoint);
    let p = MetaS2sFactory.create(&c).unwrap();
    let err = p.open(&c).await.unwrap_err().to_string();
    assert!(err.contains("invalid access token"), "{err}");
    assert!(!err.contains(KEY), "{err}");
}

#[tokio::test]
async fn close_before_session_created_is_an_error_with_the_key_scrubbed() {
    let mock = start(|mut ws| async move {
        let _ = recv(&mut ws).await;
        let _ = ws
            .close(Some(CloseFrame {
                code: CloseCode::Policy,
                reason: format!("key {KEY} not valid").into(),
            }))
            .await;
    })
    .await;
    let c = cfg(&mock.endpoint);
    let p = MetaS2sFactory.create(&c).unwrap();
    let err = p.open(&c).await.unwrap_err().to_string();
    assert!(err.contains("not valid"), "{err}");
    assert!(!err.contains(KEY), "{err}");
}

#[tokio::test]
async fn connection_refused_error_does_not_contain_the_key() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let c = cfg(&endpoint);
    let p = MetaS2sFactory.create(&c).unwrap();
    let err = p.open(&c).await.unwrap_err().to_string();
    assert!(!err.contains(KEY), "{err}");
}

// raw events

#[tokio::test]
async fn raw_vendor_events_redact_audio_and_scrub_the_key() {
    let mock = start(|mut ws| async move {
        handshake(&mut ws).await;
        send(&mut ws, ev("response.created", json!({}))).await;
        send(&mut ws, delta(&[7, 7, 7, 7, 7, 7])).await;
        send(
            &mut ws,
            ev(
                "response.output_audio_transcript.done",
                json!({"transcript": format!("my key is {KEY}")}),
            ),
        )
        .await;
        send(
            &mut ws,
            json!({"event_id": "evt_srv", "type": "error", "message": {"type": "error",
                "error": {"type": "invalid_request_error",
                          "message": format!("bad {KEY} here"), "event_id": "evt_x"}}}),
        )
        .await;
        let _ = ws.next().await;
    })
    .await;
    let mut c = cfg(&mock.endpoint);
    c.raw_vendor_events = true;
    let p = open(&c).await;
    let mut raws = Vec::new();
    let mut outs = Vec::new();
    for _ in 0..8 {
        match next(&p).await {
            S2sOutput::VendorEvent { json } => raws.push(json),
            other => outs.push(other),
        }
    }
    assert_eq!(raws.len(), 5, "{raws:?}");
    for r in &raws {
        assert!(!r.contains(KEY), "{r}");
        assert!(!r.contains(&b64(&[7, 7, 7, 7, 7, 7])), "{r}");
    }
    assert!(raws.iter().any(|r| r.contains("<6 bytes>")), "{raws:?}");
    for o in &outs {
        if let S2sOutput::Error { message, .. } = o {
            assert!(!message.contains(KEY), "{message}");
        }
    }
    p.close().await.unwrap();
}

#[test]
fn factory_rejects_unknown_model_other_vendors_and_missing_key() {
    let mut c = S2sSessionConfig::new(S2sVendor::Meta);
    c.api_key = Some(KEY.into());
    c.model = Some("muse-nope".into());
    assert!(MetaS2sFactory.create(&c).is_err());
    let mut c = S2sSessionConfig::new(S2sVendor::Openai);
    c.api_key = Some(KEY.into());
    assert!(MetaS2sFactory.create(&c).is_err());
    let mut c = S2sSessionConfig::new(S2sVendor::Meta);
    c.api_key = Some(KEY.into());
    assert!(MetaS2sFactory.create(&c).is_ok(), "default model");
}
