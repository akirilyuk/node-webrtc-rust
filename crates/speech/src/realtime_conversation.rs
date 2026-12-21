//! Conversation history of a realtime voice session (user turns, agent turns, tool calls).
//!
//! Times are ms since `RealtimeVoiceAgent::start()`. Items are ordered by start time.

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
}

/// Ordered history with a cap. Every method that completes items returns them so the caller can
/// emit one `ConversationItem` event each.
pub struct ConversationLog {
    items: Vec<Entry>,
    next_id: u64,
    max_items: usize,
    truncated: bool,
    truncation_reported: bool,
}

impl ConversationLog {
    pub fn new(max_items: usize) -> Self {
        Self {
            items: Vec::new(),
            next_id: 1,
            max_items: max_items.max(1),
            truncated: false,
            truncation_reported: false,
        }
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
        });
        while self.items.len() > self.max_items {
            self.items.remove(0);
            self.truncated = true;
        }
    }

    fn open_user(&self) -> Option<usize> {
        self.items
            .iter()
            .rposition(|e| e.open && matches!(e.item, ConversationItem::User { .. }))
    }

    fn open_agent(&self) -> Option<usize> {
        self.items
            .iter()
            .rposition(|e| e.open && matches!(e.item, ConversationItem::Agent { .. }))
    }

    /// Delta of a user transcript; starts an open user item.
    pub fn user_partial(&mut self, delta: &str, now: u64) {
        if let Some(i) = self.open_user() {
            if let ConversationItem::User { text, .. } = &mut self.items[i].item {
                text.push_str(delta);
            }
            return;
        }
        let id = self.new_id();
        self.push(
            ConversationItem::User {
                id,
                text: delta.to_string(),
                started_at_ms: now,
                ended_at_ms: now,
                text_source: TextSource::AssembledDeltas,
            },
            true,
        );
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

    /// First audio or text of a response: finishes an open assembled user item, then starts the
    /// agent item when none is open.
    pub fn agent_activity(&mut self, now: u64) -> Vec<ConversationItem> {
        let mut done = Vec::new();
        if let Some(i) = self.open_user() {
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

    /// Agent transcript: delta appends, final replaces.
    pub fn agent_text(&mut self, text: &str, is_final: bool, now: u64) -> Vec<ConversationItem> {
        let done = self.agent_activity(now);
        if let Some(i) = self.open_agent() {
            if let ConversationItem::Agent {
                text: t,
                text_source,
                ..
            } = &mut self.items[i].item
            {
                if is_final {
                    if !text.is_empty() {
                        *t = text.to_string();
                    }
                    *text_source = TextSource::VendorFinal;
                } else {
                    t.push_str(text);
                }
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
        vec![self.close_agent(i, false, now)]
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
            done.push(self.close_agent(i, true, now));
        }
        done
    }

    /// The response that just ended has nothing left to play (text-only, or playback already
    /// drained): finishes the newest open agent item, unless that item belongs to an earlier
    /// response (already response-done and still playing).
    pub fn agent_end_newest(&mut self, now: u64) -> Vec<ConversationItem> {
        match self.open_agent() {
            Some(i) if !self.items[i].response_done => vec![self.close_agent(i, false, now)],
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
