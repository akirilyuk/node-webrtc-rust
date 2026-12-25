//! Inworld Realtime STT matrix from the published docs.
//!
//! WebSocket reference: <https://docs.inworld.ai/api-reference/sttAPI/speechtotext/transcribe-stream-websocket>
//! Turn detection (manual mode): <https://docs.inworld.ai/stt/turn-detection>

use std::time::Duration;

use node_webrtc_rust_speech::pipeline::SttTranscript;
use node_webrtc_rust_voice_catalog as voice_catalog;

pub const STREAM_DOC: &str =
    "https://docs.inworld.ai/api-reference/sttAPI/speechtotext/transcribe-stream-websocket";

pub const DEFAULT_BASE_URL: &str = "https://api.inworld.ai";
const STREAM_PATH: &str = "/stt/v1/transcribe:streamBidirectional";

/// Bound for the WebSocket connect and for every send (`infra.unbounded-external-wait`).
pub const WS_BOUND: Duration = Duration::from_secs(10);
/// Longest wait for the `isFinal` frame after `endTurn`.
pub const FINALIZE_WAIT: Duration = Duration::from_millis(5000);
/// After `closeStream`: how long to read until the server closes.
pub const CLOSE_DRAIN_BOUND: Duration = Duration::from_secs(2);
/// How long `disconnect` waits for the socket task before aborting it.
pub const DISCONNECT_BOUND: Duration = Duration::from_secs(3);

pub fn default_stt_model() -> &'static str {
    voice_catalog::default_stt_model("inworld").expect("inworld default STT in voice catalog")
}

pub fn validate_stt_model(model: &str) -> Result<(), String> {
    let models = voice_catalog::stt_models("inworld").expect("inworld in voice catalog");
    if models.contains(&model) {
        return Ok(());
    }
    Err(format!(
        "unsupported Inworld STT model `{model}`; documented models: {}",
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

/// First message of the session. `audioProtocol` is a sibling of `transcribeConfig`; `vadThreshold`
/// 0 hands turn control to the client (finals only come from `endTurn`).
pub fn first_message(model: &str, language: Option<&str>) -> String {
    let mut config = serde_json::json!({
        "modelId": model,
        "audioEncoding": "LINEAR16",
        "sampleRateHertz": 16000,
        "numberOfChannels": 1,
        "inworldSttV1Config": { "vadThreshold": 0 },
    });
    if let Some(language) = language.filter(|l| !l.is_empty()) {
        config["language"] = serde_json::Value::String(language.to_string());
    }
    serde_json::json!({ "transcribeConfig": config, "audioProtocol": "BINARY" }).to_string()
}

/// One decoded server frame.
#[derive(Debug, PartialEq)]
pub enum ServerFrame {
    /// `isFinal: false`: replaces the previous interim.
    Interim(String),
    /// `isFinal: true`; the text may be empty (an empty turn).
    Final(String),
    Error {
        code: i64,
        message: String,
    },
    /// `speechStarted`, `speechStopped`, `usage`, anything else.
    Ignored,
}

pub fn parse_server_frame(raw: &str) -> ServerFrame {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
        return ServerFrame::Ignored;
    };
    if let Some(error) = value.get("error") {
        return ServerFrame::Error {
            code: error.get("code").and_then(|c| c.as_i64()).unwrap_or(-1),
            message: error
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("")
                .to_string(),
        };
    }
    let Some(transcription) = value.get("result").and_then(|r| r.get("transcription")) else {
        return ServerFrame::Ignored;
    };
    let text = transcription
        .get("transcript")
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if transcription
        .get("isFinal")
        .and_then(|f| f.as_bool())
        .unwrap_or(false)
    {
        ServerFrame::Final(text)
    } else {
        ServerFrame::Interim(text)
    }
}

impl ServerFrame {
    /// The transcript this frame yields, if any (empty text yields none).
    pub fn transcript(&self) -> Option<SttTranscript> {
        match self {
            ServerFrame::Interim(t) if !t.is_empty() => Some(SttTranscript::Partial(t.clone())),
            ServerFrame::Final(t) if !t.is_empty() => Some(SttTranscript::Final(t.clone())),
            _ => None,
        }
    }
}

/// Validate `SttConfig.transport` against the voice catalog (`None` / `auto` = the catalog
/// default). An unsupported value is a config error, raised at provider construction.
pub(crate) fn check_stt_transport(
    requested: Option<node_webrtc_rust_speech::config::SpeechTransport>,
) -> node_webrtc_rust_speech::error::SpeechResult<()> {
    node_webrtc_rust_speech::resolve_transport(
        "inworld",
        "stt",
        requested,
        voice_catalog::stt_transports("inworld"),
        voice_catalog::default_stt_transport("inworld"),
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
            "wss://api.inworld.ai/stt/v1/transcribe:streamBidirectional"
        );
        assert_eq!(
            stream_url("http://127.0.0.1:9/"),
            "ws://127.0.0.1:9/stt/v1/transcribe:streamBidirectional"
        );
    }

    #[test]
    fn models_come_from_the_catalog() {
        assert_eq!(default_stt_model(), "inworld/inworld-stt-1.5");
        assert!(validate_stt_model("inworld/inworld-stt-1").is_ok());
        assert!(validate_stt_model("nope").is_err());
    }

    #[test]
    fn first_message_shape() {
        let expected = serde_json::json!({
            "transcribeConfig": {
                "modelId": "inworld/inworld-stt-1.5",
                "audioEncoding": "LINEAR16",
                "sampleRateHertz": 16000,
                "numberOfChannels": 1,
                "language": "de",
                "inworldSttV1Config": {"vadThreshold": 0},
            },
            "audioProtocol": "BINARY",
        });
        let got: serde_json::Value =
            serde_json::from_str(&first_message("inworld/inworld-stt-1.5", Some("de"))).unwrap();
        assert_eq!(got, expected);
        let got: serde_json::Value =
            serde_json::from_str(&first_message("inworld/inworld-stt-1.5", None)).unwrap();
        assert!(got["transcribeConfig"].get("language").is_none());
    }

    #[test]
    fn parses_frames() {
        assert_eq!(
            parse_server_frame(
                r#"{"result":{"transcription":{"transcript":"he","isFinal":false}}}"#
            ),
            ServerFrame::Interim("he".into())
        );
        assert_eq!(
            parse_server_frame(
                r#"{"result":{"transcription":{"transcript":"hello","isFinal":true}}}"#
            ),
            ServerFrame::Final("hello".into())
        );
        assert_eq!(
            parse_server_frame(r#"{"result":{"speechStarted":{"startTimeMs":1}}}"#),
            ServerFrame::Ignored
        );
        assert_eq!(
            parse_server_frame(r#"{"result":{"usage":{"transcribedAudioMs":5}}}"#),
            ServerFrame::Ignored
        );
        assert_eq!(
            parse_server_frame(r#"{"error":{"code":16,"message":"bad"}}"#),
            ServerFrame::Error {
                code: 16,
                message: "bad".into()
            }
        );
        assert!(ServerFrame::Final(String::new()).transcript().is_none());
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
