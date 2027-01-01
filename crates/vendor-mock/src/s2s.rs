//! Scripted speech-to-speech provider for CI tests.
//!
//! Tests push [`S2sOutput`]s with [`MockS2s::send`] and inspect what the agent pushed, the tool
//! results it submitted and the playback reports it made. `set_hang_close(true)` makes `close`
//! never return; `set_block_report(true)` does the same for `report_playback` (after it recorded the
//! report).
//!
//! [`MockS2s::scripted`] needs no test code: it answers the audio it receives on its own (see the
//! crate README for the script). `MockS2sFactory::scripted` hands every session its own scripted
//! provider and is what the bindings register as the `mock` vendor.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use node_webrtc_rust_speech::error::{SpeechError, SpeechResult};
use node_webrtc_rust_speech::s2s::{
    PlaybackReport, S2sAudioFormat, S2sFactory, S2sOutput, S2sProvider, S2sSessionConfig,
};
use tokio::sync::mpsc;

struct State {
    rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<S2sOutput>>,
    tx: mpsc::UnboundedSender<S2sOutput>,
    pushes: Mutex<Vec<Bytes>>,
    tool_results: Mutex<Vec<(String, String, bool)>>,
    reports: Mutex<Vec<PlaybackReport>>,
    opened: Mutex<Option<S2sSessionConfig>>,
    closed: AtomicBool,
    hang_close: AtomicBool,
    block_report: AtomicBool,
    open_delay_ms: std::sync::atomic::AtomicU64,
    hang_push: AtomicBool,
    fail_push: AtomicBool,
    input_rate: u32,
    continuous: AtomicBool,
    emits_response_end: AtomicBool,
    emits_transcript_finals: AtomicBool,
    /// Set by [`MockS2s::scripted`]: replies to inbound audio and tool results by itself.
    script: Option<Mutex<Script>>,
}

/// Progress of the default script.
#[derive(Default)]
struct Script {
    /// Inbound bytes since the last turn.
    pending_bytes: usize,
    turns: u32,
    /// First configured tool, called once on the first turn.
    tool: Option<String>,
}

/// Inbound audio that triggers one scripted turn.
const TURN_AUDIO_MS: usize = 1000;
/// Length of the scripted reply tone.
const TONE_MS: usize = 480;
/// Reply audio rate and tone frequency.
const OUT_RATE: u32 = 24_000;
const TONE_HZ: f32 = 440.0;

/// Scripted [`S2sProvider`]. Clones share state, so a test keeps one and gives another to a
/// [`MockS2sFactory`].
#[derive(Clone)]
pub struct MockS2s {
    state: Arc<State>,
}

impl MockS2s {
    /// A mock that expects mono PCM at `input_rate` Hz.
    pub fn new(input_rate: u32) -> Self {
        Self::build(input_rate, None)
    }

    /// A mock that answers on its own (default script, see the crate README). Expects mono PCM
    /// at 24 kHz.
    pub fn scripted() -> Self {
        Self::build(OUT_RATE, Some(Mutex::new(Script::default())))
    }

    fn build(input_rate: u32, script: Option<Mutex<Script>>) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            state: Arc::new(State {
                rx: tokio::sync::Mutex::new(rx),
                tx,
                pushes: Mutex::new(Vec::new()),
                tool_results: Mutex::new(Vec::new()),
                reports: Mutex::new(Vec::new()),
                opened: Mutex::new(None),
                closed: AtomicBool::new(false),
                hang_close: AtomicBool::new(false),
                block_report: AtomicBool::new(false),
                open_delay_ms: std::sync::atomic::AtomicU64::new(0),
                hang_push: AtomicBool::new(false),
                fail_push: AtomicBool::new(false),
                input_rate,
                continuous: AtomicBool::new(false),
                emits_response_end: AtomicBool::new(true),
                emits_transcript_finals: AtomicBool::new(true),
                script,
            }),
        }
    }

    /// Makes `needs_continuous_input()` return true.
    pub fn with_continuous_input(self) -> Self {
        self.state.continuous.store(true, Ordering::SeqCst);
        self
    }

    /// Sets what `emits_response_end()` returns (default true).
    pub fn set_emits_response_end(&self, v: bool) {
        self.state.emits_response_end.store(v, Ordering::SeqCst);
    }

    /// Sets what `emits_transcript_finals()` returns (default true). Set it before the session
    /// starts: the agent reads it once.
    pub fn set_emits_transcript_finals(&self, v: bool) {
        self.state
            .emits_transcript_finals
            .store(v, Ordering::SeqCst);
    }

    /// Queues an output for the agent's `next_output`.
    pub fn send(&self, out: S2sOutput) {
        let _ = self.state.tx.send(out);
    }

    /// Every `push_audio` payload, in order.
    pub fn pushes(&self) -> Vec<Bytes> {
        self.state.pushes.lock().unwrap().clone()
    }

    /// `(call_id, output, is_error)` per `submit_tool_result`.
    pub fn tool_results(&self) -> Vec<(String, String, bool)> {
        self.state.tool_results.lock().unwrap().clone()
    }

    pub fn reports(&self) -> Vec<PlaybackReport> {
        self.state.reports.lock().unwrap().clone()
    }

    /// The config `open` received.
    pub fn opened_config(&self) -> Option<S2sSessionConfig> {
        self.state.opened.lock().unwrap().clone()
    }

    pub fn is_closed(&self) -> bool {
        self.state.closed.load(Ordering::SeqCst)
    }

    /// Makes `open` wait this long before it resolves.
    pub fn set_open_delay(&self, delay: Duration) {
        self.state
            .open_delay_ms
            .store(delay.as_millis() as u64, Ordering::SeqCst);
    }

    /// Makes `push_audio` never resolve (a stuck vendor socket).
    pub fn set_hang_push(&self, hang: bool) {
        self.state.hang_push.store(hang, Ordering::SeqCst);
    }

    /// Makes `push_audio` fail with a vendor error (the socket is gone).
    pub fn set_fail_push(&self, fail: bool) {
        self.state.fail_push.store(fail, Ordering::SeqCst);
    }

    /// Makes `report_playback` record the report and then never return.
    pub fn set_block_report(&self, block: bool) {
        self.state.block_report.store(block, Ordering::SeqCst);
    }

    pub fn set_hang_close(&self, hang: bool) {
        self.state.hang_close.store(hang, Ordering::SeqCst);
    }

    /// One scripted turn: the caller's words, then either a tool call (first turn, when a tool
    /// is configured) or the spoken reply.
    fn script_turn(&self, script: &mut Script) {
        script.turns += 1;
        self.send(S2sOutput::UserTranscript {
            text: format!("mock user turn {}", script.turns),
            is_final: true,
        });
        if script.turns == 1 {
            if let Some(name) = script.tool.clone() {
                self.send(S2sOutput::ToolCall {
                    call_id: "mock-call-1".into(),
                    name,
                    arguments: "{}".into(),
                });
                return;
            }
        }
        self.script_reply();
    }

    /// Agent transcript, 480 ms of a 440 Hz tone (in three chunks) and the end of the response.
    fn script_reply(&self) {
        self.send(S2sOutput::AgentTranscript {
            text: "mock reply".into(),
            is_final: true,
        });
        let total = OUT_RATE as usize * TONE_MS / 1000;
        let chunk = total / 3;
        let mut index = 0usize;
        while index < total {
            let end = (index + chunk).min(total);
            let mut pcm = Vec::with_capacity((end - index) * 2);
            for n in index..end {
                let phase = 2.0 * std::f32::consts::PI * TONE_HZ * n as f32 / OUT_RATE as f32;
                pcm.extend_from_slice(&((phase.sin() * 8000.0) as i16).to_le_bytes());
            }
            self.send(S2sOutput::Audio {
                pcm: Bytes::from(pcm),
                sample_rate: OUT_RATE,
                output_index: Some(0),
            });
            index = end;
        }
        self.send(S2sOutput::ResponseEnd {
            status: "completed".into(),
        });
    }

    fn closed_err() -> SpeechError {
        SpeechError::Vendor {
            vendor: "mock".into(),
            message: "mock s2s websocket closed".into(),
        }
    }

    fn check_open(&self) -> SpeechResult<()> {
        if self.is_closed() {
            Err(Self::closed_err())
        } else {
            Ok(())
        }
    }
}

#[async_trait]
impl S2sProvider for MockS2s {
    fn vendor_name(&self) -> &'static str {
        "mock"
    }

    async fn open(&self, cfg: &S2sSessionConfig) -> SpeechResult<()> {
        let delay = self.state.open_delay_ms.load(Ordering::SeqCst);
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        if let Some(script) = &self.state.script {
            script.lock().unwrap().tool = cfg.tools.first().map(|t| t.name.clone());
        }
        *self.state.opened.lock().unwrap() = Some(cfg.clone());
        Ok(())
    }

    fn input_format(&self) -> S2sAudioFormat {
        S2sAudioFormat {
            sample_rate: self.state.input_rate,
        }
    }

    fn emits_response_end(&self) -> bool {
        self.state.emits_response_end.load(Ordering::SeqCst)
    }

    fn emits_transcript_finals(&self) -> bool {
        self.state.emits_transcript_finals.load(Ordering::SeqCst)
    }

    fn needs_continuous_input(&self) -> bool {
        self.state.continuous.load(Ordering::SeqCst)
    }

    async fn push_audio(&self, pcm: Bytes) -> SpeechResult<()> {
        self.check_open()?;
        if self.state.fail_push.load(Ordering::SeqCst) {
            return Err(Self::closed_err());
        }
        if self.state.hang_push.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        if let Some(script) = &self.state.script {
            let turn_bytes = self.state.input_rate as usize * 2 * TURN_AUDIO_MS / 1000;
            let mut script = script.lock().unwrap();
            script.pending_bytes += pcm.len();
            if script.pending_bytes >= turn_bytes {
                script.pending_bytes -= turn_bytes;
                self.script_turn(&mut script);
            }
        }
        self.state.pushes.lock().unwrap().push(pcm);
        Ok(())
    }

    async fn next_output(&self, wait: Duration) -> SpeechResult<Option<S2sOutput>> {
        self.check_open()?;
        let mut rx = self.state.rx.lock().await;
        match tokio::time::timeout(wait, rx.recv()).await {
            Ok(Some(out)) => {
                if matches!(out, S2sOutput::Closed { .. }) {
                    self.state.closed.store(true, Ordering::SeqCst);
                }
                Ok(Some(out))
            }
            Ok(None) => Err(Self::closed_err()),
            Err(_) => Ok(None),
        }
    }

    async fn submit_tool_result(
        &self,
        call_id: &str,
        output: &str,
        is_error: bool,
    ) -> SpeechResult<()> {
        self.check_open()?;
        self.state.tool_results.lock().unwrap().push((
            call_id.to_string(),
            output.to_string(),
            is_error,
        ));
        if self.state.script.is_some() {
            self.script_reply();
        }
        Ok(())
    }

    async fn report_playback(&self, r: PlaybackReport) -> SpeechResult<()> {
        self.state.reports.lock().unwrap().push(r);
        if self.state.block_report.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        Ok(())
    }

    async fn close(&self) -> SpeechResult<()> {
        if self.state.hang_close.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        self.state.closed.store(true, Ordering::SeqCst);
        Ok(())
    }
}

/// Factory that hands out a shared [`MockS2s`].
pub struct MockS2sFactory {
    provider: MockS2s,
    /// Scripted factory: a fresh provider per session instead of the shared one.
    per_session: bool,
}

impl MockS2sFactory {
    pub fn new(provider: MockS2s) -> Self {
        Self {
            provider,
            per_session: false,
        }
    }
}

impl MockS2sFactory {
    /// A factory whose every session gets its own [`MockS2s::scripted`] provider.
    pub fn scripted() -> Self {
        Self {
            provider: MockS2s::scripted(),
            per_session: true,
        }
    }
}

impl S2sFactory for MockS2sFactory {
    fn create(&self, _cfg: &S2sSessionConfig) -> SpeechResult<Arc<dyn S2sProvider>> {
        if self.per_session {
            return Ok(Arc::new(MockS2s::scripted()));
        }
        Ok(Arc::new(self.provider.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use node_webrtc_rust_speech::s2s::{S2sTool, S2sVendor};

    async fn drain(mock: &MockS2s) -> Vec<S2sOutput> {
        let mut out = Vec::new();
        while let Some(o) = mock.next_output(Duration::from_millis(20)).await.unwrap() {
            out.push(o);
        }
        out
    }

    fn second_of_audio() -> Bytes {
        Bytes::from(vec![0u8; OUT_RATE as usize * 2])
    }

    #[tokio::test]
    async fn scripted_turn_without_tools_replies_with_text_tone_and_end() {
        let mock = MockS2s::scripted();
        mock.open(&S2sSessionConfig::new(S2sVendor::Mock))
            .await
            .unwrap();
        mock.push_audio(second_of_audio()).await.unwrap();
        let out = drain(&mock).await;
        assert!(matches!(
            out[0],
            S2sOutput::UserTranscript { is_final: true, .. }
        ));
        assert!(matches!(&out[1], S2sOutput::AgentTranscript { text, .. } if text == "mock reply"));
        let tone: usize = out
            .iter()
            .filter_map(|o| match o {
                S2sOutput::Audio { pcm, .. } => Some(pcm.len()),
                _ => None,
            })
            .sum();
        assert_eq!(tone, OUT_RATE as usize * TONE_MS / 1000 * 2);
        assert!(matches!(out.last(), Some(S2sOutput::ResponseEnd { .. })));
    }

    #[tokio::test]
    async fn scripted_first_turn_calls_the_first_tool_then_speaks_after_the_result() {
        let mock = MockS2s::scripted();
        let mut cfg = S2sSessionConfig::new(S2sVendor::Mock);
        cfg.tools = vec![S2sTool {
            name: "lookup".into(),
            description: "d".into(),
            parameters: serde_json::json!({"type": "object"}),
        }];
        mock.open(&cfg).await.unwrap();
        mock.push_audio(second_of_audio()).await.unwrap();
        let out = drain(&mock).await;
        assert!(matches!(&out[1], S2sOutput::ToolCall { name, .. } if name == "lookup"));
        assert!(!out.iter().any(|o| matches!(o, S2sOutput::Audio { .. })));
        mock.submit_tool_result("mock-call-1", "ok", false)
            .await
            .unwrap();
        let out = drain(&mock).await;
        assert!(out.iter().any(|o| matches!(o, S2sOutput::Audio { .. })));
        assert!(matches!(out.last(), Some(S2sOutput::ResponseEnd { .. })));
        // The second turn has no tool call.
        mock.push_audio(second_of_audio()).await.unwrap();
        let out = drain(&mock).await;
        assert!(!out.iter().any(|o| matches!(o, S2sOutput::ToolCall { .. })));
    }

    #[tokio::test]
    async fn unscripted_mock_stays_silent() {
        let mock = MockS2s::new(24_000);
        mock.open(&S2sSessionConfig::new(S2sVendor::Mock))
            .await
            .unwrap();
        mock.push_audio(second_of_audio()).await.unwrap();
        assert!(drain(&mock).await.is_empty());
    }
}
