//! Local mock Gemini servers for both protocols.
//!
//! Bidi (`gemini-live-1`): URL with the `?key=` parameter and no auth header, the exact `setup`
//! body, `setupComplete`, audio frames, the ordered mapping of `serverContent`, tool calls and
//! responses, `toolCallCancellation`, `goAway`, a server close, a bounded `close()`, a 401 and a
//! close before setup. Interactions (`gemini-live-duplex-1`): the `x-goog-api-key` header (key never
//! in the URL), the exact `interaction.create` frame, `events` batches, transcripts by source, tool
//! calls and `function_result`, reconnection and completion events, `interaction.cancel` on close,
//! and the agent gap filler keeping `input.audio.append` flowing while inbound stalls. The key must
//! never show up in an error message.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use node_webrtc_rust_speech::error::SpeechError;
use node_webrtc_rust_speech::realtime_agent::{RealtimeVoiceAgent, RealtimeVoiceAgentConfig};
use node_webrtc_rust_speech::realtime_conversation::{ConversationItem, TextSource};
use node_webrtc_rust_speech::realtime_events::RealtimeEventKind;
use node_webrtc_rust_speech::registry::VendorRegistry;
use node_webrtc_rust_speech::s2s::{
    S2sFactory, S2sOutput, S2sProvider, S2sSessionConfig, S2sTool, S2sVendor,
};
use node_webrtc_rust_vendor_s2s_gemini::GeminiS2sFactory;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::Message;

const KEY: &str = "test-secret-key";
const BIDI: &str = "gemini-live-1";
const DUPLEX: &str = "gemini-live-duplex-1";
const BOUND: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Seen {
    uris: Vec<String>,
    api_key_header: Vec<String>,
    authorization: Vec<String>,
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
                        if let Some(v) = req.headers().get("x-goog-api-key") {
                            s.api_key_header
                                .push(v.to_str().unwrap_or_default().to_string());
                        }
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

fn cfg(endpoint: &str, model: &str) -> S2sSessionConfig {
    let mut c = S2sSessionConfig::new(S2sVendor::Gemini);
    c.model = Some(model.into());
    c.api_key = Some(KEY.into());
    c.endpoint = Some(endpoint.into());
    c.instructions = Some("be brief".into());
    c
}

/// JSON Schema as agents declare it: closed objects, an enum, and properties named like schema
/// keywords.
fn tool_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "title": {"type": "string", "description": "City"},
            "format": {"type": "string", "enum": ["12h", "24h"]},
            "options": {
                "type": "object",
                "properties": {"additionalProperties": {"type": "boolean"}},
                "additionalProperties": false
            }
        },
        "required": ["title"],
        "additionalProperties": false
    })
}

async fn open(cfg: &S2sSessionConfig) -> Arc<dyn S2sProvider> {
    let p = GeminiS2sFactory.create(cfg).unwrap();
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

/// Reads the Bidi `setup` frame, answers `setupComplete`, returns the setup frame.
async fn bidi_handshake(ws: &mut Ws) -> Value {
    let setup = recv(ws).await;
    send(ws, json!({"setupComplete": {}})).await;
    setup
}

/// Reads the `interaction.create` frame, answers `interaction.created`, returns the create frame.
async fn duplex_handshake(ws: &mut Ws) -> Value {
    let create = recv(ws).await;
    send(
        ws,
        json!({"event_type": "interaction.created", "interaction_id": "int_1"}),
    )
    .await;
    create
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

// ---------------------------------------------------------------- Bidi

#[tokio::test]
async fn bidi_handshake_url_key_and_setup_body() {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let tx = Arc::new(Mutex::new(Some(tx)));
    let mock = start(move |mut ws| {
        let tx = tx.clone();
        async move {
            let setup = bidi_handshake(&mut ws).await;
            if let Some(tx) = tx.lock().unwrap().take() {
                let _ = tx.send(setup);
            }
            let _ = ws.next().await;
        }
    })
    .await;
    let mut c = cfg(&mock.endpoint, BIDI);
    c.voice = Some("Puck".into());
    c.language = Some("en-US".into());
    c.tools = vec![S2sTool {
        name: "get_time".into(),
        description: "Returns the time".into(),
        parameters: tool_schema(),
    }];
    let p = open(&c).await;
    let setup = rx.await.unwrap();
    assert_eq!(
        setup,
        json!({"setup": {
            "model": "models/gemini-live-1",
            "generationConfig": {
                "responseModalities": ["AUDIO"],
                "speechConfig": {
                    "voiceConfig": {"prebuiltVoiceConfig": {"voiceName": "Puck"}},
                    "languageCode": "en-US"
                }
            },
            "systemInstruction": {"parts": [{"text": "be brief"}]},
            "tools": [{"functionDeclarations": [{
                "name": "get_time", "description": "Returns the time",
                "parametersJsonSchema": tool_schema()}]}],
            "inputAudioTranscription": {},
            "outputAudioTranscription": {}
        }})
    );
    {
        let s = mock.seen.lock().unwrap();
        assert_eq!(s.uris.len(), 1);
        assert_eq!(
            s.uris[0],
            format!(
                "/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent?key={KEY}"
            )
        );
        assert!(s.authorization.is_empty() && s.api_key_header.is_empty());
    }
    assert_eq!(p.input_format().sample_rate, 16000);
    assert!(p.needs_continuous_input());
    assert!(p.emits_response_end());
    assert!(!p.emits_transcript_finals());
    p.close().await.unwrap();
}

#[tokio::test]
async fn bidi_setup_without_voice_has_no_speech_config() {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let tx = Arc::new(Mutex::new(Some(tx)));
    let mock = start(move |mut ws| {
        let tx = tx.clone();
        async move {
            let setup = bidi_handshake(&mut ws).await;
            if let Some(tx) = tx.lock().unwrap().take() {
                let _ = tx.send(setup);
            }
            let _ = ws.next().await;
        }
    })
    .await;
    let mut c = cfg(&mock.endpoint, BIDI);
    c.user_transcripts = false;
    let p = open(&c).await;
    let setup = rx.await.unwrap();
    assert_eq!(
        setup["setup"]["generationConfig"],
        json!({"responseModalities": ["AUDIO"]})
    );
    assert!(setup["setup"].get("tools").is_none());
    assert!(setup["setup"].get("inputAudioTranscription").is_none());
    p.close().await.unwrap();
}

#[tokio::test]
async fn bidi_audio_in_and_server_content_out_in_order() {
    let mock = start(|mut ws| async move {
        bidi_handshake(&mut ws).await;
        let frame = recv(&mut ws).await;
        assert_eq!(
            frame,
            json!({"realtimeInput": {"audio": {
                "data": b64(&[1, 2, 3, 4]), "mimeType": "audio/pcm;rate=16000"}}})
        );
        send(
            &mut ws,
            json!({"serverContent": {
                "modelTurn": {"parts": [{"inlineData": {
                    "data": b64(&[9, 8, 7, 6]), "mimeType": "audio/pcm;rate=24000"}}]},
                "inputTranscription": {"text": "hel"},
                "outputTranscription": {"text": "hi"}}}),
        )
        .await;
        send(
            &mut ws,
            json!({"serverContent": {"outputTranscription": {"text": " there"}}}),
        )
        .await;
        send(&mut ws, json!({"serverContent": {"turnComplete": true}})).await;
        send(&mut ws, json!({"usageMetadata": {"totalTokenCount": 7}})).await;
        let _ = ws.next().await;
    })
    .await;
    let p = open(&cfg(&mock.endpoint, BIDI)).await;
    p.push_audio(pcm(&[1, 2, 3, 4])).await.unwrap();
    assert_eq!(
        next(&p).await,
        S2sOutput::Audio {
            pcm: pcm(&[9, 8, 7, 6]),
            sample_rate: 24000,
            output_index: None
        }
    );
    assert_eq!(
        next(&p).await,
        S2sOutput::UserTranscript {
            text: "hel".into(),
            is_final: false
        }
    );
    assert_eq!(
        next(&p).await,
        S2sOutput::AgentTranscript {
            text: "hi".into(),
            is_final: false
        }
    );
    assert_eq!(
        next(&p).await,
        S2sOutput::AgentTranscript {
            text: " there".into(),
            is_final: false
        }
    );
    assert_eq!(
        next(&p).await,
        S2sOutput::ResponseEnd {
            status: "completed".into()
        }
    );
    match next(&p).await {
        S2sOutput::Usage { json } => assert!(json.contains("totalTokenCount")),
        other => panic!("{other:?}"),
    }
    p.close().await.unwrap();
}

#[tokio::test]
async fn bidi_interrupted_and_go_away() {
    let mock = start(|mut ws| async move {
        bidi_handshake(&mut ws).await;
        send(&mut ws, json!({"serverContent": {"interrupted": true}})).await;
        send(&mut ws, json!({"goAway": {"timeLeft": "50s"}})).await;
        let _ = ws.next().await;
    })
    .await;
    let p = open(&cfg(&mock.endpoint, BIDI)).await;
    assert_eq!(
        next(&p).await,
        S2sOutput::Interrupted { output_index: None }
    );
    match next(&p).await {
        S2sOutput::Error {
            code,
            message,
            fatal,
        } => {
            assert_eq!(code.as_deref(), Some("go_away"));
            assert!(message.contains("50s"));
            assert!(!fatal);
        }
        other => panic!("{other:?}"),
    }
    p.close().await.unwrap();
}

#[tokio::test]
async fn bidi_tool_call_response_and_cancellation() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mock = start(move |mut ws| {
        let tx = tx.clone();
        async move {
            bidi_handshake(&mut ws).await;
            send(
                &mut ws,
                json!({"toolCall": {"functionCalls": [
                    {"id": "c1", "name": "get_time", "args": {"tz": "utc"}},
                    {"id": "c2", "name": "lookup", "args": {}},
                    {"id": "c3", "name": "boom", "args": {}}]}}),
            )
            .await;
            for _ in 0..3 {
                tx.send(recv(&mut ws).await).unwrap();
            }
            send(&mut ws, json!({"toolCallCancellation": {"ids": ["c9"]}})).await;
            let _ = ws.next().await;
        }
    })
    .await;
    let p = open(&cfg(&mock.endpoint, BIDI)).await;
    for (id, name, args) in [
        ("c1", "get_time", "{\"tz\":\"utc\"}"),
        ("c2", "lookup", "{}"),
        ("c3", "boom", "{}"),
    ] {
        assert_eq!(
            next(&p).await,
            S2sOutput::ToolCall {
                call_id: id.into(),
                name: name.into(),
                arguments: args.into()
            }
        );
    }
    p.submit_tool_result("c1", "{\"time\":\"12:00\"}", false)
        .await
        .unwrap();
    p.submit_tool_result("c2", "plain text", false)
        .await
        .unwrap();
    p.submit_tool_result("c3", "it broke", true).await.unwrap();
    let r1 = rx.recv().await.unwrap();
    assert_eq!(
        r1,
        json!({"toolResponse": {"functionResponses": [
            {"id": "c1", "name": "get_time", "response": {"time": "12:00"}}]}})
    );
    let r2 = rx.recv().await.unwrap();
    assert_eq!(
        r2["toolResponse"]["functionResponses"][0]["response"],
        json!({"output": "plain text"})
    );
    let r3 = rx.recv().await.unwrap();
    assert_eq!(
        r3["toolResponse"]["functionResponses"][0]["response"],
        json!({"error": "it broke"})
    );
    assert_eq!(
        next(&p).await,
        S2sOutput::ToolCallCancelled {
            call_ids: vec!["c9".into()]
        }
    );
    // Answered and unknown ids are rejected.
    assert!(p.submit_tool_result("c1", "x", false).await.is_err());
    assert!(p.submit_tool_result("nope", "x", false).await.is_err());
    p.close().await.unwrap();
}

#[tokio::test]
async fn bidi_server_close_yields_closed_then_errors_without_the_key() {
    let mock = start(|mut ws| async move {
        bidi_handshake(&mut ws).await;
        let _ = ws
            .close(Some(CloseFrame {
                code: CloseCode::Policy,
                reason: "inactive for 120s".into(),
            }))
            .await;
    })
    .await;
    let p = open(&cfg(&mock.endpoint, BIDI)).await;
    match next(&p).await {
        S2sOutput::Closed { reason } => assert!(reason.contains("1008"), "{reason}"),
        other => panic!("{other:?}"),
    }
    let err = loop {
        match p.push_audio(pcm(&[0, 0])).await {
            Err(e) => break e,
            Ok(()) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    };
    match err {
        SpeechError::Vendor { vendor, message } => {
            assert_eq!(vendor, "gemini");
            assert_eq!(message, "gemini s2s websocket closed");
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn close_against_a_silent_server_returns_within_the_bound() {
    for model in [BIDI, DUPLEX] {
        let mock = start(move |mut ws| async move {
            if model == BIDI {
                bidi_handshake(&mut ws).await;
            } else {
                duplex_handshake(&mut ws).await;
            }
            // Never answers the client's close.
            tokio::time::sleep(Duration::from_secs(30)).await;
        })
        .await;
        let p = open(&cfg(&mock.endpoint, model)).await;
        let t = Instant::now();
        p.close().await.unwrap();
        assert!(t.elapsed() < Duration::from_millis(2500), "{model}");
    }
}

async fn reject_with(status: tokio_tungstenite::tungstenite::http::StatusCode) -> String {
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
                        "HTTP/1.1 {} {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        status.as_u16(),
                        status.canonical_reason().unwrap_or("")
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
    for model in [BIDI, DUPLEX] {
        let endpoint =
            reject_with(tokio_tungstenite::tungstenite::http::StatusCode::UNAUTHORIZED).await;
        let c = cfg(&endpoint, model);
        let p = GeminiS2sFactory.create(&c).unwrap();
        let err = p.open(&c).await.unwrap_err().to_string();
        assert!(err.contains("401"), "{err}");
        assert!(!err.contains(KEY), "{err}");
    }
}

#[tokio::test]
async fn connection_refused_error_does_not_contain_the_key_or_url() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let c = cfg(&endpoint, BIDI);
    let p = GeminiS2sFactory.create(&c).unwrap();
    let err = p.open(&c).await.unwrap_err().to_string();
    assert!(!err.contains(KEY) && !err.contains("key="), "{err}");
}

#[tokio::test]
async fn close_before_setup_complete_is_an_error_with_the_key_scrubbed() {
    let mock = start(|mut ws| async move {
        let _ = recv(&mut ws).await;
        let _ = ws
            .close(Some(CloseFrame {
                code: CloseCode::Policy,
                reason: format!("API key {KEY} not valid").into(),
            }))
            .await;
    })
    .await;
    let c = cfg(&mock.endpoint, BIDI);
    let p = GeminiS2sFactory.create(&c).unwrap();
    let err = p.open(&c).await.unwrap_err().to_string();
    assert!(err.contains("not valid"), "{err}");
    assert!(!err.contains(KEY), "{err}");
}

#[tokio::test]
async fn raw_vendor_events_redact_audio_and_never_carry_the_key() {
    let mock = start(|mut ws| async move {
        bidi_handshake(&mut ws).await;
        send(
            &mut ws,
            json!({"serverContent": {"modelTurn": {"parts": [{"inlineData": {
                "data": b64(&[1, 2, 3, 4, 5, 6]), "mimeType": "audio/pcm;rate=24000"}}]}}}),
        )
        .await;
        let _ = ws.next().await;
    })
    .await;
    let mut c = cfg(&mock.endpoint, BIDI);
    c.raw_vendor_events = true;
    let p = open(&c).await;
    let mut raws = Vec::new();
    for _ in 0..2 {
        if let S2sOutput::VendorEvent { json } = next(&p).await {
            raws.push(json);
        }
    }
    let all = raws.join("\n");
    assert!(all.contains("<6 bytes>"), "{all}");
    assert!(!all.contains(&b64(&[1, 2, 3, 4, 5, 6])) && !all.contains(KEY));
    p.close().await.unwrap();
}

#[tokio::test]
async fn bidi_two_turns_with_ping_between() {
    let mock = start(|mut ws| async move {
        bidi_handshake(&mut ws).await;
        send(
            &mut ws,
            json!({"serverContent": {
                "modelTurn": {"parts": [{"inlineData": {"data": b64(&[1, 1]), "mimeType": "audio/pcm;rate=24000"}}]},
                "outputTranscription": {"text": "one"}}}),
        )
        .await;
        send(&mut ws, json!({"serverContent": {"turnComplete": true}})).await;
        ws.send(Message::Ping(vec![1, 2].into())).await.unwrap();
        send(
            &mut ws,
            json!({"serverContent": {
                "modelTurn": {"parts": [{"inlineData": {"data": b64(&[2, 2]), "mimeType": "audio/pcm;rate=24000"}}]},
                "outputTranscription": {"text": "two"}}}),
        )
        .await;
        send(&mut ws, json!({"serverContent": {"turnComplete": true}})).await;
        while let Some(Ok(_)) = ws.next().await {}
    })
    .await;
    let p = open(&cfg(&mock.endpoint, BIDI)).await;
    let mut got = Vec::new();
    for _ in 0..6 {
        got.push(next(&p).await);
    }
    let audio = |b: &[u8]| S2sOutput::Audio {
        pcm: pcm(b),
        sample_rate: 24000,
        output_index: None,
    };
    let text = |t: &str| S2sOutput::AgentTranscript {
        text: t.into(),
        is_final: false,
    };
    let end = S2sOutput::ResponseEnd {
        status: "completed".into(),
    };
    assert_eq!(
        got,
        vec![
            audio(&[1, 1]),
            text("one"),
            end.clone(),
            audio(&[2, 2]),
            text("two"),
            end
        ]
    );
    p.close().await.unwrap();
}

#[tokio::test]
async fn bidi_server_close_mid_response() {
    let mock = start(|mut ws| async move {
        bidi_handshake(&mut ws).await;
        send(
            &mut ws,
            json!({"serverContent": {"modelTurn": {"parts": [{"inlineData": {
                "data": b64(&[3, 3]), "mimeType": "audio/pcm;rate=24000"}}]}}}),
        )
        .await;
        let _ = ws
            .close(Some(CloseFrame {
                code: CloseCode::Away,
                reason: "bye".into(),
            }))
            .await;
    })
    .await;
    let p = open(&cfg(&mock.endpoint, BIDI)).await;
    assert!(matches!(next(&p).await, S2sOutput::Audio { .. }));
    match next(&p).await {
        S2sOutput::Closed { reason } => assert!(reason.contains("1001"), "{reason}"),
        other => panic!("{other:?}"),
    }
    assert_closed_error(&p).await;
}

/// Waits until `push_audio` reports the closed session and checks the error text.
async fn assert_closed_error(p: &Arc<dyn S2sProvider>) {
    let err = loop {
        match p.push_audio(pcm(&[0, 0])).await {
            Err(e) => break e,
            Ok(()) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    };
    match err {
        SpeechError::Vendor { message, .. } => {
            assert_eq!(message, "gemini s2s websocket closed")
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn raw_vendor_events_scrub_key_in_server_text() {
    let mock = start(|mut ws| async move {
        bidi_handshake(&mut ws).await;
        send(
            &mut ws,
            json!({"error": {"status": "INVALID", "message": format!("bad key {KEY} here")}}),
        )
        .await;
        let _ = ws.next().await;
    })
    .await;
    let mut c = cfg(&mock.endpoint, BIDI);
    c.raw_vendor_events = true;
    let p = open(&c).await;
    let mut seen_raw = false;
    for _ in 0..2 {
        match next(&p).await {
            S2sOutput::VendorEvent { json } => {
                seen_raw = true;
                assert!(!json.contains(KEY), "{json}");
            }
            S2sOutput::Error { message, .. } => assert!(!message.contains(KEY), "{message}"),
            other => panic!("{other:?}"),
        }
    }
    assert!(seen_raw);
    p.close().await.unwrap();
}

// ---------------------------------------------------------------- Live Interactions

#[tokio::test]
async fn duplex_handshake_header_and_create_frame() {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let tx = Arc::new(Mutex::new(Some(tx)));
    let mock = start(move |mut ws| {
        let tx = tx.clone();
        async move {
            let create = duplex_handshake(&mut ws).await;
            if let Some(tx) = tx.lock().unwrap().take() {
                let _ = tx.send(create);
            }
            let _ = ws.next().await;
        }
    })
    .await;
    let mut c = cfg(&mock.endpoint, DUPLEX);
    c.voice = Some("Fola".into());
    c.language = Some("en-US".into());
    c.tools = vec![S2sTool {
        name: "get_time".into(),
        description: "Returns the time".into(),
        parameters: tool_schema(),
    }];
    let p = open(&c).await;
    assert_eq!(
        rx.await.unwrap(),
        json!({
            "event_type": "interaction.create",
            "model": "gemini-live-duplex-1",
            "store": false,
            "system_instruction": "be brief",
            "tools": [{"type": "function", "name": "get_time",
                       "description": "Returns the time",
                       "parameters": tool_schema()}],
            "generation_config": {"speech_config": [{"voice": "Fola", "language": "en-US"}]}
        })
    );
    {
        let s = mock.seen.lock().unwrap();
        assert_eq!(s.uris, vec!["/v1beta/interactions/live".to_string()]);
        assert_eq!(s.api_key_header, vec![KEY.to_string()]);
        assert!(s.authorization.is_empty());
    }
    assert_eq!(p.input_format().sample_rate, 16000);
    assert!(p.needs_continuous_input());
    assert!(!p.emits_response_end());
    assert!(p.emits_transcript_finals());
    p.close().await.unwrap();
}

#[tokio::test]
async fn duplex_events_map_in_order_including_batches() {
    let mock = start(|mut ws| async move {
        duplex_handshake(&mut ws).await;
        let frame = recv(&mut ws).await;
        assert_eq!(
            frame,
            json!({"event_type": "input.audio.append", "data": b64(&[1, 2, 3, 4])})
        );
        send(
            &mut ws,
            json!({"event_type": "output.transcript.start", "transcript_id": "tr_0", "source": "user"}),
        )
        .await;
        send(
            &mut ws,
            json!({"events": [
                {"event_type": "output.transcript.delta", "transcript_id": "tr_0",
                 "text": "hello", "transcription_type": "interim"},
                {"event_type": "output.transcript.stop", "transcript_id": "tr_0"},
                {"event_type": "output.transcript.start", "transcript_id": "tr_1", "source": "model"},
                {"event_type": "output.audio.start", "stream_id": "out_0",
                 "mime_type": "audio/pcm;rate=24000"},
                {"event_type": "output.audio.append", "stream_id": "out_0", "data": b64(&[5, 6])},
                {"event_type": "output.transcript.delta", "transcript_id": "tr_1", "text": "hi"}
            ]}),
        )
        .await;
        send(&mut ws, json!({"event_type": "output.interrupted"})).await;
        send(
            &mut ws,
            json!({"event_type": "interaction.status_update", "interaction_id": "int_1",
                   "status": "in_progress", "usage": {"total_audio_seconds": 3}}),
        )
        .await;
        let _ = ws.next().await;
    })
    .await;
    let p = open(&cfg(&mock.endpoint, DUPLEX)).await;
    p.push_audio(pcm(&[1, 2, 3, 4])).await.unwrap();
    assert_eq!(
        next(&p).await,
        S2sOutput::UserTranscript {
            text: "hello".into(),
            is_final: false
        }
    );
    assert_eq!(
        next(&p).await,
        S2sOutput::Audio {
            pcm: pcm(&[5, 6]),
            sample_rate: 24000,
            output_index: None
        }
    );
    assert_eq!(
        next(&p).await,
        S2sOutput::AgentTranscript {
            text: "hi".into(),
            is_final: false
        }
    );
    assert_eq!(
        next(&p).await,
        S2sOutput::Interrupted { output_index: None }
    );
    match next(&p).await {
        S2sOutput::Usage { json } => assert!(json.contains("total_audio_seconds")),
        other => panic!("{other:?}"),
    }
    p.close().await.unwrap();
}

#[tokio::test]
async fn duplex_tool_call_and_function_result_frames() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mock = start(move |mut ws| {
        let tx = tx.clone();
        async move {
            duplex_handshake(&mut ws).await;
            send(
                &mut ws,
                json!({"event_type": "function_call", "call_id": "c1", "name": "get_time",
                       "arguments": {"tz": "utc"}}),
            )
            .await;
            send(
                &mut ws,
                json!({"event_type": "function_call", "call_id": "c2", "name": "boom",
                       "arguments": {}}),
            )
            .await;
            for _ in 0..2 {
                tx.send(recv(&mut ws).await).unwrap();
            }
            let _ = ws.next().await;
        }
    })
    .await;
    let p = open(&cfg(&mock.endpoint, DUPLEX)).await;
    assert_eq!(
        next(&p).await,
        S2sOutput::ToolCall {
            call_id: "c1".into(),
            name: "get_time".into(),
            arguments: "{\"tz\":\"utc\"}".into()
        }
    );
    assert!(matches!(next(&p).await, S2sOutput::ToolCall { .. }));
    p.submit_tool_result("c1", "{\"time\":\"12:00\"}", false)
        .await
        .unwrap();
    p.submit_tool_result("c2", "it broke", true).await.unwrap();
    assert_eq!(
        rx.recv().await.unwrap(),
        json!({"event_type": "function_result", "call_id": "c1", "name": "get_time",
               "is_error": false, "result": {"time": "12:00"}})
    );
    assert_eq!(
        rx.recv().await.unwrap(),
        json!({"event_type": "function_result", "call_id": "c2", "name": "boom",
               "is_error": true, "result": "it broke"})
    );
    assert!(p.submit_tool_result("c1", "x", false).await.is_err());
    p.close().await.unwrap();
}

#[tokio::test]
async fn duplex_error_reconnection_and_completion_events() {
    let mock = start(|mut ws| async move {
        duplex_handshake(&mut ws).await;
        send(
            &mut ws,
            json!({"event_type": "error", "error": {"code": 429, "message": "slow down"}}),
        )
        .await;
        send(
            &mut ws,
            json!({"event_type": "interaction.requires_reconnection"}),
        )
        .await;
        send(&mut ws, json!({"event_type": "interaction.completed"})).await;
        let _ = ws.next().await;
    })
    .await;
    let p = open(&cfg(&mock.endpoint, DUPLEX)).await;
    assert_eq!(
        next(&p).await,
        S2sOutput::Error {
            code: Some("429".into()),
            message: "slow down".into(),
            fatal: false
        }
    );
    match next(&p).await {
        S2sOutput::Error { code, fatal, .. } => {
            assert_eq!(code.as_deref(), Some("requires_reconnection"));
            assert!(fatal);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        next(&p).await,
        S2sOutput::Closed {
            reason: "completed".into()
        }
    );
}

#[tokio::test]
async fn duplex_error_before_created_fails_open() {
    let mock = start(|mut ws| async move {
        let _ = recv(&mut ws).await;
        send(
            &mut ws,
            json!({"event_type": "error", "error": {"code": "INVALID_ARGUMENT", "message": "bad model"}}),
        )
        .await;
        let _ = ws.next().await;
    })
    .await;
    let c = cfg(&mock.endpoint, DUPLEX);
    let p = GeminiS2sFactory.create(&c).unwrap();
    let err = p.open(&c).await.unwrap_err().to_string();
    assert!(err.contains("bad model") && !err.contains(KEY), "{err}");
}

#[tokio::test]
async fn duplex_close_sends_interaction_cancel() {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let tx = Arc::new(Mutex::new(Some(tx)));
    let mock = start(move |mut ws| {
        let tx = tx.clone();
        async move {
            duplex_handshake(&mut ws).await;
            let frame = recv(&mut ws).await;
            if let Some(tx) = tx.lock().unwrap().take() {
                let _ = tx.send(frame);
            }
            while let Some(Ok(_)) = ws.next().await {}
        }
    })
    .await;
    let p = open(&cfg(&mock.endpoint, DUPLEX)).await;
    p.close().await.unwrap();
    assert_eq!(
        rx.await.unwrap(),
        json!({"event_type": "interaction.cancel"})
    );
}

/// The agent's gap filler keeps `input.audio.append` flowing while inbound audio stalls.
#[tokio::test]
async fn duplex_gap_filler_keeps_sending_while_inbound_stalls() {
    let count = Arc::new(Mutex::new(0usize));
    let c2 = count.clone();
    let mock = start(move |mut ws| {
        let count = c2.clone();
        async move {
            duplex_handshake(&mut ws).await;
            while let Some(Ok(m)) = ws.next().await {
                if let Message::Text(t) = m {
                    let v: Value = serde_json::from_str(t.as_str()).unwrap();
                    if v["event_type"] == "input.audio.append" {
                        *count.lock().unwrap() += 1;
                    }
                }
            }
        }
    })
    .await;
    let mut registry = VendorRegistry::new();
    registry.register_s2s(S2sVendor::Gemini, Arc::new(GeminiS2sFactory));
    let agent = RealtimeVoiceAgent::new(
        RealtimeVoiceAgentConfig::new(cfg(&mock.endpoint, DUPLEX)),
        Arc::new(registry),
    );
    agent.attach(Arc::new(|_: Bytes, _: u32| Ok(())));
    agent.start().await.unwrap();
    // One inbound frame (20 ms, 48 kHz stereo), then nothing for 1 s.
    agent
        .process_inbound_pcm(Bytes::from(vec![0u8; 3840]), 20)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let n = *count.lock().unwrap();
    agent.stop().await.unwrap();
    assert!(n >= 5, "only {n} audio frames reached the server");
}

#[tokio::test]
async fn duplex_two_turns_with_ping_between() {
    let mock = start(|mut ws| async move {
        duplex_handshake(&mut ws).await;
        send(
            &mut ws,
            json!({"event_type": "output.audio.append", "data": b64(&[1, 1])}),
        )
        .await;
        send(
            &mut ws,
            json!({"event_type": "output.transcript.start", "transcript_id": "t1", "source": "model"}),
        )
        .await;
        send(
            &mut ws,
            json!({"event_type": "output.transcript.delta", "transcript_id": "t1", "text": "one"}),
        )
        .await;
        ws.send(Message::Ping(vec![1, 2].into())).await.unwrap();
        send(
            &mut ws,
            json!({"event_type": "output.audio.append", "data": b64(&[2, 2])}),
        )
        .await;
        send(
            &mut ws,
            json!({"event_type": "output.transcript.delta", "transcript_id": "t1", "text": "two"}),
        )
        .await;
        while let Some(Ok(_)) = ws.next().await {}
    })
    .await;
    let p = open(&cfg(&mock.endpoint, DUPLEX)).await;
    let mut got = Vec::new();
    for _ in 0..4 {
        got.push(next(&p).await);
    }
    let audio = |b: &[u8]| S2sOutput::Audio {
        pcm: pcm(b),
        sample_rate: 24000,
        output_index: None,
    };
    let text = |t: &str| S2sOutput::AgentTranscript {
        text: t.into(),
        is_final: false,
    };
    assert_eq!(
        got,
        vec![audio(&[1, 1]), text("one"), audio(&[2, 2]), text("two")]
    );
    p.close().await.unwrap();
}

#[tokio::test]
async fn duplex_server_close_mid_response() {
    let mock = start(|mut ws| async move {
        duplex_handshake(&mut ws).await;
        send(
            &mut ws,
            json!({"event_type": "output.audio.append", "data": b64(&[3, 3])}),
        )
        .await;
        let _ = ws
            .close(Some(CloseFrame {
                code: CloseCode::Away,
                reason: "bye".into(),
            }))
            .await;
    })
    .await;
    let p = open(&cfg(&mock.endpoint, DUPLEX)).await;
    assert!(matches!(next(&p).await, S2sOutput::Audio { .. }));
    match next(&p).await {
        S2sOutput::Closed { reason } => assert!(reason.contains("1001"), "{reason}"),
        other => panic!("{other:?}"),
    }
    assert_closed_error(&p).await;
}

#[tokio::test]
async fn duplex_error_inside_batch_keeps_other_events() {
    let mock = start(|mut ws| async move {
        duplex_handshake(&mut ws).await;
        send(
            &mut ws,
            json!({"events": [
                {"event_type": "function_call", "call_id": "c1", "name": "get_time", "arguments": {}},
                {"event_type": "error", "error": {"code": 400, "message": format!("bad {KEY}")}}
            ]}),
        )
        .await;
        let _ = ws.next().await;
    })
    .await;
    let p = open(&cfg(&mock.endpoint, DUPLEX)).await;
    assert_eq!(
        next(&p).await,
        S2sOutput::ToolCall {
            call_id: "c1".into(),
            name: "get_time".into(),
            arguments: "{}".into()
        }
    );
    match next(&p).await {
        S2sOutput::Error {
            code,
            message,
            fatal,
        } => {
            assert_eq!(code.as_deref(), Some("400"));
            assert!(!message.contains(KEY), "{message}");
            assert!(!fatal);
        }
        other => panic!("{other:?}"),
    }
    p.close().await.unwrap();
}

// ---------------------------------------------------------------- Factory

#[test]
fn factory_rejects_unknown_model_and_other_vendors() {
    let mut c = S2sSessionConfig::new(S2sVendor::Gemini);
    c.api_key = Some(KEY.into());
    c.model = Some("gemini-nope".into());
    assert!(GeminiS2sFactory.create(&c).is_err());
    let mut c = S2sSessionConfig::new(S2sVendor::Openai);
    c.api_key = Some(KEY.into());
    assert!(GeminiS2sFactory.create(&c).is_err());
    let mut c = S2sSessionConfig::new(S2sVendor::Gemini);
    c.api_key = Some(KEY.into());
    assert!(GeminiS2sFactory.create(&c).is_ok(), "default model");
}

/// Runs the frames a mock sends through a `RealtimeVoiceAgent` and returns every transcript final
/// (`U:` / `A:`) in order, up to `Closed` after `stop`. Conversation items are not returned.
async fn finals_of(model: &str, frames: Vec<Value>) -> Vec<String> {
    let duplex = model == DUPLEX;
    let frames = Arc::new(Mutex::new(Some(frames)));
    let mock = start(move |mut ws| {
        let frames = frames.lock().unwrap().take().unwrap();
        async move {
            if duplex {
                duplex_handshake(&mut ws).await;
            } else {
                bidi_handshake(&mut ws).await;
            }
            for f in frames {
                send(&mut ws, f).await;
            }
            while let Some(Ok(_)) = ws.next().await {}
        }
    })
    .await;
    let mut registry = VendorRegistry::new();
    registry.register_s2s(S2sVendor::Gemini, Arc::new(GeminiS2sFactory));
    let agent = RealtimeVoiceAgent::new(
        RealtimeVoiceAgentConfig::new(cfg(&mock.endpoint, model)),
        Arc::new(registry),
    );
    agent.attach(Arc::new(|_, _| Ok(())));
    let mut events = agent.subscribe_events();
    agent.start().await.unwrap();
    tokio::time::sleep(Duration::from_millis(900)).await;
    agent.stop().await.unwrap();
    let mut out = Vec::new();
    while let Ok(ev) = events.try_recv() {
        match (ev.kind, ev.item) {
            (RealtimeEventKind::UserTranscriptFinal, _) => {
                out.push(format!("U:{}", ev.text.unwrap()))
            }
            (RealtimeEventKind::AgentTranscriptFinal, _) => {
                out.push(format!("A:{}", ev.text.unwrap()))
            }
            (RealtimeEventKind::Closed, _) => out.push("closed".into()),
            _ => {}
        }
    }
    out
}

#[tokio::test]
async fn bidi_turn_gets_one_derived_final_per_side() {
    let content = |c: Value| json!({"serverContent": c});
    let got = finals_of(
        BIDI,
        vec![
            content(json!({"inputTranscription": {"text": "what"}})),
            content(json!({"modelTurn": {"parts": [{"inlineData": {
                "mimeType": "audio/pcm;rate=24000", "data": b64(&[1; 4800])}}]}})),
            content(json!({"outputTranscription": {"text": "It is"}})),
            content(json!({"inputTranscription": {"text": " time"}})),
            content(json!({"outputTranscription": {"text": " noon"}})),
            content(json!({"generationComplete": true})),
            content(json!({"turnComplete": true})),
        ],
    )
    .await;
    assert_eq!(got, ["U:what time", "A:It is noon", "closed"]);
}

#[tokio::test]
async fn duplex_transcript_stop_is_the_final() {
    let start = |id: &str, source: &str| json!({"event_type": "output.transcript.start", "transcript_id": id, "source": source});
    let delta = |id: &str, text: &str, kind: &str| json!({"event_type": "output.transcript.delta", "transcript_id": id, "text": text, "transcription_type": kind});
    let stop = |id: &str| json!({"event_type": "output.transcript.stop", "transcript_id": id});
    let got = finals_of(
        DUPLEX,
        vec![
            start("u", "user"),
            start("m", "model"),
            delta("u", "wat", "interim"),
            delta("u", "what", "final"),
            delta("m", "It is", "final"),
            delta("u", " time", "final"),
            stop("u"),
            delta("m", " noon", "final"),
            stop("m"),
            // Nothing but interim text: no final.
            start("x", "user"),
            delta("x", "uh", "interim"),
            stop("x"),
        ],
    )
    .await;
    assert_eq!(got, ["U:what time", "A:It is noon", "closed"]);
}

// ---------------------------------------------------------------- Duplex: end of speech

/// 40 ms of 24 kHz audio, every sample `level`, as the live stream sends it.
fn chunk_40ms(level: i16) -> Vec<u8> {
    level.to_le_bytes().repeat(960)
}

/// Level of the noise that the live stream carries between two answers.
const NOISE: i16 = 60;
const SPEECH: i16 = 3000;

async fn send_audio(ws: &mut Ws, level: i16) {
    send(
        ws,
        json!({"event_type": "output.audio.append", "stream_id": "out_0",
               "data": b64(&chunk_40ms(level))}),
    )
    .await;
}

/// Runs a real agent against a server that never stops sending audio: `(level, ms)` stretches in
/// real time inside one model transcript per stretch of speech, whose stop comes `stop_after_ms`
/// into the silence. Returns the kinds of the speaking events and the agent's conversation texts.
async fn speak(script: &'static [(i16, u64)], stop_after_ms: u64) -> (Vec<String>, Vec<String>) {
    let mock = start(move |mut ws| async move {
        duplex_handshake(&mut ws).await;
        let mut tick = tokio::time::interval(Duration::from_millis(40));
        let mut turn = 0;
        let mut open = false;
        for (level, ms) in script.iter().chain([&(NOISE, 60_000)]) {
            for i in 0..ms / 40 {
                tick.tick().await;
                let id = format!("m{turn}");
                if *level == SPEECH && !open {
                    open = true;
                    for v in [
                        json!({"event_type": "output.transcript.start", "transcript_id": id,
                               "source": "model"}),
                        json!({"event_type": "output.transcript.delta", "transcript_id": id,
                               "text": format!("answer {turn}")}),
                    ] {
                        send(&mut ws, v).await;
                    }
                }
                if *level == NOISE && open && i * 40 >= stop_after_ms {
                    open = false;
                    turn += 1;
                    send(
                        &mut ws,
                        json!({"event_type": "output.transcript.stop", "transcript_id": id}),
                    )
                    .await;
                }
                let frame = json!({"event_type": "output.audio.append", "stream_id": "out_0",
                                   "data": b64(&chunk_40ms(*level))});
                if ws
                    .send(Message::Text(frame.to_string().into()))
                    .await
                    .is_err()
                {
                    return;
                }
            }
        }
    })
    .await;
    let mut registry = VendorRegistry::new();
    registry.register_s2s(S2sVendor::Gemini, Arc::new(GeminiS2sFactory));
    let agent = RealtimeVoiceAgent::new(
        RealtimeVoiceAgentConfig::new(cfg(&mock.endpoint, DUPLEX)),
        Arc::new(registry),
    );
    agent.attach(Arc::new(|_: Bytes, _: u32| Ok(())));
    let mut events = agent.subscribe_events();
    agent.start().await.unwrap();
    let total: u64 = script.iter().map(|(_, ms)| ms).sum();
    let deadline = Instant::now() + Duration::from_millis(total + 1500);
    let mut kinds = Vec::new();
    while Instant::now() < deadline {
        let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(50), events.recv()).await
        else {
            continue;
        };
        if matches!(
            ev.kind,
            RealtimeEventKind::AgentSpeakingStart | RealtimeEventKind::AgentSpeakingEnd
        ) {
            kinds.push(format!("{:?}", ev.kind));
        }
    }
    let texts = agent
        .conversation()
        .into_iter()
        .filter_map(|i| match i {
            ConversationItem::Agent { text, .. } => Some(text),
            _ => None,
        })
        .collect();
    agent.stop().await.unwrap();
    (kinds, texts)
}

const ONE_SPEECH: [&str; 2] = ["AgentSpeakingStart", "AgentSpeakingEnd"];

#[tokio::test]
async fn duplex_continuous_audio_gives_one_start_and_end_per_speech() {
    let (kinds, texts) = speak(
        &[(0, 400), (SPEECH, 400), (NOISE, 2000), (SPEECH, 400)],
        200,
    )
    .await;
    assert_eq!(kinds, [ONE_SPEECH, ONE_SPEECH].concat());
    assert_eq!(texts, ["answer 0", "answer 1"]);
}

#[tokio::test]
async fn duplex_short_pause_stays_inside_one_speech() {
    let (kinds, texts) = speak(&[(SPEECH, 400), (NOISE, 320), (SPEECH, 400)], 0).await;
    assert_eq!(kinds, ONE_SPEECH);
    assert_eq!(texts.len(), 1);
}

/// The live stream ends the transcript up to 1.7 s after the last word. The final must land in
/// the item of the speech, not in a second one.
#[tokio::test]
async fn duplex_late_transcript_stop_keeps_one_conversation_item() {
    let (kinds, texts) = speak(&[(SPEECH, 400), (NOISE, 2400)], 1600).await;
    assert_eq!(kinds, ONE_SPEECH);
    assert_eq!(texts, ["answer 0"]);
}

fn t_start(id: &str, source: &str) -> Value {
    json!({"event_type": "output.transcript.start", "transcript_id": id, "source": source})
}

fn t_delta(id: &str, text: &str) -> Value {
    json!({"event_type": "output.transcript.delta", "transcript_id": id, "text": text,
           "transcription_type": "final"})
}

fn t_stop(id: &str) -> Value {
    json!({"event_type": "output.transcript.stop", "transcript_id": id})
}

/// What a host sees of one round: the conversation at the end, and the finals and distinct item
/// ids in the order of the events.
struct Round {
    items: Vec<ConversationItem>,
    finals: Vec<String>,
    ids: Vec<String>,
}

impl Round {
    fn assert_one_question_and_answer(&self, question: &str, answer: &str) {
        let texts: Vec<_> = self
            .items
            .iter()
            .map(|i| match i {
                ConversationItem::User {
                    text, text_source, ..
                } => ("user", text.as_str(), *text_source),
                ConversationItem::Agent {
                    text, text_source, ..
                } => ("agent", text.as_str(), *text_source),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            texts,
            [
                ("user", question, TextSource::VendorFinal),
                ("agent", answer, TextSource::VendorFinal)
            ]
        );
        assert_eq!(
            self.finals,
            [format!("U:{question}"), format!("A:{answer}")]
        );
        assert_eq!(self.ids.len(), 2, "ids in the events: {:?}", self.ids);
    }
}

/// Runs a real agent against a server that streams audio without a break, `SPEECH` between
/// `speech.0` and `speech.1` ms and `NOISE` around it, and sends `script` at its times between the
/// chunks. `after_playback` follows once the agent stopped speaking.
async fn round(
    script: Vec<(u64, Value)>,
    speech: (u64, u64),
    after_playback: Option<Value>,
) -> Round {
    let ended = Arc::new(tokio::sync::Notify::new());
    let plan = Arc::new(Mutex::new(Some((script, after_playback))));
    let server_ended = ended.clone();
    let mock = start(move |mut ws| {
        let (script, mut after) = plan.lock().unwrap().take().unwrap();
        let ended = server_ended.clone();
        async move {
            duplex_handshake(&mut ws).await;
            let mut script = script.into_iter().peekable();
            let mut tick = tokio::time::interval(Duration::from_millis(40));
            for i in 0u64.. {
                tick.tick().await;
                let now = i * 40;
                while let Some((_, v)) = script.next_if(|(at, _)| *at <= now) {
                    send(&mut ws, v).await;
                }
                if after.is_some()
                    && futures_util::FutureExt::now_or_never(ended.notified()).is_some()
                {
                    send(&mut ws, after.take().unwrap()).await;
                }
                let level = if (speech.0..speech.1).contains(&now) {
                    SPEECH
                } else {
                    NOISE
                };
                let frame = json!({"event_type": "output.audio.append", "stream_id": "out_0",
                                   "data": b64(&chunk_40ms(level))});
                if ws
                    .send(Message::Text(frame.to_string().into()))
                    .await
                    .is_err()
                {
                    return;
                }
            }
        }
    })
    .await;
    let mut registry = VendorRegistry::new();
    registry.register_s2s(S2sVendor::Gemini, Arc::new(GeminiS2sFactory));
    let agent = RealtimeVoiceAgent::new(
        RealtimeVoiceAgentConfig::new(cfg(&mock.endpoint, DUPLEX)),
        Arc::new(registry),
    );
    agent.attach(Arc::new(|_: Bytes, _: u32| Ok(())));
    let mut events = agent.subscribe_events();
    agent.start().await.unwrap();
    let (mut finals, mut ids) = (Vec::new(), Vec::new());
    let (mut spoken, mut answered) = (false, false);
    let deadline = Instant::now() + Duration::from_secs(20);
    // Both the end of the speech and the final of the answer, in either order, then 300 ms more
    // for anything that should not come.
    let mut until = deadline;
    while Instant::now() < until {
        let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(50), events.recv()).await
        else {
            continue;
        };
        match (ev.kind, ev.item) {
            (RealtimeEventKind::UserTranscriptFinal, _) => {
                finals.push(format!("U:{}", ev.text.unwrap()))
            }
            (RealtimeEventKind::AgentTranscriptFinal, _) => {
                finals.push(format!("A:{}", ev.text.unwrap()));
                answered = true;
            }
            (RealtimeEventKind::AgentSpeakingEnd, _) => {
                spoken = true;
                ended.notify_one();
            }
            (_, Some(ConversationItem::User { id, .. } | ConversationItem::Agent { id, .. }))
                if !ids.contains(&id) =>
            {
                ids.push(id)
            }
            _ => {}
        }
        if spoken && answered && until == deadline {
            until = Instant::now() + Duration::from_millis(300);
        }
    }
    assert!(spoken && answered, "round not finished: {finals:?}");
    let items = agent.conversation();
    agent.stop().await.unwrap();
    Round { items, finals, ids }
}

/// Order measured live (2026-12-29): the model starts to answer before the user's transcript is
/// complete, so user text arrives between chunks of the answer.
#[tokio::test]
async fn duplex_user_text_during_the_answer_stays_one_item() {
    let got = round(
        vec![
            (0, t_start("u", "user")),
            (0, t_delta("u", "what")),
            (200, t_delta("u", " is")),
            (400, t_start("m", "model")),
            (400, t_delta("m", "It is")),
            (520, t_delta("u", " the")),
            (640, t_delta("u", " time")),
            (700, t_stop("u")),
            (800, t_delta("m", " noon")),
            (1400, t_stop("m")),
        ],
        (400, 1200),
        None,
    )
    .await;
    got.assert_one_question_and_answer("what is the time", "It is noon");
}

/// The answer's transcript ends after the 3 s of silence that end the speech: its final updates
/// the finished item.
#[tokio::test]
async fn duplex_transcript_stop_after_the_speech_ended_keeps_one_item() {
    let got = round(
        vec![
            (0, t_start("u", "user")),
            (0, t_delta("u", "what is the time")),
            (200, t_stop("u")),
            (400, t_start("m", "model")),
            (400, t_delta("m", "It is noon")),
        ],
        (400, 800),
        Some(t_stop("m")),
    )
    .await;
    got.assert_one_question_and_answer("what is the time", "It is noon");
}

#[tokio::test]
async fn duplex_gate_loses_no_speech() {
    let mock = start(|mut ws| async move {
        duplex_handshake(&mut ws).await;
        for turn in 0..3i16 {
            for _ in 0..25 {
                send_audio(&mut ws, NOISE).await;
            }
            for i in 0..10 {
                send_audio(&mut ws, SPEECH + turn * 10 + i).await;
            }
        }
        send(&mut ws, json!({"event_type": "interaction.completed"})).await;
        let _ = ws.next().await;
    })
    .await;
    let p = open(&cfg(&mock.endpoint, DUPLEX)).await;
    let mut levels = Vec::new();
    loop {
        match next(&p).await {
            S2sOutput::Audio { pcm, .. } => {
                assert_eq!(pcm.len(), 1920);
                levels.push(i16::from_le_bytes([pcm[0], pcm[1]]));
            }
            S2sOutput::Closed { .. } => break,
            other => panic!("{other:?}"),
        }
    }
    let speech: Vec<i16> = levels.iter().copied().filter(|l| *l != NOISE).collect();
    let sent: Vec<i16> = (0..3i16)
        .flat_map(|turn| (0..10).map(move |i| SPEECH + turn * 10 + i))
        .collect();
    assert_eq!(speech, sent);
    // 80 ms before each speech, 400 ms after the first two.
    assert_eq!(levels.len() - speech.len(), 3 * 2 + 2 * 10);
}
