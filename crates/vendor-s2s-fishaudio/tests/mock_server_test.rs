//! Local mock Fish Audio Realtime server. Guards the handshake (URL, bearer), the exact
//! `session.update` body (`fish.language` only with a language), two turns across a server Ping,
//! barge-in without any client event (one Interrupted per item), the tool-result flow without
//! `response.create`, an error event mid-response, a server close, a bounded `close()`, a 401, a
//! 402 and the voice check.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use node_webrtc_rust_speech::error::SpeechError;
use node_webrtc_rust_speech::realtime_agent::{RealtimeVoiceAgent, RealtimeVoiceAgentConfig};
use node_webrtc_rust_speech::realtime_conversation::{ConversationItem, TextSource};
use node_webrtc_rust_speech::registry::VendorRegistry;
use node_webrtc_rust_speech::s2s::{
    PlaybackReport, S2sFactory, S2sOutput, S2sProvider, S2sSessionConfig, S2sTool, S2sVendor,
};
use node_webrtc_rust_vendor_s2s_fishaudio::FishAudioS2sFactory;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::Message;

const KEY: &str = "test-secret-key";
const MODEL: &str = "realtime-1-mini";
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
    let mut c = S2sSessionConfig::new(S2sVendor::Fishaudio);
    c.model = Some(MODEL.into());
    c.api_key = Some(KEY.into());
    c.endpoint = Some(endpoint.into());
    c.instructions = Some("be brief".into());
    c
}

async fn open(cfg: &S2sSessionConfig) -> Arc<dyn S2sProvider> {
    let p = FishAudioS2sFactory.create(cfg).unwrap();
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

const VOICE: &str = "2321552f1b0d4120b89e59a108bfa9d7";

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

    let mut c = cfg(&mock.endpoint);
    c.user_transcripts = false;
    let p1 = open(&c).await;
    assert!(p1.needs_continuous_input());
    assert_eq!(p1.input_format().sample_rate, 24000);
    let mut full = cfg(&mock.endpoint);
    full.voice = Some(VOICE.into());
    full.language = Some("en".into());
    full.user_transcripts = true;
    full.tools = vec![S2sTool {
        name: "lookup".into(),
        description: "Look it up".into(),
        parameters: json!({"type": "object", "properties": {"q": {"type": "string"}}}),
    }];
    let _p2 = open(&full).await;
    let mut no_lang = cfg(&mock.endpoint);
    no_lang.user_transcripts = true;
    let _p3 = open(&no_lang).await;
    let started = Instant::now();
    while updates.lock().unwrap().len() < 3 {
        assert!(started.elapsed() < BOUND, "updates not seen");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    {
        let seen = mock.seen.lock().unwrap();
        assert!(seen
            .uris
            .iter()
            .all(|u| u == "/v1/realtime?model=realtime-1-mini"));
        assert!(seen
            .authorization
            .iter()
            .all(|a| a == "Bearer test-secret-key"));
    }
    let input = |transcription: Option<Value>| {
        let mut i = json!({"format": {"type": "audio/pcm", "rate": 24000},
               "turn_detection": {"type": "semantic_vad", "create_response": true,
                                  "interrupt_response": true}});
        if let Some(t) = transcription {
            i["transcription"] = t;
        }
        i
    };
    let updates = updates.lock().unwrap();
    // No language and no tools: no `fish` object, no `transcription`, no `tools`, no voice.
    let plain = json!({"type": "session.update", "session": {
        "type": "realtime", "instructions": "be brief",
        "audio": {"input": input(None)}}});
    let with_all = json!({"type": "session.update", "session": {
        "type": "realtime", "instructions": "be brief",
        "tools": [{"type": "function", "name": "lookup", "description": "Look it up",
                   "parameters": {"type": "object", "properties": {"q": {"type": "string"}}}}],
        "audio": {"input": input(Some(json!({"language": "en"}))),
                  "output": {"voice": VOICE}},
        "fish": {"language": "en"}}});
    assert!(
        updates.contains(&plain),
        "plain update missing: {updates:?}"
    );
    assert!(
        updates.contains(&with_all),
        "full update missing: {updates:?}"
    );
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
            send(&mut ws, done("completed")).await;
            ws.send(Message::Ping(vec![1].into())).await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    for (i, word) in ["Hello", "World"].into_iter().enumerate() {
        assert!(matches!(next(&p).await, S2sOutput::Audio { pcm, .. } if pcm[0] == i as u8));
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
    }
}

#[tokio::test]
async fn barge_in_interrupts_once_sends_no_client_event_and_cancelled_ends_the_response() {
    let frames: Arc<Mutex<Vec<Value>>> = Arc::default();
    let f = frames.clone();
    let mock = start(move |mut ws| {
        let f = f.clone();
        async move {
            handshake(&mut ws).await;
            send(&mut ws, audio("", 0, &vec![9u8; 400 * 48])).await;
            for at in [900, 950] {
                send(
                    &mut ws,
                    json!({"type": "input_audio_buffer.speech_started",
                           "item_id": "u1", "audio_start_ms": at}),
                )
                .await;
            }
            send(&mut ws, json!({"type": "response.done", "response":
                {"status": "cancelled", "status_details": {"type": "cancelled", "reason": "turn_detected"}}}))
                .await;
            while let Ok(Some(Ok(Message::Text(t)))) =
                tokio::time::timeout(Duration::from_millis(1200), ws.next()).await
            {
                f.lock()
                    .unwrap()
                    .push(serde_json::from_str(t.as_str()).unwrap());
            }
        }
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    assert!(matches!(next(&p).await, S2sOutput::Audio { .. }));
    assert_eq!(
        next(&p).await,
        S2sOutput::Interrupted {
            output_index: Some(0)
        }
    );
    // The second speech_started produced no second Interrupted: the next output is the end.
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
    assert!(p
        .next_output(Duration::from_millis(300))
        .await
        .unwrap()
        .is_none());
    tokio::time::sleep(Duration::from_millis(1500)).await;
    // `conversation.item.truncate` has no effect on Fish, so it is never sent.
    let frames = frames.lock().unwrap();
    assert!(
        frames
            .iter()
            .all(|f| f["type"] == "input_audio_buffer.append"),
        "unexpected client frames: {frames:?}"
    );
}

#[tokio::test]
async fn tool_call_result_sends_only_function_call_output() {
    let got: Arc<Mutex<Vec<Value>>> = Arc::default();
    let g = got.clone();
    let mock = start(move |mut ws| {
        let g = g.clone();
        async move {
            handshake(&mut ws).await;
            send(
                &mut ws,
                json!({"type": "response.function_call_arguments.done", "call_id": "call_1",
                       "name": "lookup", "arguments": "{\"q\":\"x\"}"}),
            )
            .await;
            send(&mut ws, done("completed")).await;
            let first = recv(&mut ws).await;
            g.lock().unwrap().push(first);
            // The agent continues by itself: no response.create is expected.
            if let Ok(Some(Ok(Message::Text(t)))) =
                tokio::time::timeout(Duration::from_millis(500), ws.next()).await
            {
                g.lock()
                    .unwrap()
                    .push(serde_json::from_str(t.as_str()).unwrap());
            }
            send(&mut ws, audio("", 0, &[5, 6])).await;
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
    assert!(matches!(next(&p).await, S2sOutput::ResponseEnd { .. }));
    p.submit_tool_result("call_1", "{\"a\":1}", false)
        .await
        .unwrap();
    assert!(matches!(next(&p).await, S2sOutput::Audio { .. }));
    assert!(matches!(next(&p).await, S2sOutput::ResponseEnd { .. }));
    let got = got.lock().unwrap();
    assert_eq!(
        *got,
        vec![json!({"type": "conversation.item.create",
                    "item": {"type": "function_call_output", "call_id": "call_1",
                             "output": "{\"a\":1}"}})]
    );
}

#[tokio::test]
async fn error_event_mid_response_is_reported_and_the_loop_continues() {
    let mock = start(|mut ws| async move {
        handshake(&mut ws).await;
        send(&mut ws, audio("", 0, &[1, 2])).await;
        send(
            &mut ws,
            json!({"type": "error", "event_id": "e9",
                   "error": {"type": "invalid_request_error", "code": "bad", "message": "nope"}}),
        )
        .await;
        send(&mut ws, audio("", 0, &[3, 4])).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    assert!(matches!(next(&p).await, S2sOutput::Audio { .. }));
    assert_eq!(
        next(&p).await,
        S2sOutput::Error {
            code: Some("bad".into()),
            message: "nope".into(),
            fatal: false
        }
    );
    assert!(matches!(next(&p).await, S2sOutput::Audio { .. }));
}

#[tokio::test]
async fn server_close_mid_response_yields_closed_then_errors() {
    let mock = start(|mut ws| async move {
        handshake(&mut ws).await;
        send(&mut ws, audio("", 0, &[1, 2])).await;
        let _ = ws
            .send(Message::Close(Some(CloseFrame {
                code: CloseCode::Restart,
                reason: "restart".into(),
            })))
            .await;
        tokio::time::sleep(Duration::from_millis(500)).await;
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    assert!(matches!(next(&p).await, S2sOutput::Audio { .. }));
    match next(&p).await {
        S2sOutput::Closed { reason } => assert!(reason.starts_with("1012"), "{reason}"),
        other => panic!("expected Closed, got {other:?}"),
    }
    let err = p.push_audio(pcm(&[0, 0])).await.unwrap_err().to_string();
    assert!(err.contains("fishaudio s2s websocket closed"), "{err}");
}

#[tokio::test]
async fn close_against_a_silent_server_returns_within_the_bound() {
    let mock = start(|mut ws| async move {
        handshake(&mut ws).await;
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

/// Serves an upgrade rejection with `status`.
#[allow(clippy::result_large_err)] // the handshake callback signature is fixed by tungstenite
async fn reject_with(status: tokio_tungstenite::tungstenite::http::StatusCode) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let _ = tokio_tungstenite::accept_hdr_async(stream, move |_req: &_, _resp| {
                    let mut r = tokio_tungstenite::tungstenite::http::Response::new(Some(
                        "denied".to_string(),
                    ));
                    *r.status_mut() = status;
                    Err(r)
                })
                .await;
            });
        }
    });
    let c = cfg(&endpoint);
    let p = FishAudioS2sFactory.create(&c).unwrap();
    p.open(&c).await.unwrap_err().to_string()
}

#[tokio::test]
async fn upgrade_401_is_an_error_without_the_key() {
    let err = reject_with(tokio_tungstenite::tungstenite::http::StatusCode::UNAUTHORIZED).await;
    assert!(err.contains("401"), "{err}");
    assert!(!err.contains(KEY), "{err}");
}

#[tokio::test]
async fn upgrade_402_maps_to_the_billing_message() {
    let err = reject_with(tokio_tungstenite::tungstenite::http::StatusCode::PAYMENT_REQUIRED).await;
    assert!(
        err.contains("fishaudio")
            && err.contains("HTTP 402 Not enough API credit (billing, not a code bug)"),
        "{err}"
    );
    assert!(!err.contains(KEY), "{err}");
}

#[test]
fn factory_rejects_non_hex_voice_unknown_model_and_other_vendors() {
    let mut c = S2sSessionConfig::new(S2sVendor::Fishaudio);
    c.api_key = Some(KEY.into());
    assert!(FishAudioS2sFactory.create(&c).is_ok());
    c.voice = Some("Reese".into());
    assert!(matches!(
        FishAudioS2sFactory.create(&c),
        Err(SpeechError::Config(_))
    ));
    c.voice = Some("2321552F1B0D4120B89E59A108BFA9D7".into());
    assert!(FishAudioS2sFactory.create(&c).is_err());
    c.voice = Some(VOICE.into());
    assert!(FishAudioS2sFactory.create(&c).is_ok());
    c.model = Some("realtime-9".into());
    assert!(FishAudioS2sFactory.create(&c).is_err());
    c.model = None;
    c.vendor = S2sVendor::Openai;
    assert!(FishAudioS2sFactory.create(&c).is_err());
}

/// The transcription of the question runs next to the response, so its text can arrive between the
/// audio of the answer: still one user item per question.
#[tokio::test]
async fn late_user_transcript_gives_one_item_per_question() {
    let mock = start(|mut ws| async move {
        handshake(&mut ws).await;
        for (question, answer) in [("what time", "Noon."), ("which day", "Monday.")] {
            let (first, second) = question.split_at(4);
            let user = |delta: &str| {
                json!({"type": "conversation.item.input_audio_transcription.delta",
                       "item_id": question, "delta": delta})
            };
            let chunk = audio(answer, 0, &[1; 1920]);
            for v in [
                chunk.clone(),
                user(first),
                chunk.clone(),
                user(second),
                chunk.clone(),
                json!({"type": "conversation.item.input_audio_transcription.completed",
                       "item_id": question, "transcript": question}),
                chunk,
                json!({"type": "response.output_audio_transcript.done", "transcript": answer}),
                done("completed"),
            ] {
                send(&mut ws, v).await;
            }
        }
        while let Some(Ok(_)) = ws.next().await {}
    })
    .await;
    let mut registry = VendorRegistry::new();
    registry.register_s2s(S2sVendor::Fishaudio, Arc::new(FishAudioS2sFactory));
    let agent = RealtimeVoiceAgent::new(
        RealtimeVoiceAgentConfig::new(cfg(&mock.endpoint)),
        Arc::new(registry),
    );
    agent.attach(Arc::new(|_, _| Ok(())));
    agent.start().await.unwrap();
    let texts = |want_user: bool| -> Vec<(String, TextSource)> {
        agent
            .conversation()
            .into_iter()
            .filter_map(|i| match i {
                ConversationItem::User {
                    text, text_source, ..
                } if want_user => Some((text, text_source)),
                ConversationItem::Agent {
                    text, text_source, ..
                } if !want_user => Some((text, text_source)),
                _ => None,
            })
            .collect()
    };
    let started = Instant::now();
    while !texts(false).iter().any(|(t, _)| t == "Monday.") {
        assert!(started.elapsed() < BOUND, "no second answer in time");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let finals = |t: [&str; 2]| t.map(|t| (t.to_string(), TextSource::VendorFinal));
    assert_eq!(texts(true), finals(["what time", "which day"]));
    assert_eq!(texts(false), finals(["Noon.", "Monday."]));
    agent.stop().await.unwrap();
}
