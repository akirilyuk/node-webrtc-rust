//! Conversation history of a realtime voice session (user turns, agent turns, tool calls).
//!
//! Times are ms since `RealtimeVoiceAgent::start()`. Items are ordered by start time.
//!
//! # Turns of a vendor without transcript finals
//!
//! With [`ConversationLog::set_derive_finals`] the log also decides when an assembled turn is
//! final. Fragment times on the vendor's session timeline decide what belongs together, never
//! arrival times.
//!
//! - User fragments are collected while the agent talks: both sides may talk at once, and the last
//!   words of a question often overlap the first words of the answer.
//! - When the agent turn closes, `E` is the `end_ms` of its last transcript fragment. The first user
//!   fragment that starts at or after `E`, and at least [`NEW_TURN_PAUSE_MS`] after everything the
//!   user said before it in this turn, starts the next user turn; it stays open with all that
//!   follows. Everything else is the user turn that is now final. Without times, or when the agent
//!   turn has no transcript, nothing is split off.
//! - When the agent spoke first (a greeting) and the user started at or after `E`, there is nothing
//!   to be final: the whole user turn stays open, whatever the pause.
//! - A tool call and the end of the session also make the user turn final. A tool call splits the
//!   turn at `E` of the open agent turn as above: what was said before `E` is one final and what
//!   follows is another. The agent holds a tool call for a moment when the user's last words may
//!   still arrive (`TOOL_CALL_SETTLE_MS` in `realtime_agent`). During a hold `E` is the one at the
//!   arrival of the call, whatever the agent says meanwhile and whichever event closes the turn.
//! - An agent turn is final where its item closes.
//! - Text that belongs to a turn that is already final (a user fragment before `E`, an agent
//!   fragment before the user speech that followed it) is appended to that item. `E` grows from
//!   turn to turn, so the first final user turn whose `E` is after the fragment's start is the one;
//!   a fragment before the first `E` joins the first turn, which is returned
//!   again under the same id. It gets no second final.
//!
//! Limits: words that overlap the agent's speech, or follow it after a shorter pause, join the
//! previous user turn. If the user is still talking when the agent turn closes, the words after
//! that are a turn of their own. The user final comes only at the end of the agent turn or at a tool
//! call, so partials of the next user turn can precede the final of the previous one.
//!
//! # Items of a vendor with transcript finals
//!
//! The first agent output closes the open user item, but the user's transcript can still be
//! running: `gemini-live-duplex-1` starts to answer before it is complete, and `gpt-realtime`
//! transcribes next to the response. An item that closed without its final therefore waits for it.
//! User text and the final that arrive later update that item under the same id, and so does a late
//! agent final.
//!
//! Limits: a late agent final counts only until the `ResponseEnd` of its response; after that a
//! final is a new answer. A vendor without `ResponseEnd` (`gemini-live-duplex-1`) has no such
//! limit. For a user item, `LOST_FINAL_MS` is the limit: when a user final is lost, the next
//! question joins that item if it comes within 5 s of the last user text or while the same answer
//! is still playing.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

/// Pause on the vendor's session timeline (`start_ms` minus the latest earlier `end_ms`) that
/// separates two user turns once the agent's text has ended.
///
/// This is our own heuristic, not a boundary OpenAI documents. It is needed because the order of
/// the fragments is the same for the last word of a question that a very short reply overlapped and
/// for a quick next question. It uses only the documented fragment times, never arrival times, and
/// never applies before the agent's text ended. Evidence is thin: one recorded speaker, whose
/// longest pause inside a phrase was 600 ms.
pub const NEW_TURN_PAUSE_MS: u64 = 1000;

/// A user item that closed without its vendor final stops waiting for it when an agent item has
/// finished since and the last text of the user is more than this long ago (arrival times).
///
/// This is our own heuristic, no vendor documents such a limit. Without it, one lost final would
/// join two questions into one item. An agent item alone is not enough: the agent can make a short
/// sound while the user keeps talking.
const LOST_FINAL_MS: u64 = 5000;

/// How an item's text was obtained.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextSource {
    VendorFinal,
    AssembledDeltas,
}

/// One finished (or in-progress) history item.
///
/// Consumers upsert by `id`: an item can be emitted again with the same id when later data
/// arrives (for example `heard_text` after the item finished).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ConversationItem {
    User {
        id: String,
        text: String,
        started_at_ms: u64,
        ended_at_ms: u64,
        text_source: TextSource,
    },
    Agent {
        id: String,
        text: String,
        heard_text: Option<String>,
        interrupted: bool,
        played_ms: u32,
        started_at_ms: u64,
        ended_at_ms: u64,
        text_source: TextSource,
    },
    ToolCall {
        id: String,
        call_id: String,
        name: String,
        arguments: String,
        output: Option<String>,
        is_error: bool,
        source: Option<String>,
        cancelled: bool,
        called_at_ms: u64,
        answered_at_ms: Option<u64>,
    },
}

struct Entry {
    item: ConversationItem,
    open: bool,
    /// Agent items: the vendor's response end arrived (playback may still be running).
    response_done: bool,
    /// Open user items (derived finals): the fragments the text is made of.
    fragments: Vec<Fragment>,
    /// Final user items (derived finals): `E` of the agent turn that was open at that point.
    closed_before_ms: Option<u64>,
    /// User items: vendor `start_ms` of the first fragment.
    first_start_ms: Option<u64>,
    /// Agent items: vendor `end_ms` of the last fragment (`E`).
    last_end_ms: Option<u64>,
    /// Vendor finals: the item closed with assembled text and its final can still arrive.
    awaiting_final: bool,
    /// User items: arrival of the last text.
    last_text_ms: u64,
    /// User items that await their final: an agent item closed since this item closed.
    agent_closed_since: bool,
}

fn item_id(item: &ConversationItem) -> &str {
    match item {
        ConversationItem::User { id, .. }
        | ConversationItem::Agent { id, .. }
        | ConversationItem::ToolCall { id, .. } => id,
    }
}

struct Fragment {
    text: String,
    times: FragmentTimes,
    /// Arrival, ms since the agent started.
    at: u64,
}

/// Vendor times of a transcript fragment, ms since the vendor session began.
#[derive(Debug, Clone, Copy, Default)]
pub struct FragmentTimes {
    pub start_ms: Option<u64>,
    pub end_ms: Option<u64>,
}

impl Entry {
    fn is_user(&self) -> bool {
        matches!(self.item, ConversationItem::User { .. })
    }

    fn is_agent(&self) -> bool {
        matches!(self.item, ConversationItem::Agent { .. })
    }

    fn append(&mut self, delta: &str) {
        if let ConversationItem::User { text, .. } | ConversationItem::Agent { text, .. } =
            &mut self.item
        {
            text.push_str(delta);
        }
    }

    /// The vendor's final of an item that closed without it.
    fn late_final(&mut self, final_text: &str) -> ConversationItem {
        if let ConversationItem::User {
            text, text_source, ..
        }
        | ConversationItem::Agent {
            text, text_source, ..
        } = &mut self.item
        {
            if !final_text.is_empty() {
                *text = final_text.to_string();
            }
            *text_source = TextSource::VendorFinal;
        }
        self.awaiting_final = false;
        self.item.clone()
    }
}

/// Index of the first fragment of the next user turn, given the end of the agent's text: it starts
/// at or after that end and [`NEW_TURN_PAUSE_MS`] after the user's earlier fragments. Index 0 needs
/// no pause: the user said nothing before the agent.
fn next_turn_at(fragments: &[Fragment], agent_end_ms: Option<u64>) -> Option<usize> {
    let agent_end = agent_end_ms?;
    let mut said_until: Option<u64> = None;
    fragments.iter().enumerate().position(|(i, f)| {
        let starts = f.times.start_ms.is_some_and(|start| {
            let paused =
                said_until.is_some_and(|end| start.saturating_sub(end) >= NEW_TURN_PAUSE_MS);
            start >= agent_end && (i == 0 || paused)
        });
        said_until = said_until.max(f.times.end_ms);
        starts
    })
}

/// Ordered history with a cap. Every method that completes items returns them so the caller can
/// emit one `ConversationItem` event each.
pub struct ConversationLog {
    items: Vec<Entry>,
    next_id: u64,
    max_items: usize,
    truncated: bool,
    truncation_reported: bool,
    derive_finals: bool,
    /// While the agent holds a tool call: `E` at the arrival of that call (see
    /// [`Self::set_held_call_end`]).
    held_call_end: Option<Option<u64>>,
    /// Items whose derived final was handed out.
    finals_sent: HashSet<String>,
}

impl ConversationLog {
    pub fn new(max_items: usize) -> Self {
        Self {
            items: Vec::new(),
            next_id: 1,
            max_items: max_items.max(1),
            truncated: false,
            truncation_reported: false,
            derive_finals: false,
            held_call_end: None,
            finals_sent: HashSet::new(),
        }
    }

    /// Turns on derived finals, for a vendor that sends transcript deltas only (see the module
    /// docs).
    pub fn set_derive_finals(&mut self, on: bool) {
        self.derive_finals = on;
    }

    /// Text of the transcript final to emit before `item`: once per assembled item, never blank,
    /// and only with derived finals.
    pub fn take_derived_final(&mut self, item: &ConversationItem) -> Option<String> {
        let (ConversationItem::User {
            id,
            text,
            text_source: TextSource::AssembledDeltas,
            ..
        }
        | ConversationItem::Agent {
            id,
            text,
            text_source: TextSource::AssembledDeltas,
            ..
        }) = item
        else {
            return None;
        };
        if !self.derive_finals || text.trim().is_empty() || self.finals_sent.contains(id) {
            return None;
        }
        // An item that was evicted between closing and emitting still gets its final, but its id
        // is not kept: nothing can ask for it again.
        if self.items.iter().any(|e| item_id(&e.item) == id) {
            self.finals_sent.insert(id.clone());
        }
        Some(text.clone())
    }

    /// Every item (open ones included), in start order.
    pub fn snapshot(&self) -> Vec<ConversationItem> {
        self.items.iter().map(|e| e.item.clone()).collect()
    }

    /// True once, the first time the cap dropped an item.
    pub fn take_truncation(&mut self) -> bool {
        if self.truncated && !self.truncation_reported {
            self.truncation_reported = true;
            return true;
        }
        false
    }

    fn new_id(&mut self) -> String {
        let id = format!("item-{}", self.next_id);
        self.next_id += 1;
        id
    }

    fn push(&mut self, item: ConversationItem, open: bool) {
        self.items.push(Entry {
            item,
            open,
            response_done: false,
            fragments: Vec::new(),
            closed_before_ms: None,
            first_start_ms: None,
            last_end_ms: None,
            awaiting_final: false,
            last_text_ms: 0,
            agent_closed_since: false,
        });
        while self.items.len() > self.max_items {
            let gone = self.items.remove(0);
            self.finals_sent.remove(item_id(&gone.item));
            self.truncated = true;
        }
    }

    fn open_user(&self) -> Option<usize> {
        self.items.iter().rposition(|e| e.open && e.is_user())
    }

    fn open_agent(&self) -> Option<usize> {
        self.items.iter().rposition(|e| e.open && e.is_agent())
    }

    /// Vendor finals: the newest user item when it closed without its final and still waits for it.
    fn awaiting_user(&self, now: u64) -> Option<usize> {
        let i = self.items.iter().rposition(Entry::is_user)?;
        let e = &self.items[i];
        let lost = e.agent_closed_since && now.saturating_sub(e.last_text_ms) > LOST_FINAL_MS;
        (e.awaiting_final && !lost).then_some(i)
    }

    /// Vendor finals: the newest agent item when it closed without its final.
    fn awaiting_agent(&self) -> Option<usize> {
        let i = self.items.iter().rposition(Entry::is_agent)?;
        self.items[i].awaiting_final.then_some(i)
    }

    /// The response ended: its item gets no late final any more.
    fn stop_awaiting_agent(&mut self) {
        let waiting = |e: &&mut Entry| e.is_agent() && e.awaiting_final;
        if let Some(e) = self.items.iter_mut().rev().find(waiting) {
            e.awaiting_final = false;
        }
    }

    fn push_user(&mut self, text: &str, now: u64) {
        let id = self.new_id();
        self.push(
            ConversationItem::User {
                id,
                text: text.to_string(),
                started_at_ms: now,
                ended_at_ms: now,
                text_source: TextSource::AssembledDeltas,
            },
            true,
        );
    }

    /// Derived finals: adds a fragment to the open user turn, or starts one.
    fn add_user_fragment(&mut self, f: Fragment) {
        let i = match self.open_user() {
            Some(i) => {
                self.items[i].append(&f.text);
                i
            }
            None => {
                self.push_user(&f.text, f.at);
                self.items.len() - 1
            }
        };
        let e = &mut self.items[i];
        if let ConversationItem::User { ended_at_ms, .. } = &mut e.item {
            *ended_at_ms = f.at;
        }
        e.first_start_ms = e.first_start_ms.or(f.times.start_ms);
        e.fragments.push(f);
    }

    /// Derived finals: the open user turn is final, except the start of the next turn (see
    /// [`next_turn_at`]), which is returned.
    fn close_user(
        &mut self,
        agent_end_ms: Option<u64>,
    ) -> (Option<ConversationItem>, Vec<Fragment>) {
        let Some(i) = self.open_user().filter(|_| self.derive_finals) else {
            return (None, Vec::new());
        };
        let e = &mut self.items[i];
        let mut turn = std::mem::take(&mut e.fragments);
        let next = match next_turn_at(&turn, agent_end_ms) {
            Some(at) => turn.split_off(at),
            None => Vec::new(),
        };
        let Some(last) = turn.last() else {
            // Said entirely after the agent's text: the whole turn stays open.
            e.fragments = next;
            return (None, Vec::new());
        };
        if let ConversationItem::User {
            text, ended_at_ms, ..
        } = &mut e.item
        {
            *text = turn.iter().map(|f| f.text.as_str()).collect();
            *ended_at_ms = last.at;
        }
        e.open = false;
        e.closed_before_ms = agent_end_ms;
        (Some(e.item.clone()), next)
    }

    /// Derived finals: arrival of the last fragment of the open user turn.
    pub fn open_user_text_at(&self) -> Option<u64> {
        let i = self.open_user().filter(|_| self.derive_finals)?;
        self.items[i].fragments.last().map(|f| f.at)
    }

    /// `E` of the open agent turn.
    pub fn open_agent_text_end(&self) -> Option<u64> {
        self.open_agent().and_then(|a| self.items[a].last_end_ms)
    }

    /// Set while a tool call is held, to [`Self::open_agent_text_end`] at its arrival: the user turn
    /// closes against that `E`. With a later one, a word that overlaps what the agent said during
    /// the hold would be appended to the closed turn and get no final.
    pub fn set_held_call_end(&mut self, end: Option<Option<u64>>) {
        self.held_call_end = end;
    }

    /// Derived finals: a tool call makes the user turn that caused it final. When the agent's text
    /// ended in the middle of the fragments (a question that came after the agent's answer), the
    /// part before that end is one final and the rest another.
    pub fn user_turn_done(&mut self) -> Vec<ConversationItem> {
        let end = self
            .held_call_end
            .unwrap_or_else(|| self.open_agent_text_end());
        let (first, next) = self.close_user(end);
        let mut done: Vec<_> = first.into_iter().collect();
        for f in next {
            self.add_user_fragment(f);
        }
        let (rest, _) = self.close_user(None);
        done.extend(rest);
        if !done.is_empty() {
            if let Some(u) = self.items.iter().rposition(Entry::is_user) {
                self.items[u].closed_before_ms = end;
            }
        }
        done
    }

    /// Finishes agent item `i`. With derived finals the user turn it answered comes first.
    fn finish_agent(&mut self, i: usize, interrupted: bool, now: u64) -> Vec<ConversationItem> {
        let end = self.held_call_end.unwrap_or(self.items[i].last_end_ms);
        let (user, next) = self.close_user(end);
        let mut done: Vec<_> = user.into_iter().collect();
        done.push(self.close_agent(i, interrupted, now));
        for f in next {
            self.add_user_fragment(f);
        }
        done
    }

    /// Delta of a user transcript; starts an open user item. Returns an item only when the text
    /// belongs to an item that is already closed.
    pub fn user_partial(
        &mut self,
        delta: &str,
        times: FragmentTimes,
        now: u64,
    ) -> Vec<ConversationItem> {
        if !self.derive_finals {
            let late = self.open_user().is_none();
            if let Some(i) = self.awaiting_user(now).filter(|_| late) {
                if delta.is_empty() {
                    return Vec::new();
                }
                let e = &mut self.items[i];
                e.append(delta);
                e.last_text_ms = now;
                if let ConversationItem::User { ended_at_ms, .. } = &mut e.item {
                    *ended_at_ms = now;
                }
                return vec![e.item.clone()];
            }
            let i = match self.open_user() {
                Some(i) => {
                    self.items[i].append(delta);
                    i
                }
                None => {
                    self.push_user(delta, now);
                    self.items.len() - 1
                }
            };
            self.items[i].last_text_ms = now;
            return Vec::new();
        }
        if delta.is_empty() {
            return Vec::new();
        }
        if self.open_user().is_none() {
            // `E` grows from turn to turn, so the first match is the turn the fragment belongs to.
            let late = self.items.iter().position(|e| {
                e.is_user()
                    && times
                        .start_ms
                        .zip(e.closed_before_ms)
                        .is_some_and(|(s, end)| s < end)
            });
            if let Some(i) = late {
                let e = &mut self.items[i];
                e.append(delta);
                return vec![e.item.clone()];
            }
        }
        self.add_user_fragment(Fragment {
            text: delta.to_string(),
            times,
            at: now,
        });
        Vec::new()
    }

    /// Final user transcript: finishes the open item (replacing assembled text), updates the item
    /// that waits for it, or adds one.
    pub fn user_final(&mut self, final_text: &str, now: u64) -> Vec<ConversationItem> {
        if let Some(i) = self.open_user() {
            if let ConversationItem::User {
                text,
                ended_at_ms,
                text_source,
                ..
            } = &mut self.items[i].item
            {
                if !final_text.is_empty() {
                    *text = final_text.to_string();
                }
                *ended_at_ms = now;
                *text_source = TextSource::VendorFinal;
            }
            self.items[i].open = false;
            return vec![self.items[i].item.clone()];
        }
        if let Some(i) = self.awaiting_user(now) {
            return vec![self.items[i].late_final(final_text)];
        }
        let id = self.new_id();
        let item = ConversationItem::User {
            id,
            text: final_text.to_string(),
            started_at_ms: now,
            ended_at_ms: now,
            text_source: TextSource::VendorFinal,
        };
        self.push(item.clone(), false);
        vec![item]
    }

    /// First audio or text of a response: finishes an open assembled user item (not with derived
    /// finals, see the module docs), then starts the agent item when none is open.
    pub fn agent_activity(&mut self, now: u64) -> Vec<ConversationItem> {
        let mut done = Vec::new();
        let open_user = self.open_user().filter(|_| !self.derive_finals);
        if let Some(i) = open_user {
            let empty = matches!(&self.items[i].item, ConversationItem::User { text, .. } if text.is_empty());
            if empty {
                self.items.remove(i);
            } else {
                if let ConversationItem::User { ended_at_ms, .. } = &mut self.items[i].item {
                    *ended_at_ms = now;
                }
                self.items[i].open = false;
                self.items[i].awaiting_final = true;
                done.push(self.items[i].item.clone());
            }
        }
        let need_new = match self.open_agent() {
            None => true,
            Some(i) => self.items[i].response_done,
        };
        if need_new {
            let id = self.new_id();
            self.push(
                ConversationItem::Agent {
                    id,
                    text: String::new(),
                    heard_text: None,
                    interrupted: false,
                    played_ms: 0,
                    started_at_ms: now,
                    ended_at_ms: now,
                    text_source: TextSource::AssembledDeltas,
                },
                true,
            );
        }
        done
    }

    /// Derived finals: the finished agent item that a late fragment belongs to, when the user
    /// started to talk after the fragment and no agent turn has started since.
    fn late_agent_item(&self, start_ms: Option<u64>) -> Option<usize> {
        let start = start_ms.filter(|_| self.derive_finals)?;
        let a = self.items.iter().rposition(Entry::is_agent)?;
        let next_user = self.items[a..].iter().find(|e| e.is_user())?;
        let is_late = !self.items[a].open && next_user.first_start_ms.is_some_and(|u| start < u);
        is_late.then_some(a)
    }

    /// Agent transcript: delta appends, final replaces, also in an item that closed without it.
    pub fn agent_text(
        &mut self,
        text: &str,
        is_final: bool,
        times: FragmentTimes,
        now: u64,
    ) -> Vec<ConversationItem> {
        if self.derive_finals && !is_final {
            if text.is_empty() {
                return Vec::new();
            }
            if let Some(i) = self.late_agent_item(times.start_ms) {
                self.items[i].append(text);
                return vec![self.items[i].item.clone()];
            }
        }
        if is_final && self.open_agent().is_none() {
            if let Some(i) = self.awaiting_agent() {
                return vec![self.items[i].late_final(text)];
            }
        }
        let done = self.agent_activity(now);
        if let Some(i) = self.open_agent() {
            if !is_final {
                let e = &mut self.items[i];
                e.append(text);
                e.last_end_ms = times.end_ms.or(e.last_end_ms);
            } else if let ConversationItem::Agent {
                text: t,
                text_source,
                ..
            } = &mut self.items[i].item
            {
                if !text.is_empty() {
                    *t = text.to_string();
                }
                *text_source = TextSource::VendorFinal;
            }
        }
        done
    }

    /// What the user actually heard: sets it on the most recent agent item, open or finished.
    /// A finished item is returned so the caller emits it again (same id, updated text).
    pub fn agent_heard(&mut self, heard: &str) -> Vec<ConversationItem> {
        let Some(i) = self
            .items
            .iter()
            .rposition(|e| matches!(e.item, ConversationItem::Agent { .. }))
        else {
            return Vec::new();
        };
        if let ConversationItem::Agent { heard_text, .. } = &mut self.items[i].item {
            *heard_text = Some(heard.to_string());
        }
        if self.items[i].open {
            Vec::new()
        } else {
            vec![self.items[i].item.clone()]
        }
    }

    /// The vendor's response end arrived: marks the newest open agent item so the next agent
    /// activity starts a new item. The item stays open until playback ends or is interrupted.
    pub fn agent_response_done(&mut self) {
        self.stop_awaiting_agent();
        if let Some(i) = self.open_agent() {
            self.items[i].response_done = true;
        }
    }

    /// Id of the newest open agent item: the item that response audio goes to after
    /// [`Self::agent_activity`].
    pub fn open_agent_id(&self) -> Option<String> {
        self.open_agent().map(|i| match &self.items[i].item {
            ConversationItem::Agent { id, .. } => id.clone(),
            _ => unreachable!(),
        })
    }

    fn open_agent_by_id(&self, item_id: &str) -> Option<usize> {
        self.items.iter().position(|e| {
            e.open && matches!(&e.item, ConversationItem::Agent { id, .. } if id == item_id)
        })
    }

    fn close_agent(&mut self, i: usize, interrupted: bool, now: u64) -> ConversationItem {
        if let ConversationItem::Agent {
            interrupted: int,
            ended_at_ms,
            ..
        } = &mut self.items[i].item
        {
            *int = interrupted;
            *ended_at_ms = now;
        }
        let e = &mut self.items[i];
        let assembled = matches!(
            &e.item,
            ConversationItem::Agent {
                text_source: TextSource::AssembledDeltas,
                ..
            }
        );
        e.open = false;
        e.awaiting_final = assembled && !self.derive_finals && !e.response_done;
        if let Some(u) = self.items.iter().rposition(Entry::is_user) {
            self.items[u].agent_closed_since |= self.items[u].awaiting_final;
        }
        self.items[i].item.clone()
    }

    fn add_played(&mut self, i: usize, played: u32) {
        if let ConversationItem::Agent { played_ms, .. } = &mut self.items[i].item {
            *played_ms = played_ms.saturating_add(played);
        }
    }

    /// Playback of agent item `item_id` stopped (the writer moved to another item, or the
    /// output drained): adds `played_ms` to the item, then finishes it when its response is done,
    /// or unconditionally when `require_response_done` is false (vendor has no response end).
    /// Otherwise the item stays open with the played time recorded.
    pub fn agent_finish_id(
        &mut self,
        item_id: &str,
        played_ms: u32,
        require_response_done: bool,
        now: u64,
    ) -> Vec<ConversationItem> {
        let Some(i) = self.open_agent_by_id(item_id) else {
            return Vec::new();
        };
        self.add_played(i, played_ms);
        if require_response_done && !self.items[i].response_done {
            return Vec::new();
        }
        self.finish_agent(i, false, now)
    }

    /// Interruption: finishes every open agent item as interrupted. `current` (the item being
    /// played) gets `played_ms` added; every other item keeps what it had recorded.
    pub fn agent_interrupt_all(
        &mut self,
        current: Option<&str>,
        played_ms: u32,
        now: u64,
    ) -> Vec<ConversationItem> {
        let mut done = Vec::new();
        while let Some(i) = self.items.iter().position(|e| e.open && e.is_agent()) {
            let is_current = matches!(
                (&self.items[i].item, current),
                (ConversationItem::Agent { id, .. }, Some(c)) if id == c
            );
            if is_current {
                self.add_played(i, played_ms);
            }
            done.extend(self.finish_agent(i, true, now));
        }
        done
    }

    /// The response that just ended has nothing left to play (text-only, or playback already
    /// drained): finishes the newest open agent item, unless that item belongs to an earlier
    /// response (already response-done and still playing).
    pub fn agent_end_newest(&mut self, now: u64) -> Vec<ConversationItem> {
        let done = match self.open_agent() {
            Some(i) if !self.items[i].response_done => self.finish_agent(i, false, now),
            _ => Vec::new(),
        };
        self.stop_awaiting_agent();
        done
    }

    pub fn tool_call(&mut self, call_id: &str, name: &str, arguments: &str, now: u64) {
        let id = self.new_id();
        self.push(
            ConversationItem::ToolCall {
                id,
                call_id: call_id.to_string(),
                name: name.to_string(),
                arguments: arguments.to_string(),
                output: None,
                is_error: false,
                source: None,
                cancelled: false,
                called_at_ms: now,
                answered_at_ms: None,
            },
            true,
        );
    }

    fn open_tool(&self, call_id: &str) -> Option<usize> {
        self.items.iter().rposition(|e| {
            e.open
                && matches!(&e.item, ConversationItem::ToolCall { call_id: c, .. } if c == call_id)
        })
    }

    pub fn tool_answered(
        &mut self,
        call_id: &str,
        output: &str,
        is_error: bool,
        source: &str,
        now: u64,
    ) -> Option<ConversationItem> {
        let i = self.open_tool(call_id)?;
        if let ConversationItem::ToolCall {
            output: o,
            is_error: e,
            source: s,
            answered_at_ms,
            ..
        } = &mut self.items[i].item
        {
            *o = Some(output.to_string());
            *e = is_error;
            *s = Some(source.to_string());
            *answered_at_ms = Some(now);
        }
        self.items[i].open = false;
        Some(self.items[i].item.clone())
    }

    pub fn tool_cancelled(&mut self, call_ids: &[String], now: u64) -> Vec<ConversationItem> {
        let mut done = Vec::new();
        for call_id in call_ids {
            if let Some(i) = self.open_tool(call_id) {
                if let ConversationItem::ToolCall {
                    cancelled,
                    answered_at_ms,
                    ..
                } = &mut self.items[i].item
                {
                    *cancelled = true;
                    *answered_at_ms = Some(now);
                }
                self.items[i].open = false;
                done.push(self.items[i].item.clone());
            }
        }
        done
    }

    /// Finishes every open item (session end): tools as cancelled, agent as not interrupted.
    pub fn finish_all(&mut self, now: u64) -> Vec<ConversationItem> {
        let mut done = Vec::new();
        if self.derive_finals {
            while let Some(i) = self.items.iter().position(|e| e.open && e.is_agent()) {
                done.extend(self.finish_agent(i, false, now));
            }
            done.extend(self.close_user(None).0);
        }
        let mut empty_users = Vec::new();
        for (i, e) in self.items.iter_mut().enumerate() {
            if !e.open {
                continue;
            }
            match &mut e.item {
                ConversationItem::User {
                    text, ended_at_ms, ..
                } => {
                    if text.is_empty() {
                        empty_users.push(i);
                        continue;
                    }
                    *ended_at_ms = now;
                }
                ConversationItem::Agent { ended_at_ms, .. } => *ended_at_ms = now,
                ConversationItem::ToolCall {
                    cancelled,
                    answered_at_ms,
                    ..
                } => {
                    *cancelled = true;
                    *answered_at_ms = Some(now);
                }
            }
            e.open = false;
            done.push(e.item.clone());
        }
        for i in empty_users.into_iter().rev() {
            self.items.remove(i);
        }
        done
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializes_camel_case_with_type_tag() {
        let mut log = ConversationLog::new(10);
        let done = log.user_final("hi", 5);
        let json = serde_json::to_value(&done[0]).unwrap();
        assert_eq!(json["type"], "user");
        assert_eq!(json["startedAtMs"], 5);
        assert_eq!(json["textSource"], "vendor_final");
    }

    #[test]
    fn cap_drops_oldest_and_reports_once() {
        let mut log = ConversationLog::new(2);
        for i in 0..4 {
            log.user_final(&format!("u{i}"), i);
        }
        assert_eq!(log.snapshot().len(), 2);
        assert!(log.take_truncation());
        assert!(!log.take_truncation());
    }

    // ---- vendor with its own transcript finals ----

    const NO_TIMES: FragmentTimes = FragmentTimes {
        start_ms: None,
        end_ms: None,
    };

    /// `(id, text, final from the vendor)` of every user item.
    fn users(log: &ConversationLog) -> Vec<(String, String, bool)> {
        let all = log.snapshot();
        all.iter()
            .filter_map(|i| match i {
                ConversationItem::User {
                    id,
                    text,
                    text_source,
                    ..
                } => Some((
                    id.clone(),
                    text.clone(),
                    *text_source == TextSource::VendorFinal,
                )),
                _ => None,
            })
            .collect()
    }

    fn agents(log: &ConversationLog) -> Vec<ConversationItem> {
        let mut all = log.snapshot();
        all.retain(|i| matches!(i, ConversationItem::Agent { .. }));
        all
    }

    /// Audio of an agent turn from `from` to `to`, then the item closes.
    fn agent_turn(log: &mut ConversationLog, from: u64, to: u64) {
        log.agent_activity(from);
        let id = log.open_agent_id().unwrap();
        assert!(!log.agent_finish_id(&id, 100, false, to).is_empty());
    }

    /// Order measured on `gemini-live-duplex-1`: the model starts before the user transcript stops.
    #[test]
    fn user_text_around_the_start_of_the_answer_is_one_item() {
        let mut log = ConversationLog::new(10);
        assert!(log.user_partial("what", NO_TIMES, 100).is_empty());
        let closed = log.agent_activity(500);
        assert_eq!(closed.len(), 1);
        let id = item_id(&closed[0]).to_string();
        for (delta, now) in [(" is", 520), (" it", 560)] {
            let again = log.user_partial(delta, NO_TIMES, now);
            assert_eq!(again.len(), 1);
            assert_eq!(item_id(&again[0]), id);
            assert!(
                matches!(again[0], ConversationItem::User { ended_at_ms, .. } if ended_at_ms == now)
            );
            assert!(log.agent_activity(now + 20).is_empty());
        }
        let done = log.user_final("What is it?", 700);
        assert_eq!(done.len(), 1);
        assert_eq!(item_id(&done[0]), id);
        assert_eq!(users(&log), [(id, "What is it?".to_string(), true)]);
        assert_eq!(agents(&log).len(), 1);
    }

    #[test]
    fn empty_late_final_keeps_the_assembled_text() {
        let mut log = ConversationLog::new(10);
        log.user_partial("what", NO_TIMES, 100);
        log.agent_activity(200);
        log.user_final("", 300);
        assert_eq!(
            users(&log),
            [("item-1".to_string(), "what".to_string(), true)]
        );
    }

    #[test]
    fn two_questions_are_two_items_even_in_quick_succession() {
        let mut log = ConversationLog::new(10);
        for (text, t) in [("one", 0), ("two", 1000)] {
            log.user_partial(text, NO_TIMES, t);
            log.agent_activity(t + 100);
            log.user_final(text, t + 200);
            agent_turn(&mut log, t + 300, t + 400);
        }
        let texts: Vec<_> = users(&log).into_iter().map(|(_, t, f)| (t, f)).collect();
        assert_eq!(
            texts,
            [("one".to_string(), true), ("two".to_string(), true)]
        );
    }

    /// Two finals without any partial (Meta) are two items.
    #[test]
    fn finals_without_partials_never_join() {
        let mut log = ConversationLog::new(10);
        log.user_final("one", 0);
        log.user_final("two", 10);
        assert_eq!(users(&log).len(), 2);
    }

    #[test]
    fn question_after_a_lost_final_is_its_own_item() {
        for (gap, items) in [(5_000, 1), (5_001, 2)] {
            // The next question comes with partials, or with its final only.
            for partial in [true, false] {
                let mut log = ConversationLog::new(10);
                log.user_partial("one", NO_TIMES, 100);
                agent_turn(&mut log, 200, 1000);
                if partial {
                    log.user_partial("two", NO_TIMES, 100 + gap);
                } else {
                    log.user_final("two", 100 + gap);
                }
                assert_eq!(users(&log).len(), items, "gap {gap}, partial {partial}");
            }
        }
    }

    /// Without a finished agent item in between, a long wait for the final is still one question.
    #[test]
    fn late_final_during_a_long_answer_updates_the_question() {
        let mut log = ConversationLog::new(10);
        log.user_partial("one", NO_TIMES, 100);
        log.agent_activity(200);
        log.user_final("One.", 20_000);
        assert_eq!(
            users(&log),
            [("item-1".to_string(), "One.".to_string(), true)]
        );
    }

    #[test]
    fn short_agent_sound_does_not_split_a_question() {
        let mut log = ConversationLog::new(10);
        log.user_partial("well", NO_TIMES, 0);
        agent_turn(&mut log, 100, 400);
        // 9 s in total: every word restarts the 5 s, not the first one.
        for t in [3_000, 6_000, 9_000] {
            log.user_partial(" so", NO_TIMES, t);
        }
        log.user_final("Well, so, so, so.", 9_200);
        assert_eq!(
            users(&log),
            [("item-1".to_string(), "Well, so, so, so.".to_string(), true)]
        );
    }

    #[test]
    fn agent_final_after_the_item_closed_updates_it() {
        let mut log = ConversationLog::new(10);
        log.agent_text("It is", false, NO_TIMES, 100);
        agent_turn(&mut log, 200, 900);
        // The next question is already open: the late final must not close it.
        log.user_partial("and", NO_TIMES, 950);
        let done = log.agent_text("It is noon.", true, NO_TIMES, 1000);
        assert_eq!(done.len(), 1);
        assert!(matches!(
            &done[0],
            ConversationItem::Agent { id, text, text_source: TextSource::VendorFinal,
                ended_at_ms: 900, interrupted: false, .. }
                if id == "item-1" && text == "It is noon."
        ));
        assert_eq!(agents(&log), done);
        assert!(log.user_partial(" now", NO_TIMES, 1010).is_empty());
        // That item has its final: the next one belongs to a new answer.
        log.agent_text("Bye.", true, NO_TIMES, 1100);
        assert_eq!(agents(&log).len(), 2);
    }

    #[test]
    fn late_final_of_an_interrupted_item_keeps_what_was_heard() {
        let mut log = ConversationLog::new(10);
        log.agent_text("It is", false, NO_TIMES, 100);
        log.agent_interrupt_all(Some("item-1"), 300, 500);
        log.agent_heard("It");
        log.agent_text("It is noon.", true, NO_TIMES, 600);
        assert_eq!(
            agents(&log),
            [ConversationItem::Agent {
                id: "item-1".into(),
                text: "It is noon.".into(),
                heard_text: Some("It".into()),
                interrupted: true,
                played_ms: 300,
                started_at_ms: 100,
                ended_at_ms: 500,
                text_source: TextSource::VendorFinal,
            }]
        );
    }

    /// Derived finals have their own rules: the late-final rules above stay off.
    #[test]
    fn derived_finals_ignore_the_late_final_rules() {
        let mut log = ConversationLog::new(10);
        log.set_derive_finals(true);
        log.user_partial("one", NO_TIMES, 0);
        agent_turn(&mut log, 100, 200);
        assert!(log.user_partial("two", NO_TIMES, 300).is_empty());
        let texts: Vec<_> = users(&log).into_iter().map(|(_, t, _)| t).collect();
        assert_eq!(texts, ["one", "two"]);
    }

    #[test]
    fn finals_sent_follows_the_cap_and_each_turn_gets_one_final() {
        let mut log = ConversationLog::new(2);
        log.set_derive_finals(true);
        let mut finals = 0;
        for i in 0..10u64 {
            let times = FragmentTimes {
                start_ms: Some(i * 10_000),
                end_ms: Some(i * 10_000 + 200),
            };
            log.user_partial(&format!("q{i}"), times, i * 10_000);
            for item in log.user_turn_done() {
                if log.take_derived_final(&item).is_some() {
                    finals += 1;
                }
                assert!(
                    log.take_derived_final(&item).is_none(),
                    "second final for {item:?}"
                );
            }
            assert!(log.finals_sent.len() <= 2, "{:?}", log.finals_sent);
        }
        assert_eq!(finals, 10);
    }

    #[test]
    fn evicted_item_still_gets_its_final_but_is_not_remembered() {
        let mut log = ConversationLog::new(1);
        log.set_derive_finals(true);
        log.user_partial("a", FragmentTimes::default(), 1);
        let done = log.user_turn_done();
        log.user_final("other", 2);
        assert_eq!(log.take_derived_final(&done[0]).as_deref(), Some("a"));
        assert!(log.finals_sent.is_empty());
    }

    fn times(start: u64) -> FragmentTimes {
        FragmentTimes {
            start_ms: Some(start),
            end_ms: Some(start + 200),
        }
    }

    fn user(log: &mut ConversationLog, text: &str, start: u64) {
        assert!(log.user_partial(text, times(start), start).is_empty());
    }

    fn agent_answer(log: &mut ConversationLog, text: &str, start: u64) {
        log.agent_text(text, false, times(start), start);
        log.agent_interrupt_all(None, 0, start);
    }

    fn texts(log: &ConversationLog) -> Vec<String> {
        log.snapshot()
            .into_iter()
            .filter_map(|i| match i {
                ConversationItem::User { text, .. } => Some(text),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn late_fragment_before_the_first_start_joins_its_closed_turn() {
        let late = |log: &mut ConversationLog, text: &str, start: u64, want: &str| {
            let out = log.user_partial(text, times(start), 9000);
            assert_eq!(out.len(), 1, "{out:?}");
            assert!(matches!(&out[0], ConversationItem::User { text, .. } if text == want));
        };
        // Before the first start.
        let mut log = ConversationLog::new(20);
        log.set_derive_finals(true);
        user(&mut log, "Q1", 1000);
        agent_answer(&mut log, "A1", 2000);
        late(&mut log, "early", 900, "Q1early");
        assert_eq!(texts(&log), ["Q1early"]);

        // Between two closed questions: the second one.
        let mut log = ConversationLog::new(20);
        log.set_derive_finals(true);
        user(&mut log, "Q1", 1000);
        agent_answer(&mut log, "A1", 2000);
        user(&mut log, "Q2", 4000);
        agent_answer(&mut log, "A2", 5000);
        late(&mut log, "mid", 3800, "Q2mid");
        assert_eq!(texts(&log), ["Q1", "Q2mid"]);

        // Overlapping a greeting, closed by a tool call.
        let mut log = ConversationLog::new(20);
        log.set_derive_finals(true);
        log.agent_text("Hi", false, times(1000), 1000);
        user(&mut log, "Q1", 1300);
        log.user_turn_done();
        late(&mut log, "ov", 1100, "Q1ov");
        assert_eq!(texts(&log), ["Q1ov"]);

        // Before E1, after Q2 was closed too: the first question.
        let mut log = ConversationLog::new(20);
        log.set_derive_finals(true);
        user(&mut log, "Q1", 1000);
        agent_answer(&mut log, "A1", 2000);
        user(&mut log, "Q2", 4000);
        agent_answer(&mut log, "A2", 5000);
        late(&mut log, "x", 1500, "Q1x");
        assert_eq!(texts(&log), ["Q1x", "Q2"]);
    }
}
