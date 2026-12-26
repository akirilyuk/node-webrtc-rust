//! Message builders and the server-event mapper (pure, no socket).
//!
//! Shapes follow https://docs.soniox.com/api-reference/interactions/websocket-api.mdx and the
//! Omnio guides (connecting, playback-and-interruptions, tools).

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use bytes::Bytes;
use node_webrtc_rust_speech::error::{SpeechError, SpeechResult};
use node_webrtc_rust_speech::s2s::{S2sOutput, S2sSessionConfig};
use serde_json::{json, Map, Value};

pub const DEFAULT_ENDPOINT: &str = "wss://interactions-rt.soniox.com";
pub const PATH: &str = "/v1/interactions-websocket";
pub const RATE: u32 = 24000;
/// 20 ms and 100 ms of mono s16le at 24 kHz: the documented binary frame size range.
pub const MIN_FRAME: usize = 960;
pub const MAX_FRAME: usize = 4800;
/// Documented maximum size of one binary audio message (omnio/limits-and-quotas).
pub const MAX_AUDIO_MESSAGE: usize = 65_536;
/// `tool_result` strings are limited to 65,536 bytes.
pub const MAX_TOOL_RESULT: usize = 65_536;
const _: () = assert!(MAX_FRAME <= MAX_AUDIO_MESSAGE);
const MAX_INSTRUCTIONS: usize = 32_000;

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

/// The configured voice id, else the catalog default. `create` requires a voice and the server has
/// no default of its own (`GET /v1/interaction-models` lists the ids).
pub fn voice_or_default(cfg: &S2sSessionConfig) -> SpeechResult<&str> {
    cfg.voice
        .as_deref()
        .filter(|v| !v.is_empty())
        .or_else(|| node_webrtc_rust_voice_catalog::default_s2s_voice("soniox"))
        .ok_or_else(|| {
            SpeechError::Config("soniox omnio needs a voice id (GET /v1/interaction-models)".into())
        })
}

/// `instructions` is required (1 to 32,000 characters).
pub fn require_instructions(cfg: &S2sSessionConfig) -> SpeechResult<&str> {
    let i = cfg
        .instructions
        .as_deref()
        .filter(|i| !i.is_empty())
        .ok_or_else(|| SpeechError::Config("soniox omnio needs instructions".into()))?;
    if i.chars().count() > MAX_INSTRUCTIONS {
        return Err(SpeechError::Config(
            "soniox omnio instructions are limited to 32000 characters".into(),
        ));
    }
    Ok(i)
}

/// The first client message.
pub fn create_frame(model: &str, cfg: &S2sSessionConfig, voice: &str, instructions: &str) -> Value {
    let mut m = Map::new();
    m.insert("type".into(), json!("create"));
    m.insert("model".into(), json!(model));
    m.insert("instructions".into(), json!(instructions));
    m.insert("voice".into(), json!(voice));
    if let Some(l) = cfg.language.as_deref().filter(|l| !l.is_empty()) {
        m.insert("language_hints".into(), json!([l]));
    }
    if !cfg.tools.is_empty() {
        let tools: Vec<Value> = cfg
            .tools
            .iter()
            .map(|t| {
                let mut tool = json!({"type": "function", "name": t.name,
                       "description": t.description, "parameters": t.parameters});
                // 1 s over the agent's own timeout, so its error result wins the race.
                if let Some(ms) = cfg.tool_timeout_ms {
                    tool["timeout_seconds"] = json!(ms.div_ceil(1000).max(1) + 1);
                }
                tool
            })
            .collect();
        m.insert("tools".into(), json!(tools));
    }
    m.insert("input_audio_format".into(), json!("pcm_s16le"));
    m.insert("input_sample_rate".into(), json!(RATE));
    m.insert("input_num_channels".into(), json!(1));
    m.insert("output_audio_format".into(), json!("pcm_s16le"));
    m.insert("output_sample_rate".into(), json!(RATE));
    Value::Object(m)
}

pub fn stop_frame() -> Value {
    json!({"type": "stop"})
}

pub fn position_frame(output_index: u32, played_ms: u32, done: bool) -> Value {
    json!({"type": "position", "output_index": output_index,
           "played_s": f64::from(played_ms) / 1000.0, "done": done})
}

/// `{call_id, result}`, or `{call_id, error}` when `is_error`. Exactly one of the two.
///
/// Strings over the documented 65,536-byte limit are never truncated into a result: an oversized
/// result becomes an `error` string saying so, and an oversized error string is cut to fit. The
/// second value is the notice for the host in both cases.
pub fn tool_result_frame(call_id: &str, output: &str, is_error: bool) -> (Value, Option<String>) {
    let n = output.len();
    if n <= MAX_TOOL_RESULT {
        let frame = if is_error {
            json!({"type": "tool_result", "call_id": call_id, "error": output})
        } else {
            json!({"type": "tool_result", "call_id": call_id, "result": output})
        };
        return (frame, None);
    }
    let note = format!("tool result too large ({n} bytes, limit {MAX_TOOL_RESULT})");
    let error = if is_error {
        let mut end = MAX_TOOL_RESULT;
        while !output.is_char_boundary(end) {
            end -= 1;
        }
        output[..end].to_string()
    } else {
        note.clone()
    };
    (
        json!({"type": "tool_result", "call_id": call_id, "error": error}),
        Some(note),
    )
}

/// Splits `carry + pcm` into binary frames of 20 to 100 ms. A remainder shorter than 20 ms (or an
/// odd byte) stays in `carry` for the next push, so no frame ever leaves outside the range.
pub fn split_audio(carry: &mut Vec<u8>, pcm: &[u8]) -> Vec<Vec<u8>> {
    carry.extend_from_slice(pcm);
    let mut frames = Vec::new();
    let mut at = 0;
    while carry.len() - at >= MIN_FRAME {
        let left = carry.len() - at;
        let mut take = left.min(MAX_FRAME) & !1;
        // Never leave a tail shorter than 20 ms behind a full frame of a longer buffer.
        if left > MAX_FRAME && left - take < MIN_FRAME {
            take = (left - MIN_FRAME) & !1;
        }
        frames.push(carry[at..at + take].to_vec());
        at += take;
    }
    carry.drain(..at);
    frames
}

/// Replaces the base64 `audio` of `agent_output_audio` with `"<N bytes>"` for raw events.
pub fn redact(v: &Value) -> String {
    let mut v = v.clone();
    if str_of(&v, "type") == "agent_output_audio" {
        if let Some(s) = v.get("audio").and_then(Value::as_str) {
            let n = s.len() / 4 * 3;
            v["audio"] = json!(format!("<{n} bytes>"));
        }
    }
    v.to_string()
}

/// `(error_type, error_message)` of a server `error`.
pub fn error_of(v: &Value) -> Option<(Option<String>, String)> {
    if str_of(v, "type") != "error" {
        return None;
    }
    let code = Some(str_of(v, "error_type")).filter(|c| !c.is_empty());
    Some((
        code.map(str::to_string),
        str_of(v, "error_message").to_string(),
    ))
}

/// Per-session mapper state.
pub struct MapState {
    pub user_transcripts: bool,
    /// The `final + nonfinal` text already emitted as deltas for the current utterance.
    pub emitted: String,
}

impl MapState {
    pub fn new(user_transcripts: bool) -> Self {
        Self {
            user_transcripts,
            emitted: String::new(),
        }
    }
}

fn index_of(v: &Value) -> Option<u32> {
    v.get("output_index")
        .and_then(Value::as_u64)
        .and_then(|i| u32::try_from(i).ok())
}

/// Maps one non-error server event to outputs. Unknown types are ignored.
pub fn map_event(v: &Value, st: &mut MapState) -> Vec<S2sOutput> {
    match str_of(v, "type") {
        // A snapshot: emit only the growth over what was already emitted. A revision of earlier
        // words emits nothing; `user_input` carries the final text.
        "user_hearing" => {
            if !st.user_transcripts {
                return vec![];
            }
            let cur = format!("{}{}", str_of(v, "final"), str_of(v, "nonfinal"));
            match cur.strip_prefix(st.emitted.as_str()) {
                Some(suffix) if !suffix.is_empty() => {
                    let out = S2sOutput::UserTranscript {
                        text: suffix.to_string(),
                        is_final: false,
                    };
                    st.emitted = cur;
                    vec![out]
                }
                _ => vec![],
            }
        }
        "user_input" => {
            st.emitted.clear();
            let t = str_of(v, "text");
            if st.user_transcripts && !t.is_empty() {
                vec![S2sOutput::UserTranscript {
                    text: t.to_string(),
                    is_final: true,
                }]
            } else {
                vec![]
            }
        }
        "agent_output_text" => {
            let t = str_of(v, "text");
            if t.is_empty() {
                vec![]
            } else {
                vec![S2sOutput::AgentTranscript {
                    text: t.to_string(),
                    is_final: false,
                }]
            }
        }
        "agent_output_text_end" => vec![S2sOutput::AgentTranscript {
            text: str_of(v, "text").to_string(),
            is_final: true,
        }],
        "agent_output_audio" => {
            let a = str_of(v, "audio");
            if a.is_empty() {
                return vec![];
            }
            match B64.decode(a) {
                Ok(pcm) => vec![S2sOutput::Audio {
                    pcm: Bytes::from(pcm),
                    sample_rate: RATE,
                    output_index: index_of(v),
                }],
                Err(_) => vec![S2sOutput::Error {
                    code: None,
                    message: "undecodable audio chunk".into(),
                    fatal: false,
                }],
            }
        }
        "agent_output_end" => vec![S2sOutput::ResponseEnd {
            status: "completed".into(),
        }],
        "agent_output_cancel" => vec![S2sOutput::Interrupted {
            output_index: index_of(v),
        }],
        "agent_output_heard" => vec![S2sOutput::AgentHeard {
            output_index: index_of(v),
            text: str_of(v, "text").to_string(),
        }],
        "tool_call" => vec![S2sOutput::ToolCall {
            call_id: str_of(v, "call_id").to_string(),
            name: str_of(v, "name").to_string(),
            arguments: str_of(v, "arguments").to_string(),
        }],
        "tool_cancel" => vec![S2sOutput::ToolCallCancelled {
            call_ids: vec![str_of(v, "call_id").to_string()],
        }],
        "message_rejected" => vec![S2sOutput::Error {
            code: Some("message_rejected".into()),
            message: format!(
                "message rejected ({}): {}",
                str_of(v, "reason"),
                str_of(v, "message")
            ),
            fatal: false,
        }],
        _ => vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_audio_keeps_every_frame_within_20_to_100_ms() {
        let mut carry = Vec::new();
        for len in [
            0usize, 100, 959, 960, 4800, 4801, 5759, 5760, 9600, 65_536, 200_000,
        ] {
            let mut c = std::mem::take(&mut carry);
            let frames = split_audio(&mut c, &vec![1u8; len]);
            for f in &frames {
                assert!(
                    (MIN_FRAME..=MAX_FRAME).contains(&f.len()),
                    "len {len}: {}",
                    f.len()
                );
                assert_eq!(f.len() % 2, 0);
            }
            assert!(c.len() < MIN_FRAME);
            carry = c;
        }
    }

    #[test]
    fn split_audio_loses_no_bytes() {
        let mut carry = Vec::new();
        let mut sent = 0;
        let mut total = 0;
        for len in [500usize, 500, 7001, 3] {
            total += len;
            sent += split_audio(&mut carry, &vec![0u8; len])
                .iter()
                .map(Vec::len)
                .sum::<usize>();
        }
        assert_eq!(sent + carry.len(), total);
    }

    #[test]
    fn hearing_snapshots_become_suffix_deltas() {
        let mut st = MapState::new(true);
        let snap = |f: &str, n: &str| json!({"type":"user_hearing","final":f,"nonfinal":n});
        let text = |o: Vec<S2sOutput>| match o.as_slice() {
            [S2sOutput::UserTranscript {
                text,
                is_final: false,
            }] => text.clone(),
            [] => String::new(),
            other => panic!("{other:?}"),
        };
        assert_eq!(text(map_event(&snap("", "Can I"), &mut st)), "Can I");
        assert_eq!(text(map_event(&snap("Can I", " move"), &mut st)), " move");
        assert_eq!(text(map_event(&snap("Can I", " move"), &mut st)), "");
        // A revision of earlier words emits nothing.
        assert_eq!(text(map_event(&snap("Can I", " mood"), &mut st)), "");
        assert_eq!(text(map_event(&snap("Can I move", " my"), &mut st)), " my");
        let fin = map_event(
            &json!({"type":"user_input","text":"Can I move my","typed":false}),
            &mut st,
        );
        assert!(matches!(
            &fin[..],
            [S2sOutput::UserTranscript { is_final: true, .. }]
        ));
        assert_eq!(text(map_event(&snap("", "Next"), &mut st)), "Next");
    }

    #[test]
    fn tool_result_has_exactly_one_of_result_and_error() {
        let (ok, n) = tool_result_frame("c1", "fine", false);
        assert_eq!(
            ok,
            json!({"type":"tool_result","call_id":"c1","result":"fine"})
        );
        assert!(n.is_none());
        let (bad, n) = tool_result_frame("c1", "boom", true);
        assert_eq!(
            bad,
            json!({"type":"tool_result","call_id":"c1","error":"boom"})
        );
        assert!(n.is_none());
        let exact = "a".repeat(MAX_TOOL_RESULT);
        assert!(tool_result_frame("c", &exact, false).1.is_none());
    }

    #[test]
    fn oversized_result_becomes_an_error_and_oversized_error_is_cut() {
        let big = "é".repeat(40_000); // 80,000 bytes
        let (f, note) = tool_result_frame("c", &big, false);
        assert_eq!(
            f,
            json!({"type":"tool_result","call_id":"c",
                   "error":"tool result too large (80000 bytes, limit 65536)"})
        );
        assert_eq!(
            note.as_deref(),
            Some("tool result too large (80000 bytes, limit 65536)")
        );
        assert!(f.get("result").is_none());
        let (f, note) = tool_result_frame("c", &big, true);
        assert!(f.get("result").is_none());
        assert!(f["error"].as_str().unwrap().len() <= MAX_TOOL_RESULT);
        assert!(note.is_some());
    }

    #[test]
    fn create_frame_tool_timeout_seconds() {
        use node_webrtc_rust_speech::s2s::{S2sTool, S2sVendor};
        let mut cfg = S2sSessionConfig::new(S2sVendor::Soniox);
        cfg.tools = vec![S2sTool {
            name: "t".into(),
            description: "d".into(),
            parameters: json!({"type": "object"}),
        }];
        let mut secs = |ms: Option<u64>| {
            cfg.tool_timeout_ms = ms;
            create_frame("omnio-v1", &cfg, "Emma", "i")["tools"][0]
                .get("timeout_seconds")
                .cloned()
        };
        assert_eq!(secs(Some(1500)), Some(json!(3)));
        assert_eq!(secs(Some(0)), Some(json!(2)));
        assert_eq!(secs(Some(60_000)), Some(json!(61)));
        assert_eq!(secs(None), None);
    }

    #[test]
    fn position_frame_uses_seconds() {
        assert_eq!(
            position_frame(4, 1750, false),
            json!({"type":"position","output_index":4,"played_s":1.75,"done":false})
        );
    }

    #[test]
    fn redact_replaces_the_audio_payload() {
        let v = json!({"type":"agent_output_audio","output_index":0,"audio":"A".repeat(100)});
        let r = redact(&v);
        assert!(!r.contains("AAAA") && r.contains("<75 bytes>"), "{r}");
    }
}
