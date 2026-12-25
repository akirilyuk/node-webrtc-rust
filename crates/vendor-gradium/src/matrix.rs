//! Gradium streaming TTS matrix from the published docs.
//!
//! WebSocket reference: <https://docs.gradium.ai/api-reference/endpoint/tts-websocket.md>
//! Lifecycle: <https://docs.gradium.ai/guides/websocket-lifecycle.md>
//! Data residency (pinned regions): <https://docs.gradium.ai/guides/data-residency.md>
//! Voices: `GET /api/voices/` (read-only listing).

use std::time::Duration;

use node_webrtc_rust_speech::error::SpeechResult;
use node_webrtc_rust_voice_catalog as voice_catalog;

pub const TTS_DOC: &str = "https://docs.gradium.ai/api-reference/endpoint/tts-websocket.md";
pub const VOICES_DOC: &str = "https://docs.gradium.ai/api-reference/endpoint/get-voices";

/// Default base (`TtsConfig.endpoint` unset). Pinned regions are `https://eu.api.gradium.ai` and
/// `https://us.api.gradium.ai` (same key and routes).
pub const DEFAULT_BASE_URL: &str = "https://api.gradium.ai";
const TTS_PATH: &str = "/api/speech/tts";

/// The only `output_format` used: `pcm` is 48 kHz s16le mono (documented).
pub const OUTPUT_FORMAT: &str = "pcm";
/// Sample rate of `pcm` audio.
pub const PCM_SAMPLE_RATE: u32 = 48_000;

/// Bound for the WebSocket handshake and for every send (`infra.unbounded-external-wait`).
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Bound for the `ready` answer to `setup`.
pub const READY_TIMEOUT: Duration = Duration::from_secs(10);
/// Wait for the first `audio` frame after `end_of_stream` was sent.
pub const FIRST_AUDIO_TIMEOUT: Duration = Duration::from_secs(15);
/// Wait between frames once audio has started.
pub const CHUNK_IDLE_TIMEOUT: Duration = Duration::from_secs(10);
/// How often a waiting read wakes to look at the cancel flag.
pub const CANCEL_POLL: Duration = Duration::from_millis(50);

pub fn default_tts_model() -> &'static str {
    voice_catalog::default_tts_model("gradium").expect("gradium default TTS in voice catalog")
}

pub fn validate_tts_model(model: &str) -> Result<(), String> {
    let models = voice_catalog::tts_models("gradium").expect("gradium in voice catalog");
    if models.contains(&model) {
        return Ok(());
    }
    Err(format!(
        "unsupported Gradium TTS model `{model}`; documented models: {}",
        models.join(", ")
    ))
}

/// Streaming URL for `base` (`https://` maps to `wss://`, `http://` to `ws://`; the mock-server
/// tests use `http://127.0.0.1:<port>`).
pub fn tts_url(base: &str) -> String {
    let base = base.trim().trim_end_matches('/');
    if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}{TTS_PATH}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}{TTS_PATH}")
    } else {
        format!("{base}{TTS_PATH}")
    }
}

/// `setup`: must be the first message. The key goes in the `x-api-key` header, never here.
pub fn setup_message(model: &str, voice: &str) -> String {
    serde_json::json!({
        "type": "setup",
        "model_name": model,
        "voice_id": voice,
        "output_format": OUTPUT_FORMAT,
    })
    .to_string()
}

pub fn text_message(text: &str) -> String {
    serde_json::json!({ "type": "text", "text": text }).to_string()
}

pub const END_OF_STREAM_MESSAGE: &str = r#"{"type":"end_of_stream"}"#;

/// One decoded server frame.
#[derive(Debug, PartialEq)]
pub enum ServerFrame {
    Ready,
    /// Base64-decoded `audio` payload (48 kHz s16le mono).
    Audio(Vec<u8>),
    /// `end_of_stream`: the request is complete.
    EndOfStream,
    /// Terminal `error`; the socket closes after it.
    Error {
        code: Option<i64>,
        message: String,
    },
    /// `text` (word timing), `log`, `flushed` and anything else.
    Ignored,
}

pub fn parse_server_frame(raw: &str) -> Result<ServerFrame, String> {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Ok(ServerFrame::Ignored);
    };
    Ok(match value.get("type").and_then(|v| v.as_str()) {
        Some("ready") => ServerFrame::Ready,
        Some("audio") => {
            let data = value.get("audio").and_then(|v| v.as_str()).unwrap_or("");
            ServerFrame::Audio(
                STANDARD
                    .decode(data)
                    .map_err(|err| format!("gradium audio frame is not base64: {err}"))?,
            )
        }
        Some("end_of_stream") => ServerFrame::EndOfStream,
        Some("error") => ServerFrame::Error {
            code: value.get("code").and_then(|v| v.as_i64()),
            message: value
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("gradium error")
                .to_string(),
        },
        _ => ServerFrame::Ignored,
    })
}

/// Validate `TtsConfig.transport` against the voice catalog (`None` / `auto` = the catalog
/// default). An unsupported value is a config error, raised at provider construction.
pub(crate) fn check_tts_transport(
    requested: Option<node_webrtc_rust_speech::config::SpeechTransport>,
) -> SpeechResult<()> {
    node_webrtc_rust_speech::resolve_transport(
        "gradium",
        "tts",
        requested,
        voice_catalog::tts_transports("gradium"),
        voice_catalog::default_tts_transport("gradium"),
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
            tts_url(DEFAULT_BASE_URL),
            "wss://api.gradium.ai/api/speech/tts"
        );
        assert_eq!(
            tts_url("https://eu.api.gradium.ai/"),
            "wss://eu.api.gradium.ai/api/speech/tts"
        );
        assert_eq!(
            tts_url("http://127.0.0.1:9/"),
            "ws://127.0.0.1:9/api/speech/tts"
        );
    }

    #[test]
    fn models_come_from_the_catalog() {
        assert_eq!(default_tts_model(), "default");
        assert!(validate_tts_model("gradium-tts-beta-202611").is_ok());
        assert!(validate_tts_model("full-duplex-tts").is_err());
    }

    #[test]
    fn setup_message_shape() {
        let got: serde_json::Value = serde_json::from_str(&setup_message("default", "v1")).unwrap();
        assert_eq!(
            got,
            serde_json::json!({
                "type": "setup",
                "model_name": "default",
                "voice_id": "v1",
                "output_format": "pcm",
            })
        );
    }

    #[test]
    fn parses_frames() {
        assert_eq!(
            parse_server_frame(r#"{"type":"ready","request_id":"r","sample_rate":48000}"#),
            Ok(ServerFrame::Ready)
        );
        assert_eq!(
            parse_server_frame(r#"{"type":"audio","audio":"AQID","start_s":0,"stop_s":0.08}"#),
            Ok(ServerFrame::Audio(vec![1, 2, 3]))
        );
        assert_eq!(
            parse_server_frame(r#"{"type":"end_of_stream"}"#),
            Ok(ServerFrame::EndOfStream)
        );
        assert_eq!(
            parse_server_frame(r#"{"type":"error","message":"bad key","code":1008}"#),
            Ok(ServerFrame::Error {
                code: Some(1008),
                message: "bad key".into()
            })
        );
        for ignored in [
            r#"{"type":"text","text":"hi","start_s":0,"stop_s":1}"#,
            r#"{"type":"log","message":"x"}"#,
            r#"{"type":"flushed"}"#,
            "not json",
        ] {
            assert_eq!(parse_server_frame(ignored), Ok(ServerFrame::Ignored));
        }
        assert!(parse_server_frame(r#"{"type":"audio","audio":"!!"}"#).is_err());
    }

    #[test]
    fn transport_accepts_auto_and_websocket_and_rejects_http() {
        assert!(check_tts_transport(None).is_ok());
        assert!(check_tts_transport(Some(SpeechTransport::Auto)).is_ok());
        assert!(check_tts_transport(Some(SpeechTransport::Websocket)).is_ok());
        assert!(matches!(
            check_tts_transport(Some(SpeechTransport::Http)),
            Err(SpeechError::Config(_))
        ));
    }
}
