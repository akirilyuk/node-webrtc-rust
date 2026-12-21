//! Speechify Homer dictation STT matrix from the published docs.
//!
//! WebSocket reference: <https://docs.speechify.ai/build/api-reference/v1/audio/dictation/ws>
//! Guide: <https://docs.speechify.ai/build/guides/dictation/overview>

use std::time::Duration;

use node_webrtc_rust_speech::pipeline::SttTranscript;
use node_webrtc_rust_voice_catalog as voice_catalog;

pub const STREAM_DOC: &str = "https://docs.speechify.ai/build/api-reference/v1/audio/dictation/ws";

pub const DEFAULT_BASE_URL: &str = "https://api.speechify.ai";
const STREAM_PATH: &str = "/v1/audio/dictation/ws";

/// Bound for the WebSocket connect and for every send (`infra.unbounded-external-wait`).
pub const WS_BOUND: Duration = Duration::from_secs(10);
/// Longest wait for `dictation.done` after `input.close`. Plus `DISCONNECT_BOUND` it must stay
/// within `finalize_wait_ms` (10 s), the pipeline's outer timeout for an Inline finalize.
pub const FINALIZE_WAIT: Duration = Duration::from_millis(7_000);
/// How long `stop` / `finalize` wait for the socket task before aborting it.
pub const DISCONNECT_BOUND: Duration = Duration::from_secs(3);
/// Bound for the close frame the task sends when it is told to stop.
pub const CLOSE_BOUND: Duration = Duration::from_secs(1);
/// Largest binary audio frame the API accepts (256 KiB).
pub const MAX_FRAME_BYTES: usize = 256 * 1024;

pub fn default_stt_model() -> &'static str {
    voice_catalog::default_stt_model("speechify").expect("speechify default STT in voice catalog")
}

pub fn validate_stt_model(model: &str) -> Result<(), String> {
    let models = voice_catalog::stt_models("speechify").expect("speechify in voice catalog");
    if models.contains(&model) {
        return Ok(());
    }
    Err(format!(
        "unsupported Speechify STT model `{model}`; documented models: {}",
        models.join(", ")
    ))
}

/// Dictation URL for `base` (`https://` maps to `wss://`, `http://` to `ws://`; the mock-server
/// tests use `http://127.0.0.1:<port>`). No other query parameters are sent.
pub fn stream_url(base: &str, model: &str) -> String {
    let base = base.trim().trim_end_matches('/');
    let query = format!("?model={model}&input_format=pcm_16000");
    if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}{STREAM_PATH}{query}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}{STREAM_PATH}{query}")
    } else {
        format!("{base}{STREAM_PATH}{query}")
    }
}

/// Homer is English only: a set language other than `en*` is a config error.
pub fn check_language(language: Option<&str>) -> Result<(), String> {
    match language.map(str::trim).filter(|l| !l.is_empty()) {
        Some(l) if !l.to_ascii_lowercase().starts_with("en") => {
            Err("Speechify Homer is English only".to_string())
        }
        _ => Ok(()),
    }
}

/// One decoded server frame.
#[derive(Debug, PartialEq)]
pub enum ServerFrame {
    /// `dictation.partial`: the whole hypothesis, replaces the previous one.
    Partial(String),
    /// `dictation.done` (terminal): formatted `text`, verbatim `transcript`, and the `reason`.
    Done {
        text: String,
        transcript: String,
        reason: String,
    },
    /// `dictation.error`.
    Error { code: String, message: String },
    /// `dictation.started`, `dictation.speech_started`, `dictation.speech_ended`, anything else.
    Ignored,
}

pub fn parse_server_frame(raw: &str) -> ServerFrame {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
        return ServerFrame::Ignored;
    };
    let str_of = |key: &str| {
        value
            .get(key)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    match value.get("type").and_then(|t| t.as_str()) {
        Some("dictation.partial") => ServerFrame::Partial(str_of("text").trim().to_string()),
        Some("dictation.done") => ServerFrame::Done {
            text: str_of("text"),
            transcript: str_of("transcript"),
            reason: str_of("reason"),
        },
        Some("dictation.error") => {
            let error = value.get("error");
            let code = match error.and_then(|e| e.get("code")) {
                Some(serde_json::Value::String(s)) => s.clone(),
                Some(serde_json::Value::Number(n)) => n.to_string(),
                _ => "unknown".to_string(),
            };
            let message = error
                .and_then(|e| e.get("message"))
                .and_then(|m| m.as_str())
                .unwrap_or("")
                .to_string();
            ServerFrame::Error { code, message }
        }
        _ => ServerFrame::Ignored,
    }
}

/// The final transcript of a `dictation.done`: formatted `text`, else `transcript`; `None` when
/// both are empty.
pub fn done_transcript(text: &str, transcript: &str) -> Option<SttTranscript> {
    let pick = if text.trim().is_empty() {
        transcript
    } else {
        text
    }
    .trim();
    (!pick.is_empty()).then(|| SttTranscript::Final(pick.to_string()))
}

/// Error text for a `dictation.error` frame (never contains the key). A `forbidden` code names the
/// cause: Homer access is per workspace.
pub fn error_message(code: &str, message: &str) -> String {
    let mut text = format!("speechify stt error {code}: {message}");
    if code == "forbidden" {
        text.push_str(" (the Speechify workspace needs Homer access)");
    }
    text
}

/// Validate `SttConfig.transport` against the voice catalog (`None` / `auto` = the catalog
/// default). An unsupported value is a config error, raised at provider construction.
pub(crate) fn check_stt_transport(
    requested: Option<node_webrtc_rust_speech::config::SpeechTransport>,
) -> node_webrtc_rust_speech::error::SpeechResult<()> {
    node_webrtc_rust_speech::resolve_transport(
        "speechify",
        "stt",
        requested,
        voice_catalog::stt_transports("speechify"),
        voice_catalog::default_stt_transport("speechify"),
    )
    .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use node_webrtc_rust_speech::config::SpeechTransport;
    use node_webrtc_rust_speech::error::SpeechError;

    #[test]
    fn url_maps_schemes() {
        assert_eq!(
            stream_url(DEFAULT_BASE_URL, "homer-1.0"),
            "wss://api.speechify.ai/v1/audio/dictation/ws?model=homer-1.0&input_format=pcm_16000"
        );
        assert_eq!(
            stream_url("http://127.0.0.1:9/", "homer-1.0"),
            "ws://127.0.0.1:9/v1/audio/dictation/ws?model=homer-1.0&input_format=pcm_16000"
        );
    }

    #[test]
    fn models_come_from_the_catalog() {
        assert_eq!(default_stt_model(), "homer-1.0");
        assert!(validate_stt_model("homer-1.0").is_ok());
        assert!(validate_stt_model("nope").is_err());
    }

    #[test]
    fn language_must_be_english() {
        assert!(check_language(None).is_ok());
        assert!(check_language(Some("")).is_ok());
        assert!(check_language(Some("en")).is_ok());
        assert!(check_language(Some("en-US")).is_ok());
        assert_eq!(
            check_language(Some("de")).unwrap_err(),
            "Speechify Homer is English only"
        );
    }

    #[test]
    fn parses_frames() {
        assert_eq!(
            parse_server_frame(r#"{"type":"dictation.partial","text":" hel ","chunks":[]}"#),
            ServerFrame::Partial("hel".into())
        );
        assert_eq!(
            parse_server_frame(
                r#"{"type":"dictation.done","reason":"closed","text":"Hello.","transcript":"hello"}"#
            ),
            ServerFrame::Done {
                text: "Hello.".into(),
                transcript: "hello".into(),
                reason: "closed".into()
            }
        );
        assert_eq!(
            parse_server_frame(
                r#"{"type":"dictation.error","error":{"code":"forbidden","message":"no"},"request_id":"r"}"#
            ),
            ServerFrame::Error {
                code: "forbidden".into(),
                message: "no".into()
            }
        );
        // Robustness only: a numeric code parses to its string.
        assert_eq!(
            parse_server_frame(
                r#"{"type":"dictation.error","error":{"code":403,"message":"no"},"request_id":"r"}"#
            ),
            ServerFrame::Error {
                code: "403".into(),
                message: "no".into()
            }
        );
        assert_eq!(
            parse_server_frame(
                r#"{"type":"dictation.started","request_id":"r","model":"homer-1.0"}"#
            ),
            ServerFrame::Ignored
        );
        assert_eq!(parse_server_frame("not json"), ServerFrame::Ignored);
    }

    #[test]
    fn done_prefers_formatted_text_then_transcript() {
        assert_eq!(
            done_transcript(" Hello, world. ", "hello world"),
            Some(SttTranscript::Final("Hello, world.".into()))
        );
        assert_eq!(
            done_transcript("", "hello world"),
            Some(SttTranscript::Final("hello world".into()))
        );
        assert_eq!(done_transcript("  ", ""), None);
    }

    #[test]
    fn forbidden_names_homer_access() {
        assert!(error_message("forbidden", "x").contains("needs Homer access"));
        assert!(!error_message("403", "x").contains("Homer access"));
        assert!(!error_message("rate_limited", "x").contains("Homer access"));
    }

    #[test]
    fn transport_accepts_auto_and_websocket_and_rejects_http() {
        assert!(check_stt_transport(None).is_ok());
        assert!(check_stt_transport(Some(SpeechTransport::Auto)).is_ok());
        assert!(check_stt_transport(Some(SpeechTransport::Websocket)).is_ok());
        assert!(matches!(
            check_stt_transport(Some(SpeechTransport::Http)),
            Err(SpeechError::Config(_))
        ));
    }
}
