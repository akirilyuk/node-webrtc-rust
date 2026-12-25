//! `RealtimeVoiceAgent` against the scripted `MockS2s` provider (tokio paused time).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use node_webrtc_rust_speech::s2s::{S2sOutput, S2sSessionConfig, S2sVendor};
use node_webrtc_rust_speech::{
    ConversationItem, RealtimeEvent, RealtimeEventKind as K, RealtimeVoiceAgent,
    RealtimeVoiceAgentConfig, TextSource, ToolCallAnswer, ToolHandler, ToolResultSource,
    VendorRegistry,
};
use node_webrtc_rust_vendor_mock::{MockS2s, MockS2sFactory};
use tokio::sync::broadcast;
use tokio::time::{sleep, Instant};

type Writes = Arc<Mutex<Vec<(Instant, Bytes)>>>;

struct H {
    agent: RealtimeVoiceAgent,
    mock: MockS2s,
    writes: Writes,
    rx: broadcast::Receiver<RealtimeEvent>,
}

async fn harness(mock: MockS2s, tweak: impl FnOnce(&mut RealtimeVoiceAgentConfig)) -> H {
    let mut reg = VendorRegistry::new();
    reg.register_s2s(
        S2sVendor::Openai,
        Arc::new(MockS2sFactory::new(mock.clone())),
    );
    let mut cfg = RealtimeVoiceAgentConfig::new(S2sSessionConfig::new(S2sVendor::Openai));
    tweak(&mut cfg);
    let agent = RealtimeVoiceAgent::new(cfg, Arc::new(reg));
    let writes: Writes = Arc::new(Mutex::new(Vec::new()));
    let w = writes.clone();
    agent.attach(Arc::new(move |b, _| {
        w.lock().unwrap().push((Instant::now(), b));
        Ok(())
    }));
    let rx = agent.subscribe_events();
    agent.start().await.unwrap();
    H {
        agent,
        mock,
        writes,
        rx,
    }
}

fn drain(rx: &mut broadcast::Receiver<RealtimeEvent>) -> Vec<RealtimeEvent> {
    let mut out = Vec::new();
    loop {
        match rx.try_recv() {
            Ok(e) => out.push(e),
            Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
            Err(_) => return out,
        }
    }
}

fn kinds(evs: &[RealtimeEvent]) -> Vec<K> {
    evs.iter().map(|e| e.kind).collect()
}

/// `ms` of mono s16le at `rate` Hz, constant non-zero amplitude.
fn audio(ms: u32, rate: u32) -> S2sOutput {
    audio_idx(ms, rate, 0)
}

fn audio_idx(ms: u32, rate: u32, idx: u32) -> S2sOutput {
    let samples = (rate * ms / 1000) as usize;
    let mut pcm = Vec::with_capacity(samples * 2);
    for _ in 0..samples {
        pcm.extend_from_slice(&1000_i16.to_le_bytes());
    }
    S2sOutput::Audio {
        pcm: Bytes::from(pcm),
        sample_rate: rate,
        output_index: Some(idx),
    }
}

fn response_end() -> S2sOutput {
    S2sOutput::ResponseEnd {
        status: "completed".into(),
    }
}

fn tool_call(id: &str) -> S2sOutput {
    S2sOutput::ToolCall {
        call_id: id.into(),
        name: "get_weather".into(),
        arguments: r#"{"city":"Berlin"}"#.into(),
    }
}

fn stereo_20ms() -> Bytes {
    let mut v = Vec::with_capacity(3840);
    for _ in 0..960 {
        v.extend_from_slice(&1000_i16.to_le_bytes());
        v.extend_from_slice(&1000_i16.to_le_bytes());
    }
    Bytes::from(v)
}

#[tokio::test(start_paused = true)]
async fn a_audio_is_written_as_paced_20ms_frames() {
    let h = harness(MockS2s::new(24_000), |c| c.post_speech_silence_ms = 0).await;
    h.mock.send(audio(480, 24_000));
    h.mock.send(response_end());
    sleep(Duration::from_secs(1)).await;
    let writes = h.writes.lock().unwrap().clone();
    assert_eq!(writes.len(), 24);
    assert!(writes.iter().all(|(_, b)| b.len() == 3840));
    for pair in writes.windows(2) {
        assert_eq!(pair[1].0 - pair[0].0, Duration::from_millis(20));
    }
    let evs = drain(&mut { h.rx });
    let k = kinds(&evs);
    let start = k.iter().position(|k| *k == K::AgentSpeakingStart).unwrap();
    let end = k.iter().position(|k| *k == K::AgentSpeakingEnd).unwrap();
    assert!(start < end);
}

#[tokio::test(start_paused = true)]
async fn b_inbound_stereo_20ms_pushes_480_samples_at_24k() {
    let h = harness(MockS2s::new(24_000), |_| {}).await;
    h.agent
        .process_inbound_pcm(stereo_20ms(), 20)
        .await
        .unwrap();
    // The sender task pushes after the enqueue.
    sleep(Duration::from_millis(1)).await;
    let pushes = h.mock.pushes();
    assert_eq!(pushes.len(), 1);
    assert_eq!(pushes[0].len(), 480 * 2);
}

#[tokio::test(start_paused = true)]
async fn c_interrupt_drops_old_generation_frames() {
    let mut h = harness(MockS2s::new(24_000), |_| {}).await;
    h.mock.send(audio(1000, 24_000));
    sleep(Duration::from_millis(100)).await;
    let before = h.writes.lock().unwrap().len();
    assert!(before > 0);
    h.mock.send(S2sOutput::Interrupted {
        output_index: Some(0),
    });
    sleep(Duration::from_millis(1)).await;
    let at_interrupt = h.writes.lock().unwrap().len();
    sleep(Duration::from_secs(2)).await;
    assert_eq!(h.writes.lock().unwrap().len(), at_interrupt);
    let evs = drain(&mut h.rx);
    let int = evs.iter().find(|e| e.kind == K::Interrupted).unwrap();
    let played = int.played_ms.unwrap();
    assert!((80..=140).contains(&played), "played_ms={played}");
    let last = h.mock.reports().last().copied().unwrap();
    assert!(last.done);
    assert_eq!(last.played_ms, played);
}

#[tokio::test(start_paused = true)]
async fn d_tool_call_host_answer_reaches_provider_once() {
    let mut h = harness(MockS2s::new(24_000), |_| {}).await;
    h.mock.send(tool_call("c1"));
    sleep(Duration::from_millis(10)).await;
    h.agent
        .submit_tool_result("c1", "sunny", false)
        .await
        .unwrap();
    assert_eq!(
        h.mock.tool_results(),
        vec![("c1".to_string(), "sunny".to_string(), false)]
    );
    assert!(h
        .agent
        .submit_tool_result("c1", "again", false)
        .await
        .is_err());
    assert!(h
        .agent
        .submit_tool_result("nope", "x", false)
        .await
        .is_err());
    let evs = drain(&mut h.rx);
    let call = evs.iter().find(|e| e.kind == K::ToolCall).unwrap();
    assert_eq!(call.name.as_deref(), Some("get_weather"));
    assert_eq!(call.arguments.as_deref(), Some(r#"{"city":"Berlin"}"#));
    let res = evs.iter().find(|e| e.kind == K::ToolResult).unwrap();
    assert_eq!(res.source.as_deref(), Some("host"));
    assert_eq!(res.output.as_deref(), Some("sunny"));
    assert!(!res.is_error);
}

#[tokio::test(start_paused = true)]
async fn e_handler_answers_and_tool_call_event_is_still_emitted() {
    let mut h = harness(MockS2s::new(24_000), |_| {}).await;
    let handler: ToolHandler = Arc::new(|req| {
        Box::pin(async move {
            ToolCallAnswer {
                output: format!("ran {}", req.name),
                is_error: false,
            }
        })
    });
    h.agent.set_tool_handler(Some(handler));
    h.mock.send(tool_call("c1"));
    sleep(Duration::from_millis(10)).await;
    assert_eq!(
        h.mock.tool_results(),
        vec![("c1".to_string(), "ran get_weather".to_string(), false)]
    );
    let k = kinds(&drain(&mut h.rx));
    let call = k.iter().position(|k| *k == K::ToolCall).unwrap();
    let res = k.iter().position(|k| *k == K::ToolResult).unwrap();
    assert!(call < res);
    assert!(h
        .agent
        .submit_tool_result("c1", "late", false)
        .await
        .is_err());
}

#[tokio::test(start_paused = true)]
async fn f_unanswered_tool_times_out_with_error_result() {
    let mut h = harness(MockS2s::new(24_000), |_| {}).await;
    h.mock.send(tool_call("c1"));
    sleep(Duration::from_secs(59)).await;
    assert!(h.mock.tool_results().is_empty());
    sleep(Duration::from_secs(2)).await;
    assert_eq!(
        h.mock.tool_results(),
        vec![("c1".to_string(), "tool timed out".to_string(), true)]
    );
    let evs = drain(&mut h.rx);
    let res = evs.iter().find(|e| e.kind == K::ToolResult).unwrap();
    assert_eq!(res.source.as_deref(), Some("timeout"));
    assert!(res.is_error);
    assert!(h
        .agent
        .submit_tool_result("c1", "late", false)
        .await
        .is_err());
}

#[tokio::test(start_paused = true)]
async fn g_conversation_has_four_items_in_order() {
    let mut h = harness(MockS2s::new(24_000), |_| {}).await;
    h.mock.send(S2sOutput::UserTranscript {
        text: "what is the weather".into(),
        is_final: true,
    });
    sleep(Duration::from_millis(50)).await;
    h.mock.send(audio(100, 24_000));
    h.mock.send(S2sOutput::AgentTranscript {
        text: "Let me check".into(),
        is_final: true,
    });
    h.mock.send(response_end());
    sleep(Duration::from_millis(500)).await;
    h.mock.send(tool_call("c1"));
    sleep(Duration::from_millis(50)).await;
    h.agent
        .submit_tool_result("c1", "sunny", false)
        .await
        .unwrap();
    h.mock.send(audio(1000, 24_000));
    h.mock.send(S2sOutput::AgentTranscript {
        text: "It is".into(),
        is_final: false,
    });
    sleep(Duration::from_millis(100)).await;
    h.mock.send(S2sOutput::Interrupted {
        output_index: Some(0),
    });
    sleep(Duration::from_millis(50)).await;

    let items = h.agent.conversation();
    assert_eq!(items.len(), 4, "{items:?}");
    match &items[0] {
        ConversationItem::User {
            text, text_source, ..
        } => {
            assert_eq!(text, "what is the weather");
            assert_eq!(*text_source, TextSource::VendorFinal);
        }
        other => panic!("item 0: {other:?}"),
    }
    match &items[1] {
        ConversationItem::Agent {
            text, interrupted, ..
        } => {
            assert_eq!(text, "Let me check");
            assert!(!interrupted);
        }
        other => panic!("item 1: {other:?}"),
    }
    match &items[2] {
        ConversationItem::ToolCall {
            name,
            output,
            source,
            cancelled,
            answered_at_ms,
            ..
        } => {
            assert_eq!(name, "get_weather");
            assert_eq!(output.as_deref(), Some("sunny"));
            assert_eq!(source.as_deref(), Some("host"));
            assert!(!cancelled);
            assert!(answered_at_ms.is_some());
        }
        other => panic!("item 2: {other:?}"),
    }
    match &items[3] {
        ConversationItem::Agent {
            text,
            interrupted,
            played_ms,
            ..
        } => {
            assert_eq!(text, "It is");
            assert!(*interrupted);
            assert!((80..=140).contains(played_ms), "played_ms={played_ms}");
        }
        other => panic!("item 3: {other:?}"),
    }
    let evs = drain(&mut h.rx);
    let n = evs.iter().filter(|e| e.kind == K::ConversationItem).count();
    assert_eq!(n, 4);
}

#[tokio::test(start_paused = true)]
async fn h_deltas_only_user_transcript_is_assembled_when_agent_starts() {
    let mut h = harness(MockS2s::new(24_000), |_| {}).await;
    for d in ["hel", "lo"] {
        h.mock.send(S2sOutput::UserTranscript {
            text: d.into(),
            is_final: false,
        });
    }
    sleep(Duration::from_millis(50)).await;
    assert!(!drain(&mut h.rx)
        .iter()
        .any(|e| e.kind == K::ConversationItem));
    h.mock.send(audio(40, 24_000));
    sleep(Duration::from_millis(50)).await;
    let evs = drain(&mut h.rx);
    let item = evs
        .iter()
        .find_map(|e| e.item.clone())
        .expect("user item event");
    match item {
        ConversationItem::User {
            text, text_source, ..
        } => {
            assert_eq!(text, "hello");
            assert_eq!(text_source, TextSource::AssembledDeltas);
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn i_two_responses_with_a_transcript_between_keep_order() {
    let mut h = harness(MockS2s::new(24_000), |_| {}).await;
    h.mock.send(audio(40, 24_000));
    h.mock.send(response_end());
    h.mock.send(S2sOutput::UserTranscript {
        text: "x".into(),
        is_final: true,
    });
    h.mock.send(audio(40, 24_000));
    h.mock.send(response_end());
    sleep(Duration::from_secs(1)).await;
    let k: Vec<K> = kinds(&drain(&mut h.rx))
        .into_iter()
        .filter(|k| {
            matches!(
                k,
                K::ResponseEnd | K::UserTranscriptFinal | K::AgentTranscriptFinal
            )
        })
        .collect();
    assert_eq!(
        k,
        vec![K::ResponseEnd, K::UserTranscriptFinal, K::ResponseEnd]
    );
}

#[tokio::test(start_paused = true)]
async fn j_provider_close_mid_response_finishes_items_and_rejects_inbound() {
    let mut h = harness(MockS2s::new(24_000), |_| {}).await;
    h.mock.send(audio(1000, 24_000));
    h.mock.send(S2sOutput::AgentTranscript {
        text: "partial".into(),
        is_final: false,
    });
    sleep(Duration::from_millis(50)).await;
    h.mock.send(S2sOutput::Closed {
        reason: "remote_hangup".into(),
    });
    sleep(Duration::from_millis(50)).await;
    let evs = drain(&mut h.rx);
    let closed = evs.iter().find(|e| e.kind == K::Closed).unwrap();
    assert_eq!(closed.reason.as_deref(), Some("remote_hangup"));
    assert!(evs
        .iter()
        .any(|e| matches!(e.item, Some(ConversationItem::Agent { .. }))));
    assert!(h
        .agent
        .process_inbound_pcm(stereo_20ms(), 20)
        .await
        .is_err());
    assert!(!h.agent.is_running());
    h.agent.stop().await.unwrap();
    let after = drain(&mut h.rx);
    assert!(!after.iter().any(|e| e.kind == K::Closed));
}

#[tokio::test(start_paused = true)]
async fn k_stop_with_hanging_close_returns_within_3s() {
    let mut h = harness(MockS2s::new(24_000), |_| {}).await;
    h.mock.set_hang_close(true);
    let t0 = Instant::now();
    h.agent.stop().await.unwrap();
    assert!(t0.elapsed() < Duration::from_secs(3), "{:?}", t0.elapsed());
    let evs = drain(&mut h.rx);
    let closed: Vec<_> = evs.iter().filter(|e| e.kind == K::Closed).collect();
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0].reason.as_deref(), Some("stopped"));
}

#[tokio::test(start_paused = true)]
async fn l_gap_filler_pushes_silence_only_when_inbound_stalls() {
    let h = harness(MockS2s::new(24_000).with_continuous_input(), |_| {}).await;
    for _ in 0..10 {
        h.agent
            .process_inbound_pcm(stereo_20ms(), 20)
            .await
            .unwrap();
        sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(h.mock.pushes().len(), 10, "no silence while inbound flows");
    sleep(Duration::from_millis(400)).await;
    let pushes = h.mock.pushes();
    let silence = &pushes[10..];
    assert!(silence.len() >= 5, "silence pushes: {}", silence.len());
    assert!(silence
        .iter()
        .all(|b| b.len() == 960 && b.iter().all(|x| *x == 0)));
}

#[tokio::test(start_paused = true)]
async fn m_vendor_events_only_with_raw_vendor_events() {
    let json = r#"{"type":"response.output_audio.delta","delta":"<640 bytes>"}"#;
    let mut off = harness(MockS2s::new(24_000), |_| {}).await;
    off.mock.send(S2sOutput::VendorEvent { json: json.into() });
    sleep(Duration::from_millis(50)).await;
    assert!(!drain(&mut off.rx).iter().any(|e| e.kind == K::VendorEvent));
    assert!(!off.mock.opened_config().unwrap().raw_vendor_events);

    let mut on = harness(MockS2s::new(24_000), |c| c.raw_vendor_events = true).await;
    on.mock.send(S2sOutput::VendorEvent { json: json.into() });
    sleep(Duration::from_millis(50)).await;
    let evs = drain(&mut on.rx);
    let ev = evs.iter().find(|e| e.kind == K::VendorEvent).unwrap();
    assert_eq!(ev.json.as_deref(), Some(json));
    assert!(on.mock.opened_config().unwrap().raw_vendor_events);
}

fn agent_items(evs: &[RealtimeEvent]) -> Vec<(String, ConversationItem)> {
    evs.iter()
        .filter_map(|e| match &e.item {
            Some(it @ ConversationItem::Agent { id, .. }) => Some((id.clone(), it.clone())),
            _ => None,
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn n_interrupt_after_response_end_marks_item_interrupted() {
    let mut h = harness(MockS2s::new(24_000), |_| {}).await;
    h.mock.send(audio(2000, 24_000));
    h.mock.send(response_end());
    sleep(Duration::from_millis(300)).await;
    h.mock.send(S2sOutput::Interrupted {
        output_index: Some(0),
    });
    sleep(Duration::from_millis(50)).await;
    let items = agent_items(&drain(&mut h.rx));
    assert_eq!(items.len(), 1, "{items:?}");
    match &items[0].1 {
        ConversationItem::Agent {
            interrupted,
            played_ms,
            ..
        } => {
            assert!(*interrupted);
            assert!((260..=340).contains(played_ms), "played_ms={played_ms}");
        }
        _ => unreachable!(),
    }
}

#[tokio::test(start_paused = true)]
async fn o_response_end_item_played_ms_is_played() {
    let mut h = harness(MockS2s::new(24_000), |_| {}).await;
    h.mock.send(audio(480, 24_000));
    h.mock.send(response_end());
    sleep(Duration::from_secs(1)).await;
    let evs = drain(&mut h.rx);
    let end = evs
        .iter()
        .position(|e| e.kind == K::AgentSpeakingEnd)
        .unwrap();
    let item = evs
        .iter()
        .position(|e| matches!(e.item, Some(ConversationItem::Agent { .. })))
        .unwrap();
    assert!(end < item);
    match &h.agent.conversation()[0] {
        ConversationItem::Agent {
            played_ms,
            interrupted,
            ..
        } => {
            assert_eq!(*played_ms, 480);
            assert!(!interrupted);
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn o2_stall_does_not_split_response() {
    let mut h = harness(MockS2s::new(24_000), |_| {}).await;
    h.mock.send(audio(200, 24_000));
    sleep(Duration::from_millis(800)).await;
    h.mock.send(audio(200, 24_000));
    h.mock.send(response_end());
    sleep(Duration::from_secs(1)).await;
    let items = agent_items(&drain(&mut h.rx));
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!(
        h.agent
            .conversation()
            .iter()
            .filter(|i| matches!(i, ConversationItem::Agent { .. }))
            .count(),
        1
    );
}

#[tokio::test(start_paused = true)]
async fn p_back_to_back_outputs_each_report_done() {
    let h = harness(MockS2s::new(24_000), |_| {}).await;
    h.mock.send(audio_idx(240, 24_000, 0));
    h.mock.send(audio_idx(240, 24_000, 1));
    sleep(Duration::from_secs(1)).await;
    let reports = h.mock.reports();
    let done: Vec<_> = reports.iter().filter(|r| r.done).collect();
    assert_eq!(done.len(), 2, "{reports:?}");
    assert_eq!((done[0].output_index, done[0].played_ms), (0, 240));
    assert_eq!((done[1].output_index, done[1].played_ms), (1, 240));
    assert!(reports
        .iter()
        .filter(|r| r.output_index == 1)
        .all(|r| r.played_ms <= 240));
}

#[tokio::test(start_paused = true)]
async fn q_heard_after_interrupt_sets_heard_text() {
    let mut h = harness(MockS2s::new(24_000), |_| {}).await;
    h.mock.send(audio(1000, 24_000));
    sleep(Duration::from_millis(100)).await;
    h.mock.send(S2sOutput::Interrupted {
        output_index: Some(0),
    });
    h.mock.send(S2sOutput::AgentHeard {
        output_index: Some(0),
        text: "It is".into(),
    });
    sleep(Duration::from_millis(50)).await;
    match h.agent.conversation().last().unwrap() {
        ConversationItem::Agent { heard_text, .. } => {
            assert_eq!(heard_text.as_deref(), Some("It is"));
        }
        other => panic!("{other:?}"),
    }
    let items = agent_items(&drain(&mut h.rx));
    assert_eq!(items.len(), 2, "{items:?}");
    assert_eq!(items[0].0, items[1].0);
    assert!(
        matches!(&items[1].1, ConversationItem::Agent { heard_text: Some(t), .. } if t == "It is")
    );
}

#[tokio::test(start_paused = true)]
async fn r_fatal_error_emits_closed_once() {
    let mut h = harness(MockS2s::new(24_000), |_| {}).await;
    h.mock.send(audio(500, 24_000));
    sleep(Duration::from_millis(50)).await;
    h.mock.send(S2sOutput::Error {
        code: Some("boom".into()),
        message: "bad".into(),
        fatal: true,
    });
    sleep(Duration::from_millis(50)).await;
    h.agent.stop().await.unwrap();
    let evs = drain(&mut h.rx);
    let closed: Vec<_> = evs.iter().filter(|e| e.kind == K::Closed).collect();
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0].reason.as_deref(), Some("error"));
    let err = evs.iter().position(|e| e.kind == K::Error).unwrap();
    let cl = evs.iter().position(|e| e.kind == K::Closed).unwrap();
    assert!(err < cl);
}

fn agent_fields(it: &ConversationItem) -> (&str, &str, bool, u32) {
    match it {
        ConversationItem::Agent {
            id,
            text,
            interrupted,
            played_ms,
            ..
        } => (id, text, *interrupted, *played_ms),
        other => panic!("not an agent item: {other:?}"),
    }
}

fn event_count(items: &[(String, ConversationItem)], id: &str) -> usize {
    items.iter().filter(|(i, _)| i == id).count()
}

#[tokio::test(start_paused = true)]
async fn s_text_only_response_while_previous_plays() {
    let mut h = harness(MockS2s::new(24_000), |_| {}).await;
    h.mock.send(audio(1000, 24_000));
    h.mock.send(response_end());
    sleep(Duration::from_millis(100)).await;
    h.mock.send(S2sOutput::AgentTranscript {
        text: "ok".into(),
        is_final: true,
    });
    h.mock.send(response_end());
    sleep(Duration::from_secs(2)).await;
    let conv = h.agent.conversation();
    assert_eq!(conv.len(), 2, "{conv:?}");
    let (id1, _, int1, played1) = agent_fields(&conv[0]);
    assert_eq!(played1, 1000);
    assert!(!int1);
    let (id2, text2, int2, played2) = agent_fields(&conv[1]);
    assert_eq!(text2, "ok");
    assert_eq!(played2, 0);
    assert!(!int2);
    let evs = agent_items(&drain(&mut h.rx));
    assert_eq!(event_count(&evs, id1), 1, "{evs:?}");
    assert_eq!(event_count(&evs, id2), 1, "{evs:?}");
    // Both finished: a final snapshot after stop() must not re-emit them.
    let (id1, id2) = (id1.to_string(), id2.to_string());
    h.agent.stop().await.unwrap();
    let after = agent_items(&drain(&mut h.rx));
    assert_eq!(event_count(&after, &id1), 0, "{after:?}");
    assert_eq!(event_count(&after, &id2), 0, "{after:?}");
}

#[tokio::test(start_paused = true)]
async fn t_interrupt_with_two_items_open() {
    let mut h = harness(MockS2s::new(24_000), |_| {}).await;
    h.mock.send(audio(1000, 24_000));
    h.mock.send(response_end());
    h.mock.send(audio(1000, 24_000));
    h.mock.send(response_end());
    sleep(Duration::from_millis(300)).await;
    h.mock.send(S2sOutput::Interrupted {
        output_index: Some(0),
    });
    sleep(Duration::from_millis(50)).await;
    let evs = agent_items(&drain(&mut h.rx));
    assert_eq!(evs.len(), 2, "{evs:?}");
    let (id1, _, int1, played1) = agent_fields(&evs[0].1);
    let (id2, _, int2, played2) = agent_fields(&evs[1].1);
    assert_ne!(id1, id2);
    assert!(int1 && int2);
    assert!((260..=340).contains(&played1), "played_ms={played1}");
    assert_eq!(played2, 0);
}

#[tokio::test(start_paused = true)]
async fn u_back_to_back_same_output_index() {
    let mut h = harness(MockS2s::new(24_000), |_| {}).await;
    h.mock.send(audio_idx(240, 24_000, 0));
    h.mock.send(response_end());
    h.mock.send(audio_idx(240, 24_000, 0));
    h.mock.send(response_end());
    sleep(Duration::from_secs(2)).await;
    let evs = agent_items(&drain(&mut h.rx));
    assert_eq!(evs.len(), 2, "{evs:?}");
    for (_, it) in &evs {
        let (_, _, interrupted, played) = agent_fields(it);
        assert!(!interrupted);
        assert_eq!(played, 240);
    }
    assert_ne!(evs[0].0, evs[1].0);
}

#[tokio::test(start_paused = true)]
async fn v_interrupt_after_natural_end_sends_no_extra_done() {
    let h = harness(MockS2s::new(24_000), |_| {}).await;
    h.mock.send(audio_idx(240, 24_000, 0));
    h.mock.send(response_end());
    sleep(Duration::from_secs(1)).await;
    h.mock.send(S2sOutput::Interrupted {
        output_index: Some(0),
    });
    sleep(Duration::from_millis(50)).await;
    let reports = h.mock.reports();
    let done: Vec<_> = reports
        .iter()
        .filter(|r| r.done && r.output_index == 0)
        .collect();
    assert_eq!(done.len(), 1, "{reports:?}");
    assert_eq!(done[0].played_ms, 240);
}

#[tokio::test(start_paused = true)]
async fn v_interrupt_after_stall_drain_without_response_end_sends_one_done() {
    let h = harness(MockS2s::new(24_000), |_| {}).await;
    h.mock.send(audio_idx(240, 24_000, 0));
    // No ResponseEnd: playback drains (natural end done:true), then the vendor interrupts.
    sleep(Duration::from_secs(1)).await;
    h.mock.send(S2sOutput::Interrupted {
        output_index: Some(0),
    });
    sleep(Duration::from_millis(50)).await;
    let reports = h.mock.reports();
    let done: Vec<_> = reports
        .iter()
        .filter(|r| r.done && r.output_index == 0)
        .collect();
    assert_eq!(done.len(), 1, "{reports:?}");
}

#[tokio::test(start_paused = true)]
async fn v_interrupt_of_unplayed_output_after_natural_end_sends_done() {
    let h = harness(MockS2s::new(24_000), |_| {}).await;
    h.mock.send(audio_idx(240, 24_000, 0));
    h.mock.send(response_end());
    sleep(Duration::from_secs(1)).await;
    // Output 1 never reaches the writer (text only), then the vendor cancels it.
    h.mock.send(S2sOutput::AgentTranscript {
        text: "hi".into(),
        is_final: false,
    });
    h.mock.send(S2sOutput::Interrupted {
        output_index: Some(1),
    });
    sleep(Duration::from_millis(50)).await;
    let reports = h.mock.reports();
    for idx in [0u32, 1] {
        let n = reports
            .iter()
            .filter(|r| r.done && r.output_index == idx)
            .count();
        assert_eq!(n, 1, "output {idx}: {reports:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn v_handler_sourced_submit_is_reported_as_handler() {
    let mut h = harness(MockS2s::new(24_000), |_| {}).await;
    h.mock.send(tool_call("c1"));
    sleep(Duration::from_millis(10)).await;
    h.agent
        .submit_tool_result_from("c1", "ok", false, ToolResultSource::Handler)
        .await
        .unwrap();
    let evs = drain(&mut h.rx);
    let res = evs.iter().find(|e| e.kind == K::ToolResult).unwrap();
    assert_eq!(res.source.as_deref(), Some("handler"));
    let item = h
        .agent
        .conversation()
        .into_iter()
        .find_map(|i| match i {
            ConversationItem::ToolCall { source, .. } => Some(source),
            _ => None,
        })
        .expect("tool_call item");
    assert_eq!(item.as_deref(), Some("handler"));
}

#[tokio::test(start_paused = true)]
async fn w_stop_during_start_closes_provider_and_emits_closed_once() {
    let mock = MockS2s::new(24_000);
    mock.set_open_delay(Duration::from_millis(500));
    let mut reg = VendorRegistry::new();
    reg.register_s2s(
        S2sVendor::Openai,
        Arc::new(MockS2sFactory::new(mock.clone())),
    );
    let cfg = RealtimeVoiceAgentConfig::new(S2sSessionConfig::new(S2sVendor::Openai));
    let agent = Arc::new(RealtimeVoiceAgent::new(cfg, Arc::new(reg)));
    agent.attach(Arc::new(|_, _| Ok(())));
    let mut rx = agent.subscribe_events();
    let starter = {
        let agent = agent.clone();
        tokio::spawn(async move { agent.start().await })
    };
    sleep(Duration::from_millis(100)).await;
    agent.stop().await.unwrap();
    let err = starter.await.unwrap().expect_err("start must fail");
    assert!(err.to_string().contains("stopped during start"), "{err}");
    assert!(mock.is_closed());
    let evs = drain(&mut rx);
    assert_eq!(evs.iter().filter(|e| e.kind == K::Closed).count(), 1);
    assert!(!evs.iter().any(|e| e.kind == K::SessionStarted));
    assert!(!agent.is_running());
}

#[tokio::test(start_paused = true)]
async fn n_stalled_provider_push_does_not_block_the_inbound_path() {
    let mock = MockS2s::new(24_000);
    mock.set_hang_push(true);
    let h = harness(mock, |_| {}).await;
    let t = std::time::Instant::now();
    // More frames than the sender queue holds: the oldest are dropped, none of the calls waits.
    for _ in 0..400 {
        h.agent
            .process_inbound_pcm(stereo_20ms(), 20)
            .await
            .unwrap();
    }
    assert!(
        t.elapsed() < Duration::from_millis(500),
        "inbound path blocked for {:?}",
        t.elapsed()
    );
    assert!(h.mock.pushes().is_empty());
}

#[tokio::test(start_paused = true)]
async fn p_push_failures_emit_one_error() {
    let mock = MockS2s::new(24_000);
    mock.set_fail_push(true);
    let mut h = harness(mock, |_| {}).await;
    for _ in 0..50 {
        h.agent
            .process_inbound_pcm(stereo_20ms(), 20)
            .await
            .unwrap();
    }
    sleep(Duration::from_millis(50)).await;
    // More frames after the first failure: still one error event in total.
    for _ in 0..10 {
        h.agent
            .process_inbound_pcm(stereo_20ms(), 20)
            .await
            .unwrap();
    }
    sleep(Duration::from_millis(50)).await;
    let errors: Vec<_> = drain(&mut h.rx)
        .into_iter()
        .filter(|e| {
            e.kind == node_webrtc_rust_speech::realtime_events::RealtimeEventKind::Error
                && e.code.as_deref() == Some("push_audio_failed")
        })
        .collect();
    assert_eq!(errors.len(), 1, "{errors:?}");
}

#[tokio::test(start_paused = true)]
async fn q_stop_emits_no_push_error() {
    let mut h = harness(MockS2s::new(24_000), |_| {}).await;
    for _ in 0..20 {
        h.agent
            .process_inbound_pcm(stereo_20ms(), 20)
            .await
            .unwrap();
    }
    h.mock.set_fail_push(true);
    h.mock.set_hang_close(true);
    h.agent.stop().await.unwrap();
    sleep(Duration::from_millis(50)).await;
    let events = drain(&mut h.rx);
    use node_webrtc_rust_speech::realtime_events::RealtimeEventKind as K;
    assert!(
        !events
            .iter()
            .any(|e| e.kind == K::Error && e.code.as_deref() == Some("push_audio_failed")),
        "{events:?}"
    );
    assert_eq!(events.iter().filter(|e| e.kind == K::Closed).count(), 1);
}

/// 20 ms of 48 kHz stereo s16le at a constant `level`.
fn stereo_20ms_level(level: i16) -> Bytes {
    let mut v = Vec::with_capacity(3840);
    for _ in 0..1920 {
        v.extend_from_slice(&level.to_le_bytes());
    }
    Bytes::from(v)
}

fn opening_agent(mock: &MockS2s) -> Arc<RealtimeVoiceAgent> {
    mock.set_open_delay(Duration::from_millis(500));
    let mut reg = VendorRegistry::new();
    reg.register_s2s(
        S2sVendor::Openai,
        Arc::new(MockS2sFactory::new(mock.clone())),
    );
    let cfg = RealtimeVoiceAgentConfig::new(S2sSessionConfig::new(S2sVendor::Openai));
    let agent = Arc::new(RealtimeVoiceAgent::new(cfg, Arc::new(reg)));
    agent.attach(Arc::new(|_, _| Ok(())));
    agent
}

/// Mean sample value of each push, in push order.
fn push_means(pushes: &[Bytes]) -> Vec<f64> {
    pushes
        .iter()
        .map(|p| {
            let s: Vec<i16> = p
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| i16::from_le_bytes(*c))
                .collect();
            s.iter().map(|&x| f64::from(x)).sum::<f64>() / s.len().max(1) as f64
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn x_inbound_during_open_reaches_provider_first_and_in_order() {
    let mock = MockS2s::new(24_000);
    let agent = opening_agent(&mock);
    let starter = {
        let agent = agent.clone();
        tokio::spawn(async move { agent.start().await })
    };
    // Two frames before `start` has even been polled, eight while `open` is in flight.
    for i in 0..2_i16 {
        agent
            .process_inbound_pcm(stereo_20ms_level(1000 + i * 1000), 20)
            .await
            .expect("frame before start is held");
    }
    sleep(Duration::from_millis(10)).await;
    for i in 2..10_i16 {
        agent
            .process_inbound_pcm(stereo_20ms_level(1000 + i * 1000), 20)
            .await
            .expect("frame during open is held");
        sleep(Duration::from_millis(20)).await;
    }
    assert!(
        mock.pushes().is_empty(),
        "nothing reaches the vendor before open"
    );
    starter.await.unwrap().unwrap();
    for i in 10..15_i16 {
        agent
            .process_inbound_pcm(stereo_20ms_level(1000 + i * 1000), 20)
            .await
            .unwrap();
    }
    sleep(Duration::from_millis(200)).await;
    let pushes = mock.pushes();
    let samples: usize = pushes.iter().map(|p| p.len() / 2).sum();
    assert!(
        (15 * 480 - 48..=15 * 480).contains(&samples),
        "all 15 frames reach the vendor: {samples} samples"
    );
    let means = push_means(&pushes);
    assert!(
        means[0] > 500.0,
        "first push is the first held frame: {means:?}"
    );
    for w in means.windows(2) {
        assert!(w[1] > w[0], "pushes keep arrival order: {means:?}");
    }
    agent.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn x_inbound_held_during_open_is_discarded_on_stop() {
    let mock = MockS2s::new(24_000);
    let agent = opening_agent(&mock);
    let starter = {
        let agent = agent.clone();
        tokio::spawn(async move { agent.start().await })
    };
    sleep(Duration::from_millis(10)).await;
    for _ in 0..5 {
        agent
            .process_inbound_pcm(stereo_20ms_level(1000), 20)
            .await
            .unwrap();
    }
    agent.stop().await.unwrap();
    assert!(agent
        .process_inbound_pcm(stereo_20ms_level(1000), 20)
        .await
        .is_err());
    starter.await.unwrap().expect_err("start must fail");
    sleep(Duration::from_millis(100)).await;
    assert!(
        mock.pushes().is_empty(),
        "held audio is never sent after stop"
    );
}

#[tokio::test(start_paused = true)]
async fn x_inbound_held_during_open_is_capped_at_5s_oldest_dropped() {
    let mock = MockS2s::new(24_000);
    let agent = opening_agent(&mock);
    mock.set_open_delay(Duration::from_millis(7_000));
    let starter = {
        let agent = agent.clone();
        tokio::spawn(async move { agent.start().await })
    };
    sleep(Duration::from_millis(10)).await;
    // 6 s of audio: the first 50 frames (level 1000) are dropped, 250 frames (level 2000) stay.
    for i in 0..300 {
        let level = if i < 50 { 1000 } else { 2000 };
        agent
            .process_inbound_pcm(stereo_20ms_level(level), 20)
            .await
            .unwrap();
    }
    starter.await.unwrap().unwrap();
    sleep(Duration::from_secs(1)).await;
    let pushes = mock.pushes();
    let samples: usize = pushes.iter().map(|p| p.len() / 2).sum();
    assert!(
        (250 * 480 - 48..=250 * 480).contains(&samples),
        "5 s reach the vendor: {samples} samples"
    );
    let means = push_means(&pushes);
    assert!(
        means.iter().skip(1).all(|m| (m - 2000.0).abs() < 50.0),
        "only the newest 5 s are kept"
    );
    agent.stop().await.unwrap();
}
