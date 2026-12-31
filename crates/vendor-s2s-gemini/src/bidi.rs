//! `gemini-live-1` over the raw BidiGenerateContent WebSocket.
//!
//! Shapes (see the commit body for the doc quotes): `setup` -> `setupComplete`;
//! `realtimeInput.audio {data, mimeType:"audio/pcm;rate=16000"}`; server
//! `serverContent {modelTurn.parts[].inlineData, inputTranscription.text, outputTranscription.text,
//! interrupted, turnComplete}`, `toolCall.functionCalls[{id,name,args}]`,
//! `toolCallCancellation.ids`, `goAway`, `usageMetadata`; answers `toolResponse.functionResponses
//! [{id,name,response}]`. The key is the `?key=` query parameter and is never logged.

use node_webrtc_rust_speech::s2s::{S2sOutput, S2sSessionConfig};
use serde_json::{json, Map, Value};

use crate::session::{
    audio_output, parse_output, rate_of, str_of, url_encode, ws_base, ProtoState, Protocol,
};

const DEFAULT_ENDPOINT: &str = "wss://generativelanguage.googleapis.com";
const PATH: &str = "/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";
const INPUT_RATE: u32 = 16000;

pub struct Bidi {
    model: String,
    base: String,
    key: String,
}

impl Bidi {
    pub fn new(model: &str, endpoint: Option<&str>, key: String) -> Self {
        Self {
            model: model.to_string(),
            base: ws_base(endpoint.unwrap_or(DEFAULT_ENDPOINT)),
            key,
        }
    }
}

/// The first client frame.
pub fn setup_frame(model: &str, cfg: &S2sSessionConfig) -> Value {
    let mut generation = Map::new();
    generation.insert("responseModalities".into(), json!(["AUDIO"]));
    let voice = cfg.voice.as_deref().filter(|v| !v.is_empty());
    let language = cfg.language.as_deref().filter(|l| !l.is_empty());
    if voice.is_some() || language.is_some() {
        let mut speech = Map::new();
        if let Some(v) = voice {
            speech.insert(
                "voiceConfig".into(),
                json!({"prebuiltVoiceConfig": {"voiceName": v}}),
            );
        }
        if let Some(l) = language {
            speech.insert("languageCode".into(), json!(l));
        }
        generation.insert("speechConfig".into(), Value::Object(speech));
    }
    let mut setup = Map::new();
    setup.insert("model".into(), json!(format!("models/{model}")));
    setup.insert("generationConfig".into(), Value::Object(generation));
    if let Some(i) = cfg.instructions.as_deref().filter(|i| !i.is_empty()) {
        setup.insert("systemInstruction".into(), json!({"parts": [{"text": i}]}));
    }
    if !cfg.tools.is_empty() {
        let decls: Vec<Value> = cfg
            .tools
            .iter()
            .map(|t| {
                // `parameters` is Google's own `Schema` type and rejects JSON Schema keywords such
                // as `additionalProperties`; `parametersJsonSchema` takes JSON Schema as it is
                // (https://aistudio.google.com/api-reference/caching, FunctionDeclaration).
                json!({"name": t.name, "description": t.description,
                       "parametersJsonSchema": t.parameters})
            })
            .collect();
        setup.insert("tools".into(), json!([{"functionDeclarations": decls}]));
    }
    if cfg.user_transcripts {
        setup.insert("inputAudioTranscription".into(), json!({}));
    }
    setup.insert("outputAudioTranscription".into(), json!({}));
    json!({"setup": setup})
}

impl Protocol for Bidi {
    fn input_rate(&self) -> u32 {
        INPUT_RATE
    }

    fn emits_response_end(&self) -> bool {
        true
    }

    /// `BidiGenerateContentTranscription` has no field that marks the end of a transcription, and
    /// input transcriptions are "sent independently of the other server messages and there is no
    /// guaranteed ordering" (https://aistudio.google.com/api-reference/live), so the agent derives
    /// the finals.
    fn emits_transcript_finals(&self) -> bool {
        false
    }

    fn url(&self) -> String {
        format!("{}{PATH}?key={}", self.base, url_encode(&self.key))
    }

    fn auth_header(&self) -> Option<(&'static str, String)> {
        None
    }

    fn setup(&self, cfg: &S2sSessionConfig) -> Value {
        setup_frame(&self.model, cfg)
    }

    fn is_ready(&self, v: &Value) -> bool {
        v.get("setupComplete").is_some()
    }

    /// Bidi reports failures as a close frame; a JSON `error` object is read when present.
    fn error_of(&self, v: &Value) -> Option<(Option<String>, String)> {
        let e = v.get("error")?;
        Some((
            e.get("status").and_then(Value::as_str).map(str::to_string),
            str_of(e, "message").to_string(),
        ))
    }

    fn audio_frame(&self, pcm: &[u8]) -> Value {
        use base64::Engine as _;
        json!({"realtimeInput": {"audio": {
            "data": base64::engine::general_purpose::STANDARD.encode(pcm),
            "mimeType": format!("audio/pcm;rate={INPUT_RATE}"),
        }}})
    }

    fn tool_result_frame(&self, call_id: &str, name: &str, output: &str, is_error: bool) -> Value {
        let response = if is_error {
            json!({"error": output})
        } else {
            match parse_output(output) {
                v @ Value::Object(_) => v,
                _ => json!({"output": output}),
            }
        };
        json!({"toolResponse": {"functionResponses": [
            {"id": call_id, "name": name, "response": response}
        ]}})
    }

    fn close_frame(&self) -> Option<Value> {
        None
    }

    fn handle(&self, v: &Value, st: &mut ProtoState) -> Vec<S2sOutput> {
        let mut out = Vec::new();
        if let Some(sc) = v.get("serverContent") {
            if let Some(parts) = sc.pointer("/modelTurn/parts").and_then(Value::as_array) {
                for p in parts {
                    if let Some(d) = p.get("inlineData") {
                        let rate = rate_of(str_of(d, "mimeType")).unwrap_or(24000);
                        out.push(audio_output(str_of(d, "data"), rate));
                    }
                }
            }
            if st.user_transcripts {
                if let Some(t) = sc
                    .pointer("/inputTranscription/text")
                    .and_then(Value::as_str)
                {
                    if !t.is_empty() {
                        out.push(S2sOutput::UserTranscript {
                            text: t.to_string(),
                            is_final: false,
                        });
                    }
                }
            }
            if let Some(t) = sc
                .pointer("/outputTranscription/text")
                .and_then(Value::as_str)
            {
                if !t.is_empty() {
                    out.push(S2sOutput::AgentTranscript {
                        text: t.to_string(),
                        is_final: false,
                    });
                }
            }
            if sc.get("interrupted").and_then(Value::as_bool) == Some(true) {
                out.push(S2sOutput::Interrupted { output_index: None });
            }
            if sc.get("turnComplete").and_then(Value::as_bool) == Some(true) {
                out.push(S2sOutput::ResponseEnd {
                    status: "completed".into(),
                });
            }
        }
        if let Some(calls) = v
            .pointer("/toolCall/functionCalls")
            .and_then(Value::as_array)
        {
            for c in calls {
                let args = c.get("args").cloned().unwrap_or_else(|| json!({}));
                out.push(S2sOutput::ToolCall {
                    call_id: str_of(c, "id").to_string(),
                    name: str_of(c, "name").to_string(),
                    arguments: args.to_string(),
                });
            }
        }
        if let Some(ids) = v
            .pointer("/toolCallCancellation/ids")
            .and_then(Value::as_array)
        {
            out.push(S2sOutput::ToolCallCancelled {
                call_ids: ids
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect(),
            });
        }
        if let Some(g) = v.get("goAway") {
            out.push(S2sOutput::Error {
                code: Some("go_away".into()),
                message: format!("server will disconnect, timeLeft {}", str_of(g, "timeLeft")),
                fatal: false,
            });
        }
        if let Some(u) = v.get("usageMetadata") {
            out.push(S2sOutput::Usage {
                json: u.to_string(),
            });
        }
        out
    }
}
