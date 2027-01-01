//! [`RealtimeVoiceAgent`]: a speech-to-speech session over an [`S2sProvider`].
//!
//! Inbound 48 kHz stereo is downmixed and resampled to the provider rate; provider audio is
//! converted to 48 kHz stereo and written as 20 ms frames paced from an anchor. This agent is the
//! single writer of the outbound track. Tools run on the host: each call becomes a `ToolCall`
//! event (or goes to the Rust [`ToolHandler`]), and a call nobody answers within
//! `tool_timeout_ms` is answered with an error so the vendor never waits forever.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use bytes::Bytes;
use tokio::sync::{broadcast, Notify};
use tokio::task::{AbortHandle, JoinHandle};
use tokio::time::Instant;

use crate::agent::{voice_debug, PcmWriter};
use crate::error::{SpeechError, SpeechResult};
use crate::pcm::{MonoToStereo48k, Stereo48kToMono};
use crate::realtime_conversation::{ConversationItem, ConversationLog, FragmentTimes};
use crate::realtime_events::{RealtimeEvent, RealtimeEventBus, RealtimeEventKind};
use crate::registry::VendorRegistry;
use crate::s2s::{PlaybackReport, S2sOutput, S2sProvider, S2sSessionConfig, S2sSpeaker};
use crate::s2s_sender::{AudioSender, QUEUE_FRAMES};

/// 20 ms of 48 kHz stereo s16le.
const FRAME_BYTES: usize = 3840;
const FRAME_MS: u64 = 20;
const REANCHOR_GAP: Duration = Duration::from_millis(100);
const REPORT_EVERY_MS: u32 = 250;
const GAP_FILL_AFTER: Duration = Duration::from_millis(100);
const CLOSE_BOUND: Duration = Duration::from_secs(2);
/// Longest wait of `detach_media` for a frame that is being written. It runs on the JS thread,
/// so a write that hangs on a dead connection must not block it.
const DETACH_WRITE_BOUND: Duration = Duration::from_millis(100);
/// Inbound audio held while the provider session opens: 5 s of 48 kHz stereo s16le.
const PRE_OPEN_MAX_BYTES: usize = 5_000 / FRAME_MS as usize * FRAME_BYTES;

/// Longest wait of the output task for the vendor's next output; the audio tail is flushed after
/// this much silence.
const OUTPUT_IDLE: Duration = Duration::from_millis(250);
/// A vendor without transcript finals can send the last word of a question just after the tool
/// call it caused. A call is therefore held until the caller's last transcript fragment is this
/// old, and never longer than this after the call arrived, so the word is in the user final that
/// precedes the `ToolCall`.
///
/// This is our own heuristic, not a limit any vendor documents. Evidence is thin: one recorded
/// OpenAI Live session, where the last word came 2 ms after the call and 280 ms after the word
/// before it. Cost: a tool starts up to 400 ms later. A word that comes after the hold is a user
/// item of its own, with its own final.
const TOOL_CALL_SETTLE_MS: u64 = 400;

/// Boxed future returned by a [`ToolHandler`].
pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// A tool call the model asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallRequest {
    pub call_id: String,
    pub name: String,
    /// JSON string as sent by the vendor.
    pub arguments: String,
}

/// A handler's answer to a [`ToolCallRequest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallAnswer {
    pub output: String,
    pub is_error: bool,
}

/// Native hook for Rust hosts and Rust live tests; the bindings do not use it.
pub type ToolHandler = Arc<dyn Fn(ToolCallRequest) -> BoxFuture<ToolCallAnswer> + Send + Sync>;

/// Who answered a tool call, as reported in `tool_result.source`. `timeout` is only ever set by
/// the agent itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolResultSource {
    /// The host called `submit_tool_result`.
    Host,
    /// A tool handler (the SDK's per-tool `handler`) produced the answer.
    Handler,
}

impl ToolResultSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Handler => "handler",
        }
    }
}

/// [`RealtimeVoiceAgent`] settings.
#[derive(Debug, Clone)]
pub struct RealtimeVoiceAgentConfig {
    pub session: S2sSessionConfig,
    /// A tool nobody answers within this time is answered with an error (default 60 000).
    pub tool_timeout_ms: u64,
    /// Silence written after the last frame before `AgentSpeakingEnd` (default 250).
    pub post_speech_silence_ms: u32,
    pub debug: bool,
    pub raw_vendor_events: bool,
    /// Conversation log cap (default 2000).
    pub conversation_max_items: usize,
}

impl RealtimeVoiceAgentConfig {
    pub fn new(session: S2sSessionConfig) -> Self {
        Self {
            session,
            tool_timeout_ms: 60_000,
            post_speech_silence_ms: 250,
            debug: false,
            raw_vendor_events: false,
            conversation_max_items: 2000,
        }
    }
}

fn lk<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The outbound writer of one connection.
#[derive(Clone)]
struct OutboundWriter {
    write: PcmWriter,
    /// Set by the first failed write. Kept with the writer, so a late failure on an old
    /// connection never hides one on the next connection.
    error_reported: Arc<AtomicBool>,
}

impl OutboundWriter {
    fn new(write: PcmWriter) -> Self {
        Self {
            write,
            error_reported: Arc::new(AtomicBool::new(false)),
        }
    }
}

struct Frame {
    gen: u64,
    output_index: u32,
    /// Conversation item (agent) this frame's audio belongs to.
    item_id: Option<String>,
    data: Bytes,
}

/// Writer playback position per conversation item, shared with the output task so an
/// interruption knows which item was playing and how much of it was heard.
#[derive(Default)]
struct PlayState {
    /// Item of the last written frame; `None` after a natural end or an interruption.
    cur_item: Option<String>,
    /// Played ms of `cur_item` since it was last reported to the log.
    item_played: u32,
    /// Output index that got its natural-end `done: true` report (cleared when a frame is popped).
    done_index: Option<u32>,
}

/// Inbound resampler plus the audio that arrived before it existed. Until `start` has opened the
/// provider (or before `start` runs at all) frames wait in `pending`, bounded by
/// [`PRE_OPEN_MAX_BYTES`] with the oldest dropped; `start` sends them first, in order, under
/// this lock, so no later frame can overtake them. `stop` and a failed start discard them.
///
/// Frames are resampled and queued under this lock, so a frame of a connection that
/// `detach_media` ended cannot reach the vendor after it.
#[derive(Default)]
struct InboundState {
    /// Between `detach_media` and `resume_media`: inbound frames are ignored.
    detached: bool,
    /// Incremented by every `detach_media`; an inbound loop passes the value it started with.
    epoch: u64,
    resampler: Option<Stereo48kToMono>,
    pending: VecDeque<Bytes>,
    pending_bytes: usize,
    /// Frames dropped from `pending` because it was full.
    dropped: u64,
}

impl InboundState {
    fn clear_pending(&mut self) {
        self.pending.clear();
        self.pending_bytes = 0;
        self.dropped = 0;
    }
}

struct PendingTool {
    called_at: Instant,
    timer: Option<AbortHandle>,
}

/// A tool call that waits for the caller's last words (see [`TOOL_CALL_SETTLE_MS`]).
struct HeldTool {
    call: ToolCallRequest,
    /// Arrival, ms since the agent started.
    arrived_ms: u64,
    /// `E` of the open agent turn at the arrival: the user turn closes as if the call had not
    /// been held.
    agent_end_ms: Option<u64>,
}

#[derive(PartialEq, Eq)]
enum Flow {
    Continue,
    End,
}

struct Inner {
    cfg: RealtimeVoiceAgentConfig,
    registry: Arc<VendorRegistry>,
    bus: RealtimeEventBus,
    pull_rx: tokio::sync::Mutex<broadcast::Receiver<RealtimeEvent>>,
    log: Mutex<ConversationLog>,
    t0: Mutex<Instant>,
    /// Outbound writer, read for every frame; empty while the agent is detached. Locked after
    /// `queue`, before `inbound`, and never held during a write.
    pcm_writer: Mutex<Option<OutboundWriter>>,
    provider: Mutex<Option<Arc<dyn S2sProvider>>>,
    handler: Mutex<Option<ToolHandler>>,
    pending: Mutex<HashMap<String, PendingTool>>,
    /// Calls the host has not seen yet, oldest first. Only the output task adds and releases them.
    held_tools: Mutex<VecDeque<HeldTool>>,
    queue: Mutex<VecDeque<Frame>>,
    /// Locked after `queue` (never the other way round); `log` is locked after both.
    play: Mutex<PlayState>,
    generation: AtomicU64,
    played_ms: AtomicU32,
    speaking: AtomicBool,
    notify: Notify,
    started: AtomicBool,
    stopped: AtomicBool,
    closed: AtomicBool,
    closed_emitted: AtomicBool,
    writer_stop: AtomicBool,
    push_error_reported: AtomicBool,
    last_inbound: Mutex<Instant>,
    inbound: Mutex<InboundState>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    sender: Arc<AudioSender>,
}

/// Output-task local state.
#[derive(Default)]
struct OutState {
    rate: Option<u32>,
    conv: Option<MonoToStereo48k>,
    carry: Vec<u8>,
    output_index: u32,
    /// Agent item that incoming audio belongs to.
    item_id: Option<String>,
    response_audio_ms: u64,
}

impl Inner {
    fn now_ms(&self) -> u64 {
        lk(&self.t0).elapsed().as_millis() as u64
    }

    fn debug_line(&self, msg: &str) {
        if self.cfg.debug {
            eprintln!("[voice-debug] {msg}");
        } else {
            voice_debug(msg);
        }
    }

    fn emit(&self, ev: RealtimeEvent) {
        let text: String = ev.text.as_deref().unwrap_or("").chars().take(200).collect();
        self.debug_line(&format!("s2s event {:?} {}", ev.kind, text));
        self.bus.emit(ev);
    }

    /// Emits one `ConversationItem` per item. For a vendor without transcript finals, an item's
    /// first emission is preceded by the transcript final derived from it. The caller holds the
    /// log lock, so items that the output and writer tasks finish keep their order.
    fn emit_items(&self, log: &mut ConversationLog, items: Vec<ConversationItem>) {
        for item in items {
            if let Some(text) = log.take_derived_final(&item) {
                let kind = match item {
                    ConversationItem::User { .. } => RealtimeEventKind::UserTranscriptFinal,
                    _ => RealtimeEventKind::AgentTranscriptFinal,
                };
                self.emit_transcript(kind, &text, true);
            }
            let mut ev = RealtimeEvent::new(RealtimeEventKind::ConversationItem);
            ev.item = Some(item);
            self.emit(ev);
        }
    }

    fn emit_transcript(&self, kind: RealtimeEventKind, text: &str, is_final: bool) {
        let mut ev = RealtimeEvent::new(kind);
        ev.text = Some(text.to_string());
        ev.is_final = is_final;
        self.emit(ev);
    }

    fn emit_error(&self, code: &str, message: &str, fatal: bool) {
        let mut ev = RealtimeEvent::new(RealtimeEventKind::Error);
        ev.code = Some(code.to_string());
        ev.error = Some(message.to_string());
        ev.fatal = fatal;
        self.emit(ev);
    }

    /// Runs `f` on the conversation log, then emits the completed items (and the one-time
    /// truncation error).
    fn log_op<F>(&self, f: F)
    where
        F: FnOnce(&mut ConversationLog, u64) -> Vec<ConversationItem>,
    {
        let now = self.now_ms();
        let truncated = {
            let mut log = lk(&self.log);
            let items = f(&mut log, now);
            self.emit_items(&mut log, items);
            log.take_truncation()
        };
        if truncated {
            self.emit_error(
                "conversation_truncated",
                "conversation log reached its cap; oldest items dropped",
                false,
            );
        }
    }

    fn provider(&self) -> SpeechResult<Arc<dyn S2sProvider>> {
        lk(&self.provider).clone().ok_or(SpeechError::NotRunning)
    }

    fn closed_error(&self) -> SpeechError {
        let vendor = lk(&self.provider)
            .as_ref()
            .map(|p| p.vendor_name())
            .unwrap_or("s2s");
        SpeechError::Vendor {
            vendor: vendor.to_string(),
            message: "s2s session closed".into(),
        }
    }

    fn emit_closed(&self, reason: &str) {
        if self.closed_emitted.swap(true, Ordering::SeqCst) {
            return;
        }
        let mut ev = RealtimeEvent::new(RealtimeEventKind::Closed);
        ev.reason = Some(reason.to_string());
        self.emit(ev);
    }

    /// Stops the writer, drops held tool calls and pending tool timers and finishes the open items.
    fn end_session(&self) {
        self.writer_stop.store(true, Ordering::SeqCst);
        self.notify.notify_one();
        self.sender.shutdown();
        // Not `lock`: a write that hangs holds the queue, and ending must stay bounded. The
        // writer pops nothing more once `writer_stop` is set.
        if let Ok(mut q) = self.queue.try_lock() {
            q.clear();
        }
        for h in lk(&self.held_tools).drain(..) {
            let id = h.call.call_id;
            self.debug_line(&format!("s2s held tool call {id} dropped: session ended"));
        }
        for (_, p) in lk(&self.pending).drain() {
            if let Some(t) = p.timer {
                t.abort();
            }
        }
        self.log_op(|log, now| log.finish_all(now));
    }

    // ---- tools ----

    async fn answer(
        self: &Arc<Self>,
        call_id: &str,
        output: &str,
        is_error: bool,
        source: &'static str,
        abort_timer: bool,
    ) -> SpeechResult<()> {
        let pending = lk(&self.pending).remove(call_id);
        let Some(p) = pending else {
            return Err(SpeechError::Config("unknown tool call id".into()));
        };
        if abort_timer {
            if let Some(t) = p.timer {
                t.abort();
            }
        }
        let provider = self.provider()?;
        if let Err(e) = provider.submit_tool_result(call_id, output, is_error).await {
            self.emit_error("tool_result_failed", &e.to_string(), false);
            return Err(e);
        }
        let duration_ms = p.called_at.elapsed().as_millis() as u64;
        let mut ev = RealtimeEvent::new(RealtimeEventKind::ToolResult);
        ev.call_id = Some(call_id.to_string());
        ev.output = Some(output.to_string());
        ev.is_error = is_error;
        ev.duration_ms = Some(duration_ms);
        ev.source = Some(source.to_string());
        self.emit(ev);
        self.log_op(|log, now| {
            log.tool_answered(call_id, output, is_error, source, now)
                .into_iter()
                .collect()
        });
        Ok(())
    }

    /// Emits the call, or holds it while the caller's last words can still arrive (see
    /// [`TOOL_CALL_SETTLE_MS`]). A call never overtakes a held one.
    fn on_tool_call(self: &Arc<Self>, call: ToolCallRequest) {
        if lk(&self.pending).contains_key(&call.call_id) {
            return;
        }
        let arrived_ms = self.now_ms();
        {
            let mut held = lk(&self.held_tools);
            if held.iter().any(|h| h.call.call_id == call.call_id) {
                return;
            }
            if !held.is_empty() || self.settle_left_ms(arrived_ms).is_some() {
                let agent_end_ms = lk(&self.log).open_agent_text_end();
                held.push_back(HeldTool {
                    call,
                    arrived_ms,
                    agent_end_ms,
                });
                self.pin_agent_end(&held);
                return;
            }
        }
        self.emit_tool_call(call);
    }

    /// Tells the log which `E` counts while calls are held: that of the first one.
    fn pin_agent_end(&self, held: &VecDeque<HeldTool>) {
        lk(&self.log).set_held_call_end(held.front().map(|h| h.agent_end_ms));
    }

    /// How long a call that arrived at `arrived_ms` still has to wait; `None` when it is due.
    fn settle_left_ms(&self, arrived_ms: u64) -> Option<u64> {
        let said_ms = lk(&self.log).open_user_text_at()?;
        let due = said_ms.min(arrived_ms) + TOOL_CALL_SETTLE_MS;
        due.checked_sub(self.now_ms()).filter(|left| *left > 0)
    }

    /// Emits the held calls that are due. Returns how long the next one still has to wait.
    fn release_held_tools(self: &Arc<Self>) -> Option<Duration> {
        loop {
            let call = {
                let mut held = lk(&self.held_tools);
                let arrived_ms = held.front()?.arrived_ms;
                if self.stopped.load(Ordering::SeqCst) {
                    return None;
                }
                if let Some(left) = self.settle_left_ms(arrived_ms) {
                    return Some(Duration::from_millis(left));
                }
                held.pop_front()?.call
            };
            self.emit_tool_call(call);
            // Only now: the user turn closed against the `E` of this call.
            self.pin_agent_end(&lk(&self.held_tools));
        }
    }

    fn emit_tool_call(self: &Arc<Self>, call: ToolCallRequest) {
        let ToolCallRequest {
            call_id,
            name,
            arguments,
        } = call;
        self.log_op(|log, _| log.user_turn_done());
        let mut ev = RealtimeEvent::new(RealtimeEventKind::ToolCall);
        ev.call_id = Some(call_id.clone());
        ev.name = Some(name.clone());
        ev.arguments = Some(arguments.clone());
        self.emit(ev);
        self.log_op(|log, now| {
            log.tool_call(&call_id, &name, &arguments, now);
            Vec::new()
        });
        lk(&self.pending).insert(
            call_id.clone(),
            PendingTool {
                called_at: Instant::now(),
                timer: None,
            },
        );
        let me = self.clone();
        let id = call_id.clone();
        let timeout = Duration::from_millis(self.cfg.tool_timeout_ms);
        let timer = tokio::spawn(async move {
            tokio::time::sleep(timeout).await;
            let _ = me
                .answer(&id, "tool timed out", true, "timeout", false)
                .await;
        });
        match lk(&self.pending).get_mut(&call_id) {
            Some(p) => p.timer = Some(timer.abort_handle()),
            None => timer.abort(),
        }
        let handler = lk(&self.handler).clone();
        if let Some(h) = handler {
            let me = self.clone();
            let req = ToolCallRequest {
                call_id: call_id.clone(),
                name,
                arguments,
            };
            tokio::spawn(async move {
                let ans = h(req).await;
                let _ = me
                    .answer(&call_id, &ans.output, ans.is_error, "handler", true)
                    .await;
            });
        }
    }

    fn on_tool_cancelled(&self, mut call_ids: Vec<String>) {
        let mut host_saw_none = false;
        let mut held = lk(&self.held_tools);
        held.retain(|h| {
            let id = &h.call.call_id;
            let cancelled = call_ids.contains(id);
            if cancelled {
                self.debug_line(&format!("s2s held tool call {id} dropped: cancelled"));
                call_ids.retain(|c| c != id);
                host_saw_none = call_ids.is_empty();
            }
            !cancelled
        });
        self.pin_agent_end(&held);
        drop(held);
        if host_saw_none {
            return;
        }
        for id in &call_ids {
            if let Some(p) = lk(&self.pending).remove(id) {
                if let Some(t) = p.timer {
                    t.abort();
                }
            }
        }
        self.log_op(|log, now| log.tool_cancelled(&call_ids, now));
        let mut ev = RealtimeEvent::new(RealtimeEventKind::ToolCallCancelled);
        ev.call_ids = call_ids;
        self.emit(ev);
    }

    // ---- output task ----

    fn enqueue_full_frames(&self, st: &mut OutState) {
        let mut queued = false;
        {
            let mut q = lk(&self.queue);
            let gen = self.generation.load(Ordering::SeqCst);
            while st.carry.len() >= FRAME_BYTES {
                let data: Vec<u8> = st.carry.drain(..FRAME_BYTES).collect();
                q.push_back(Frame {
                    gen,
                    output_index: st.output_index,
                    item_id: st.item_id.clone(),
                    data: Bytes::from(data),
                });
                queued = true;
            }
        }
        if queued {
            self.notify.notify_one();
        }
    }

    /// Flushes the resampler tail and the padded partial frame.
    fn flush_carry(&self, st: &mut OutState) {
        if let Some(conv) = st.conv.as_mut() {
            let tail = conv.finish();
            st.carry.extend_from_slice(&tail);
        }
        if st.carry.is_empty() {
            return;
        }
        let padded = st.carry.len().div_ceil(FRAME_BYTES) * FRAME_BYTES;
        st.carry.resize(padded, 0);
        self.enqueue_full_frames(st);
    }

    fn on_user_transcript(self: &Arc<Self>, text: &str, is_final: bool, times: FragmentTimes) {
        if is_final {
            self.emit_transcript(RealtimeEventKind::UserTranscriptFinal, text, true);
            self.log_op(|log, now| log.user_final(text, now));
            return;
        }
        // The agent turn can close the question while a call is held. The hold is over then, and
        // this word comes after it.
        let question_open = lk(&self.log).open_user_text_at().is_some();
        if !question_open {
            self.release_held_tools();
        }
        self.emit_transcript(RealtimeEventKind::UserTranscriptPartial, text, false);
        self.log_op(|log, now| log.user_partial(text, times, now));
    }

    fn on_agent_transcript(&self, text: &str, is_final: bool, times: FragmentTimes) {
        let kind = if is_final {
            RealtimeEventKind::AgentTranscriptFinal
        } else {
            RealtimeEventKind::AgentTranscriptPartial
        };
        self.emit_transcript(kind, text, is_final);
        self.log_op(|log, now| log.agent_text(text, is_final, times, now));
    }

    async fn handle_output(
        self: &Arc<Self>,
        provider: &Arc<dyn S2sProvider>,
        st: &mut OutState,
        out: S2sOutput,
    ) -> Flow {
        match out {
            S2sOutput::Audio {
                pcm,
                sample_rate,
                output_index,
            } => {
                let mut item_id = None;
                self.log_op(|log, now| {
                    let done = log.agent_activity(now);
                    item_id = log.open_agent_id();
                    done
                });
                if item_id != st.item_id {
                    // Frames never mix two items: pad the previous item's tail first.
                    self.flush_carry(st);
                    st.item_id = item_id;
                }
                if st.rate != Some(sample_rate) {
                    self.flush_carry(st);
                    match MonoToStereo48k::new(sample_rate) {
                        Ok(c) => {
                            st.conv = Some(c);
                            st.rate = Some(sample_rate);
                        }
                        Err(e) => {
                            self.emit_error("bad_sample_rate", &e.to_string(), false);
                            return Flow::Continue;
                        }
                    }
                }
                let idx = output_index.unwrap_or(0);
                if idx != st.output_index {
                    // Frames never mix two outputs: pad the previous output's tail first.
                    self.flush_carry(st);
                }
                st.output_index = idx;
                st.response_audio_ms += (pcm.len() as u64 / 2) * 1000 / u64::from(sample_rate);
                if let Some(conv) = st.conv.as_mut() {
                    let stereo = conv.push(&pcm);
                    st.carry.extend_from_slice(&stereo);
                }
                self.enqueue_full_frames(st);
            }
            S2sOutput::UserTranscript { text, is_final } => {
                self.on_user_transcript(&text, is_final, FragmentTimes::default())
            }
            S2sOutput::AgentTranscript { text, is_final } => {
                self.on_agent_transcript(&text, is_final, FragmentTimes::default())
            }
            S2sOutput::TimedTranscript {
                speaker,
                text,
                start_ms,
                end_ms,
            } => {
                let times = FragmentTimes { start_ms, end_ms };
                match speaker {
                    S2sSpeaker::User => self.on_user_transcript(&text, false, times),
                    S2sSpeaker::Agent => self.on_agent_transcript(&text, false, times),
                }
            }
            S2sOutput::AgentHeard { text, .. } => {
                self.log_op(|log, _| log.agent_heard(&text));
            }
            S2sOutput::ToolCall {
                call_id,
                name,
                arguments,
            } => self.on_tool_call(ToolCallRequest {
                call_id,
                name,
                arguments,
            }),
            S2sOutput::ToolCallCancelled { call_ids } => self.on_tool_cancelled(call_ids),
            S2sOutput::Interrupted { output_index } => {
                let played;
                let items;
                let skip_report;
                let target = output_index.unwrap_or(st.output_index);
                {
                    let mut q = lk(&self.queue);
                    self.generation.fetch_add(1, Ordering::SeqCst);
                    q.clear();
                    played = self.played_ms.load(Ordering::SeqCst);
                    let mut ps = lk(&self.play);
                    let cur = ps.cur_item.take();
                    let cur_played = std::mem::take(&mut ps.item_played);
                    let now = self.now_ms();
                    let mut log = lk(&self.log);
                    // The output already got its natural-end done and no item is playing: the
                    // vendor expects exactly one done report per output.
                    skip_report = cur.is_none() && ps.done_index == Some(target);
                    items = log.agent_interrupt_all(cur.as_deref(), cur_played, now);
                    ps.done_index = Some(target);
                    drop(ps);
                    drop(q);
                    // The log guard is held from the Interrupted event to the last item, before
                    // `report_playback` runs, so `Closed` cannot overtake them.
                    st.carry.clear();
                    if let Some(rate) = st.rate {
                        st.conv = MonoToStereo48k::new(rate).ok();
                    }
                    st.response_audio_ms = 0;
                    let mut ev = RealtimeEvent::new(RealtimeEventKind::Interrupted);
                    ev.played_ms = Some(played);
                    ev.interrupted = true;
                    self.emit(ev);
                    self.emit_items(&mut log, items);
                }
                // A writer that waits for a new connection has to see the new generation.
                self.notify.notify_one();
                if !skip_report {
                    let report = PlaybackReport {
                        output_index: target,
                        played_ms: played,
                        done: true,
                    };
                    let mut sent = provider.report_playback(report);
                    // A report that blocks does not hold a tool call longer than its settle time.
                    let result = loop {
                        let Some(left) = self.release_held_tools() else {
                            break sent.await;
                        };
                        if let Ok(r) = tokio::time::timeout(left, &mut sent).await {
                            break r;
                        }
                    };
                    if let Err(e) = result {
                        self.debug_line(&format!("s2s report_playback failed: {e}"));
                    }
                }
            }
            S2sOutput::ResponseEnd { status } => {
                self.flush_carry(st);
                let total = st.response_audio_ms.min(u64::from(u32::MAX)) as u32;
                st.response_audio_ms = 0;
                let mut ev = RealtimeEvent::new(RealtimeEventKind::ResponseEnd);
                ev.reason = Some(status);
                self.emit(ev);
                // Text-only response, or playback already drained: finish the newest item now.
                // Otherwise it stays open until the writer drains it or an interruption arrives.
                // Decided under the queue lock so the writer's natural end cannot slip between.
                let q = lk(&self.queue);
                let idle = !self.speaking.load(Ordering::SeqCst) && q.is_empty();
                if idle || total == 0 {
                    self.log_op(|log, now| log.agent_end_newest(now));
                } else {
                    lk(&self.log).agent_response_done();
                }
                drop(q);
            }
            S2sOutput::VendorEvent { json } => {
                if self.cfg.raw_vendor_events {
                    let mut ev = RealtimeEvent::new(RealtimeEventKind::VendorEvent);
                    ev.json = Some(json);
                    self.emit(ev);
                }
            }
            S2sOutput::Usage { json } => {
                let mut ev = RealtimeEvent::new(RealtimeEventKind::Usage);
                ev.json = Some(json);
                self.emit(ev);
            }
            S2sOutput::Error {
                code,
                message,
                fatal,
            } => {
                self.emit_error(code.as_deref().unwrap_or("vendor_error"), &message, fatal);
                if fatal {
                    self.closed.store(true, Ordering::SeqCst);
                    self.end_session();
                    self.emit_closed("error");
                    return Flow::End;
                }
            }
            S2sOutput::Closed { reason } => {
                self.closed.store(true, Ordering::SeqCst);
                self.end_session();
                self.emit_closed(&reason);
                return Flow::End;
            }
        }
        Flow::Continue
    }

    async fn run_output(self: Arc<Self>, provider: Arc<dyn S2sProvider>) {
        let mut st = OutState::default();
        // A held tool call shortens the wait, so the silence is added up over several waits.
        let mut quiet = Duration::ZERO;
        loop {
            if self.stopped.load(Ordering::SeqCst) {
                break;
            }
            let idle_left = OUTPUT_IDLE - quiet;
            let wait = self
                .release_held_tools()
                .map_or(idle_left, |left| left.min(idle_left));
            match provider.next_output(wait).await {
                Ok(Some(out)) => {
                    quiet = Duration::ZERO;
                    if self.handle_output(&provider, &mut st, out).await == Flow::End {
                        break;
                    }
                }
                Ok(None) => {
                    quiet += wait;
                    if quiet >= OUTPUT_IDLE {
                        quiet = Duration::ZERO;
                        self.flush_carry(&mut st);
                    }
                }
                Err(e) => {
                    if self.stopped.load(Ordering::SeqCst) {
                        break;
                    }
                    self.emit_error("provider_error", &e.to_string(), true);
                    self.closed.store(true, Ordering::SeqCst);
                    self.end_session();
                    self.emit_closed("error");
                    break;
                }
            }
        }
    }

    // ---- writer task ----

    fn write_frame(&self, writer: &OutboundWriter, data: Bytes) {
        if let Err(e) = (writer.write)(data, FRAME_MS as u32) {
            if !writer.error_reported.swap(true, Ordering::SeqCst) {
                self.emit_error("writer_failed", &e.to_string(), false);
            }
        }
    }

    /// Writes queued frames to the writer in `pcm_writer`. While that slot is empty (detached)
    /// nothing is popped or reported and the position stands still.
    async fn run_writer(self: Arc<Self>, provider: Arc<dyn S2sProvider>) {
        let silence = Bytes::from(vec![0u8; FRAME_BYTES]);
        let mut speaking = false;
        let mut anchor = Instant::now();
        let mut n: u64 = 0;
        let mut speak_gen = 0u64;
        let mut played: u32 = 0;
        let mut since_report: u32 = 0;
        let mut silence_left: u32 = 0;
        let mut cur_index: u32 = 0;
        // Waited for a writer in the middle of a reply: pacing starts over.
        let mut held = false;
        let require_done = provider.emits_response_end();
        loop {
            if self.writer_stop.load(Ordering::SeqCst) {
                self.speaking.store(false, Ordering::SeqCst);
                if speaking {
                    self.emit_speaking_end(played);
                }
                break;
            }
            let attached = lk(&self.pcm_writer).is_some();
            if !speaking {
                let has = {
                    let mut q = lk(&self.queue);
                    let gen = self.generation.load(Ordering::SeqCst);
                    while q.front().is_some_and(|f| f.gen != gen) {
                        q.pop_front();
                    }
                    !q.is_empty()
                };
                if !has || !attached {
                    self.notify.notified().await;
                    continue;
                }
                speaking = true;
                held = false;
                anchor = Instant::now();
                n = 0;
                played = 0;
                since_report = 0;
                speak_gen = self.generation.load(Ordering::SeqCst);
                silence_left = self.cfg.post_speech_silence_ms;
                self.played_ms.store(0, Ordering::SeqCst);
                self.speaking.store(true, Ordering::SeqCst);
                self.emit(RealtimeEvent::new(RealtimeEventKind::AgentSpeakingStart));
            } else if !attached && self.generation.load(Ordering::SeqCst) == speak_gen {
                held = true;
                self.notify.notified().await;
                continue;
            } else {
                let mut deadline = anchor + Duration::from_millis(FRAME_MS * n);
                let now = Instant::now();
                if std::mem::take(&mut held) {
                    anchor = now.max(deadline);
                    n = 0;
                    deadline = anchor;
                } else if now > deadline + REANCHOR_GAP {
                    anchor = now;
                    n = 0;
                    deadline = now;
                }
                tokio::time::sleep_until(deadline).await;
            }
            if self.writer_stop.load(Ordering::SeqCst) {
                continue;
            }
            if self.generation.load(Ordering::SeqCst) != speak_gen {
                speaking = false;
                self.speaking.store(false, Ordering::SeqCst);
                self.emit_speaking_end(played);
                self.played_ms.store(0, Ordering::SeqCst);
                continue;
            }
            // Pop and write under the queue lock so an interruption (which bumps the
            // generation under the same lock) can never be followed by an old-generation frame.
            let mut natural_end = false;
            let mut output_done: Option<PlaybackReport> = None;
            {
                let mut q = lk(&self.queue);
                let gen = self.generation.load(Ordering::SeqCst);
                if gen != speak_gen {
                    continue;
                }
                // Read under the queue lock: `detach_media` empties the slot and then waits for
                // this lock, so no frame goes to the old writer after it returned.
                let Some(writer) = lk(&self.pcm_writer).clone() else {
                    continue;
                };
                match q.pop_front() {
                    Some(f) if f.gen == gen => {
                        if f.output_index != cur_index && played > 0 {
                            output_done = Some(PlaybackReport {
                                output_index: cur_index,
                                played_ms: played,
                                done: true,
                            });
                            played = 0;
                            since_report = 0;
                        }
                        cur_index = f.output_index;
                        {
                            let mut ps = lk(&self.play);
                            ps.done_index = None;
                            if f.item_id != ps.cur_item {
                                if let Some(prev) = ps.cur_item.take() {
                                    let p = ps.item_played;
                                    self.log_op(|log, now| {
                                        log.agent_finish_id(&prev, p, require_done, now)
                                    });
                                }
                                ps.item_played = 0;
                                ps.cur_item = f.item_id.clone();
                            }
                            ps.item_played += FRAME_MS as u32;
                        }
                        self.write_frame(&writer, f.data);
                        played += FRAME_MS as u32;
                        since_report += FRAME_MS as u32;
                        silence_left = self.cfg.post_speech_silence_ms;
                        self.played_ms.store(played, Ordering::SeqCst);
                    }
                    Some(_) => {}
                    None => {
                        if silence_left > 0 {
                            self.write_frame(&writer, silence.clone());
                            silence_left = silence_left.saturating_sub(FRAME_MS as u32);
                        } else {
                            natural_end = true;
                            self.emit_speaking_end(played);
                            self.speaking.store(false, Ordering::SeqCst);
                            let mut ps = lk(&self.play);
                            if let Some(id) = ps.cur_item.take() {
                                let p = ps.item_played;
                                self.log_op(|log, now| {
                                    log.agent_finish_id(&id, p, require_done, now)
                                });
                            }
                            ps.item_played = 0;
                            ps.done_index = Some(cur_index);
                        }
                    }
                }
            }
            if let Some(r) = output_done {
                if let Err(e) = provider.report_playback(r).await {
                    self.debug_line(&format!("s2s report_playback failed: {e}"));
                }
            }
            if natural_end {
                speaking = false;
                let report = PlaybackReport {
                    output_index: cur_index,
                    played_ms: played,
                    done: true,
                };
                if let Err(e) = provider.report_playback(report).await {
                    self.debug_line(&format!("s2s report_playback failed: {e}"));
                }
                self.played_ms.store(0, Ordering::SeqCst);
                continue;
            }
            n += 1;
            if since_report >= REPORT_EVERY_MS {
                since_report = 0;
                let report = PlaybackReport {
                    output_index: cur_index,
                    played_ms: played,
                    done: false,
                };
                if let Err(e) = provider.report_playback(report).await {
                    self.debug_line(&format!("s2s report_playback failed: {e}"));
                }
            }
        }
    }

    fn emit_speaking_end(&self, _played: u32) {
        self.emit(RealtimeEvent::new(RealtimeEventKind::AgentSpeakingEnd));
    }

    // ---- gap filler ----

    /// Queues inbound audio for the sender task; never awaits the vendor.
    fn enqueue_audio(&self, pcm: Bytes) {
        if let Some(n) = self.sender.enqueue(pcm) {
            let msg = format!("s2s inbound queue full: dropped {n} oldest frame(s)");
            crate::s2s::s2s_debug("agent", "drop", "inbound_audio", &msg);
            self.debug_line(&msg);
        }
    }

    async fn run_gap_filler(self: Arc<Self>, rate: u32) {
        let silence = Bytes::from(vec![0u8; (rate as usize * FRAME_MS as usize / 1000) * 2]);
        let mut iv = tokio::time::interval(Duration::from_millis(FRAME_MS));
        iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            iv.tick().await;
            if self.stopped.load(Ordering::SeqCst) || self.closed.load(Ordering::SeqCst) {
                break;
            }
            let age = lk(&self.last_inbound).elapsed();
            if age > GAP_FILL_AFTER {
                self.enqueue_audio(silence.clone());
            }
        }
    }
}

/// A speech-to-speech session: audio in, audio out, host-executed tools.
pub struct RealtimeVoiceAgent {
    inner: Arc<Inner>,
}

impl RealtimeVoiceAgent {
    pub fn new(cfg: RealtimeVoiceAgentConfig, registry: Arc<VendorRegistry>) -> Self {
        let bus = RealtimeEventBus::new();
        let pull_rx = tokio::sync::Mutex::new(bus.subscribe());
        let max_items = cfg.conversation_max_items;
        Self {
            inner: Arc::new(Inner {
                cfg,
                registry,
                bus,
                pull_rx,
                log: Mutex::new(ConversationLog::new(max_items)),
                t0: Mutex::new(Instant::now()),
                pcm_writer: Mutex::new(None),
                provider: Mutex::new(None),
                handler: Mutex::new(None),
                pending: Mutex::new(HashMap::new()),
                held_tools: Mutex::new(VecDeque::new()),
                queue: Mutex::new(VecDeque::new()),
                play: Mutex::new(PlayState::default()),
                generation: AtomicU64::new(0),
                played_ms: AtomicU32::new(0),
                speaking: AtomicBool::new(false),
                notify: Notify::new(),
                started: AtomicBool::new(false),
                stopped: AtomicBool::new(false),
                closed: AtomicBool::new(false),
                closed_emitted: AtomicBool::new(false),
                writer_stop: AtomicBool::new(false),
                push_error_reported: AtomicBool::new(false),
                last_inbound: Mutex::new(Instant::now()),
                inbound: Mutex::new(InboundState::default()),
                tasks: Mutex::new(Vec::new()),
                sender: Arc::new(AudioSender::new(QUEUE_FRAMES)),
            }),
        }
    }

    /// Sets the outbound PCM writer (48 kHz stereo s16le, 20 ms frames). Ignored once started:
    /// a running agent changes its writer with [`Self::detach_media`] and [`Self::resume_media`].
    pub fn attach(&self, writer: PcmWriter) {
        let mut slot = lk(&self.inner.pcm_writer);
        if self.inner.started.load(Ordering::SeqCst) {
            return;
        }
        lk(&self.inner.inbound).detached = false;
        *slot = Some(OutboundWriter::new(writer));
    }

    /// Takes the agent off its connection while the provider session stays open. Agent audio
    /// that was not written yet is held for [`Self::resume_media`], and inbound frames are
    /// ignored until then. No frame is handed to the old writer after this returned. A write
    /// that is already running is waited for, up to 100 ms. Calling it twice is harmless.
    pub fn detach_media(&self) {
        let inner = &self.inner;
        {
            let mut slot = lk(&inner.pcm_writer);
            let mut inbound = lk(&inner.inbound);
            inbound.detached = true;
            inbound.epoch += 1;
            *slot = None;
        }
        let deadline = std::time::Instant::now() + DETACH_WRITE_BOUND;
        while matches!(
            inner.queue.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        ) {
            if std::time::Instant::now() >= deadline {
                inner.debug_line("s2s detach: the last write is still running");
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Continues a detached agent on a new connection: held audio plays into `writer` from where
    /// it stopped, at the normal pace. The inbound resampler starts empty.
    ///
    /// # Errors
    /// When the agent is not running or not detached.
    pub fn resume_media(&self, writer: PcmWriter) -> SpeechResult<()> {
        let inner = &self.inner;
        {
            let mut slot = lk(&inner.pcm_writer);
            if !self.is_running() {
                return Err(SpeechError::Config(
                    "resume needs a running agent (this one is not started, stopped or closed)"
                        .into(),
                ));
            }
            if slot.is_some() {
                return Err(SpeechError::Config(
                    "resume needs a detached agent (call detachMedia first)".into(),
                ));
            }
            let mut inbound = lk(&inner.inbound);
            // `None` while the session still opens: `start` creates it.
            if inbound.resampler.is_some() {
                let rate = inner.provider()?.input_format().sample_rate;
                inbound.resampler = Some(Stereo48kToMono::new(rate)?);
            }
            inbound.detached = false;
            *slot = Some(OutboundWriter::new(writer));
        }
        inner.notify.notify_one();
        Ok(())
    }

    /// Identifies the current connection for [`Self::process_inbound_pcm_at`]. Every
    /// [`Self::detach_media`] changes it.
    pub fn media_epoch(&self) -> u64 {
        lk(&self.inner.inbound).epoch
    }

    /// Native tool hook (Rust hosts and Rust live tests).
    pub fn set_tool_handler(&self, handler: Option<ToolHandler>) {
        *lk(&self.inner.handler) = handler;
    }

    /// Creates the provider, opens the session and starts the output, writer and gap-filler
    /// tasks. Emits `SessionStarted`.
    pub async fn start(&self) -> SpeechResult<()> {
        let inner = &self.inner;
        if lk(&inner.pcm_writer).is_none() {
            return Err(SpeechError::NotAttached);
        }
        if inner.started.swap(true, Ordering::SeqCst) {
            return Err(SpeechError::AlreadyRunning);
        }
        match self.start_inner().await {
            Ok(()) => Ok(()),
            Err(e) => {
                lk(&inner.inbound).clear_pending();
                inner.started.store(false, Ordering::SeqCst);
                Err(e)
            }
        }
    }

    async fn start_inner(&self) -> SpeechResult<()> {
        let inner = &self.inner;
        let mut session = inner.cfg.session.clone();
        session.raw_vendor_events = inner.cfg.raw_vendor_events;
        session.tool_timeout_ms = Some(inner.cfg.tool_timeout_ms);
        let factory = inner.registry.s2s(session.vendor)?;
        let provider = factory.create(&session)?;
        provider.open(&session).await?;
        // Set before the stop check, so a concurrent `stop` finds it too.
        *lk(&inner.provider) = Some(provider.clone());
        if inner.stopped.load(Ordering::SeqCst) {
            // `stop` ran while `open` was in flight and found nothing to close.
            inner.sender.shutdown();
            if tokio::time::timeout(CLOSE_BOUND, provider.close())
                .await
                .is_err()
            {
                inner.debug_line("s2s close timed out after 2s");
            }
            inner.end_session();
            inner.emit_closed("stopped");
            return Err(SpeechError::Config("stopped during start".into()));
        }
        lk(&inner.log).set_derive_finals(!provider.emits_transcript_finals());
        let format = provider.input_format();
        let mut resampler = Stereo48kToMono::new(format.sample_rate)?;
        let now = Instant::now();
        *lk(&inner.t0) = now;
        *lk(&inner.last_inbound) = now;
        {
            // Audio that arrived while `open` was in flight goes out first, in 20 ms chunks.
            // Holding the lock until the resampler is in place keeps later frames behind it.
            let mut st = lk(&inner.inbound);
            let mut mono = Vec::with_capacity(st.pending_bytes / 4 + 64);
            for frame in st.pending.drain(..) {
                mono.extend_from_slice(&resampler.push(&frame));
            }
            st.pending_bytes = 0;
            let dropped = std::mem::take(&mut st.dropped);
            let chunk = ((format.sample_rate as usize * FRAME_MS as usize / 1000) * 2).max(2);
            for c in mono.chunks(chunk) {
                inner.enqueue_audio(Bytes::copy_from_slice(c));
            }
            if dropped > 0 {
                let msg = format!(
                    "s2s pre-open inbound buffer full: dropped {dropped} oldest frame(s) while the session opened"
                );
                crate::s2s::s2s_debug("agent", "drop", "inbound_audio", &msg);
                inner.debug_line(&msg);
            }
            st.resampler = Some(resampler);
        }

        let on_push_error = {
            let inner = inner.clone();
            move |e: &SpeechError| {
                if !inner.closed.load(Ordering::SeqCst)
                    && !inner.stopped.load(Ordering::SeqCst)
                    && !inner.push_error_reported.swap(true, Ordering::SeqCst)
                {
                    inner.emit_error("push_audio_failed", &e.to_string(), false);
                }
            }
        };
        let mut spawned = vec![
            tokio::spawn(inner.sender.clone().run(provider.clone(), on_push_error)),
            tokio::spawn(inner.clone().run_output(provider.clone())),
            tokio::spawn(inner.clone().run_writer(provider.clone())),
        ];
        if provider.needs_continuous_input() {
            spawned.push(tokio::spawn(
                inner.clone().run_gap_filler(format.sample_rate),
            ));
        }
        {
            // `stop` sets `stopped` before it drains `tasks`, so checking under the lock means
            // either we see the flag here or `stop` sees (and aborts) the tasks we push.
            let mut tasks = lk(&inner.tasks);
            if inner.stopped.load(Ordering::SeqCst) {
                drop(tasks);
                inner.sender.shutdown();
                for t in &spawned {
                    t.abort();
                }
                if tokio::time::timeout(CLOSE_BOUND, provider.close())
                    .await
                    .is_err()
                {
                    inner.debug_line("s2s close timed out after 2s");
                }
                inner.end_session();
                inner.emit_closed("stopped");
                return Err(SpeechError::Config("stopped during start".into()));
            }
            tasks.extend(spawned);
        }
        inner.emit(RealtimeEvent::new(RealtimeEventKind::SessionStarted));
        Ok(())
    }

    /// Queues one inbound frame (48 kHz stereo s16le) for the provider; it never awaits the
    /// vendor. Frames that arrive before the provider session is open (before or during
    /// `start`) are held, up to 5 s with the oldest dropped, and sent first once it opens; `stop`
    /// or a failed start discards them. A failed vendor push is reported once as an `Error`
    /// event (`push_audio_failed`), not as a return value here. Returns `Err` only when the agent
    /// is stopped or closed. Frames that arrive while the agent is detached are ignored.
    pub async fn process_inbound_pcm(&self, pcm: Bytes, _duration_ms: u32) -> SpeechResult<()> {
        self.feed_inbound(pcm, None)
    }

    /// Like [`Self::process_inbound_pcm`], for a loop that reads one connection: a frame is
    /// ignored when `epoch` (from [`Self::media_epoch`] at the start of the loop) is no longer
    /// current, so late work of an ended loop never reaches the next connection's audio.
    pub async fn process_inbound_pcm_at(
        &self,
        epoch: u64,
        pcm: Bytes,
        _duration_ms: u32,
    ) -> SpeechResult<()> {
        self.feed_inbound(pcm, Some(epoch))
    }

    fn feed_inbound(&self, pcm: Bytes, epoch: Option<u64>) -> SpeechResult<()> {
        let inner = &self.inner;
        if inner.stopped.load(Ordering::SeqCst) || inner.closed.load(Ordering::SeqCst) {
            return Err(inner.closed_error());
        }
        let mut st = lk(&inner.inbound);
        if st.detached || epoch.is_some_and(|e| e != st.epoch) {
            return Ok(());
        }
        let Some(resampler) = st.resampler.as_mut() else {
            st.pending_bytes += pcm.len();
            st.pending.push_back(pcm);
            while st.pending_bytes > PRE_OPEN_MAX_BYTES && st.pending.len() > 1 {
                if let Some(old) = st.pending.pop_front() {
                    st.pending_bytes -= old.len();
                    st.dropped += 1;
                    if st.dropped == 1 {
                        eprintln!(
                            "[voice] s2s inbound audio held for more than 5 s while the session opens: dropping the oldest frames"
                        );
                    }
                }
            }
            return Ok(());
        };
        let mono = resampler.push(&pcm);
        *lk(&inner.last_inbound) = Instant::now();
        if !mono.is_empty() {
            inner.enqueue_audio(Bytes::from(mono));
        }
        Ok(())
    }

    /// Answers a tool call from the host. An unknown or already answered id is an error.
    pub async fn submit_tool_result(
        &self,
        call_id: &str,
        output: &str,
        is_error: bool,
    ) -> SpeechResult<()> {
        self.submit_tool_result_from(call_id, output, is_error, ToolResultSource::Host)
            .await
    }

    /// Like [`Self::submit_tool_result`], with the `source` reported in `tool_result` and the
    /// conversation item.
    pub async fn submit_tool_result_from(
        &self,
        call_id: &str,
        output: &str,
        is_error: bool,
        source: ToolResultSource,
    ) -> SpeechResult<()> {
        self.inner
            .answer(call_id, output, is_error, source.as_str(), true)
            .await
    }

    /// Snapshot of the conversation log (open items included), in start order.
    pub fn conversation(&self) -> Vec<ConversationItem> {
        lk(&self.inner.log).snapshot()
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<RealtimeEvent> {
        self.inner.bus.subscribe()
    }

    /// Next event for the internal pull subscriber, or `None` after `wait`.
    pub async fn pull_event(&self, wait: Duration) -> Option<RealtimeEvent> {
        let mut rx = self.inner.pull_rx.lock().await;
        let deadline = Instant::now() + wait;
        loop {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Ok(ev)) => return Some(ev),
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(broadcast::error::RecvError::Closed)) | Err(_) => return None,
            }
        }
    }

    /// False once the agent is stopped or closed: the inbound loop may feed it until then,
    /// also while `start` is still opening the provider session.
    pub fn accepts_inbound(&self) -> bool {
        let i = &self.inner;
        !i.stopped.load(Ordering::SeqCst) && !i.closed.load(Ordering::SeqCst)
    }

    pub fn is_running(&self) -> bool {
        let i = &self.inner;
        i.started.load(Ordering::SeqCst)
            && !i.stopped.load(Ordering::SeqCst)
            && !i.closed.load(Ordering::SeqCst)
    }

    /// Stops the session; returns within about 2 s even if the provider hangs.
    pub async fn stop(&self) -> SpeechResult<()> {
        let inner = &self.inner;
        lk(&inner.inbound).clear_pending();
        if !inner.started.load(Ordering::SeqCst) || inner.stopped.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        inner.sender.shutdown();
        let provider = lk(&inner.provider).clone();
        if let Some(p) = provider {
            match tokio::time::timeout(CLOSE_BOUND, p.close()).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => inner.debug_line(&format!("s2s close failed: {e}")),
                Err(_) => inner.debug_line("s2s close timed out after 2s"),
            }
        }
        inner.writer_stop.store(true, Ordering::SeqCst);
        for t in lk(&inner.tasks).drain(..) {
            t.abort();
        }
        inner.end_session();
        inner.emit_closed("stopped");
        Ok(())
    }
}
