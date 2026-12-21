//! Events emitted by [`crate::RealtimeVoiceAgent`].

use serde::Serialize;
use tokio::sync::broadcast;

use crate::realtime_conversation::ConversationItem;

/// What happened. Serialized as snake_case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RealtimeEventKind {
    SessionStarted,
    UserTranscriptPartial,
    UserTranscriptFinal,
    AgentTranscriptPartial,
    AgentTranscriptFinal,
    /// Always emitted, even when a tool handler answers.
    ToolCall,
    /// Every answer; `source` is `handler`, `host` or `timeout`.
    ToolResult,
    ToolCallCancelled,
    Interrupted,
    AgentSpeakingStart,
    AgentSpeakingEnd,
    ResponseEnd,
    /// A finished history item, in `item`.
    ConversationItem,
    /// Raw vendor message (only with `raw_vendor_events`); audio fields are `"<N bytes>"`.
    VendorEvent,
    Usage,
    Error,
    Closed,
}

/// One event. Only the fields that belong to `kind` are set.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RealtimeEvent {
    pub kind: RealtimeEventKind,
    pub text: Option<String>,
    pub is_final: bool,
    pub call_id: Option<String>,
    pub name: Option<String>,
    pub arguments: Option<String>,
    pub output: Option<String>,
    pub is_error: bool,
    pub duration_ms: Option<u64>,
    /// `handler` | `host` | `timeout` on `ToolResult`.
    pub source: Option<String>,
    pub call_ids: Vec<String>,
    pub played_ms: Option<u32>,
    pub interrupted: bool,
    pub item: Option<ConversationItem>,
    pub json: Option<String>,
    pub code: Option<String>,
    pub error: Option<String>,
    /// `Error` only: the session cannot continue.
    pub fatal: bool,
    /// `Closed` reason, or the `ResponseEnd` status.
    pub reason: Option<String>,
}

impl RealtimeEvent {
    pub fn new(kind: RealtimeEventKind) -> Self {
        Self {
            kind,
            text: None,
            is_final: false,
            call_id: None,
            name: None,
            arguments: None,
            output: None,
            is_error: false,
            duration_ms: None,
            source: None,
            call_ids: Vec::new(),
            played_ms: None,
            interrupted: false,
            item: None,
            json: None,
            code: None,
            error: None,
            fatal: false,
            reason: None,
        }
    }
}

/// Broadcast bus for [`RealtimeEvent`] (capacity 1024; a lagging receiver drops events).
#[derive(Clone)]
pub struct RealtimeEventBus {
    tx: broadcast::Sender<RealtimeEvent>,
}

impl RealtimeEventBus {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(1024);
        Self { tx }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<RealtimeEvent> {
        self.tx.subscribe()
    }

    pub fn emit(&self, event: RealtimeEvent) {
        let _ = self.tx.send(event);
    }
}

impl Default for RealtimeEventBus {
    fn default() -> Self {
        Self::new()
    }
}
