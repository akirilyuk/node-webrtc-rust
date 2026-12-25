//! Hardcoded ElevenLabs TTS capability matrix from published docs.
//!
//! HTTP streaming: <https://elevenlabs.io/docs/api-reference/text-to-speech/stream>
//! WebSocket stream-input: <https://elevenlabs.io/docs/eleven-api/guides/how-to/websockets/realtime-tts>
//! (`/v1/text-to-speech/{voice_id}/stream-input` does not support `eleven_v3`.)

use std::time::Duration;

use node_webrtc_rust_speech::config::SpeechTransport;
use node_webrtc_rust_speech::error::{SpeechError, SpeechResult};
use node_webrtc_rust_speech::resolve_transport;
use node_webrtc_rust_voice_catalog as voice_catalog;

pub const WS_STREAM_INPUT_DOC: &str =
    "https://elevenlabs.io/docs/eleven-api/guides/how-to/websockets/realtime-tts";
pub const HTTP_STREAM_DOC: &str = "https://elevenlabs.io/docs/api-reference/text-to-speech/stream";

pub const DEFAULT_MODEL_ID: &str = "eleven_multilingual_v2";

/// Default REST base URL (`TtsConfig.endpoint` unset). The WebSocket host is derived from it.
pub const DEFAULT_BASE_URL: &str = "https://api.elevenlabs.io";

/// TCP + TLS connect of every HTTP request.
#[cfg_attr(not(feature = "live"), allow(dead_code))]
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// TCP + TLS + WebSocket upgrade handshake, and each WebSocket control send
/// (`infra.unbounded-external-wait`).
#[cfg_attr(not(feature = "live"), allow(dead_code))]
pub const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Wait for the response headers and the first audio body chunk.
#[cfg_attr(not(feature = "live"), allow(dead_code))]
pub const FIRST_AUDIO_TIMEOUT: Duration = Duration::from_secs(15);
/// Wait between audio body chunks once audio has started.
#[cfg_attr(not(feature = "live"), allow(dead_code))]
pub const CHUNK_IDLE_TIMEOUT: Duration = Duration::from_secs(10);
/// Whole full-body HTTP request, headers through the last body byte.
#[cfg_attr(not(feature = "live"), allow(dead_code))]
pub const HTTP_TOTAL_TIMEOUT: Duration = Duration::from_secs(60);
/// How long an idle pooled HTTP connection is kept for the next request.
#[cfg_attr(not(feature = "live"), allow(dead_code))]
pub const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
/// TCP keepalive on pooled HTTP connections.
#[cfg_attr(not(feature = "live"), allow(dead_code))]
pub const TCP_KEEPALIVE: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TtsDeliveryPlan {
    /// Chunked HTTP `POST …/text-to-speech/{voice_id}/stream`.
    HttpStream,
    /// Full-body `POST …/text-to-speech/{voice_id}` only.
    FullBodyPost,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TtsProgressiveTransport {
    HttpStream,
    WebSocketStreamInput,
    /// `wss://…/v1/text-to-dialogue/stream-input`: the only socket that serves `eleven_v4*`.
    DialogueWebSocket,
    FullBodyPost,
}

/// Text to Dialogue docs: <https://elevenlabs.io/docs/api-reference/text-to-dialogue/ttd-websocket>
pub const DIALOGUE_WS_DOC: &str =
    "https://elevenlabs.io/docs/api-reference/text-to-dialogue/ttd-websocket";

/// `eleven_v4` models are served only over the Text to Dialogue WebSocket.
pub fn is_v4_model(model: &str) -> bool {
    model == "eleven_v4" || model == "eleven_v4_turbo"
}

pub fn tts_delivery_plan(model: &str) -> TtsDeliveryPlan {
    if model == "eleven_v3" {
        TtsDeliveryPlan::FullBodyPost
    } else {
        TtsDeliveryPlan::HttpStream
    }
}

/// Whether the TTS `stream-input` socket serves `model` (not `eleven_v3`, not `eleven_v4*`).
pub fn tts_websocket_allowed(model: &str) -> bool {
    model != "eleven_v3" && !is_v4_model(model)
}

/// Progressive transport for the `http` customer transport.
pub fn tts_progressive_transport(model: &str) -> TtsProgressiveTransport {
    tts_progressive_transport_for(model, SpeechTransport::Http)
}

/// Progressive transport for a resolved customer transport. `websocket` is never offered for
/// `eleven_v3` (see [`tts_websocket_allowed`]); [`resolve_tts_transport`] rejects that pair.
pub fn tts_progressive_transport_for(
    model: &str,
    transport: SpeechTransport,
) -> TtsProgressiveTransport {
    if is_v4_model(model) {
        return TtsProgressiveTransport::DialogueWebSocket;
    }
    if transport == SpeechTransport::Websocket && tts_websocket_allowed(model) {
        return TtsProgressiveTransport::WebSocketStreamInput;
    }
    if model == "eleven_v3" {
        TtsProgressiveTransport::FullBodyPost
    } else {
        TtsProgressiveTransport::HttpStream
    }
}

/// TTS transports this crate implements. Lockstep with `voice_catalog::tts_transports("elevenlabs")`.
pub fn implemented_tts_transports() -> &'static [&'static str] {
    &["http", "websocket"]
}

/// Resolve `TtsConfig.transport` for `model` against the voice catalog (`None` / `auto` = default).
///
/// The default is `websocket`. On 2026-10-19 (CI runner, Hetzner EU, 10 runs, 40 samples per
/// transport) its median first audio was 422.5 ms warm / 415.5 ms cold against 645 / 722.5 ms
/// over `http`, and both transports qualified (`benchmarks/METHODOLOGY.md`, "Default transport rule").
/// `auto` with a model the socket does not support (`eleven_v3`) resolves to `http`; an explicit
/// `websocket` with such a model is a config error.
pub fn resolve_tts_transport(
    model: &str,
    requested: Option<SpeechTransport>,
) -> SpeechResult<SpeechTransport> {
    let resolved = resolve_transport(
        "elevenlabs",
        "tts",
        requested,
        voice_catalog::tts_transports("elevenlabs"),
        voice_catalog::default_tts_transport("elevenlabs"),
    )?
    .ok_or_else(|| SpeechError::Config("elevenlabs tts has no catalog default transport".into()))?;
    if is_v4_model(model) {
        if resolved == SpeechTransport::Http {
            return Err(SpeechError::Config(format!(
                "{model} models are served only over the Text to Dialogue WebSocket (transport websocket)"
            )));
        }
        return Ok(resolved);
    }
    if resolved == SpeechTransport::Websocket && !tts_websocket_allowed(model) {
        // The catalog default is `websocket`, but the model decides when the caller asked for
        // `auto`: `eleven_v3` has no `stream-input` socket, so it stays on the full-body POST.
        if matches!(requested, None | Some(SpeechTransport::Auto)) {
            return Ok(SpeechTransport::Http);
        }
        return Err(SpeechError::Config(format!(
            "elevenlabs tts transport 'websocket' is not supported for model '{model}'; use http or auto"
        )));
    }
    Ok(resolved)
}

pub fn http_stream_url(base_url: &str, voice_id: &str) -> String {
    format!(
        "{}/v1/text-to-speech/{voice_id}/stream?output_format=pcm_48000",
        base_url.trim_end_matches('/')
    )
}

/// Full-body `POST …/text-to-speech/{voice_id}`.
pub fn full_body_url(base_url: &str, voice_id: &str) -> String {
    format!(
        "{}/v1/text-to-speech/{voice_id}?output_format=pcm_48000",
        base_url.trim_end_matches('/')
    )
}

pub fn websocket_stream_input_url(base_url: &str, voice_id: &str, model_id: &str) -> String {
    let base = base_url.trim_end_matches('/');
    let ws_base = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        base.to_string()
    };
    // Same `output_format` as the HTTP transport. Without it the socket answers in the API default
    // (mp3_44100_128) and the bytes would be read as 48 kHz PCM: ~1/6 of the real duration, noise.
    format!(
        "{ws_base}/v1/text-to-speech/{voice_id}/stream-input?model_id={model_id}&output_format=pcm_48000"
    )
}

/// Text to Dialogue socket URL. Same `output_format` as the other transports; no `language_code`
/// because the TTS path sends none.
pub fn dialogue_websocket_url(base_url: &str, model_id: &str) -> String {
    let base = base_url.trim_end_matches('/');
    let ws_base = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        base.to_string()
    };
    format!(
        "{ws_base}/v1/text-to-dialogue/stream-input?model_id={model_id}&output_format=pcm_48000"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eleven_v3_no_websocket() {
        assert!(!tts_websocket_allowed("eleven_v3"));
        assert_eq!(
            tts_delivery_plan("eleven_v3"),
            TtsDeliveryPlan::FullBodyPost
        );
    }

    #[test]
    fn implemented_transports_match_the_catalog() {
        let mut implemented = implemented_tts_transports().to_vec();
        let mut catalog = voice_catalog::tts_transports("elevenlabs").to_vec();
        implemented.sort_unstable();
        catalog.sort_unstable();
        assert_eq!(implemented, catalog);
    }

    #[test]
    fn auto_is_websocket_and_http_is_selectable() {
        let m = "eleven_flash_v2_5";
        assert_eq!(
            resolve_tts_transport(m, None).unwrap(),
            SpeechTransport::Websocket
        );
        assert_eq!(
            resolve_tts_transport(m, Some(SpeechTransport::Auto)).unwrap(),
            SpeechTransport::Websocket
        );
        assert_eq!(
            resolve_tts_transport(m, Some(SpeechTransport::Http)).unwrap(),
            SpeechTransport::Http
        );
    }

    #[test]
    fn websocket_is_rejected_for_eleven_v3() {
        match resolve_tts_transport("eleven_v3", Some(SpeechTransport::Websocket)) {
            Err(SpeechError::Config(message)) => {
                assert!(message.contains("eleven_v3"), "{message}")
            }
            other => panic!("expected a Config error, got {other:?}"),
        }
        // `auto` follows the model: the websocket default does not apply to `eleven_v3`.
        for requested in [None, Some(SpeechTransport::Auto)] {
            assert_eq!(
                resolve_tts_transport("eleven_v3", requested).unwrap(),
                SpeechTransport::Http
            );
        }
    }

    #[test]
    fn progressive_transport_follows_the_resolved_transport() {
        assert_eq!(
            tts_progressive_transport_for("eleven_flash_v2_5", SpeechTransport::Websocket),
            TtsProgressiveTransport::WebSocketStreamInput
        );
        assert_eq!(
            tts_progressive_transport_for("eleven_flash_v2_5", SpeechTransport::Http),
            TtsProgressiveTransport::HttpStream
        );
        assert_eq!(
            tts_progressive_transport_for("eleven_v3", SpeechTransport::Http),
            TtsProgressiveTransport::FullBodyPost
        );
    }

    #[test]
    fn v4_http_is_a_config_error_naming_text_to_dialogue() {
        for model in ["eleven_v4", "eleven_v4_turbo"] {
            match resolve_tts_transport(model, Some(SpeechTransport::Http)) {
                Err(SpeechError::Config(message)) => {
                    assert!(message.contains("Text to Dialogue"), "{message}")
                }
                other => panic!("expected a Config error, got {other:?}"),
            }
            for requested in [None, Some(SpeechTransport::Auto)] {
                assert_eq!(
                    resolve_tts_transport(model, requested).unwrap(),
                    SpeechTransport::Websocket
                );
            }
        }
    }

    #[test]
    fn v4_websocket_uses_the_dialogue_socket_and_others_are_unchanged() {
        assert_eq!(
            tts_progressive_transport_for("eleven_v4_turbo", SpeechTransport::Websocket),
            TtsProgressiveTransport::DialogueWebSocket
        );
        assert_eq!(
            tts_progressive_transport_for("eleven_v4", SpeechTransport::Websocket),
            TtsProgressiveTransport::DialogueWebSocket
        );
        assert_eq!(
            tts_progressive_transport_for("eleven_multilingual_v2", SpeechTransport::Websocket),
            TtsProgressiveTransport::WebSocketStreamInput
        );
        assert!(!tts_websocket_allowed("eleven_v4"));
        assert!(!tts_websocket_allowed("eleven_v4_turbo"));
    }

    #[test]
    fn dialogue_url_has_path_model_and_pcm_format() {
        assert_eq!(
            dialogue_websocket_url(DEFAULT_BASE_URL, "eleven_v4"),
            "wss://api.elevenlabs.io/v1/text-to-dialogue/stream-input?model_id=eleven_v4&output_format=pcm_48000"
        );
    }

    #[test]
    fn flash_uses_http_stream() {
        assert_eq!(
            tts_delivery_plan("eleven_flash_v2_5"),
            TtsDeliveryPlan::HttpStream
        );
        assert!(tts_websocket_allowed("eleven_flash_v2_5"));
    }

    #[test]
    fn default_urls_unchanged() {
        assert_eq!(
            http_stream_url(DEFAULT_BASE_URL, "v1"),
            "https://api.elevenlabs.io/v1/text-to-speech/v1/stream?output_format=pcm_48000"
        );
        assert_eq!(
            full_body_url(DEFAULT_BASE_URL, "v1"),
            "https://api.elevenlabs.io/v1/text-to-speech/v1?output_format=pcm_48000"
        );
        assert_eq!(
            websocket_stream_input_url(DEFAULT_BASE_URL, "v1", "m"),
            "wss://api.elevenlabs.io/v1/text-to-speech/v1/stream-input?model_id=m&output_format=pcm_48000"
        );
    }

    #[test]
    fn http_endpoint_maps_to_ws() {
        assert_eq!(
            websocket_stream_input_url("http://127.0.0.1:9/", "v1", "m"),
            "ws://127.0.0.1:9/v1/text-to-speech/v1/stream-input?model_id=m&output_format=pcm_48000"
        );
        assert_eq!(
            http_stream_url("http://127.0.0.1:9/", "v1"),
            "http://127.0.0.1:9/v1/text-to-speech/v1/stream?output_format=pcm_48000"
        );
        assert_eq!(
            full_body_url("http://127.0.0.1:9", "v1"),
            "http://127.0.0.1:9/v1/text-to-speech/v1?output_format=pcm_48000"
        );
    }
}
