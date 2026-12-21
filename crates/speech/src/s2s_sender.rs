//! The agent-owned sender of inbound audio to a speech-to-speech provider.
//!
//! `process_inbound_pcm` and the gap filler run once per 20 ms frame, so they must never await a
//! vendor socket (error class `rt.serial-queue-head-of-line`). They only [`AudioSender::enqueue`]
//! into a bounded queue; the single task in [`AudioSender::run`] awaits `provider.push_audio`
//! (each adapter bounds that send at 1 s). When the queue is full the oldest frame is dropped,
//! because late real-time audio is useless to a speech-to-speech model.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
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
    last_log: Mutex<Instant>,
    cap: usize,
}

impl AudioSender {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            queue: Mutex::new(VecDeque::new()),
            notify: Notify::new(),
            dropped: AtomicU64::new(0),
            last_log: Mutex::new(Instant::now() - LOG_EVERY),
            cap,
        }
    }

    /// Queues one frame without awaiting. Returns `Some(n)` (at most once per second) with the
    /// number of frames dropped since the last report, for the caller to log.
    pub(crate) fn enqueue(&self, pcm: Bytes) -> Option<u64> {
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

    /// The only task that awaits the provider's `push_audio`. `on_error` runs for each failed push.
    pub(crate) async fn run(
        self: Arc<Self>,
        provider: Arc<dyn S2sProvider>,
        on_error: impl Fn(&SpeechError) + Send + 'static,
    ) {
        loop {
            let next = self
                .queue
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pop_front();
            match next {
                Some(pcm) => {
                    if let Err(e) = provider.push_audio(pcm).await {
                        on_error(&e);
                    }
                }
                None => self.notify.notified().await,
            }
        }
    }
}
