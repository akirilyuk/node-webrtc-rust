//! The agent-owned sender of inbound audio to a speech-to-speech provider.
//!
//! `process_inbound_pcm` and the gap filler run once per 20 ms frame, so they must never await a
//! vendor socket (error class `rt.serial-queue-head-of-line`). They only [`AudioSender::enqueue`]
//! into a bounded queue; the single task in [`AudioSender::run`] awaits `provider.push_audio`
//! (each adapter bounds that send at 1 s). When the queue is full the oldest frame is dropped,
//! because late real-time audio is useless to a speech-to-speech model.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::error::SpeechError;
use crate::s2s::S2sProvider;

/// 20 ms frames: 5 s of audio.
pub(crate) const QUEUE_FRAMES: usize = 250;
const LOG_EVERY: Duration = Duration::from_secs(1);

pub(crate) struct AudioSender {
    queue: Mutex<VecDeque<Bytes>>,
    notify: Notify,
    dropped: AtomicU64,
    shutdown: AtomicBool,
    last_log: Mutex<Instant>,
    cap: usize,
}

impl AudioSender {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            queue: Mutex::new(VecDeque::new()),
            notify: Notify::new(),
            dropped: AtomicU64::new(0),
            shutdown: AtomicBool::new(false),
            last_log: Mutex::new(Instant::now() - LOG_EVERY),
            cap,
        }
    }

    /// Queues one frame without awaiting. Returns `Some(n)` (at most once per second) with the
    /// number of frames dropped since the last report, for the caller to log.
    pub(crate) fn enqueue(&self, pcm: Bytes) -> Option<u64> {
        if self.shutdown.load(Ordering::SeqCst) {
            return None;
        }
        {
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            if q.len() >= self.cap {
                q.pop_front();
                self.dropped.fetch_add(1, Ordering::SeqCst);
            }
            q.push_back(pcm);
        }
        self.notify.notify_one();
        if self.dropped.load(Ordering::SeqCst) == 0 {
            return None;
        }
        let mut last = self.last_log.lock().unwrap_or_else(|e| e.into_inner());
        if last.elapsed() >= LOG_EVERY {
            *last = Instant::now();
            return Some(self.dropped.swap(0, Ordering::SeqCst));
        }
        None
    }

    /// Ends the sender: drops the backlog, rejects later frames and wakes `run`, which returns.
    pub(crate) fn shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        self.clear();
        self.notify.notify_one();
    }

    /// Drops every queued frame (a push failed: the session is going down).
    pub(crate) fn clear(&self) {
        self.queue.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// The only task that awaits the provider's `push_audio`. `on_error` runs for each failed push.
    pub(crate) async fn run(
        self: Arc<Self>,
        provider: Arc<dyn S2sProvider>,
        on_error: impl Fn(&SpeechError) + Send + 'static,
    ) {
        loop {
            if self.shutdown.load(Ordering::SeqCst) {
                return;
            }
            let next = self
                .queue
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pop_front();
            match next {
                Some(pcm) => {
                    if let Err(e) = provider.push_audio(pcm).await {
                        self.clear();
                        on_error(&e);
                    }
                }
                None => {
                    self.notify.notified().await;
                    if self.shutdown.load(Ordering::SeqCst) {
                        return;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::SpeechResult;
    use crate::s2s::{S2sAudioFormat, S2sOutput, S2sSessionConfig};
    use async_trait::async_trait;

    struct Noop;

    #[async_trait]
    impl S2sProvider for Noop {
        fn vendor_name(&self) -> &'static str {
            "noop"
        }
        async fn open(&self, _: &S2sSessionConfig) -> SpeechResult<()> {
            Ok(())
        }
        fn input_format(&self) -> S2sAudioFormat {
            S2sAudioFormat { sample_rate: 24000 }
        }
        fn needs_continuous_input(&self) -> bool {
            false
        }
        async fn push_audio(&self, _: Bytes) -> SpeechResult<()> {
            Ok(())
        }
        async fn next_output(&self, _: Duration) -> SpeechResult<Option<S2sOutput>> {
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
    async fn run_returns_after_shutdown() {
        let sender = Arc::new(AudioSender::new(4));
        let handle = tokio::spawn(sender.clone().run(Arc::new(Noop), |_| {}));
        tokio::task::yield_now().await;
        sender.shutdown();
        let done = tokio::time::timeout(Duration::from_secs(1), handle).await;
        assert!(matches!(done, Ok(Ok(()))));
        assert_eq!(sender.enqueue(Bytes::from_static(b"x")), None);
        assert!(sender.queue.lock().unwrap().is_empty());
    }
}
