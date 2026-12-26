//! Transcript finals that `RealtimeVoiceAgent` derives for a vendor without any (OpenAI Live):
//! the scripted `MockS2s` with `emits_transcript_finals` off, tokio paused time.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use node_webrtc_rust_speech::s2s::{S2sOutput, S2sSessionConfig, S2sSpeaker, S2sVendor};
use node_webrtc_rust_speech::{
    ConversationItem, RealtimeEvent, RealtimeEventKind as K, RealtimeVoiceAgent,
    RealtimeVoiceAgentConfig, TextSource, VendorRegistry,
};
use node_webrtc_rust_vendor_mock::{MockS2s, MockS2sFactory};
use tokio::sync::broadcast;
use tokio::time::sleep;

struct H {
    agent: RealtimeVoiceAgent,
    mock: MockS2s,
    rx: broadcast::Receiver<RealtimeEvent>,
}

async fn harness(vendor_finals: bool) -> H {
    let mock = MockS2s::new(24_000);
    mock.set_emits_transcript_finals(vendor_finals);
    mock.set_emits_response_end(vendor_finals);
    let mut reg = VendorRegistry::new();
    reg.register_s2s(
        S2sVendor::Openai,
        Arc::new(MockS2sFactory::new(mock.clone())),
    );
    let cfg = RealtimeVoiceAgentConfig::new(S2sSessionConfig::new(S2sVendor::Openai));
    let agent = RealtimeVoiceAgent::new(cfg, Arc::new(reg));
    agent.attach(Arc::new(|_, _| Ok(())));
    let rx = agent.subscribe_events();
    agent.start().await.unwrap();
    H { agent, mock, rx }
}

impl H {
    fn user(&self, text: &str, start_ms: u64) {
        self.said(S2sSpeaker::User, text, start_ms);
    }

    fn agent(&self, text: &str, start_ms: u64) {
        self.said(S2sSpeaker::Agent, text, start_ms);
    }

    fn said(&self, speaker: S2sSpeaker, text: &str, start_ms: u64) {
        self.mock.send(S2sOutput::TimedTranscript {
            speaker,
            text: text.into(),
            start_ms: Some(start_ms),
            end_ms: Some(start_ms + 200),
        });
    }

    fn audio(&self, ms: usize) {
        self.mock.send(S2sOutput::Audio {
            pcm: Bytes::from(vec![1u8; 24 * 2 * ms]),
            sample_rate: 24_000,
            output_index: None,
        });
    }

    fn tool_call(&self) {
        self.mock.send(S2sOutput::ToolCall {
            call_id: "c1".into(),
            name: "lookup".into(),
            arguments: "{}".into(),
        });
    }

    /// Lets the agent handle what was sent; far shorter than any playback.
    async fn settle(&self) {
        sleep(Duration::from_millis(5)).await;
    }

    /// Lets playback drain, so the open agent item finishes.
    async fn playback_ends(&self) {
        sleep(Duration::from_secs(3)).await;
    }

    /// Finals, tool calls, items and `Closed` since the last call: `U:` / `A:` are finals, `u:` /
    /// `a:` conversation items.
    fn story(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(ev) = self.rx.try_recv() {
            let text = ev.text.clone().unwrap_or_default();
            out.push(match (ev.kind, ev.item) {
                (K::UserTranscriptFinal, _) => {
                    assert!(ev.is_final);
                    format!("U:{text}")
                }
                (K::AgentTranscriptFinal, _) => {
                    assert!(ev.is_final);
                    format!("A:{text}")
                }
                (K::ToolCall, _) => "tool".into(),
                (K::Closed, _) => "closed".into(),
                (_, Some(ConversationItem::User { text, .. })) => format!("u:{text}"),
                (_, Some(ConversationItem::Agent { text, .. })) => format!("a:{text}"),
                _ => continue,
            });
        }
        out
    }
}

#[tokio::test(start_paused = true)]
async fn one_final_per_side_with_the_exact_text_before_its_item() {
    let mut h = harness(false).await;
    h.user("What is", 1000);
    h.user(" the  the weather?", 1200);
    h.agent("It is", 3000);
    h.audio(200);
    h.agent(" sunny. ", 3200);
    h.settle().await;
    assert!(h.story().is_empty(), "nothing is final yet");
    h.playback_ends().await;
    assert_eq!(
        h.story(),
        [
            "U:What is the  the weather?",
            "u:What is the  the weather?",
            "A:It is sunny. ",
            "a:It is sunny. ",
        ]
    );
    for item in h.agent.conversation() {
        let (ConversationItem::User { text_source, .. }
        | ConversationItem::Agent { text_source, .. }) = item
        else {
            panic!("{item:?}");
        };
        assert_eq!(text_source, TextSource::AssembledDeltas);
    }
    h.agent.stop().await.unwrap();
    assert_eq!(h.story(), ["closed"], "no second final at session end");
}

/// CI run 51847453826: the first output fragment came at +5353 ms, the last input fragment at
/// +5545 ms.
#[tokio::test(start_paused = true)]
async fn user_fragment_before_t_joins_the_pending_turn() {
    let mut h = harness(false).await;
    h.user("What is the", 1000);
    h.agent("It is", 5000);
    h.settle().await;
    h.user(" weather?", 4999);
    h.audio(200);
    h.playback_ends().await;
    assert_eq!(
        h.story(),
        [
            "U:What is the weather?",
            "u:What is the weather?",
            "A:It is",
            "a:It is"
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn user_fragment_at_t_starts_the_next_turn() {
    let mut h = harness(false).await;
    h.user("first", 1000);
    h.audio(1000);
    h.agent("reply", 5000);
    h.user("second", 5000);
    h.settle().await;
    assert_eq!(h.story(), ["U:first", "u:first"]);
    // The agent keeps talking over it, then the caller goes on: still one turn.
    h.audio(100);
    h.user(" part", 5400);
    h.playback_ends().await;
    assert_eq!(h.story(), ["A:reply", "a:reply"]);
    h.agent("answer", 9000);
    h.audio(100);
    h.playback_ends().await;
    assert_eq!(
        h.story(),
        ["U:second part", "u:second part", "A:answer", "a:answer"]
    );
}

#[tokio::test(start_paused = true)]
async fn short_remark_the_agent_talks_over_is_final_with_that_agent_turn() {
    let mut h = harness(false).await;
    h.agent("Once", 1000);
    h.audio(1000);
    h.user("uh-huh", 1500);
    h.agent(" upon a time", 2000);
    h.playback_ends().await;
    assert_eq!(
        h.story(),
        [
            "U:uh-huh",
            "u:uh-huh",
            "A:Once upon a time",
            "a:Once upon a time"
        ]
    );
    h.user("next", 9000);
    h.settle().await;
    h.agent.stop().await.unwrap();
    assert_eq!(h.story(), ["U:next", "u:next", "closed"]);
}

#[tokio::test(start_paused = true)]
async fn user_final_comes_before_the_tool_call() {
    let mut h = harness(false).await;
    h.user("what time is it", 1000);
    h.tool_call();
    h.settle().await;
    assert_eq!(
        h.story(),
        ["U:what time is it", "u:what time is it", "tool"]
    );
    h.agent
        .submit_tool_result("c1", "12:00", false)
        .await
        .unwrap();
    h.agent("It is noon", 5000);
    h.audio(100);
    h.playback_ends().await;
    assert_eq!(h.story(), ["A:It is noon", "a:It is noon"]);
}

#[tokio::test(start_paused = true)]
async fn audio_before_the_first_output_transcript_keeps_the_turn_pending() {
    let mut h = harness(false).await;
    h.user("What is", 1000);
    h.audio(300);
    h.settle().await;
    // T is unknown, so any start time is appended.
    h.user(" the weather?", 4000);
    h.settle().await;
    assert!(h.story().is_empty());
    h.agent("Sunny", 5000);
    h.playback_ends().await;
    assert_eq!(
        h.story(),
        [
            "U:What is the weather?",
            "u:What is the weather?",
            "A:Sunny",
            "a:Sunny"
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn hang_up_mid_reply_finalises_both_turns_before_closed() {
    for vendor_closes in [false, true] {
        let mut h = harness(false).await;
        h.user("tell me", 1000);
        h.audio(5000);
        h.agent("Once upon", 3000);
        h.settle().await;
        if vendor_closes {
            h.mock.send(S2sOutput::Closed { reason: "x".into() });
            h.settle().await;
        } else {
            h.agent.stop().await.unwrap();
        }
        assert_eq!(
            h.story(),
            [
                "U:tell me",
                "u:tell me",
                "A:Once upon",
                "a:Once upon",
                "closed"
            ]
        );
    }
}

#[tokio::test(start_paused = true)]
async fn hang_up_before_any_reply_finalises_the_open_user_turn() {
    let mut h = harness(false).await;
    h.user("hello?", 1000);
    h.settle().await;
    h.agent.stop().await.unwrap();
    assert_eq!(h.story(), ["U:hello?", "u:hello?", "closed"]);
}

#[tokio::test(start_paused = true)]
async fn interruption_finalises_both_turns() {
    let mut h = harness(false).await;
    h.user("tell me", 1000);
    h.audio(5000);
    h.agent("Once upon", 3000);
    h.settle().await;
    h.mock.send(S2sOutput::Interrupted { output_index: None });
    h.settle().await;
    assert_eq!(
        h.story(),
        ["U:tell me", "u:tell me", "A:Once upon", "a:Once upon"]
    );
}

#[tokio::test(start_paused = true)]
async fn two_turns_get_two_finals_per_side() {
    let mut h = harness(false).await;
    for (i, at) in [(1, 1000), (2, 20_000)] {
        h.user(&format!("question {i}"), at);
        h.agent(&format!("answer {i}"), at + 2000);
        h.audio(200);
        h.playback_ends().await;
        assert_eq!(
            h.story(),
            [
                format!("U:question {i}"),
                format!("u:question {i}"),
                format!("A:answer {i}"),
                format!("a:answer {i}"),
            ]
        );
    }
}

#[tokio::test(start_paused = true)]
async fn blank_turns_get_no_final() {
    let mut h = harness(false).await;
    h.user("", 1000);
    h.user(" ", 1100);
    h.audio(200);
    h.agent("", 3000);
    h.agent("  ", 3100);
    h.playback_ends().await;
    h.agent.stop().await.unwrap();
    let story = h.story();
    assert!(
        !story.iter().any(|s| s.starts_with(['U', 'A'])),
        "{story:?}"
    );
}

/// The late text is not lost and the item gets no second final: it is emitted again, same id.
#[tokio::test(start_paused = true)]
async fn text_of_a_finished_turn_updates_its_item_without_a_second_final() {
    let mut h = harness(false).await;
    h.user("one", 1000);
    h.agent("reply", 3000);
    h.audio(200);
    h.playback_ends().await;
    h.story();
    h.user(" more", 2999);
    h.settle().await;
    assert_eq!(h.story(), ["u:one more"]);
    h.user("two", 8000);
    h.agent(" tail", 3200);
    h.settle().await;
    assert_eq!(h.story(), ["a:reply tail"]);
    h.agent("next", 9000);
    h.audio(200);
    h.playback_ends().await;
    assert_eq!(h.story(), ["U:two", "u:two", "A:next", "a:next"]);
    assert_eq!(h.agent.conversation().len(), 4);
}

#[tokio::test(start_paused = true)]
async fn agent_text_without_audio_is_final_when_the_user_speaks_again() {
    let mut h = harness(false).await;
    h.user("one", 1000);
    h.agent("silent reply", 3000);
    h.playback_ends().await;
    assert!(h.story().is_empty());
    h.user("two", 8000);
    h.settle().await;
    assert_eq!(
        h.story(),
        ["U:one", "u:one", "A:silent reply", "a:silent reply"]
    );
}

/// The vendor's own user final can arrive after the reply started and closed the assembled item.
#[tokio::test(start_paused = true)]
async fn vendor_with_real_finals_gets_no_derived_ones() {
    let mut h = harness(true).await;
    let user = |text: &str, is_final| S2sOutput::UserTranscript {
        text: text.into(),
        is_final,
    };
    h.mock.send(user("hel", false));
    h.audio(200);
    h.mock.send(S2sOutput::AgentTranscript {
        text: "hi".into(),
        is_final: false,
    });
    h.settle().await;
    assert_eq!(h.story(), ["u:hel"]);
    h.mock.send(user("hello", true));
    h.mock.send(S2sOutput::AgentTranscript {
        text: "hi there".into(),
        is_final: true,
    });
    h.mock.send(S2sOutput::ResponseEnd {
        status: "completed".into(),
    });
    h.playback_ends().await;
    h.agent.stop().await.unwrap();
    let finals: Vec<_> = h
        .story()
        .into_iter()
        .filter(|s| s.starts_with(['U', 'A']))
        .collect();
    assert_eq!(finals, ["U:hello", "A:hi there"]);
}
