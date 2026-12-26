//! Conversation history of a realtime voice session (user turns, agent turns, tool calls).
//!
//! Times are ms since `RealtimeVoiceAgent::start()`. Items are ordered by start time.
//!
//! # Turns of a vendor without transcript finals
//!
//! With [`ConversationLog::set_derive_finals`] the log also decides when an assembled turn is
//! final. Fragment times (`start_ms`, the vendor's session timeline) decide what belongs together;
//! arrival order and silence never do. `T` is the `start_ms` of the first agent transcript
//! fragment that follows a user turn.
//!
//! - Agent activity makes the user turn pending, not final. It becomes final at the first of: a
//!   user fragment with `start_ms >= T` (which starts the next user turn), a tool call, the end of
//!   the agent turn, the end of the session. While `T` is unknown (audio came first) every user
//!   fragment is appended.
//! - A user turn that starts while the agent is still talking belongs to the next agent turn. It
//!   becomes final with the current one only when the agent's transcript went on after the user's
//!   last fragment (the user said something short and the agent kept talking).
//! - An agent turn is final where its item closes. One that never got audio has no playback to
//!   end it, so the next user turn closes it.
//! - Text that provably belongs to a turn that is already final (a user fragment before `T`, an
//!   agent fragment before the user speech that followed it) is appended to that item, which is
//!   returned again under the same id. It gets no second final.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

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
    /// User items (derived finals): an agent turn started after this one.
    answered: bool,
    /// User items (derived finals): `start_ms` of the first agent fragment that followed.
    reply_start_ms: Option<u64>,
    /// Agent items: response audio arrived for this item.
    has_audio: bool,
    /// Vendor `start_ms` of the first and the last fragment, when the vendor sends one.
    first_start_ms: Option<u64>,
    last_start_ms: Option<u64>,
}

impl Entry {
    fn is_user(&self) -> bool {
        matches!(self.item, ConversationItem::User { .. })
    }

    fn is_agent(&self) -> bool {
        matches!(self.item, ConversationItem::Agent { .. })
    }

    fn append(&mut self, delta: &str, start_ms: Option<u64>) {
        if let ConversationItem::User { text, .. } | ConversationItem::Agent { text, .. } =
            &mut self.item
        {
            text.push_str(delta);
        }
        self.first_start_ms = self.first_start_ms.or(start_ms);
        self.last_start_ms = start_ms.or(self.last_start_ms);
    }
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
            answered: false,
            reply_start_ms: None,
            has_audio: false,
            first_start_ms: None,
            last_start_ms: None,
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

    fn close_user(&mut self, i: usize, now: u64) -> Option<ConversationItem> {
        let e = &mut self.items[i];
        e.open = false;
        let answered = e.answered;
        if let ConversationItem::User {
            text, ended_at_ms, ..
        } = &mut e.item
        {
            if text.is_empty() {
                return None;
            }
            if !answered {
                *ended_at_ms = now;
            }
        }
        Some(self.items[i].item.clone())
    }

    /// Derived finals: agent item `agent` is about to finish, so the user turn it answered is
    /// final (see the module docs).
    fn close_answered_user(&mut self, agent: usize, now: u64) -> Option<ConversationItem> {
        if !self.derive_finals {
            return None;
        }
        let u = self.open_user()?;
        let (user, reply) = (&self.items[u], &self.items[agent]);
        let is_final = if u < agent {
            user.answered
        } else {
            !user.answered
                && user
                    .last_start_ms
                    .zip(reply.last_start_ms)
                    .is_some_and(|(user, agent)| agent > user)
        };
        if is_final {
            self.close_user(u, now)
        } else {
            None
        }
    }

    /// Derived finals: a tool call makes the user turn that caused it final.
    pub fn user_turn_done(&mut self, now: u64) -> Vec<ConversationItem> {
        match self.open_user() {
            Some(u) if self.derive_finals => self.close_user(u, now).into_iter().collect(),
            _ => Vec::new(),
        }
    }

    /// Derived finals: a user fragment that starts at `start_ms` is about to be added. Finishes
    /// the turns it ends: the pending user turn, and an agent turn that never got audio.
    pub fn user_fragment_starts(
        &mut self,
        start_ms: Option<u64>,
        now: u64,
    ) -> Vec<ConversationItem> {
        let mut done = Vec::new();
        let Some(start) = start_ms.filter(|_| self.derive_finals) else {
            return done;
        };
        if let Some(u) = self.open_user() {
            let e = &self.items[u];
            if e.answered && e.reply_start_ms.is_some_and(|t| start >= t) {
                done.extend(self.close_user(u, now));
            }
        }
        if let Some(a) = self.open_agent() {
            let e = &self.items[a];
            if !e.has_audio && e.first_start_ms.is_some_and(|t| start >= t) {
                done.push(self.close_agent(a, false, now));
            }
        }
        done
    }

    /// Delta of a user transcript; starts an open user item. Returns an item only when the text
    /// belongs to a turn that is already final.
    pub fn user_partial(
        &mut self,
        delta: &str,
        start_ms: Option<u64>,
        now: u64,
    ) -> Vec<ConversationItem> {
        if let Some(i) = self.open_user() {
            self.items[i].append(delta, start_ms);
            return Vec::new();
        }
        if self.derive_finals {
            if delta.is_empty() {
                return Vec::new();
            }
            if let Some(i) = self.items.iter().rposition(Entry::is_user) {
                let reply = self.items[i].reply_start_ms;
                if start_ms.zip(reply).is_some_and(|(s, t)| s < t) {
                    self.items[i].append(delta, start_ms);
                    return vec![self.items[i].item.clone()];
                }
            }
        }
        let id = self.new_id();
        self.push(
            ConversationItem::User {
                id,
                text: String::new(),
                started_at_ms: now,
                ended_at_ms: now,
                text_source: TextSource::AssembledDeltas,
            },
            true,
        );
        if let Some(e) = self.items.last_mut() {
            e.append(delta, start_ms);
        }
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

    /// Response audio: [`Self::agent_activity`], and the open agent item now has audio.
    pub fn agent_audio(&mut self, now: u64) -> Vec<ConversationItem> {
        let done = self.agent_activity(now);
        if let Some(i) = self.open_agent() {
            self.items[i].has_audio = true;
        }
        done
    }

    /// First audio or text of a response: finishes an open assembled user item (with derived
    /// finals it only becomes pending), then starts the agent item when none is open.
    pub fn agent_activity(&mut self, now: u64) -> Vec<ConversationItem> {
        let mut done = Vec::new();
        let need_new = match self.open_agent() {
            None => true,
            Some(i) => self.items[i].response_done,
        };
        // With derived finals only a new agent turn answers the user: activity of a turn that is
        // already running says nothing about a user who started to talk during it.
        let open_user = self.open_user().filter(|_| need_new || !self.derive_finals);
        if let Some(i) = open_user {
            let empty = matches!(&self.items[i].item, ConversationItem::User { text, .. } if text.is_empty());
            if empty {
                self.items.remove(i);
            } else {
                if let ConversationItem::User { ended_at_ms, .. } = &mut self.items[i].item {
                    *ended_at_ms = now;
                }
                if self.derive_finals {
                    self.items[i].answered = true;
                } else {
                    self.items[i].open = false;
                    done.push(self.items[i].item.clone());
                }
            }
        }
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
        start_ms: Option<u64>,
        now: u64,
    ) -> Vec<ConversationItem> {
        if self.derive_finals && !is_final {
            if text.is_empty() {
                return Vec::new();
            }
            if let Some(i) = self.late_agent_item(start_ms) {
                self.items[i].append(text, start_ms);
                return vec![self.items[i].item.clone()];
            }
        }
        let done = self.agent_activity(now);
        if let Some(i) = self.open_agent() {
            if !is_final {
                self.items[i].append(text, start_ms);
                if self.derive_finals {
                    if let Some(u) = self.items[..i].iter().rposition(Entry::is_user) {
                        let u = &mut self.items[u];
                        u.reply_start_ms = u.reply_start_ms.or(start_ms);
                    }
                }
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
        let mut done: Vec<_> = self.close_answered_user(i, now).into_iter().collect();
        done.push(self.close_agent(i, false, now));
        done
    }

    /// Interruption: finishes every open agent item as interrupted. `current` (the item being
    /// played) gets `played_ms` added; every other item keeps what it had recorded.
    pub fn agent_interrupt_all(
        &mut self,
        current: Option<&str>,
        played_ms: u32,
        now: u64,
    ) -> Vec<ConversationItem> {
        let open: Vec<usize> = (0..self.items.len())
            .filter(|&i| {
                self.items[i].open && matches!(self.items[i].item, ConversationItem::Agent { .. })
            })
            .collect();
        let mut done = Vec::new();
        for i in open {
            let is_current = matches!(
                (&self.items[i].item, current),
                (ConversationItem::Agent { id, .. }, Some(c)) if id == c
            );
            if is_current {
                self.add_played(i, played_ms);
            }
            done.extend(self.close_answered_user(i, now));
            done.push(self.close_agent(i, true, now));
        }
        done
    }

    /// The response that just ended has nothing left to play (text-only, or playback already
    /// drained): finishes the newest open agent item, unless that item belongs to an earlier
    /// response (already response-done and still playing).
    pub fn agent_end_newest(&mut self, now: u64) -> Vec<ConversationItem> {
        match self.open_agent() {
            Some(i) if !self.items[i].response_done => {
                let mut done: Vec<_> = self.close_answered_user(i, now).into_iter().collect();
                done.push(self.close_agent(i, false, now));
                done
            }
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
                    if !e.answered {
                        *ended_at_ms = now;
                    }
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
