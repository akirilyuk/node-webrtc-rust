//! Speech-to-speech (realtime voice model) provider trait and shared types.
//!
//! A realtime voice model takes audio in and returns audio out; it reasons and calls tools
//! itself. Tools run on the host: the provider surfaces each call as [`S2sOutput::ToolCall`] and
//! the host answers with [`S2sProvider::submit_tool_result`]. The pipeline mode
//! (STT → LLM → TTS, `VoiceAgent`) is unchanged.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use serde::{Deserialize, Serialize};

use crate::error::SpeechResult;

/// Supported speech-to-speech vendor identifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum S2sVendor {
    Openai,
    Fishaudio,
    Gemini,
    Meta,
    Soniox,
    /// Offline scripted provider for tests (like the `mock` STT/TTS vendors).
    Mock,
}

impl S2sVendor {
    /// Serde wire name (matches JSON / SDK `provider` values and catalog vendor ids).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Openai => "openai",
            Self::Fishaudio => "fishaudio",
            Self::Gemini => "gemini",
            Self::Meta => "meta",
            Self::Soniox => "soniox",
            Self::Mock => "mock",
        }
    }
}

/// A function tool declared to the vendor. The host executes it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct S2sTool {
    pub name: String,
    pub description: String,
    /// JSON Schema of the arguments.
    pub parameters: serde_json::Value,
}

fn default_true() -> bool {
    true
}

/// Session configuration passed to [`S2sProvider::open`].
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct S2sSessionConfig {
    pub vendor: S2sVendor,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub voice: Option<String>,
    #[serde(default)]
    pub instructions: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub tools: Vec<S2sTool>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub endpoint: Option<String>,
    /// Backend model for vendors that delegate reasoning (OpenAI Live, Meta Muse).
    #[serde(default)]
    pub delegate_model: Option<String>,
    /// Emit user transcripts (default true).
    #[serde(default = "default_true")]
    pub user_transcripts: bool,
    /// Emit [`S2sOutput::VendorEvent`] for every vendor message (default false).
    #[serde(default)]
    pub raw_vendor_events: bool,
    /// The agent's tool timeout in ms. Set by `RealtimeVoiceAgent`; vendors with a per-tool
    /// timeout field (Soniox `timeout_seconds`) derive it from this.
    #[serde(default)]
    pub tool_timeout_ms: Option<u64>,
}

impl std::fmt::Debug for S2sSessionConfig {
    /// Prints `api_key` as `Some("<redacted>")` / `None`, never the key.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S2sSessionConfig")
            .field("vendor", &self.vendor)
            .field("model", &self.model)
            .field("voice", &self.voice)
            .field("instructions", &self.instructions)
            .field("language", &self.language)
            .field("tools", &self.tools)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("endpoint", &self.endpoint)
            .field("delegate_model", &self.delegate_model)
            .field("user_transcripts", &self.user_transcripts)
            .field("raw_vendor_events", &self.raw_vendor_events)
            .field("tool_timeout_ms", &self.tool_timeout_ms)
            .finish()
    }
}

/// Debug line for adapters: `s2s_debug(vendor, "recv", message_type, summary)`. Prints only with
/// `VOICE_DEBUG=1`. Pass audio payloads as byte counts, never the key or an auth header.
pub fn s2s_debug(vendor: &str, dir: &str, message_type: &str, summary: &str) {
    crate::agent::voice_debug(format!("s2s[{vendor}] {dir} {message_type} {summary}"));
}

impl S2sSessionConfig {
    /// A config for `vendor` with every optional field unset.
    pub fn new(vendor: S2sVendor) -> Self {
        Self {
            vendor,
            model: None,
            voice: None,
            instructions: None,
            language: None,
            tools: Vec::new(),
            api_key: None,
            endpoint: None,
            delegate_model: None,
            user_transcripts: true,
            raw_vendor_events: false,
            tool_timeout_ms: None,
        }
    }
}

/// PCM format a provider expects for input audio (mono s16le).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct S2sAudioFormat {
    pub sample_rate: u32,
}

/// Who spoke a [`S2sOutput::TimedTranscript`] fragment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum S2sSpeaker {
    User,
    Agent,
}

/// One ordered output item from a provider.
#[derive(Debug, Clone, PartialEq)]
pub enum S2sOutput {
    /// Mono s16le audio at `sample_rate`.
    Audio {
        pcm: Bytes,
        sample_rate: u32,
        output_index: Option<u32>,
    },
    /// `is_final: false` text is a delta (appended by the agent); a final carries the full text.
    UserTranscript {
        text: String,
        is_final: bool,
    },
    /// `is_final: false` text is a delta (appended by the agent); a final carries the full text.
    AgentTranscript {
        text: String,
        is_final: bool,
    },
    /// A transcript delta that carries the vendor's own session timeline (OpenAI Live). Handled
    /// like a non-final [`S2sOutput::UserTranscript`] / [`S2sOutput::AgentTranscript`]; the times
    /// decide which turn it belongs to.
    TimedTranscript {
        speaker: S2sSpeaker,
        text: String,
        /// Fragment start, ms since the vendor session began (inclusive).
        start_ms: Option<u64>,
        /// Fragment end, ms since the vendor session began (exclusive).
        end_ms: Option<u64>,
    },
    ToolCall {
        call_id: String,
        name: String,
        /// JSON string as sent by the vendor.
        arguments: String,
    },
    ToolCallCancelled {
        call_ids: Vec<String>,
    },
    Interrupted {
        output_index: Option<u32>,
    },
    ResponseEnd {
        status: String,
    },
    Usage {
        json: String,
    },
    Error {
        code: Option<String>,
        message: String,
        fatal: bool,
    },
    /// What the user actually heard of an output (Soniox `agent_output_heard`).
    AgentHeard {
        output_index: Option<u32>,
        text: String,
    },
    /// Raw vendor message with audio fields replaced by `"<N bytes>"`. Only when
    /// `raw_vendor_events` is set.
    VendorEvent {
        json: String,
    },
    Closed {
        reason: String,
    },
}

/// Playback position report (vendors that need it, e.g. Soniox `position`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaybackReport {
    pub output_index: u32,
    pub played_ms: u32,
    pub done: bool,
}

/// One realtime voice session with a vendor.
///
/// The socket task inside an adapter is the only reader. It ends only on a close frame, a
/// terminal error or [`S2sProvider::close`]; afterwards every `push_audio` /
/// `submit_tool_result` returns `SpeechError::Vendor("<vendor> s2s websocket closed")`.
#[allow(clippy::double_must_use)] // async_trait expansion re-adds must_use on boxed futures
#[async_trait]
pub trait S2sProvider: Send + Sync {
    fn vendor_name(&self) -> &'static str;

    /// Connect and handshake. The adapter bounds connect and handshake at 10 s each.
    async fn open(&self, cfg: &S2sSessionConfig) -> SpeechResult<()>;

    /// False when the vendor has no response-end event (OpenAI Live): the agent then finishes
    /// an agent item when playback drains.
    fn emits_response_end(&self) -> bool {
        true
    }

    /// False when the vendor only sends transcript deltas and never a final (OpenAI Live): the
    /// agent then emits `UserTranscriptFinal` / `AgentTranscriptFinal` itself, from the turns it
    /// assembles for the conversation log.
    fn emits_transcript_finals(&self) -> bool {
        true
    }

    /// PCM format `push_audio` expects.
    fn input_format(&self) -> S2sAudioFormat;

    /// True when the vendor drops the session without continuous input (silence must keep
    /// flowing while the user is quiet).
    fn needs_continuous_input(&self) -> bool;

    /// Push mono s16le PCM at [`Self::input_format`].
    async fn push_audio(&self, pcm: Bytes) -> SpeechResult<()>;

    /// Next ordered output. `None` means nothing arrived within `wait`; after
    /// [`S2sOutput::Closed`] this returns `Err("… closed")`.
    async fn next_output(&self, wait: Duration) -> SpeechResult<Option<S2sOutput>>;

    async fn submit_tool_result(
        &self,
        call_id: &str,
        output: &str,
        is_error: bool,
    ) -> SpeechResult<()>;

    /// Report playback position (default: ignored).
    async fn report_playback(&self, _r: PlaybackReport) -> SpeechResult<()> {
        Ok(())
    }

    /// Close the session, bounded at 2 s.
    async fn close(&self) -> SpeechResult<()>;
}

/// Builds an [`S2sProvider`] for one vendor.
pub trait S2sFactory: Send + Sync {
    fn create(&self, cfg: &S2sSessionConfig) -> SpeechResult<Arc<dyn S2sProvider>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vendor_serde_round_trip() {
        for v in [
            S2sVendor::Openai,
            S2sVendor::Fishaudio,
            S2sVendor::Gemini,
            S2sVendor::Meta,
            S2sVendor::Soniox,
            S2sVendor::Mock,
        ] {
            let json = serde_json::to_string(&v).unwrap();
            assert_eq!(json, format!("\"{}\"", v.as_str()));
            assert_eq!(serde_json::from_str::<S2sVendor>(&json).unwrap(), v);
        }
    }

    #[test]
    fn session_config_defaults() {
        let cfg: S2sSessionConfig = serde_json::from_str(r#"{"vendor":"gemini"}"#).unwrap();
        assert_eq!(cfg, S2sSessionConfig::new(S2sVendor::Gemini));
        assert!(cfg.user_transcripts);
        assert!(!cfg.raw_vendor_events);
        assert!(cfg.tools.is_empty());
    }

    #[test]
    fn session_config_debug_redacts_api_key() {
        let mut cfg = S2sSessionConfig::new(S2sVendor::Openai);
        cfg.api_key = Some("sk-secret".into());
        let shown = format!("{cfg:?}");
        assert!(!shown.contains("sk-secret"));
        assert!(shown.contains("<redacted>"));
        let none = format!("{:?}", S2sSessionConfig::new(S2sVendor::Openai));
        assert!(none.contains("api_key: None"));
    }

    #[test]
    fn session_config_camel_case_fields() {
        let cfg: S2sSessionConfig = serde_json::from_str(
            r#"{"vendor":"openai","apiKey":"k","delegateModel":"m","userTranscripts":false,"rawVendorEvents":true,
                "tools":[{"name":"t","description":"d","parameters":{"type":"object"}}]}"#,
        )
        .unwrap();
        assert_eq!(cfg.api_key.as_deref(), Some("k"));
        assert_eq!(cfg.delegate_model.as_deref(), Some("m"));
        assert!(!cfg.user_transcripts);
        assert!(cfg.raw_vendor_events);
        assert_eq!(cfg.tools[0].name, "t");
    }

    struct Dummy;

    #[async_trait]
    impl S2sProvider for Dummy {
        fn vendor_name(&self) -> &'static str {
            "dummy"
        }
        async fn open(&self, _cfg: &S2sSessionConfig) -> SpeechResult<()> {
            Ok(())
        }
        fn input_format(&self) -> S2sAudioFormat {
            S2sAudioFormat { sample_rate: 24000 }
        }
        fn needs_continuous_input(&self) -> bool {
            false
        }
        async fn push_audio(&self, _pcm: Bytes) -> SpeechResult<()> {
            Ok(())
        }
        async fn next_output(&self, _wait: Duration) -> SpeechResult<Option<S2sOutput>> {
            Ok(None)
        }
        async fn submit_tool_result(&self, _: &str, _: &str, _: bool) -> SpeechResult<()> {
            Ok(())
        }
        async fn close(&self) -> SpeechResult<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn report_playback_defaults_to_ok() {
        let p = Dummy;
        let r = PlaybackReport {
            output_index: 0,
            played_ms: 10,
            done: false,
        };
        assert!(p.report_playback(r).await.is_ok());
    }
}
