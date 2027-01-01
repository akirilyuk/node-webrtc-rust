//! Transcript finals that `RealtimeVoiceAgent` derives for a vendor without any (OpenAI Live):
//! the scripted `MockS2s` with `emits_transcript_finals` off, tokio paused time.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use node_webrtc_rust_speech::s2s::{S2sOutput, S2sSessionConfig, S2sSpeaker, S2sVendor};
use node_webrtc_rust_speech::{
    ConversationItem, RealtimeEvent, RealtimeEventKind as K, RealtimeVoiceAgent,
    RealtimeVoiceAgentConfig, TextSource, ToolCallAnswer, VendorRegistry,
};
use node_webrtc_rust_vendor_mock::{MockS2s, MockS2sFactory};
use tokio::sync::broadcast;
use tokio::time::{sleep, Instant};

struct H {
    agent: RealtimeVoiceAgent,
    mock: MockS2s,
    rx: broadcast::Receiver<RealtimeEvent>,
}

async fn harness(vendor_finals: bool) -> H {
    harness_with(vendor_finals, |_| {}).await
}

async fn harness_with(vendor_finals: bool, tweak: impl FnOnce(&mut RealtimeVoiceAgentConfig)) -> H {
    let mock = MockS2s::new(24_000);
    mock.set_emits_transcript_finals(vendor_finals);
    mock.set_emits_response_end(vendor_finals);
    let mut reg = VendorRegistry::new();
    reg.register_s2s(
        S2sVendor::Openai,
        Arc::new(MockS2sFactory::new(mock.clone())),
    );
    let mut cfg = RealtimeVoiceAgentConfig::new(S2sSessionConfig::new(S2sVendor::Openai));
    tweak(&mut cfg);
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
        self.tool_call_id("c1");
    }

    fn tool_call_id(&self, id: &str) {
        self.mock.send(S2sOutput::ToolCall {
            call_id: id.into(),
            name: "lookup".into(),
            arguments: "{}".into(),
        });
    }

    fn cancel(&self, ids: &[&str]) {
        self.mock.send(S2sOutput::ToolCallCancelled {
            call_ids: ids.iter().map(|id| id.to_string()).collect(),
        });
    }

    /// Counts the calls that reach the tool handler.
    fn count_handler_calls(&self) -> Arc<AtomicUsize> {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        self.agent.set_tool_handler(Some(Arc::new(move |_| {
            seen.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                ToolCallAnswer {
                    output: "ok".into(),
                    is_error: false,
                }
            })
        })));
        calls
    }

    /// Counts the written frames that are not silence.
    fn count_voiced_frames(&self) -> Arc<AtomicUsize> {
        let voiced = Arc::new(AtomicUsize::new(0));
        let count = voiced.clone();
        self.agent.detach_media();
        let writer = move |pcm: Bytes, _| {
            let is_voiced = pcm.iter().any(|b| *b != 0);
            count.fetch_add(usize::from(is_voiced), Ordering::SeqCst);
            Ok(())
        };
        self.agent.resume_media(Arc::new(writer)).unwrap();
        voiced
    }

    fn tool_items(&self) -> usize {
        let items = self.agent.conversation();
        let is_call = |i: &&ConversationItem| matches!(i, ConversationItem::ToolCall { .. });
        items.iter().filter(is_call).count()
    }

    /// Lets the agent handle what was sent; far shorter than any playback.
    async fn settle(&self) {
        sleep(Duration::from_millis(5)).await;
    }

    /// Lets the hold of a tool call that came right after the user's words end.
    async fn hold_ends(&self) {
        sleep(Duration::from_millis(405)).await;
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
                (K::ToolCall, _) => match ev.call_id.as_deref() {
                    Some("c1") => "tool".into(),
                    id => format!("tool {id:?}"),
                },
                (K::ToolCallCancelled, _) => format!("cancelled {:?}", ev.call_ids),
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

const PHRASE_STARTS: [u64; 8] = [1600, 1800, 2200, 2600, 3200, 3400, 3600, 4000];

/// Fragment times seen live. Run 51918106647: the answer starts at 4400, before the caller's last
/// words (4600 and 4800 with `gpt-live-1.2`, 4600 with `gpt-live-1.1`). Run 51927389005,
/// `gpt-live-1.1`: the whole reply (4200 to 4600) is over before the caller's last word.
#[tokio::test(start_paused = true)]
async fn live_timelines_give_one_user_final_with_the_full_text() {
    use S2sSpeaker::{Agent, User};
    let v12 = [
        (Agent, 4400),
        (User, 4600),
        (Agent, 4600),
        (User, 4800),
        (Agent, 4800),
        (Agent, 5000),
        (Agent, 5200),
    ];
    let v11 = [(Agent, 4400), (User, 4600), (Agent, 4600)];
    let v11_short = [(Agent, 4200), (Agent, 4400), (User, 4600)];
    for overlap in [&v12[..], &v11[..], &v11_short[..]] {
        let mut h = harness(false).await;
        let (mut user, mut agent) = (String::new(), String::new());
        let phrase = PHRASE_STARTS.iter().map(|at| (User, *at));
        for (speaker, at) in phrase.chain(overlap.iter().copied()) {
            let text = format!(" w{at}");
            match speaker {
                User => user.push_str(&text),
                Agent => agent.push_str(&text),
            }
            h.said(speaker, &text, at);
            if speaker == Agent {
                h.audio(200);
            }
            sleep(Duration::from_millis(100)).await;
        }
        h.playback_ends().await;
        h.agent.stop().await.unwrap();
        assert_eq!(
            h.story(),
            [
                format!("U:{user}"),
                format!("u:{user}"),
                format!("A:{agent}"),
                format!("a:{agent}"),
                "closed".into(),
            ]
        );
    }
}

#[tokio::test(start_paused = true)]
async fn question_after_the_agent_text_but_before_playback_drains_is_its_own_turn() {
    let mut h = harness(false).await;
    h.user("first", 1000);
    h.agent("yes", 1100);
    h.audio(1000);
    h.settle().await;
    // The caller's last word ends at 1600, after the reply (1300).
    h.user(" question", 1400);
    h.user("and", 2600);
    h.user(" the second", 2800);
    h.settle().await;
    assert!(
        h.story().is_empty(),
        "final only when the agent turn closes"
    );
    h.playback_ends().await;
    assert_eq!(
        h.story(),
        ["U:first question", "u:first question", "A:yes", "a:yes"]
    );
    h.user(" one?", 3000);
    h.agent("answer", 9000);
    h.audio(100);
    h.playback_ends().await;
    assert_eq!(
        h.story(),
        [
            "U:and the second one?",
            "u:and the second one?",
            "A:answer",
            "a:answer"
        ]
    );
}

/// The caller's first words end at 1200, the reply at 1500.
#[tokio::test(start_paused = true)]
async fn pause_constant_is_inclusive() {
    for (start, is_next_turn) in [(2199, false), (2200, true)] {
        let mut h = harness(false).await;
        h.user("one", 1000);
        h.agent("ok", 1300);
        h.audio(500);
        h.user(" two", start);
        h.playback_ends().await;
        h.agent.stop().await.unwrap();
        let expected: &[&str] = if is_next_turn {
            &[
                "U:one", "u:one", "A:ok", "a:ok", "U: two", "u: two", "closed",
            ]
        } else {
            &["U:one two", "u:one two", "A:ok", "a:ok", "closed"]
        };
        assert_eq!(h.story(), expected, "second fragment at {start}");
    }
}

#[tokio::test(start_paused = true)]
async fn long_pause_before_the_agent_text_ended_does_not_split() {
    let mut h = harness(false).await;
    h.user("one", 1000);
    h.agent("a long", 2000);
    h.audio(500);
    h.user(" two", 3000);
    h.agent(" reply", 3200);
    h.playback_ends().await;
    assert_eq!(
        h.story(),
        ["U:one two", "u:one two", "A:a long reply", "a:a long reply"]
    );
}

/// Nothing precedes the greeting, so what the caller says after it stays open as one turn, however
/// quickly they answer.
#[tokio::test(start_paused = true)]
async fn answer_to_a_greeting_stays_open_when_the_greeting_closes() {
    let mut h = harness(false).await;
    h.agent("How can I help?", 0);
    h.audio(500);
    h.user("A table", 200);
    h.playback_ends().await;
    assert_eq!(h.story(), ["A:How can I help?", "a:How can I help?"]);
    h.user(" for two", 500);
    h.agent("Sure", 2000);
    h.audio(100);
    h.playback_ends().await;
    assert_eq!(
        h.story(),
        ["U:A table for two", "u:A table for two", "A:Sure", "a:Sure"]
    );
}

#[tokio::test(start_paused = true)]
async fn hang_up_during_playback_also_finalises_the_next_question() {
    let mut h = harness(false).await;
    h.user("first", 1000);
    h.agent("reply", 5000);
    h.audio(5000);
    h.user("second", 5300);
    h.settle().await;
    h.agent.stop().await.unwrap();
    assert_eq!(
        h.story(),
        ["U:first", "u:first", "A:reply", "a:reply", "U:second", "u:second", "closed"]
    );
}

#[tokio::test(start_paused = true)]
async fn agent_turn_without_transcript_ends_the_whole_user_turn() {
    let mut h = harness(false).await;
    h.user("one", 1000);
    h.audio(200);
    h.settle().await;
    h.user(" more", 9000);
    h.playback_ends().await;
    assert_eq!(h.story(), ["U:one more", "u:one more", "a:"]);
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
    h.hold_ends().await;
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

/// Q1, the answer, Q2, then a tool call while the answer still plays: two user finals, each once.
#[tokio::test(start_paused = true)]
async fn tool_call_during_playback_splits_the_next_question() {
    let mut h = harness(false).await;
    h.user("Q1", 1000);
    h.agent("Answer", 2000);
    h.audio(5000);
    h.user("Q2", 4000);
    h.tool_call();
    h.hold_ends().await;
    assert_eq!(h.story(), ["U:Q1", "u:Q1", "U:Q2", "u:Q2", "tool"]);
    sleep(Duration::from_secs(6)).await;
    assert_eq!(h.story(), ["A:Answer", "a:Answer"]);
    h.agent.stop().await.unwrap();
    assert_eq!(h.story(), ["closed"]);
}

#[tokio::test(start_paused = true)]
async fn tool_call_with_a_second_fragment_close_to_the_first_is_one_final() {
    let mut h = harness(false).await;
    h.user("Q1", 1000);
    h.agent("Answer", 2000);
    h.audio(5000);
    h.user("Q2", 4000);
    h.user("more", 4300);
    h.tool_call();
    h.hold_ends().await;
    assert_eq!(h.story(), ["U:Q1", "u:Q1", "U:Q2more", "u:Q2more", "tool"]);
}

#[tokio::test(start_paused = true)]
async fn tool_call_with_a_second_fragment_overlapping_the_agent_is_one_final() {
    let mut h = harness(false).await;
    h.user("Q1", 1000);
    h.user("Q2", 1300);
    h.agent("Answer", 1500);
    h.audio(5000);
    h.tool_call();
    h.hold_ends().await;
    assert_eq!(h.story(), ["U:Q1Q2", "u:Q1Q2", "tool"]);
}

#[tokio::test(start_paused = true)]
async fn late_fragment_after_the_tool_call_split_joins_the_first_question() {
    let mut h = harness(false).await;
    h.user("Q1", 1000);
    h.agent("Answer", 2000);
    h.audio(5000);
    h.user("Q2", 4000);
    h.tool_call();
    h.hold_ends().await;
    h.story();
    // Starts before the agent's end (2200): belongs to Q1.
    h.user("late", 2100);
    h.settle().await;
    let story = h.story();
    assert_eq!(story, ["u:Q1late"], "{story:?}");
}

#[tokio::test(start_paused = true)]
async fn agent_first_then_one_question_then_tool_call_is_one_final() {
    let mut h = harness(false).await;
    h.agent("Hello", 0);
    h.audio(5000);
    h.user("Q1", 1000);
    h.tool_call();
    h.hold_ends().await;
    assert_eq!(h.story(), ["U:Q1", "u:Q1", "tool"]);
}

/// A blocking `report_playback` must not hold back the items of an interruption.
#[tokio::test(start_paused = true)]
async fn interruption_items_precede_closed_while_report_playback_blocks() {
    let mut h = harness(false).await;
    h.mock.set_block_report(true);
    h.user("Q1", 1000);
    h.agent("Answer", 2000);
    h.audio(5000);
    h.settle().await;
    h.mock.send(S2sOutput::Interrupted { output_index: None });
    h.settle().await;
    h.agent.stop().await.unwrap();
    let story = h.story();
    let closed = story.iter().position(|e| e == "closed").expect("closed");
    for want in ["u:Q1", "a:Answer"] {
        let at: Vec<_> = story
            .iter()
            .enumerate()
            .filter(|(_, e)| *e == want)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(at.len(), 1, "{want} in {story:?}");
        assert!(at[0] < closed, "{want} after closed in {story:?}");
    }
}

/// A tool call while the media is detached splits the questions as it does when attached, and the
/// resume repeats no final.
#[tokio::test(start_paused = true)]
async fn tool_call_while_detached_splits_the_questions_and_resume_repeats_no_final() {
    let mut h = harness(false).await;
    h.user("Q1", 1000);
    h.agent("Answer", 2000);
    h.audio(3000);
    sleep(Duration::from_millis(500)).await;
    h.agent.detach_media();
    h.user("Q2", 4000);
    h.tool_call();
    sleep(Duration::from_secs(10)).await;
    assert_eq!(h.story(), ["U:Q1", "u:Q1", "U:Q2", "u:Q2", "tool"]);
    h.agent.resume_media(Arc::new(|_, _| Ok(()))).unwrap();
    h.user("late", 2100);
    h.playback_ends().await;
    assert_eq!(h.story(), ["u:Q1late", "A:Answer", "a:Answer"]);
    h.user("Q3", 14_000);
    h.agent("A3", 15_000);
    h.audio(100);
    h.playback_ends().await;
    assert_eq!(h.story(), ["U:Q3", "u:Q3", "A:A3", "a:A3"]);
    h.agent.stop().await.unwrap();
    assert_eq!(h.story(), ["closed"]);
}

/// An interruption while detached ends the speaking although the playback report blocks.
#[tokio::test(start_paused = true)]
async fn interruption_while_detached_ends_speaking_although_the_playback_report_blocks() {
    let mut h = harness(false).await;
    h.user("Q1", 1000);
    h.agent("Answer", 2000);
    h.audio(5000);
    sleep(Duration::from_millis(505)).await;
    h.agent.detach_media();
    sleep(Duration::from_secs(1)).await;
    while h.rx.try_recv().is_ok() {}
    h.mock.set_block_report(true);
    h.mock.send(S2sOutput::Interrupted { output_index: None });
    h.settle().await;
    let mut kinds = Vec::new();
    while let Ok(ev) = h.rx.try_recv() {
        kinds.push(ev.kind);
    }
    assert_eq!(
        kinds,
        [
            K::Interrupted,
            K::UserTranscriptFinal,
            K::ConversationItem,
            K::AgentTranscriptFinal,
            K::ConversationItem,
            K::AgentSpeakingEnd,
        ],
        "{kinds:?}"
    );
    h.agent.resume_media(Arc::new(|_, _| Ok(()))).unwrap();
    h.agent.stop().await.unwrap();
    assert_eq!(h.story(), ["closed"]);
}

// ---- tool calls that wait for the last words of the question ----

/// Live run 53079918118: the last word came 2 ms after the call, 279 ms after the word before it.
#[tokio::test(start_paused = true)]
async fn last_word_just_after_the_tool_call_is_in_the_one_final_before_it() {
    let mut h = harness(false).await;
    h.user("what time", 4600);
    h.user(" is", 4800);
    sleep(Duration::from_millis(277)).await;
    h.tool_call();
    sleep(Duration::from_millis(2)).await;
    h.user(" it?", 5000);
    h.hold_ends().await;
    assert_eq!(
        h.story(),
        ["U:what time is it?", "u:what time is it?", "tool"]
    );
    h.agent.stop().await.unwrap();
    assert_eq!(h.story(), ["closed"]);
}

/// The hold counts from the last word, not from the call.
#[tokio::test(start_paused = true)]
async fn tool_call_waits_only_for_the_rest_of_the_settle_time() {
    let mut h = harness(false).await;
    h.user("what time is it", 1000);
    sleep(Duration::from_millis(300)).await;
    h.tool_call();
    sleep(Duration::from_millis(95)).await;
    assert!(h.story().is_empty());
    sleep(Duration::from_millis(10)).await;
    assert_eq!(
        h.story(),
        ["U:what time is it", "u:what time is it", "tool"]
    );
}

#[tokio::test(start_paused = true)]
async fn tool_call_with_an_old_last_word_or_no_open_question_is_not_held() {
    let mut h = harness(false).await;
    h.tool_call_id("c0");
    h.settle().await;
    assert_eq!(h.story(), [r#"tool Some("c0")"#]);
    h.user("what time is it", 1000);
    sleep(Duration::from_millis(400)).await;
    h.tool_call();
    h.tool_call_id("c2");
    h.settle().await;
    assert_eq!(
        h.story(),
        [
            "U:what time is it",
            "u:what time is it",
            "tool",
            r#"tool Some("c2")"#
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn tool_call_hold_is_capped_while_words_keep_coming_and_later_words_are_not_lost() {
    let mut h = harness(false).await;
    h.user("w0", 1000);
    h.tool_call();
    for i in 1..8 {
        sleep(Duration::from_millis(50)).await;
        h.user(&format!(" w{i}"), 1000 + i * 200);
    }
    sleep(Duration::from_millis(45)).await;
    assert!(h.story().is_empty(), "395 ms after the call");
    sleep(Duration::from_millis(10)).await;
    let text = "w0 w1 w2 w3 w4 w5 w6 w7";
    assert_eq!(
        h.story(),
        [format!("U:{text}"), format!("u:{text}"), "tool".into()]
    );
    h.user(" w8", 2600);
    h.settle().await;
    h.agent.stop().await.unwrap();
    assert_eq!(h.story(), ["U: w8", "u: w8", "closed"]);
}

#[tokio::test(start_paused = true)]
async fn held_tool_calls_keep_their_order_and_come_once() {
    let mut h = harness(false).await;
    let handled = h.count_handler_calls();
    h.user("both", 1000);
    h.tool_call();
    sleep(Duration::from_millis(100)).await;
    h.tool_call_id("c2");
    h.tool_call();
    sleep(Duration::from_millis(100)).await;
    h.tool_call_id("c3");
    sleep(Duration::from_millis(195)).await;
    assert!(h.story().is_empty());
    sleep(Duration::from_millis(10)).await;
    assert_eq!(
        h.story(),
        [
            "U:both",
            "u:both",
            "tool",
            r#"tool Some("c2")"#,
            r#"tool Some("c3")"#
        ]
    );
    sleep(Duration::from_secs(2)).await;
    assert!(h.story().is_empty());
    assert_eq!(handled.load(Ordering::SeqCst), 3);
    assert_eq!(h.mock.tool_results().len(), 3);
}

#[tokio::test(start_paused = true)]
async fn tool_call_cancelled_while_held_never_reaches_the_host() {
    let mut h = harness(false).await;
    h.tool_call_id("c0");
    h.settle().await;
    assert_eq!(h.story(), [r#"tool Some("c0")"#]);
    let handled = h.count_handler_calls();
    h.user("question", 1000);
    h.tool_call();
    h.tool_call_id("c2");
    h.tool_call_id("c3");
    h.settle().await;
    h.cancel(&["c1"]);
    h.settle().await;
    assert!(h.story().is_empty(), "the host never saw c1");
    h.cancel(&["c0", "c3"]);
    h.settle().await;
    assert_eq!(h.story(), [r#"cancelled ["c0"]"#]);
    h.hold_ends().await;
    assert_eq!(
        h.story(),
        ["U:question", "u:question", r#"tool Some("c2")"#]
    );
    sleep(Duration::from_secs(2)).await;
    assert_eq!(handled.load(Ordering::SeqCst), 1);
    assert_eq!(h.tool_items(), 2, "c0 and c2");
}

/// The close of the vendor takes up to 2 s, longer than the hold.
#[tokio::test(start_paused = true)]
async fn session_end_while_a_tool_call_is_held_gives_the_final_and_no_tool() {
    for end in ["stop", "stop with a hanging close", "closed", "fatal error"] {
        let mut h = harness(false).await;
        let handled = h.count_handler_calls();
        h.user("question", 1000);
        h.tool_call();
        h.settle().await;
        match end {
            "closed" => h.mock.send(S2sOutput::Closed { reason: "x".into() }),
            "fatal error" => h.mock.send(S2sOutput::Error {
                code: None,
                message: "x".into(),
                fatal: true,
            }),
            _ => {
                h.mock.set_hang_close(end != "stop");
                h.agent.stop().await.unwrap();
            }
        }
        sleep(Duration::from_secs(3)).await;
        assert_eq!(h.story(), ["U:question", "u:question", "closed"], "{end}");
        assert_eq!(handled.load(Ordering::SeqCst), 0, "{end}");
        assert_eq!(h.tool_items(), 0, "{end}");
    }
}

#[tokio::test(start_paused = true)]
async fn vendor_with_its_own_finals_gets_tool_calls_without_a_hold() {
    let mut h = harness(true).await;
    h.mock.send(S2sOutput::UserTranscript {
        text: "what time".into(),
        is_final: false,
    });
    h.tool_call();
    h.settle().await;
    assert_eq!(h.story(), ["tool"]);
}

#[tokio::test(start_paused = true)]
async fn agent_audio_and_text_flow_while_a_tool_call_is_held() {
    let mut h = harness(false).await;
    let voiced = h.count_voiced_frames();
    h.user("question", 1000);
    h.tool_call();
    sleep(Duration::from_millis(50)).await;
    h.audio(1000);
    h.agent("One", 1300);
    sleep(Duration::from_millis(250)).await;
    let played = voiced.load(Ordering::SeqCst);
    assert!((12..=14).contains(&played), "20 ms frames: {played}");
    let mut partials = 0;
    while let Ok(ev) = h.rx.try_recv() {
        assert_ne!(ev.kind, K::ToolCall, "still held");
        partials += usize::from(ev.kind == K::AgentTranscriptPartial);
    }
    assert_eq!(partials, 1);
    sleep(Duration::from_millis(105)).await;
    assert_eq!(h.story(), ["U:question", "u:question", "tool"]);
}

/// 30 ms just before the hold ends and 30 ms just after it play as three frames, not as two
/// padded pairs: the shorter wait for the vendor is not the end of its audio.
#[tokio::test(start_paused = true)]
async fn end_of_a_hold_does_not_pad_the_agent_audio() {
    let mut h = harness(false).await;
    let voiced = h.count_voiced_frames();
    h.user("question", 1000);
    h.tool_call();
    sleep(Duration::from_millis(390)).await;
    h.audio(30);
    sleep(Duration::from_millis(20)).await;
    assert_eq!(h.story(), ["U:question", "u:question", "tool"]);
    h.audio(30);
    h.playback_ends().await;
    assert_eq!(voiced.load(Ordering::SeqCst), 3);
}

/// An interruption that ends the question releases the call at once. After a greeting the question
/// stays open, and the call waits for its settle time. A blocking playback report delays neither.
#[tokio::test(start_paused = true)]
async fn interruption_while_a_tool_call_is_held_does_not_lose_it_although_the_report_blocks() {
    let mut h = harness(false).await;
    h.mock.set_block_report(true);
    h.user("question", 1000);
    h.tool_call();
    h.agent("Well", 2000);
    h.audio(5000);
    h.settle().await;
    assert!(h.story().is_empty());
    h.mock.send(S2sOutput::Interrupted { output_index: None });
    h.settle().await;
    assert_eq!(
        h.story(),
        ["U:question", "u:question", "A:Well", "a:Well", "tool"]
    );

    let mut h = harness(false).await;
    h.mock.set_block_report(true);
    h.agent("Hello", 0);
    h.audio(5000);
    h.user("question", 1000);
    h.tool_call();
    h.settle().await;
    h.mock.send(S2sOutput::Interrupted { output_index: None });
    h.settle().await;
    assert_eq!(h.story(), ["A:Hello", "a:Hello"]);
    h.hold_ends().await;
    assert_eq!(h.story(), ["U:question", "u:question", "tool"]);
}

#[tokio::test(start_paused = true)]
async fn tool_timeout_starts_when_the_held_call_is_emitted() {
    let mut h = harness_with(false, |cfg| cfg.tool_timeout_ms = 500).await;
    let t0 = Instant::now();
    h.user("question", 1000);
    h.tool_call();
    let (mut called, mut answered) = (None, None);
    while answered.is_none() {
        let ev = h.rx.recv().await.unwrap();
        match ev.kind {
            K::ToolCall => called = Some(t0.elapsed().as_millis()),
            K::ToolResult => answered = Some(t0.elapsed().as_millis()),
            _ => {}
        }
    }
    let (called, answered) = (called.unwrap(), answered.unwrap());
    assert!((395..=405).contains(&called), "{called}");
    assert!((495..=505).contains(&(answered - called)), "{answered}");
}

#[tokio::test(start_paused = true)]
async fn detach_and_resume_while_a_tool_call_is_held_emit_it_once() {
    for resume_in_hold in [true, false] {
        let mut h = harness(false).await;
        let handled = h.count_handler_calls();
        h.user("question", 1000);
        h.tool_call();
        h.settle().await;
        h.agent.detach_media();
        if !resume_in_hold {
            h.hold_ends().await;
        }
        h.agent.resume_media(Arc::new(|_, _| Ok(()))).unwrap();
        sleep(Duration::from_secs(2)).await;
        assert_eq!(h.story(), ["U:question", "u:question", "tool"]);
        assert_eq!(handled.load(Ordering::SeqCst), 1);
    }
}

/// What the agent says during the hold must not turn a later word into text of the closed question.
#[tokio::test(start_paused = true)]
async fn word_after_the_hold_keeps_its_own_final_although_the_agent_spoke_during_the_hold() {
    let mut h = harness(false).await;
    h.user("what time", 1000);
    h.tool_call();
    sleep(Duration::from_millis(356)).await;
    h.agent("One moment", 1600);
    sleep(Duration::from_millis(60)).await;
    h.user(" please", 1400);
    h.settle().await;
    h.agent.stop().await.unwrap();
    assert_eq!(
        h.story(),
        [
            "U:what time",
            "u:what time",
            "tool",
            "U: please",
            "u: please",
            "A:One moment",
            "a:One moment",
            "closed"
        ]
    );
}

/// How the agent turn ends while a call is held.
#[derive(Clone, Copy, Debug)]
enum AgentEnd {
    Interrupted,
    PlayedOut,
}

/// A question, a tool call, `in_hold` during the hold, a short reply whose turn ends during the
/// hold, and the word " please", which overlaps the reply, `word_after` ms later.
async fn agent_turn_ends_during_the_hold(
    end: AgentEnd,
    in_hold: Option<&str>,
    word_after: u64,
) -> Vec<String> {
    let mut h = harness_with(false, |cfg| cfg.post_speech_silence_ms = 0).await;
    h.user("what time", 1000);
    h.tool_call();
    h.settle().await;
    if let Some(text) = in_hold {
        h.user(text, 1200);
    }
    h.agent("One moment", 1600);
    match end {
        AgentEnd::Interrupted => {
            h.audio(5000);
            h.settle().await;
            h.mock.send(S2sOutput::Interrupted { output_index: None });
        }
        AgentEnd::PlayedOut => h.audio(60),
    }
    sleep(Duration::from_millis(100)).await;
    let closed = h.agent.conversation().iter().any(|i| {
        matches!(i, ConversationItem::Agent { ended_at_ms, started_at_ms, .. } if ended_at_ms > started_at_ms)
    });
    assert!(closed, "the agent turn ended during the hold");
    sleep(Duration::from_millis(word_after)).await;
    h.user(" please", 1400);
    h.settle().await;
    h.agent.stop().await.unwrap();
    h.story()
}

/// The word gets its own final, as it did when a tool call closed the question at once. The
/// position of the tool call is the only thing the hold changes, so it is checked apart.
async fn assert_overlapping_word_keeps_its_final(end: AgentEnd) {
    for word_after in [0, 400] {
        let mut story = agent_turn_ends_during_the_hold(end, None, word_after).await;
        let tools: Vec<_> = (0..story.len()).filter(|i| story[*i] == "tool").collect();
        assert_eq!(tools.len(), 1, "{story:?}");
        assert!((2..=4).contains(&tools[0]), "{story:?}");
        story.remove(tools[0]);
        assert_eq!(
            story,
            [
                "U:what time",
                "u:what time",
                "A:One moment",
                "a:One moment",
                "U: please",
                "u: please",
                "closed"
            ],
            "{end:?}, word {word_after} ms later"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn word_after_an_interruption_during_the_hold_keeps_its_own_final() {
    assert_overlapping_word_keeps_its_final(AgentEnd::Interrupted).await;
}

#[tokio::test(start_paused = true)]
async fn word_after_a_reply_that_played_out_during_the_hold_keeps_its_own_final() {
    assert_overlapping_word_keeps_its_final(AgentEnd::PlayedOut).await;
}

#[tokio::test(start_paused = true)]
async fn word_during_the_hold_is_in_the_final_although_the_agent_turn_ends_in_it() {
    for end in [AgentEnd::Interrupted, AgentEnd::PlayedOut] {
        assert_eq!(
            agent_turn_ends_during_the_hold(end, Some(" is it"), 400).await,
            [
                "U:what time is it",
                "u:what time is it",
                "A:One moment",
                "a:One moment",
                "tool",
                "U: please",
                "u: please",
                "closed"
            ],
            "{end:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn cancelled_held_tool_call_does_not_change_how_a_later_turn_is_split() {
    let mut h = harness(false).await;
    h.user("Q1", 1000);
    h.tool_call();
    h.settle().await;
    h.cancel(&["c1"]);
    h.hold_ends().await;
    h.agent("Answer", 2000);
    h.audio(1000);
    h.user("tail", 2100);
    h.user("Q2", 4000);
    h.playback_ends().await;
    h.agent("Second", 5000);
    h.audio(200);
    h.playback_ends().await;
    h.agent.stop().await.unwrap();
    assert_eq!(
        h.story(),
        [
            "U:Q1tail", "u:Q1tail", "A:Answer", "a:Answer", "U:Q2", "u:Q2", "A:Second", "a:Second",
            "closed"
        ]
    );
}
