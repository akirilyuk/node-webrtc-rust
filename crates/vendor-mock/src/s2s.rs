//! Scripted speech-to-speech provider for CI tests.
//!
//! Tests push [`S2sOutput`]s with [`MockS2s::send`] and inspect what the agent pushed, the tool
//! results it submitted and the playback reports it made. `set_hang_close(true)` makes `close`
//! never return.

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
    open_delay_ms: std::sync::atomic::AtomicU64,
    hang_push: AtomicBool,
    fail_push: AtomicBool,
    input_rate: u32,
    continuous: AtomicBool,
    emits_response_end: AtomicBool,
}

/// Scripted [`S2sProvider`]. Clones share state, so a test keeps one and gives another to a
/// [`MockS2sFactory`].
#[derive(Clone)]
pub struct MockS2s {
    state: Arc<State>,
}

impl MockS2s {
    /// A mock that expects mono PCM at `input_rate` Hz.
    pub fn new(input_rate: u32) -> Self {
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
                open_delay_ms: std::sync::atomic::AtomicU64::new(0),
                hang_push: AtomicBool::new(false),
                fail_push: AtomicBool::new(false),
                input_rate,
                continuous: AtomicBool::new(false),
                emits_response_end: AtomicBool::new(true),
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

    pub fn set_hang_close(&self, hang: bool) {
        self.state.hang_close.store(hang, Ordering::SeqCst);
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
        Ok(())
    }

    async fn report_playback(&self, r: PlaybackReport) -> SpeechResult<()> {
        self.state.reports.lock().unwrap().push(r);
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
}

impl MockS2sFactory {
    pub fn new(provider: MockS2s) -> Self {
        Self { provider }
    }
}

impl S2sFactory for MockS2sFactory {
    fn create(&self, _cfg: &S2sSessionConfig) -> SpeechResult<Arc<dyn S2sProvider>> {
        Ok(Arc::new(self.provider.clone()))
    }
}
