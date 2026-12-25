//! Frame builders and the server-event mapper (pure, no socket).
//!
//! Shapes follow https://dev.meta.ai/docs/muse-realtime-voice: the first client frame is
//! `{model, authorization:{access_token}, session}`; every later frame, both directions, is
//! `{event_id, type, message:{type, ...}}`.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use bytes::Bytes;
use node_webrtc_rust_speech::s2s::{S2sOutput, S2sSessionConfig};
use serde_json::{json, Map, Value};

pub const DEFAULT_ENDPOINT: &str = "wss://api.meta.ai";
pub const PATH: &str = "/v1/voice/realtime";
pub const RATE: u32 = 24000;
pub const ENDPOINTING_DELAY_MS: u32 = 400;

pub fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

/// Turns `endpoint` (`http`/`https`/`ws`/`wss`) into a `ws`/`wss` base without a trailing slash.
pub fn ws_base(endpoint: &str) -> String {
    let base = endpoint.trim_end_matches('/');
    if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        base.to_string()
    }
}

fn event_id() -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("evt_{nanos:x}{:08x}", N.fetch_add(1, Ordering::Relaxed))
}

fn envelope(kind: &str, fields: Value) -> Value {
    let mut message = Map::new();
    message.insert("type".into(), json!(kind));
    if let Value::Object(f) = fields {
        message.extend(f);
    }
    json!({"event_id": event_id(), "type": kind, "message": message})
}

/// The first client frame. `delegation_model` is used only when tools are present.
pub fn handshake_frame(
    model: &str,
    api_key: &str,
    cfg: &S2sSessionConfig,
    voice: &str,
    delegation_model: &str,
) -> Value {
    let format = json!({"type": "audio/pcm", "rate": RATE});
    let mut session = Map::new();
    if let Some(i) = cfg.instructions.as_deref().filter(|i| !i.is_empty()) {
        session.insert("instructions".into(), json!(i));
    }
    session.insert(
        "audio".into(),
        json!({
            "input": {
                "format": format,
                "turn_detection": {
                    "create_response": true,
                    "vad_settings": {
                        "type": "native_vad",
                        "endpointing_delay_ms": ENDPOINTING_DELAY_MS
                    }
                }
            },
            "output": {"format": format, "voice": voice}
        }),
    );
    if !cfg.tools.is_empty() {
        let tools: Vec<Value> = cfg
            .tools
            .iter()
            .map(|t| {
                json!({"type": "function", "name": t.name, "description": t.description,
                       "parameters": t.parameters})
            })
            .collect();
        session.insert(
            "delegation".into(),
            json!({"type": "RESPONSES", "responses": {"model": delegation_model, "tools": tools}}),
        );
    }
    json!({
        "model": model,
        "authorization": {"access_token": api_key},
        "session": session
    })
}

pub fn audio_frame(pcm: &[u8]) -> Value {
    envelope(
        "input_audio_buffer.append",
        json!({"audio": B64.encode(pcm)}),
    )
}

/// `is_error` becomes the value `"error: <output>"`: Muse has no error flag.
pub fn tool_value(output: &str, is_error: bool) -> String {
    if is_error {
        format!("error: {output}")
    } else {
        output.to_string()
    }
}

pub fn tool_output_frame(call_id: &str, value: &str) -> Value {
    envelope(
        "delegation.item.create",
        json!({"item": {
            "type": "function_call_output",
            "call_id": call_id,
            "output": {"type": "text", "value": value}
        }}),
    )
}

pub fn response_create_frame() -> Value {
    envelope("delegation.response.create", json!({}))
}

/// Replaces the base64 audio payload (`message.delta` of `response.output_audio.delta`,
/// `message.audio` of `input_audio_buffer.append`) with `"<N bytes>"` for raw events.
pub fn redact(v: &Value) -> String {
    let mut v = v.clone();
    let field = match str_of(&v, "type") {
        "response.output_audio.delta" => Some("delta"),
        "input_audio_buffer.append" => Some("audio"),
        _ => None,
    };
    if let Some(f) = field {
        if let Some(s) = v.pointer(&format!("/message/{f}")).and_then(Value::as_str) {
            let n = s.len() / 4 * 3;
            v["message"][f] = json!(format!("<{n} bytes>"));
        }
    }
    v.to_string()
}

/// Per-session mapper state.
pub struct MapState {
    pub user_transcripts: bool,
    /// Audio was emitted that no `report_playback{done:true}` has covered yet (the agent plays a
    /// local queue out after `response.done`). Shared with the session's `report_playback`.
    pub unplayed: Arc<AtomicBool>,
    /// A response is between `response.created` and `response.done`.
    pub active: bool,
    /// Audio deltas are dropped from a barge-in until the next `response.created`.
    pub dropping: bool,
}

impl MapState {
    pub fn new(user_transcripts: bool, unplayed: Arc<AtomicBool>) -> Self {
        Self {
            user_transcripts,
            unplayed,
            active: false,
            dropping: false,
        }
    }
}

/// `(code, message)` when `v` is an `error` event.
pub fn error_of(v: &Value) -> Option<(Option<String>, String)> {
    if str_of(v, "type") != "error" {
        return None;
    }
    let e = v.pointer("/message/error");
    let code = e.map(|e| str_of(e, "type")).filter(|c| !c.is_empty());
    let message = e.map(|e| str_of(e, "message")).unwrap_or("");
    Some((code.map(str::to_string), message.to_string()))
}

/// Maps one non-error server event to outputs. Unknown types are ignored.
pub fn map_event(v: &Value, st: &mut MapState) -> Vec<S2sOutput> {
    let m = v.get("message").cloned().unwrap_or_else(|| json!({}));
    match str_of(v, "type") {
        "response.created" => {
            st.active = true;
            st.dropping = false;
            vec![]
        }
        "input_audio_buffer.speech_started" => {
            // A response is active, or audio the agent still plays out has not been reported done.
            let tail = st.unplayed.swap(false, Ordering::SeqCst);
            if st.active {
                st.dropping = true;
            }
            if st.active || tail {
                vec![S2sOutput::Interrupted { output_index: None }]
            } else {
                vec![]
            }
        }
        "response.output_audio.delta" => {
            if st.dropping {
                return vec![];
            }
            match B64.decode(str_of(&m, "delta")) {
                Ok(pcm) => {
                    st.unplayed.store(true, Ordering::SeqCst);
                    vec![S2sOutput::Audio {
                        pcm: Bytes::from(pcm),
                        sample_rate: RATE,
                        output_index: None,
                    }]
                }
                Err(_) => vec![S2sOutput::Error {
                    code: None,
                    message: "undecodable audio chunk".into(),
                    fatal: false,
                }],
            }
        }
        "response.output_audio_transcript.done" => {
            let t = str_of(&m, "transcript");
            if t.is_empty() || st.dropping {
                vec![]
            } else {
                vec![S2sOutput::AgentTranscript {
                    text: t.to_string(),
                    is_final: true,
                }]
            }
        }
        "conversation.item.input_audio_transcription.completed" => {
            let t = str_of(&m, "transcript");
            if st.user_transcripts && !t.is_empty() {
                vec![S2sOutput::UserTranscript {
                    text: t.to_string(),
                    is_final: true,
                }]
            } else {
                vec![]
            }
        }
        "response.done" => {
            st.active = false;
            let status = Some(str_of(&m, "status"))
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown");
            vec![S2sOutput::ResponseEnd {
                status: status.to_string(),
            }]
        }
        "delegation.tool_call" => vec![S2sOutput::ToolCall {
            call_id: str_of(&m, "call_id").to_string(),
            name: str_of(&m, "name").to_string(),
            arguments: str_of(&m, "arguments").to_string(),
        }],
        "safety_violation" => vec![S2sOutput::Error {
            code: Some("safety_violation".into()),
            message: format!("safety violation: {}", str_of(&m, "violation_type")),
            fatal: false,
        }],
        _ => vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_repeats_the_type_inside_message() {
        let f = response_create_frame();
        assert_eq!(f["type"], "delegation.response.create");
        assert_eq!(f["message"], json!({"type": "delegation.response.create"}));
        assert!(f["event_id"].as_str().unwrap().starts_with("evt_"));
    }

    #[test]
    fn redact_replaces_audio_payloads() {
        let v = json!({"type": "response.output_audio.delta",
            "message": {"delta": "A".repeat(100)}});
        let r = redact(&v);
        assert!(!r.contains("AAAA"), "{r}");
        assert!(r.contains("<75 bytes>"), "{r}");
        let t = json!({"type": "response.output_audio_transcript.delta",
            "message": {"delta": "hello"}});
        assert!(redact(&t).contains("hello"));
    }

    #[test]
    fn ws_base_maps_http_schemes() {
        assert_eq!(ws_base("http://127.0.0.1:1/"), "ws://127.0.0.1:1");
        assert_eq!(ws_base("https://x"), "wss://x");
    }
}
