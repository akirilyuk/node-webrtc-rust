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
//! - A tool call and the end of the session also make the user turn final.
//! - An agent turn is final where its item closes.
//! - Text that belongs to a turn that is already final (a user fragment before `E`, an agent
//!   fragment before the user speech that followed it) is appended to that item, which is returned
//!   again under the same id. It gets no second final.
//!
//! Limits: words that overlap the agent's speech, or follow it after a shorter pause, join the
//! previous user turn. If the user is still talking when the agent turn closes, the words after
//! that are a turn of their own. The user final comes only at the end of the agent turn or at a tool
//! call, so partials of the next user turn can precede the final of the previous one.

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
        if !self.derive_finals || text.trim().is_empty() || !self.finals_sent.insert(id.clone()) {
            return None;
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
        });
        while self.items.len() > self.max_items {
            self.items.remove(0);
            self.truncated = true;
        }
    }

    fn open_user(&self) -> Option<usize> {
        self.items.iter().rposition(|e| e.open && e.is_user())
    }

    fn open_agent(&self) -> Option<usize> {
        self.items.iter().rposition(|e| e.open && e.is_agent())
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

    /// Derived finals: a tool call makes the user turn that caused it final.
    pub fn user_turn_done(&mut self) -> Vec<ConversationItem> {
        let (done, _) = self.close_user(None);
        if done.is_some() {
            let agent_end_ms = self.open_agent().and_then(|a| self.items[a].last_end_ms);
            if let Some(u) = self.items.iter().rposition(Entry::is_user) {
                self.items[u].closed_before_ms = agent_end_ms;
            }
        }
        done.into_iter().collect()
    }

    /// Finishes agent item `i`. With derived finals the user turn it answered comes first.
    fn finish_agent(&mut self, i: usize, interrupted: bool, now: u64) -> Vec<ConversationItem> {
        let (user, next) = self.close_user(self.items[i].last_end_ms);
        let mut done: Vec<_> = user.into_iter().collect();
        done.push(self.close_agent(i, interrupted, now));
        for f in next {
            self.add_user_fragment(f);
        }
        done
    }

    /// Delta of a user transcript; starts an open user item. Returns an item only when the text
    /// belongs to a turn that is already final.
    pub fn user_partial(
        &mut self,
        delta: &str,
        times: FragmentTimes,
        now: u64,
    ) -> Vec<ConversationItem> {
        if !self.derive_finals {
            match self.open_user() {
                Some(i) => self.items[i].append(delta),
                None => self.push_user(delta, now),
            }
            return Vec::new();
        }
        if delta.is_empty() {
            return Vec::new();
        }
        if self.open_user().is_none() {
            if let Some(i) = self.items.iter().rposition(Entry::is_user) {
                let e = &mut self.items[i];
                let late = times.start_ms.zip(e.closed_before_ms);
                if late.is_some_and(|(start, end)| start < end) {
                    e.append(delta);
                    return vec![e.item.clone()];
                }
            }
        }
        self.add_user_fragment(Fragment {
            text: delta.to_string(),
            times,
            at: now,
        });
        Vec::new()
    }

    /// Final user transcript: finishes the open item (replacing assembled text) or adds one.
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

    /// Agent transcript: delta appends, final replaces.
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
        self.items[i].open = false;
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
        match self.open_agent() {
            Some(i) if !self.items[i].response_done => self.finish_agent(i, false, now),
            _ => Vec::new(),
        }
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
}
