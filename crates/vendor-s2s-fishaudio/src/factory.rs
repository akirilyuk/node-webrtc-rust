use std::sync::Arc;

use node_webrtc_rust_speech::error::{SpeechError, SpeechResult};
use node_webrtc_rust_speech::s2s::{S2sFactory, S2sProvider, S2sSessionConfig, S2sVendor};
use node_webrtc_rust_vendor_s2s_openai::{RealtimeGaProfile, RealtimeGaSession};
use serde_json::{json, Map};

const DEFAULT_ENDPOINT: &str = "wss://api.fish.audio";

/// `audio.output.voice` is a 32-character lowercase hex id.
fn voice_check(voice: &str) -> SpeechResult<()> {
    let ok = voice.len() == 32
        && voice
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if ok {
        Ok(())
    } else {
        Err(SpeechError::Config(
            "fishaudio s2s voice must be 32 lowercase hex characters".into(),
        ))
    }
}

/// Upgrade statuses the docs name.
fn status_message(status: u16) -> Option<&'static str> {
    match status {
        402 => Some("HTTP 402 Not enough API credit (billing, not a code bug)"),
        429 => Some("HTTP 429 Team concurrency limit reached"),
        _ => None,
    }
}

/// Turns `endpoint` (`http`/`https`/`ws`/`wss`) into a `ws`/`wss` base without a trailing slash.
fn ws_base(endpoint: &str) -> String {
    let base = endpoint.trim_end_matches('/');
    if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        base.to_string()
    }
}

/// The Fish profile: `wss://api.fish.audio/v1/realtime?model=<model>`, `fish.language` only when
/// a language is set, no truncate and no `response.create` after tool results (the agent
/// continues by itself), continuous input.
pub fn fish_profile(model: &str, cfg: &S2sSessionConfig) -> RealtimeGaProfile {
    let base = ws_base(cfg.endpoint.as_deref().unwrap_or(DEFAULT_ENDPOINT));
    let mut extra_session = Map::new();
    if let Some(lang) = cfg.language.as_deref().filter(|l| !l.is_empty()) {
        extra_session.insert("fish".into(), json!({"language": lang}));
    }
    RealtimeGaProfile {
        url: format!("{base}/v1/realtime?model={model}"),
        auth_header: "authorization",
        vendor_name: "fishaudio",
        input_rate: 24000,
        voice_check,
        send_response_create_after_tool: false,
        truncate_on_interrupt: false,
        extra_session,
        transcription_model: None,
        needs_continuous_input: true,
        status_message,
    }
}

/// Builds the Fish Audio speech-to-speech provider.
pub struct FishAudioS2sFactory;

impl S2sFactory for FishAudioS2sFactory {
    fn create(&self, cfg: &S2sSessionConfig) -> SpeechResult<Arc<dyn S2sProvider>> {
        if cfg.vendor != S2sVendor::Fishaudio {
            return Err(SpeechError::Config(
                "FishAudioS2sFactory only serves vendor fishaudio".into(),
            ));
        }
        let model = match cfg.model.as_deref().filter(|m| !m.is_empty()) {
            Some(m) => m.to_string(),
            None => node_webrtc_rust_voice_catalog::default_s2s_model("fishaudio")
                .ok_or_else(|| SpeechError::Config("fishaudio has no default s2s model".into()))?
                .to_string(),
        };
        if !node_webrtc_rust_voice_catalog::s2s_models("fishaudio").contains(&model.as_str()) {
            return Err(SpeechError::Config(format!(
                "unknown fishaudio s2s model: {model}"
            )));
        }
        if let Some(v) = cfg.voice.as_deref().filter(|v| !v.is_empty()) {
            voice_check(v)?;
        }
        let key = match cfg.api_key.as_deref().filter(|k| !k.is_empty()) {
            Some(k) => k.to_string(),
            None => std::env::var("FISH_API_KEY")
                .ok()
                .filter(|k| !k.is_empty())
                .ok_or_else(|| SpeechError::Config("missing FISH_API_KEY".into()))?,
        };
        Ok(Arc::new(RealtimeGaSession::new(
            fish_profile(&model, cfg),
            key,
        )))
    }
}
