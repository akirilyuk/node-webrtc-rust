//! Soniox real-time STT matrix from the published docs.
//!
//! WebSocket reference: <https://docs.soniox.com/api-reference/stt/websocket-api>
//! Manual finalization: <https://docs.soniox.com/stt/rt/manual-finalization>
//! Keepalive: <https://docs.soniox.com/stt/rt/connection-keepalive>

use std::time::Duration;

use node_webrtc_rust_voice_catalog as voice_catalog;

pub const STREAM_DOC: &str = "https://docs.soniox.com/api-reference/stt/websocket-api";

pub const DEFAULT_BASE_URL: &str = "https://stt-rt.soniox.com";
const STREAM_PATH: &str = "/transcribe-websocket";

/// Documented limit of one binary audio message.
pub const MAX_AUDIO_MESSAGE_BYTES: usize = 2_097_144;

/// Bound for the WebSocket connect and for every send (`infra.unbounded-external-wait`).
pub const WS_BOUND: Duration = Duration::from_secs(10);
/// Longest wait for the `<fin>` token after a `finalize` message.
pub const FINALIZE_WAIT: Duration = Duration::from_millis(5000);
/// A `keepalive` goes out after this long without any frame sent (the server ends an idle
/// stream after 20 s by default).
pub const KEEPALIVE_AFTER: Duration = Duration::from_secs(10);
/// After the empty end-of-stream frame: how long to read until `finished`.
pub const CLOSE_DRAIN_BOUND: Duration = Duration::from_secs(2);
/// How long `stop` waits for the socket task before aborting it.
pub const DISCONNECT_BOUND: Duration = Duration::from_secs(3);

pub fn default_stt_model() -> &'static str {
    voice_catalog::default_stt_model("soniox").expect("soniox default STT in voice catalog")
}

pub fn validate_stt_model(model: &str) -> Result<(), String> {
    let models = voice_catalog::stt_models("soniox").expect("soniox in voice catalog");
    if models.contains(&model) {
        return Ok(());
    }
    Err(format!(
        "unsupported Soniox STT model `{model}`; documented models: {}",
        models.join(", ")
    ))
}

/// Streaming URL for `base` (`https://` maps to `wss://`, `http://` to `ws://`; the mock-server
/// tests use `http://127.0.0.1:<port>`).
pub fn stream_url(base: &str) -> String {
    let base = base.trim().trim_end_matches('/');
    if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}{STREAM_PATH}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}{STREAM_PATH}")
    } else {
        format!("{base}{STREAM_PATH}")
    }
}

/// Start message (first text frame). The key goes in the `Authorization` header, never here.
/// No endpoint detection: the end of an utterance comes from the pipeline's `finalize`.
pub fn start_message(model: &str, language: Option<&str>) -> String {
    let mut message = serde_json::json!({
        "model": model,
        "audio_format": "pcm_s16le",
        "sample_rate": 16000,
        "num_channels": 1,
    });
    if let Some(language) = language.filter(|l| !l.is_empty()) {
        message["language_hints"] = serde_json::json!([language]);
    }
    message.to_string()
}

pub const FINALIZE_MESSAGE: &str = r#"{"type":"finalize"}"#;
pub const KEEPALIVE_MESSAGE: &str = r#"{"type":"keepalive"}"#;

/// One token of a response.
#[derive(Debug, PartialEq)]
pub struct Token {
    pub text: String,
    pub is_final: bool,
}

/// One decoded server frame.
#[derive(Debug, PartialEq)]
pub enum ServerFrame {
    Tokens(Vec<Token>),
    Error {
        code: i64,
        error_type: String,
        message: String,
    },
    /// `finished: true`: the server ends the stream.
    Finished,
    /// Anything else (`pong`, empty token lists, unparsable text).
    Ignored,
}

pub fn parse_server_frame(raw: &str) -> ServerFrame {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
        return ServerFrame::Ignored;
    };
    if let Some(code) = value.get("error_code") {
        let text = |key: &str| {
            value
                .get(key)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        };
        return ServerFrame::Error {
            code: code.as_i64().unwrap_or(-1),
            error_type: text("error_type"),
            message: text("error_message"),
        };
    }
    let tokens: Vec<Token> = value
        .get("tokens")
        .and_then(|t| t.as_array())
        .map(|tokens| {
            tokens
                .iter()
                .map(|t| Token {
                    text: t
                        .get("text")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    is_final: t.get("is_final").and_then(|v| v.as_bool()).unwrap_or(false),
                })
                .collect()
        })
        .unwrap_or_default();
    if !tokens.is_empty() {
        return ServerFrame::Tokens(tokens);
    }
    if value.get("finished").and_then(|f| f.as_bool()) == Some(true) {
        return ServerFrame::Finished;
    }
    ServerFrame::Ignored
}

/// Validate `SttConfig.transport` against the voice catalog (`None` / `auto` = the catalog
/// default). An unsupported value is a config error, raised at provider construction.
pub(crate) fn check_stt_transport(
    requested: Option<node_webrtc_rust_speech::config::SpeechTransport>,
) -> node_webrtc_rust_speech::error::SpeechResult<()> {
    node_webrtc_rust_speech::resolve_transport(
        "soniox",
        "stt",
        requested,
        voice_catalog::stt_transports("soniox"),
        voice_catalog::default_stt_transport("soniox"),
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
            stream_url(DEFAULT_BASE_URL),
            "wss://stt-rt.soniox.com/transcribe-websocket"
        );
        assert_eq!(
            stream_url("http://127.0.0.1:9/"),
            "ws://127.0.0.1:9/transcribe-websocket"
        );
    }

    #[test]
    fn models_come_from_the_catalog() {
        assert_eq!(default_stt_model(), "stt-rt-v6");
        assert!(validate_stt_model("stt-rt-v5").is_ok());
        assert!(validate_stt_model("nope").is_err());
    }

    #[test]
    fn start_message_shape() {
        let got: serde_json::Value =
            serde_json::from_str(&start_message("stt-rt-v6", None)).unwrap();
        assert_eq!(
            got,
            serde_json::json!({
                "model": "stt-rt-v6",
                "audio_format": "pcm_s16le",
                "sample_rate": 16000,
                "num_channels": 1,
            })
        );
        let got: serde_json::Value =
            serde_json::from_str(&start_message("stt-rt-v6", Some("de"))).unwrap();
        assert_eq!(got["language_hints"], serde_json::json!(["de"]));
        assert!(got.get("api_key").is_none());
    }

    #[test]
    fn parses_frames() {
        assert_eq!(
            parse_server_frame(r#"{"tokens":[{"text":"Hel","is_final":true},{"text":"lo"}]}"#),
            ServerFrame::Tokens(vec![
                Token {
                    text: "Hel".into(),
                    is_final: true
                },
                Token {
                    text: "lo".into(),
                    is_final: false
                }
            ])
        );
        assert_eq!(
            parse_server_frame(r#"{"tokens":[],"finished":true}"#),
            ServerFrame::Finished
        );
        assert_eq!(
            parse_server_frame(
                r#"{"tokens":[],"error_code":401,"error_type":"unauthorized","error_message":"bad"}"#
            ),
            ServerFrame::Error {
                code: 401,
                error_type: "unauthorized".into(),
                message: "bad".into()
            }
        );
        assert_eq!(
            parse_server_frame(r#"{"type":"pong","id":1}"#),
            ServerFrame::Ignored
        );
        assert_eq!(
            parse_server_frame(r#"{"tokens":[],"final_audio_proc_ms":0,"total_audio_proc_ms":0}"#),
            ServerFrame::Ignored
        );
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
