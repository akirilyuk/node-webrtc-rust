//! `gemini-live-duplex-1` over Live Interactions: `wss://generativelanguage.googleapis.com/
//! v1beta/interactions/live` with the `x-goog-api-key` header.
//!
//! Envelope: flat JSON frames with an `event_type` field (google-genai Python SDK,
//! `google/genai/_interactions_websocket.py` and `_gaos/types/interactions/*`; see the commit body).
//! A server frame may also be `{"events":[...]}`, which is handled in order.

use node_webrtc_rust_speech::s2s::{S2sOutput, S2sSessionConfig};
use serde_json::{json, Map, Value};

use crate::session::{
    audio_output, parse_output, rate_of, str_of, ws_base, ProtoState, Protocol, Transcript,
};

const DEFAULT_ENDPOINT: &str = "wss://generativelanguage.googleapis.com";
const PATH: &str = "/v1beta/interactions/live";
const INPUT_RATE: u32 = 16000;

pub struct Interactions {
    model: String,
    base: String,
    key: String,
}

impl Interactions {
    pub fn new(model: &str, endpoint: Option<&str>, key: String) -> Self {
        Self {
            model: model.to_string(),
            base: ws_base(endpoint.unwrap_or(DEFAULT_ENDPOINT)),
            key,
        }
    }
}

/// The first client frame: `interaction.create` (flat, `store:false`).
pub fn create_frame(model: &str, cfg: &S2sSessionConfig) -> Value {
    let mut f = Map::new();
    f.insert("event_type".into(), json!("interaction.create"));
    f.insert("model".into(), json!(model));
    f.insert("store".into(), json!(false));
    if let Some(i) = cfg.instructions.as_deref().filter(|i| !i.is_empty()) {
        f.insert("system_instruction".into(), json!(i));
    }
    if !cfg.tools.is_empty() {
        let tools: Vec<Value> = cfg
            .tools
            .iter()
            .map(|t| {
                json!({"type": "function", "name": t.name, "description": t.description,
                       "parameters": t.parameters})
            })
            .collect();
        f.insert("tools".into(), Value::Array(tools));
    }
    let voice = cfg.voice.as_deref().filter(|v| !v.is_empty());
    let language = cfg.language.as_deref().filter(|l| !l.is_empty());
    if voice.is_some() || language.is_some() {
        let mut speech = Map::new();
        if let Some(v) = voice {
            speech.insert("voice".into(), json!(v));
        }
        if let Some(l) = language {
            speech.insert("language".into(), json!(l));
        }
        f.insert(
            "generation_config".into(),
            json!({"speech_config": [Value::Object(speech)]}),
        );
    }
    Value::Object(f)
}

fn transcript(is_user: bool, text: String, is_final: bool, st: &ProtoState) -> Option<S2sOutput> {
    match (is_user, st.user_transcripts) {
        (true, true) => Some(S2sOutput::UserTranscript { text, is_final }),
        (true, false) => None,
        (false, _) => Some(S2sOutput::AgentTranscript { text, is_final }),
    }
}

fn events_of(v: &Value) -> Vec<&Value> {
    match v.get("events").and_then(Value::as_array) {
        Some(a) => a.iter().collect(),
        None => vec![v],
    }
}

fn error_parts(e: &Value) -> (Option<String>, String) {
    let err = e.get("error").unwrap_or(&Value::Null);
    let code = match err.get("code") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    };
    (code, str_of(err, "message").to_string())
}

impl Protocol for Interactions {
    fn input_rate(&self) -> u32 {
        INPUT_RATE
    }

    /// Duplex has no turn boundary event.
    fn emits_response_end(&self) -> bool {
        false
    }

    /// `output.transcript.stop` ends a transcript.
    fn emits_transcript_finals(&self) -> bool {
        true
    }

    fn url(&self) -> String {
        format!("{}{PATH}", self.base)
    }

    fn auth_header(&self) -> Option<(&'static str, String)> {
        Some(("x-goog-api-key", self.key.clone()))
    }

    fn setup(&self, cfg: &S2sSessionConfig) -> Value {
        create_frame(&self.model, cfg)
    }

    fn is_ready(&self, v: &Value) -> bool {
        events_of(v)
            .iter()
            .any(|e| str_of(e, "event_type") == "interaction.created")
    }

    fn error_of(&self, v: &Value) -> Option<(Option<String>, String)> {
        // Errors inside an `events` batch go through `handle`, so the rest of the batch survives.
        (str_of(v, "event_type") == "error").then(|| error_parts(v))
    }

    fn audio_frame(&self, pcm: &[u8]) -> Value {
        use base64::Engine as _;
        json!({"event_type": "input.audio.append",
               "data": base64::engine::general_purpose::STANDARD.encode(pcm)})
    }

    fn tool_result_frame(&self, call_id: &str, name: &str, output: &str, is_error: bool) -> Value {
        let result = if is_error {
            json!(output)
        } else {
            parse_output(output)
        };
        json!({"event_type": "function_result", "call_id": call_id, "name": name,
               "is_error": is_error, "result": result})
    }

    /// Aborts the server-side interaction, which stops the per-minute billing.
    fn close_frame(&self) -> Option<Value> {
        Some(json!({"event_type": "interaction.cancel"}))
    }

    fn handle(&self, v: &Value, st: &mut ProtoState) -> Vec<S2sOutput> {
        let mut out = Vec::new();
        for e in events_of(v) {
            match str_of(e, "event_type") {
                "error" => {
                    let (code, message) = error_parts(e);
                    out.push(S2sOutput::Error {
                        code,
                        message,
                        fatal: false,
                    });
                }
                "output.audio.start" => {
                    st.out_rate = rate_of(str_of(e, "mime_type")).unwrap_or(24000);
                }
                "output.audio.append" => {
                    let audio = audio_output(str_of(e, "data"), st.out_rate);
                    let in_transcript = st.transcripts.values().any(|t| !t.is_user);
                    out.extend(st.gate.push(audio, in_transcript));
                }
                "output.transcript.start" => {
                    st.transcripts.insert(
                        str_of(e, "transcript_id").to_string(),
                        Transcript {
                            is_user: str_of(e, "source") == "user",
                            text: String::new(),
                        },
                    );
                }
                "output.transcript.delta" => {
                    let text = str_of(e, "text");
                    if text.is_empty() {
                        continue;
                    }
                    let mut is_user = false;
                    if let Some(t) = st.transcripts.get_mut(str_of(e, "transcript_id")) {
                        is_user = t.is_user;
                        if str_of(e, "transcription_type") != "interim" {
                            t.text.push_str(text);
                        }
                    }
                    out.extend(transcript(is_user, text.to_string(), false, st));
                }
                // Same assembly as Google's sample: every delta that is not `interim`, joined,
                // complete at `stop` (https://aistudio.google.com/docs/live-api/live-interactions).
                "output.transcript.stop" => {
                    let ended = st.transcripts.remove(str_of(e, "transcript_id"));
                    if let Some(t) = ended.filter(|t| !t.text.trim().is_empty()) {
                        out.extend(transcript(t.is_user, t.text, true, st));
                    }
                }
                "output.interrupted" => out.push(S2sOutput::Interrupted { output_index: None }),
                "function_call" => {
                    let args = match e.get("arguments") {
                        Some(Value::String(s)) => s.clone(),
                        Some(a) => a.to_string(),
                        None => "{}".into(),
                    };
                    out.push(S2sOutput::ToolCall {
                        call_id: str_of(e, "call_id").to_string(),
                        name: str_of(e, "name").to_string(),
                        arguments: args,
                    });
                }
                "interaction.status_update" => {
                    if let Some(u) = e.get("usage").filter(|u| !u.is_null()) {
                        out.push(S2sOutput::Usage {
                            json: u.to_string(),
                        });
                    }
                    if str_of(e, "status") == "failed" {
                        out.push(S2sOutput::Error {
                            code: Some("interaction_failed".into()),
                            message: "interaction failed".into(),
                            fatal: true,
                        });
                    }
                }
                "interaction.requires_reconnection" => out.push(S2sOutput::Error {
                    code: Some("requires_reconnection".into()),
                    message: "server requires a reconnection (resumption is not supported)".into(),
                    fatal: true,
                }),
                t
                @ ("interaction.completed" | "interaction.canceled" | "interaction.cancelled") => {
                    out.push(S2sOutput::Closed {
                        reason: t.trim_start_matches("interaction.").to_string(),
                    });
                }
                _ => {}
            }
        }
        out
    }
}
