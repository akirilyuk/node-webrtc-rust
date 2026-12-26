//! Local mock Soniox Omnio server.
//!
//! Covers: the exact `create` message (key in the Authorization header only), `interaction_ready`,
//! binary audio frame bounds, ordered output mapping with `user_hearing` snapshot diffing, two
//! turns with a Ping between, `agent_output_cancel` -> `Interrupted` plus a `done:true` position,
//! the tool round trip (result, error, `tool_cancel`), an error mid-response, a server close
//! mid-response, `stop` on `close()` bounded against a silent server, auth failures without the
//! key, the default voice, raw event redaction, and the position cadence through a real
//! `RealtimeVoiceAgent`.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use node_webrtc_rust_speech::error::SpeechError;
use node_webrtc_rust_speech::realtime_agent::{RealtimeVoiceAgent, RealtimeVoiceAgentConfig};
use node_webrtc_rust_speech::registry::VendorRegistry;
use node_webrtc_rust_speech::s2s::{
    PlaybackReport, S2sFactory, S2sOutput, S2sProvider, S2sSessionConfig, S2sTool, S2sVendor,
};
use node_webrtc_rust_vendor_s2s_soniox::SonioxS2sFactory;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::Message;

const KEY: &str = "test-secret-key";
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
    let mut c = S2sSessionConfig::new(S2sVendor::Soniox);
    c.model = Some("omnio-v1".into());
    c.api_key = Some(KEY.into());
    c.endpoint = Some(endpoint.into());
    c.instructions = Some("be brief".into());
    c.voice = Some("Maya".into());
    c
}

async fn open(cfg: &S2sSessionConfig) -> Arc<dyn S2sProvider> {
    let p = SonioxS2sFactory.create(cfg).unwrap();
    p.open(cfg).await.unwrap();
    p
}

async fn send(ws: &mut Ws, v: Value) {
    ws.send(Message::Text(v.to_string().into())).await.unwrap();
}

/// Next text frame; binary frames are skipped.
async fn recv(ws: &mut Ws) -> Value {
    loop {
        match tokio::time::timeout(BOUND, ws.next()).await.unwrap() {
            Some(Ok(Message::Text(t))) => return serde_json::from_str(t.as_str()).unwrap(),
            Some(Ok(_)) => {}
            other => panic!("mock server: no text frame: {other:?}"),
        }
    }
}

fn ready() -> Value {
    json!({"type": "interaction_ready", "interaction_id": "3f9d1c2e-7b0a-4f7e-9a51-2c64d0b8e1aa",
           "input_format": "pcm_s16le", "input_sample_rate": 24000, "input_num_channels": 1,
           "output_sample_rate": 24000, "output_format": "pcm_s16le"})
}

/// Reads `create`, answers `interaction_ready`, returns `create`.
async fn handshake(ws: &mut Ws) -> Value {
    let create = recv(ws).await;
    send(ws, ready()).await;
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

fn audio_msg(idx: u32, b: &[u8]) -> Value {
    json!({"type": "agent_output_audio", "output_index": idx, "audio": b64(b), "timestamps": null})
}

fn audio_out(idx: u32, b: &[u8]) -> S2sOutput {
    S2sOutput::Audio {
        pcm: Bytes::copy_from_slice(b),
        sample_rate: 24000,
        output_index: Some(idx),
    }
}

#[derive(Default, Clone)]
struct Recorded {
    text: Arc<Mutex<Vec<Value>>>,
    binary: Arc<Mutex<Vec<usize>>>,
}

/// Server loop that records every client text frame and binary frame size.
fn recorder() -> (
    Recorded,
    impl Fn(Ws) -> futures_util::future::BoxFuture<'static, ()>,
) {
    let rec = Recorded::default();
    let r = rec.clone();
    let behave = move |mut ws: Ws| {
        let r = r.clone();
        Box::pin(async move {
            let create = handshake(&mut ws).await;
            r.text.lock().unwrap().push(create);
            while let Some(Ok(m)) = ws.next().await {
                match m {
                    Message::Text(t) => r
                        .text
                        .lock()
                        .unwrap()
                        .push(serde_json::from_str(t.as_str()).unwrap()),
                    Message::Binary(b) => r.binary.lock().unwrap().push(b.len()),
                    _ => {}
                }
            }
        }) as futures_util::future::BoxFuture<'static, ()>
    };
    (rec, behave)
}

async fn wait_for(what: &str, mut cond: impl FnMut() -> bool) {
    let start = Instant::now();
    while !cond() {
        assert!(start.elapsed() < BOUND, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// (a) handshake + exact create frame, binary audio bounds

#[tokio::test]
async fn handshake_create_frame_bearer_header_and_binary_audio_bounds() {
    let (rec, behave) = recorder();
    let mock = start(behave).await;
    let mut c = cfg(&mock.endpoint);
    c.language = Some("en".into());
    c.tools = vec![S2sTool {
        name: "get_time".into(),
        description: "Returns the time".into(),
        parameters: json!({"type": "object", "properties": {}}),
    }];
    let p = open(&c).await;
    // 10 000 bytes: split into frames of 20 to 100 ms; the rest waits for the next push.
    p.push_audio(Bytes::from(vec![1u8; 10_000])).await.unwrap();
    p.push_audio(Bytes::from(vec![2u8; 10])).await.unwrap(); // under 20 ms: carried
    p.push_audio(Bytes::new()).await.unwrap(); // empty: nothing sent
    wait_for("binary frames", || {
        rec.binary.lock().unwrap().iter().sum::<usize>() >= 10_000 - 959
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let sizes = rec.binary.lock().unwrap().clone();
    assert!(!sizes.is_empty());
    for s in &sizes {
        assert!((960..=4800).contains(s), "frame of {s} bytes: {sizes:?}");
    }
    assert!(sizes.iter().sum::<usize>() <= 10_010);
    assert_eq!(
        rec.text.lock().unwrap()[0],
        json!({
            "type": "create",
            "model": "omnio-v1",
            "instructions": "be brief",
            "voice": "Maya",
            "language_hints": ["en"],
            "tools": [{"type": "function", "name": "get_time",
                       "description": "Returns the time",
                       "parameters": {"type": "object", "properties": {}}}],
            "input_audio_format": "pcm_s16le",
            "input_sample_rate": 24000,
            "input_num_channels": 1,
            "output_audio_format": "pcm_s16le",
            "output_sample_rate": 24000
        })
    );
    {
        let s = mock.seen.lock().unwrap();
        assert_eq!(s.uris, vec!["/v1/interactions-websocket".to_string()]);
        let all = s.headers.join("\n").to_lowercase();
        assert!(
            all.contains(&format!("authorization: bearer {KEY}")),
            "{all}"
        );
        assert!(!s.uris.iter().any(|u| u.contains(KEY)));
    }
    assert_eq!(p.input_format().sample_rate, 24000);
    assert!(p.needs_continuous_input());
    assert!(p.emits_response_end());
    p.close().await.unwrap();
}

/// The documented `create` requires a voice, so an unset one is sent as the catalog default.
#[tokio::test]
async fn unset_voice_sends_the_catalog_default() {
    for unset in [None, Some(String::new())] {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let rec = sent.clone();
        let mock = start(move |mut ws| {
            let rec = rec.clone();
            async move {
                let create = handshake(&mut ws).await;
                rec.lock().unwrap().push(create["voice"].clone());
                while let Some(Ok(_)) = ws.next().await {}
            }
        })
        .await;
        let mut c = cfg(&mock.endpoint);
        c.voice = unset;
        let p = open(&c).await;
        wait_for("create", || !sent.lock().unwrap().is_empty()).await;
        assert_eq!(*sent.lock().unwrap(), vec![json!("Emma")]);
        p.close().await.unwrap();
    }
}

#[tokio::test]
async fn missing_instructions_or_unknown_model_is_a_config_error() {
    let mut c = cfg("http://127.0.0.1:1");
    c.instructions = None;
    let p = SonioxS2sFactory.create(&c).unwrap();
    assert!(matches!(p.open(&c).await, Err(SpeechError::Config(_))));
    let mut c = cfg("http://127.0.0.1:1");
    c.model = Some("nope".into());
    assert!(matches!(
        SonioxS2sFactory.create(&c),
        Err(SpeechError::Config(_))
    ));
}

#[tokio::test]
async fn output_events_map_in_order() {
    let mock = start(|mut ws| async move {
        handshake(&mut ws).await;
        let hearing = |f: &str, n: &str| json!({"type": "user_hearing", "final": f, "nonfinal": n});
        send(&mut ws, hearing("", "Can I")).await;
        send(&mut ws, hearing("Can I", " move")).await;
        send(&mut ws, hearing("Can I", " mood")).await; // revision: nothing
        send(&mut ws, hearing("Can I move", " my")).await;
        send(
            &mut ws,
            json!({"type": "user_input", "text": "Can I move my cleaning?", "typed": false}),
        )
        .await;
        send(
            &mut ws,
            json!({"type": "agent_output_start", "output_index": 4}),
        )
        .await;
        send(
            &mut ws,
            json!({"type": "agent_output_text", "output_index": 4, "text": "Thursday "}),
        )
        .await;
        send(&mut ws, audio_msg(4, &[9, 8, 7, 6])).await;
        send(&mut ws, audio_msg(4, &[])).await; // empty audio: ignored
        send(&mut ws, json!({"type": "something_new"})).await; // unknown: ignored
        send(
            &mut ws,
            json!({"type": "agent_output_text_end", "output_index": 4, "text": "Thursday at ten"}),
        )
        .await;
        send(
            &mut ws,
            json!({"type": "agent_output_end", "output_index": 4}),
        )
        .await;
        send(
            &mut ws,
            json!({"type": "agent_output_heard", "output_index": 4, "text": "Thursday"}),
        )
        .await;
        let _ = ws.next().await;
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    let ut = |t: &str, f: bool| S2sOutput::UserTranscript {
        text: t.into(),
        is_final: f,
    };
    assert_eq!(next(&p).await, ut("Can I", false));
    assert_eq!(next(&p).await, ut(" move", false));
    assert_eq!(next(&p).await, ut(" my", false));
    assert_eq!(next(&p).await, ut("Can I move my cleaning?", true));
    assert_eq!(
        next(&p).await,
        S2sOutput::AgentTranscript {
            text: "Thursday ".into(),
            is_final: false
        }
    );
    assert_eq!(next(&p).await, audio_out(4, &[9, 8, 7, 6]));
    assert_eq!(
        next(&p).await,
        S2sOutput::AgentTranscript {
            text: "Thursday at ten".into(),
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
        S2sOutput::AgentHeard {
            output_index: Some(4),
            text: "Thursday".into()
        }
    );
    p.close().await.unwrap();
}

#[tokio::test]
async fn user_transcripts_off_emits_none() {
    let mock = start(|mut ws| async move {
        handshake(&mut ws).await;
        send(
            &mut ws,
            json!({"type": "user_hearing", "final": "", "nonfinal": "hi"}),
        )
        .await;
        send(
            &mut ws,
            json!({"type": "user_input", "text": "hi", "typed": false}),
        )
        .await;
        send(&mut ws, audio_msg(0, &[1, 1])).await;
        let _ = ws.next().await;
    })
    .await;
    let mut c = cfg(&mock.endpoint);
    c.user_transcripts = false;
    let p = open(&c).await;
    assert_eq!(next(&p).await, audio_out(0, &[1, 1]));
    p.close().await.unwrap();
}

// (b) two turns with a Ping between

#[tokio::test]
async fn two_turns_with_a_ping_between() {
    let mock = start(|mut ws| async move {
        handshake(&mut ws).await;
        send(&mut ws, audio_msg(0, &[1, 1])).await;
        send(
            &mut ws,
            json!({"type": "agent_output_end", "output_index": 0}),
        )
        .await;
        ws.send(Message::Ping(vec![1, 2].into())).await.unwrap();
        send(&mut ws, audio_msg(1, &[2, 2])).await;
        send(
            &mut ws,
            json!({"type": "agent_output_end", "output_index": 1}),
        )
        .await;
        let _ = ws.next().await;
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    let end = S2sOutput::ResponseEnd {
        status: "completed".into(),
    };
    assert_eq!(next(&p).await, audio_out(0, &[1, 1]));
    assert_eq!(next(&p).await, end);
    assert_eq!(next(&p).await, audio_out(1, &[2, 2]));
    assert_eq!(next(&p).await, end);
    p.close().await.unwrap();
}

// (c) agent_output_cancel -> Interrupted, then position done:true

#[tokio::test]
async fn cancel_maps_to_interrupted_and_position_done_is_sent() {
    let (rec, behave) = {
        let (rec, _) = recorder();
        let r = rec.clone();
        let behave = move |mut ws: Ws| {
            let r = r.clone();
            Box::pin(async move {
                let create = handshake(&mut ws).await;
                r.text.lock().unwrap().push(create);
                send(&mut ws, audio_msg(3, &[5, 5])).await;
                send(
                    &mut ws,
                    json!({"type": "agent_output_cancel", "output_index": 3, "cause": "user"}),
                )
                .await;
                while let Some(Ok(m)) = ws.next().await {
                    if let Message::Text(t) = m {
                        r.text
                            .lock()
                            .unwrap()
                            .push(serde_json::from_str(t.as_str()).unwrap());
                    }
                }
            }) as futures_util::future::BoxFuture<'static, ()>
        };
        (rec, behave)
    };
    let mock = start(behave).await;
    let p = open(&cfg(&mock.endpoint)).await;
    assert_eq!(next(&p).await, audio_out(3, &[5, 5]));
    assert_eq!(
        next(&p).await,
        S2sOutput::Interrupted {
            output_index: Some(3)
        }
    );
    p.report_playback(PlaybackReport {
        output_index: 3,
        played_ms: 1750,
        done: false,
    })
    .await
    .unwrap();
    p.report_playback(PlaybackReport {
        output_index: 3,
        played_ms: 1800,
        done: true,
    })
    .await
    .unwrap();
    wait_for("both positions", || rec.text.lock().unwrap().len() >= 3).await;
    let t = rec.text.lock().unwrap().clone();
    assert_eq!(
        t[1],
        json!({"type": "position", "output_index": 3, "played_s": 1.75, "done": false})
    );
    assert_eq!(
        t[2],
        json!({"type": "position", "output_index": 3, "played_s": 1.8, "done": true})
    );
    p.close().await.unwrap();
}

// position cadence and one done:true per output, through a real RealtimeVoiceAgent.
// Event driven: the server starts output 1 after it saw `done:true` for output 0, and cancels
// output 1 after it saw two periodic reports for it. No wall-clock window is asserted; the
// checks are on `played_s` (counted from the frames the agent wrote) and on report counts.

fn positions_of(pos: &Mutex<Vec<Value>>, idx: u64) -> Vec<Value> {
    pos.lock()
        .unwrap()
        .iter()
        .filter(|v| v["output_index"] == idx)
        .cloned()
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_reports_position_about_every_250ms_and_done_once_per_output() {
    let positions: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let p2 = positions.clone();
    let mock = start(move |ws| {
        let p2 = p2.clone();
        async move {
            let (mut sink, mut stream) = ws.split();
            let create = loop {
                if let Some(Ok(Message::Text(t))) = stream.next().await {
                    break t;
                }
            };
            assert!(create.as_str().contains("\"create\""));
            sink.send(Message::Text(ready().to_string().into()))
                .await
                .unwrap();
            let p3 = p2.clone();
            tokio::spawn(async move {
                while let Some(Ok(m)) = stream.next().await {
                    if let Message::Text(t) = m {
                        let v: Value = serde_json::from_str(t.as_str()).unwrap();
                        if v["type"] == "position" {
                            p3.lock().unwrap().push(v);
                        }
                    }
                }
            });
            let chunk = vec![7u8; 4800]; // 100 ms at 24 kHz s16
            let say = |idx: u32, n: usize| {
                (0..n)
                    .map(|_| Message::Text(audio_msg(idx, &chunk).to_string().into()))
                    .collect::<Vec<_>>()
            };
            // Output 0: 800 ms, plays out naturally.
            for m in say(0, 8) {
                sink.send(m).await.unwrap();
            }
            sink.send(Message::Text(
                json!({"type": "agent_output_end", "output_index": 0})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            wait_for("done for output 0", || {
                positions_of(&p2, 0).iter().any(|v| v["done"] == true)
            })
            .await;
            // Output 1: 2 s queued, cancelled once two periodic reports arrived.
            for m in say(1, 20) {
                sink.send(m).await.unwrap();
            }
            wait_for("two reports for output 1", || {
                positions_of(&p2, 1)
                    .iter()
                    .filter(|v| v["done"] == false)
                    .count()
                    >= 2
            })
            .await;
            sink.send(Message::Text(
                json!({"type": "agent_output_cancel", "output_index": 1, "cause": "user"})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
    })
    .await;
    let mut registry = VendorRegistry::new();
    registry.register_s2s(S2sVendor::Soniox, Arc::new(SonioxS2sFactory));
    let agent = RealtimeVoiceAgent::new(
        RealtimeVoiceAgentConfig::new(cfg(&mock.endpoint)),
        Arc::new(registry),
    );
    agent.attach(Arc::new(|_b: Bytes, _ms: u32| Ok(())));
    agent.start().await.unwrap();
    wait_for("done for output 1", || {
        positions_of(&positions, 1)
            .iter()
            .any(|v| v["done"] == true)
    })
    .await;
    // A duplicate would arrive right behind the first.
    tokio::time::sleep(Duration::from_millis(300)).await;
    agent.stop().await.unwrap();
    for (idx, audio_s) in [(0u64, 0.8f64), (1, 2.0)] {
        let of = positions_of(&positions, idx);
        let done: Vec<_> = of.iter().filter(|v| v["done"] == true).collect();
        assert_eq!(done.len(), 1, "output {idx}: {of:?}");
        let live: Vec<f64> = of
            .iter()
            .filter(|v| v["done"] == false)
            .map(|v| v["played_s"].as_f64().unwrap())
            .collect();
        assert!(live.len() >= 2, "output {idx} periodic reports: {of:?}");
        for w in live.windows(2) {
            let step = w[1] - w[0];
            assert!(
                (0.2..=0.3).contains(&step),
                "played_s step {step} for output {idx}: {of:?}"
            );
        }
        // Never more reports than the audio length allows at one per 250 ms.
        assert!(
            (live.len() as f64) <= audio_s / 0.2 + 1.0,
            "output {idx}: {} reports for {audio_s} s of audio",
            live.len()
        );
        let end = done[0]["played_s"].as_f64().unwrap();
        assert!(
            end >= *live.last().unwrap() && end <= audio_s + 0.1,
            "output {idx} done played_s {end}"
        );
    }
    // The cancelled output was heard for less than its 2 s.
    let d1 = positions_of(&positions, 1)
        .into_iter()
        .find(|v| v["done"] == true)
        .unwrap();
    assert!(d1["played_s"].as_f64().unwrap() < 2.0);
}

// (d) tool round trip: result, error, tool_cancel

#[tokio::test]
async fn tool_round_trip_with_error_and_cancel() {
    let (rec, _) = recorder();
    let r = rec.clone();
    let mock = start(move |mut ws| {
        let r = r.clone();
        async move {
            handshake(&mut ws).await;
            for (id, name) in [("c1", "get_time"), ("c2", "get_weather"), ("c3", "slow")] {
                send(
                    &mut ws,
                    json!({"type": "tool_call", "call_id": id, "name": name,
                           "arguments": "{\"city\":\"Oslo\"}"}),
                )
                .await;
            }
            send(&mut ws, json!({"type": "tool_cancel", "call_id": "c3"})).await;
            while let Some(Ok(Message::Text(t))) = ws.next().await {
                r.text
                    .lock()
                    .unwrap()
                    .push(serde_json::from_str(t.as_str()).unwrap());
            }
        }
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    for (id, name) in [("c1", "get_time"), ("c2", "get_weather"), ("c3", "slow")] {
        assert_eq!(
            next(&p).await,
            S2sOutput::ToolCall {
                call_id: id.into(),
                name: name.into(),
                arguments: "{\"city\":\"Oslo\"}".into()
            }
        );
    }
    assert_eq!(
        next(&p).await,
        S2sOutput::ToolCallCancelled {
            call_ids: vec!["c3".into()]
        }
    );
    p.submit_tool_result("c1", "12:00", false).await.unwrap();
    p.submit_tool_result("c2", "lookup failed", true)
        .await
        .unwrap();
    // A cancelled or unknown call, and a second answer, are refused locally.
    for id in ["c3", "nope", "c1"] {
        let err = p.submit_tool_result(id, "late", false).await.unwrap_err();
        assert!(err.to_string().contains("unknown or cancelled"), "{err}");
    }
    wait_for("tool results", || rec.text.lock().unwrap().len() >= 2).await;
    let t = rec.text.lock().unwrap().clone();
    assert_eq!(
        t[0],
        json!({"type": "tool_result", "call_id": "c1", "result": "12:00"})
    );
    assert_eq!(
        t[1],
        json!({"type": "tool_result", "call_id": "c2", "error": "lookup failed"})
    );
    p.close().await.unwrap();
}

// (e) error mid-response continues

#[tokio::test]
async fn error_mid_response_is_non_fatal_and_the_stream_continues() {
    let mock = start(|mut ws| async move {
        handshake(&mut ws).await;
        send(&mut ws, audio_msg(0, &[1, 1])).await;
        send(
            &mut ws,
            json!({"type": "error", "error_code": 500, "error_type": "server_error",
                   "error_message": format!("oops {KEY}")}),
        )
        .await;
        send(
            &mut ws,
            json!({"type": "message_rejected", "reason": "unknown_type",
                   "message": "nope", "message_type": "x"}),
        )
        .await;
        send(&mut ws, audio_msg(0, &[2, 2])).await;
        send(
            &mut ws,
            json!({"type": "agent_output_end", "output_index": 0}),
        )
        .await;
        let _ = ws.next().await;
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    assert_eq!(next(&p).await, audio_out(0, &[1, 1]));
    match next(&p).await {
        S2sOutput::Error {
            code,
            message,
            fatal,
        } => {
            assert_eq!(code.as_deref(), Some("server_error"));
            assert!(!fatal);
            assert!(!message.contains(KEY), "{message}");
        }
        other => panic!("{other:?}"),
    }
    match next(&p).await {
        S2sOutput::Error { code, fatal, .. } => {
            assert_eq!(code.as_deref(), Some("message_rejected"));
            assert!(!fatal);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(next(&p).await, audio_out(0, &[2, 2]));
    assert_eq!(
        next(&p).await,
        S2sOutput::ResponseEnd {
            status: "completed".into()
        }
    );
    p.close().await.unwrap();
}

// (f) server close mid-response -> Closed, then push Err

async fn assert_closed_error(p: &Arc<dyn S2sProvider>) {
    let err = loop {
        match p.push_audio(Bytes::from(vec![0u8; 960])).await {
            Err(e) => break e,
            Ok(()) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    };
    match err {
        SpeechError::Vendor { vendor, message } => {
            assert_eq!(vendor, "soniox");
            assert_eq!(message, "soniox s2s websocket closed");
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn server_close_mid_response_yields_closed_then_errors() {
    let mock = start(|mut ws| async move {
        handshake(&mut ws).await;
        send(&mut ws, audio_msg(0, &[3, 3])).await;
        let _ = ws
            .close(Some(CloseFrame {
                code: CloseCode::Error,
                reason: "server error".into(),
            }))
            .await;
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    assert_eq!(next(&p).await, audio_out(0, &[3, 3]));
    match next(&p).await {
        S2sOutput::Closed { reason } => assert!(reason.contains("1011"), "{reason}"),
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        p.next_output(Duration::from_millis(100)).await,
        Err(SpeechError::Vendor { .. })
    ));
    assert_closed_error(&p).await;
}

#[tokio::test]
async fn interaction_ended_yields_closed_with_the_reason() {
    let mock = start(|mut ws| async move {
        handshake(&mut ws).await;
        send(
            &mut ws,
            json!({"type": "interaction_ended", "reason": "max_duration", "message": null}),
        )
        .await;
        let _ = ws.next().await;
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    assert_eq!(
        next(&p).await,
        S2sOutput::Closed {
            reason: "max_duration".into()
        }
    );
    assert_closed_error(&p).await;
}

// (g) close() sends stop and is bounded

#[tokio::test]
async fn close_sends_stop_and_returns_when_the_interaction_ends() {
    let stops = Arc::new(Mutex::new(Vec::<Value>::new()));
    let s = stops.clone();
    let mock = start(move |mut ws| {
        let s = s.clone();
        async move {
            handshake(&mut ws).await;
            loop {
                let m = recv(&mut ws).await;
                if m["type"] == "stop" {
                    s.lock().unwrap().push(m);
                    send(
                        &mut ws,
                        json!({"type": "interaction_ended", "reason": "client_stop",
                               "message": null}),
                    )
                    .await;
                    let _ = ws.close(None).await;
                    return;
                }
            }
        }
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    let t = Instant::now();
    p.close().await.unwrap();
    assert!(
        t.elapsed() < Duration::from_millis(1000),
        "{:?}",
        t.elapsed()
    );
    assert_eq!(stops.lock().unwrap().clone(), vec![json!({"type": "stop"})]);
}

#[tokio::test]
async fn close_against_a_silent_server_returns_within_the_bound() {
    let mock = start(|mut ws| async move {
        handshake(&mut ws).await;
        // Never answers `stop` and never closes.
        tokio::time::sleep(Duration::from_secs(30)).await;
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    let t = Instant::now();
    p.close().await.unwrap();
    assert!(t.elapsed() <= Duration::from_secs(2), "{:?}", t.elapsed());
}

// (h) auth failure without the key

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
    let p = SonioxS2sFactory.create(&c).unwrap();
    let err = p.open(&c).await.unwrap_err().to_string();
    assert!(err.contains("401"), "{err}");
    assert!(!err.contains(KEY), "{err}");
}

#[tokio::test]
async fn error_before_ready_then_close_1000_fails_open_without_the_key() {
    let mock = start(|mut ws| async move {
        let _ = recv(&mut ws).await;
        send(
            &mut ws,
            json!({"type": "error", "error_code": 401, "error_type": "unauthenticated",
                   "error_message": format!("invalid api key {KEY}")}),
        )
        .await;
        let _ = ws
            .close(Some(CloseFrame {
                code: CloseCode::Normal,
                reason: format!("auth failed for {KEY}").into(),
            }))
            .await;
    })
    .await;
    let c = cfg(&mock.endpoint);
    let p = SonioxS2sFactory.create(&c).unwrap();
    let err = p.open(&c).await.unwrap_err().to_string();
    assert!(err.contains("handshake failed"), "{err}");
    assert!(err.contains("invalid api key"), "{err}");
    assert!(!err.contains(KEY), "{err}");
}

#[tokio::test]
async fn close_before_ready_is_an_error_with_the_key_scrubbed() {
    let mock = start(|mut ws| async move {
        let _ = recv(&mut ws).await;
        let _ = ws
            .close(Some(CloseFrame {
                code: CloseCode::Policy,
                reason: format!("bye {KEY}").into(),
            }))
            .await;
    })
    .await;
    let c = cfg(&mock.endpoint);
    let p = SonioxS2sFactory.create(&c).unwrap();
    let err = p.open(&c).await.unwrap_err().to_string();
    assert!(err.contains("before interaction_ready"), "{err}");
    assert!(!err.contains(KEY), "{err}");
}

// raw vendor events: audio redacted, key scrubbed

#[tokio::test]
async fn raw_vendor_events_redact_audio_and_scrub_the_key() {
    let mock = start(|mut ws| async move {
        handshake(&mut ws).await;
        send(&mut ws, audio_msg(0, &[1, 2, 3, 4, 5, 6])).await;
        send(
            &mut ws,
            json!({"type": "agent_output_text", "output_index": 0,
                   "text": format!("the key is {KEY}")}),
        )
        .await;
        let _ = ws.next().await;
    })
    .await;
    let mut c = cfg(&mock.endpoint);
    c.raw_vendor_events = true;
    let p = open(&c).await;
    let mut raws = Vec::new();
    for _ in 0..5 {
        if let S2sOutput::VendorEvent { json } = next(&p).await {
            raws.push(json);
        }
    }
    // interaction_ready, the audio message and the text message.
    assert_eq!(raws.len(), 3, "{raws:?}");
    assert!(raws[1].contains("<6 bytes>"), "{}", raws[1]);
    assert!(!raws[1].contains(&b64(&[1, 2, 3, 4, 5, 6])), "{}", raws[1]);
    assert!(!raws[2].contains(KEY), "{}", raws[2]);
    assert!(raws[2].contains("<redacted>"), "{}", raws[2]);
    p.close().await.unwrap();
}

// an oversized tool result is an error result plus a host-visible notice

#[tokio::test]
async fn oversized_tool_result_is_sent_as_an_error_with_a_notice() {
    let (rec, _) = recorder();
    let r = rec.clone();
    let mock = start(move |mut ws| {
        let r = r.clone();
        async move {
            handshake(&mut ws).await;
            for id in ["c1", "c2"] {
                send(
                    &mut ws,
                    json!({"type": "tool_call", "call_id": id, "name": "t", "arguments": "{}"}),
                )
                .await;
            }
            while let Some(Ok(m)) = ws.next().await {
                if let Message::Text(t) = m {
                    r.text
                        .lock()
                        .unwrap()
                        .push(serde_json::from_str(t.as_str()).unwrap());
                }
            }
        }
    })
    .await;
    let p = open(&cfg(&mock.endpoint)).await;
    for _ in 0..2 {
        assert!(matches!(next(&p).await, S2sOutput::ToolCall { .. }));
    }
    p.submit_tool_result("c1", &"x".repeat(65_537), false)
        .await
        .unwrap();
    match next(&p).await {
        S2sOutput::Error {
            code,
            message,
            fatal,
        } => {
            assert_eq!(code.as_deref(), Some("tool_result_too_large"));
            assert_eq!(message, "tool result too large (65537 bytes, limit 65536)");
            assert!(!fatal);
        }
        other => panic!("{other:?}"),
    }
    p.submit_tool_result("c2", &"y".repeat(70_000), true)
        .await
        .unwrap();
    assert!(matches!(
        next(&p).await,
        S2sOutput::Error { code: Some(c), .. } if c == "tool_result_too_large"
    ));
    wait_for("both answers", || rec.text.lock().unwrap().len() >= 2).await;
    let t = rec.text.lock().unwrap().clone();
    assert_eq!(
        t[0],
        json!({"type": "tool_result", "call_id": "c1",
               "error": "tool result too large (65537 bytes, limit 65536)"})
    );
    assert!(t[0].get("result").is_none());
    assert_eq!(t[1]["call_id"], "c2");
    assert_eq!(t[1]["error"].as_str().unwrap().len(), 65_536);
    assert!(t[1].get("result").is_none());
    p.close().await.unwrap();
}

// the agent passes its tool timeout (+1 s) into `create`

#[tokio::test]
async fn agent_passes_tool_timeout_to_create() {
    let (rec, behave) = recorder();
    let mock = start(behave).await;
    let mut c = cfg(&mock.endpoint);
    c.tools = vec![S2sTool {
        name: "get_time".into(),
        description: "Returns the time".into(),
        parameters: json!({"type": "object", "properties": {}}),
    }];
    let mut registry = VendorRegistry::new();
    registry.register_s2s(S2sVendor::Soniox, Arc::new(SonioxS2sFactory));
    let mut acfg = RealtimeVoiceAgentConfig::new(c);
    acfg.tool_timeout_ms = 5000;
    let agent = RealtimeVoiceAgent::new(acfg, Arc::new(registry));
    agent.attach(Arc::new(|_b: Bytes, _ms: u32| Ok(())));
    agent.start().await.unwrap();
    wait_for("create frame", || !rec.text.lock().unwrap().is_empty()).await;
    assert_eq!(
        rec.text.lock().unwrap()[0]["tools"][0]["timeout_seconds"],
        json!(6)
    );
    agent.stop().await.unwrap();
}
