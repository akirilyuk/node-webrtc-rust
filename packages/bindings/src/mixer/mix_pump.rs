//! Native client-mix pump: one Rust task per listener replaces the per-frame JS pump.
//!
//! The TTS drain pushes PCM into a [`NativeTtsQueue`]; the actor task renders the listener mix,
//! pans the TTS frame, saturating-sums both, writes the result to the PC outbound track and
//! notifies that track's write tee. Scheduling mirrors the JS pump in
//! `packages/helpers/src/client-audio-mixer.ts` (`pumpMixFrame`): TTS frames are never dropped.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use node_webrtc_rust_core::LocalAudioTrack;
use node_webrtc_rust_mixer::{Frame, MixGraph, FRAME_BYTES, MAX_BURST_WRITES};
use tokio::sync::{mpsc, oneshot};

use crate::media::WriteSampleTee;

/// One output frame.
pub(crate) const PUMP_FRAME: Duration = Duration::from_millis(20);
/// Max slots emitted from one tick (avoids silence catch-up bursts).
pub(crate) const PUMP_MAX_FRAMES_PER_TICK: u64 = MAX_BURST_WRITES;
/// A TTS enqueue within this window keeps the stream "active".
pub(crate) const TTS_ACTIVE_WINDOW: Duration = Duration::from_millis(60);
/// After this many consecutive active-window skips the stream counts as ended.
pub(crate) const TTS_MAX_CONSECUTIVE_SKIPS: u32 = 3;

#[derive(Default)]
struct NativeTtsQueueInner {
    frames: VecDeque<Bytes>,
    carry: Vec<u8>,
    last_enqueue: Option<Instant>,
    max_depth: usize,
    /// Calls of [`NativeTtsQueue::discard`]; the pump forgets the old reply's debt on a change.
    discards: u64,
}

/// Unbounded FIFO of full 20 ms TTS frames fed by the TTS drain. Never drops.
#[derive(Default)]
pub struct NativeTtsQueue {
    inner: Mutex<NativeTtsQueueInner>,
}

impl NativeTtsQueue {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, NativeTtsQueueInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Appends PCM; every complete [`FRAME_BYTES`] chunk becomes one queued frame.
    pub fn push_pcm(&self, pcm: &[u8]) {
        let mut g = self.lock();
        g.carry.extend_from_slice(pcm);
        let n = g.carry.len() / FRAME_BYTES;
        if n == 0 {
            return;
        }
        for i in 0..n {
            let frame = Bytes::copy_from_slice(&g.carry[i * FRAME_BYTES..(i + 1) * FRAME_BYTES]);
            g.frames.push_back(frame);
        }
        g.carry.drain(..n * FRAME_BYTES);
        g.last_enqueue = Some(Instant::now());
        let depth = g.frames.len();
        if depth > g.max_depth {
            g.max_depth = depth;
        }
    }

    pub fn pop(&self) -> Option<Bytes> {
        self.lock().frames.pop_front()
    }

    pub fn len(&self) -> usize {
        self.lock().frames.len()
    }

    /// Drops queued frames and the partial carry; returns the discarded frame count.
    pub fn discard(&self) -> u32 {
        let mut g = self.lock();
        let n = g.frames.len() as u32;
        g.frames.clear();
        g.carry.clear();
        g.discards += 1;
        n
    }

    /// Deepest backlog (frames) since the last call; resets to the current length.
    pub fn take_max_depth(&self) -> usize {
        let mut g = self.lock();
        let max = g.max_depth.max(g.frames.len());
        g.max_depth = g.frames.len();
        max
    }

    /// How often [`Self::discard`] ran.
    pub(crate) fn discards(&self) -> u64 {
        self.lock().discards
    }

    pub fn last_enqueue(&self) -> Option<Instant> {
        self.lock().last_enqueue
    }
}

/// What the pump writes for one due slot. Skipped slots produce no action.
pub(crate) enum SlotAction {
    Tts {
        frame: Bytes,
        at: Instant,
    },
    Silence {
        at: Instant,
    },
    /// A late reply frame on top of the due slots, written without a mix render. The regular
    /// renders catch up on the other talkers by themselves (merged, or counted as skipped);
    /// once they have, one more render in the same slot finds no new tick and repeats the
    /// talkers' last one (`listener_repeated`).
    TtsOnly {
        frame: Bytes,
    },
}

/// Pure wall-clock slot scheduler (no I/O); port of the JS `pumpMixFrame` accounting.
pub(crate) struct PumpScheduler {
    pub(crate) anchor: Instant,
    pub(crate) written: u64,
    pub(crate) consecutive_skips: u32,
    pub(crate) queue_was_non_empty: bool,
    /// Stalls longer than [`PUMP_MAX_FRAMES_PER_TICK`] slots.
    pub(crate) rebases: u64,
    pub(crate) skipped: u64,
    /// Slots the current reply lost to stalls and to an empty queue; paid back one extra
    /// frame per tick.
    pub(crate) owed: u64,
    /// A frame of the current reply was planned and the stream has not ended since.
    pub(crate) reply_open: bool,
    /// A stall kept the reply active since its last frame; the next empty stall tick does not.
    pub(crate) stall_grace_used: bool,
}

impl PumpScheduler {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            anchor: now,
            written: 0,
            consecutive_skips: 0,
            queue_was_non_empty: false,
            rebases: 0,
            skipped: 0,
            owed: 0,
            reply_open: false,
            stall_grace_used: false,
        }
    }

    pub(crate) fn resume(&mut self, now: Instant) {
        self.anchor = now;
        self.written = 0;
        self.consecutive_skips = 0;
        self.forget_reply();
    }

    /// The current reply ended or was discarded: nothing is owed to the next one.
    pub(crate) fn forget_reply(&mut self) {
        self.owed = 0;
        self.reply_open = false;
        self.stall_grace_used = false;
    }

    /// Plans the slots due at `now`. `tts` pops the next queued frame; `queue_len` is read after
    /// the loop to set the "queue was non-empty" flag for the next tick.
    ///
    /// Slots a reply loses are remembered in `owed` and paid back with at most one extra frame
    /// per tick, so the reply ends on time. An owed slot was never written, so the frames
    /// written stay within the elapsed slots.
    pub(crate) fn plan_tick(
        &mut self,
        now: Instant,
        tts: &mut dyn FnMut() -> Option<Bytes>,
        tts_active_recent: bool,
        queue_len: &dyn Fn() -> usize,
    ) -> Vec<SlotAction> {
        let elapsed_slots =
            (now.saturating_duration_since(self.anchor).as_nanos() / PUMP_FRAME.as_nanos()) as u64;
        let mut due = elapsed_slots.saturating_sub(self.written);
        let mut actions = Vec::new();
        if due == 0 {
            return actions;
        }
        let mut tts_active = self.queue_was_non_empty || tts_active_recent;
        // A stall: skip the oldest slots (their mix ticks are counted by the graph as
        // listener_skipped) and write the newest PUMP_MAX_FRAMES_PER_TICK. `written` counts the
        // skipped slots, so the anchor stays and later slots keep the 20 ms grid; moving it to
        // `now` would lose the part of a slot that has already passed. Lockstep: mixer
        // OutboundPacer, helpers pumpMixFrame.
        if due > PUMP_MAX_FRAMES_PER_TICK {
            let given_up = due - PUMP_MAX_FRAMES_PER_TICK;
            if self.reply_open || (tts_active && queue_len() > 0) {
                self.owed += given_up;
            }
            // The stall may have held up the TTS drain too, so the queue can still be empty and
            // the last enqueue old: a reply that was playing before the stall is still active.
            // For one empty stall tick only, so that an ended reply also closes under back-to-back
            // stalls. A reply whose drain misses two stall ticks in a row loses its debt.
            if self.reply_open && !self.stall_grace_used {
                tts_active = true;
                self.stall_grace_used = true;
            }
            self.written += given_up;
            self.rebases += 1;
            due = PUMP_MAX_FRAMES_PER_TICK;
        }
        let budget = due.min(PUMP_MAX_FRAMES_PER_TICK);
        let mut attempted = 0;
        while attempted < budget && due > 0 {
            let at = self.anchor + PUMP_FRAME * (self.written + 1) as u32;
            if let Some(frame) = tts() {
                actions.push(SlotAction::Tts { frame, at });
                self.written += 1;
                self.consecutive_skips = 0;
                self.reply_open = true;
                self.stall_grace_used = false;
            } else if tts_active && self.consecutive_skips < TTS_MAX_CONSECUTIVE_SKIPS {
                self.consecutive_skips += 1;
                self.written += 1;
                self.skipped += 1;
                if self.reply_open {
                    self.owed += 1;
                }
            } else {
                actions.push(SlotAction::Silence { at });
                self.written += 1;
                self.consecutive_skips = 0;
            }
            due -= 1;
            attempted += 1;
        }
        if self.owed > 0 && (actions.len() as u64) < PUMP_MAX_FRAMES_PER_TICK {
            if let Some(frame) = tts() {
                actions.push(SlotAction::TtsOnly { frame });
                self.owed -= 1;
            }
        }
        self.queue_was_non_empty = queue_len() > 0;
        // A reply that just played a frame has not ended, also when the queue is empty again.
        let played = actions
            .iter()
            .any(|a| !matches!(a, SlotAction::Silence { .. }));
        if !tts_active && !self.queue_was_non_empty && !played {
            self.forget_reply();
        }
        actions
    }
}

/// Saturating sum of two stereo i16 LE PCM buffers.
fn sum_pcm(a: &[u8], b: &[u8]) -> Bytes {
    let len = a.len().min(b.len());
    let mut out = Vec::with_capacity(len);
    let mut i = 0;
    while i + 1 < len {
        let x = i16::from_le_bytes([a[i], a[i + 1]]) as i32;
        let y = i16::from_le_bytes([b[i], b[i + 1]]) as i32;
        let s = (x + y).clamp(-32_768, 32_767) as i16;
        out.extend_from_slice(&s.to_le_bytes());
        i += 2;
    }
    Bytes::from(out)
}

/// One slot's output: the listener's mix at `at` plus its TTS frame.
fn mix_slot(graph: &mut MixGraph, listener: &str, tts: Bytes, at: Instant) -> Bytes {
    let mixed = graph.render_output(listener, at);
    let panned = graph.pan_tts_frame(&Frame::new(tts, None), listener);
    sum_pcm(panned.pcm.as_ref(), mixed.pcm.as_ref())
}

/// A [`SlotAction::TtsOnly`] output: the panned TTS frame; the listener's mix cursor stays.
fn tts_only(graph: &MixGraph, listener: &str, tts: Bytes) -> Bytes {
    graph.pan_tts_frame(&Frame::new(tts, None), listener).pcm
}

/// Queue changes the pump has already reacted to.
#[derive(Default)]
struct QueueSeen {
    enqueue: Option<Instant>,
    discards: u64,
}

/// Plans one pump tick from the native queue.
fn plan_from_queue(
    sched: &mut PumpScheduler,
    seen: &mut QueueSeen,
    queue: &NativeTtsQueue,
    now: Instant,
) -> Vec<SlotAction> {
    let discards = queue.discards();
    if discards != seen.discards {
        // Barge-in: the discarded reply's debt must not speed up the next reply.
        seen.discards = discards;
        sched.forget_reply();
    }
    let last = queue.last_enqueue();
    if last != seen.enqueue {
        // A new TTS enqueue restarts the skip count (JS `enqueueTtsFrame`).
        seen.enqueue = last;
        sched.consecutive_skips = 0;
    }
    let recent = last.is_some_and(|t| now.saturating_duration_since(t) <= TTS_ACTIVE_WINDOW);
    sched.plan_tick(now, &mut || queue.pop(), recent, &|| queue.len())
}

pub(crate) enum PumpCmd {
    Pause(oneshot::Sender<()>),
    Resume,
    Burst {
        frames: u32,
        paced: bool,
        done: oneshot::Sender<()>,
    },
    Stop,
}

/// Counters read by the 1 Hz JS stats poll.
#[derive(Default)]
pub(crate) struct PumpStats {
    pub(crate) frames_written: AtomicU64,
    pub(crate) slots_skipped: AtomicU64,
    pub(crate) rebases: AtomicU64,
    pub(crate) paused: AtomicBool,
}

/// Handle to one listener's pump task.
pub(crate) struct NativeMixPump {
    pub(crate) cmd_tx: mpsc::UnboundedSender<PumpCmd>,
    pub(crate) queue: Arc<NativeTtsQueue>,
    pub(crate) stats: Arc<PumpStats>,
}

struct PumpIo {
    graph: Arc<Mutex<MixGraph>>,
    listener: String,
    queue: Arc<NativeTtsQueue>,
    stats: Arc<PumpStats>,
    pc_outbound: Arc<LocalAudioTrack>,
    pc_tee: Arc<Mutex<Option<WriteSampleTee>>>,
}

impl PumpIo {
    async fn write_mix(&self, tts: Bytes, at: Instant) {
        let frame = {
            let mut g = self.graph.lock().unwrap_or_else(|e| e.into_inner());
            mix_slot(&mut g, &self.listener, tts, at)
        };
        self.write_frame(frame).await;
    }

    /// Writes a [`SlotAction::TtsOnly`] frame.
    async fn write_tts_only(&self, tts: Bytes) {
        let frame = {
            let g = self.graph.lock().unwrap_or_else(|e| e.into_inner());
            tts_only(&g, &self.listener, tts)
        };
        self.write_frame(frame).await;
    }

    async fn write_frame(&self, frame: Bytes) {
        if let Err(err) = self
            .pc_outbound
            .write_sample(frame.clone(), PUMP_FRAME)
            .await
        {
            log::debug!(
                "native mix pump write failed listener={}: {err}",
                self.listener
            );
        }
        crate::media::notify_write_tee_handle(&self.pc_tee, frame.as_ref(), 20);
        self.stats.frames_written.fetch_add(1, Ordering::Relaxed);
    }
}

impl NativeMixPump {
    /// Spawns the actor task on the napi runtime (callable from a sync NAPI method).
    pub(crate) fn spawn(
        graph: Arc<Mutex<MixGraph>>,
        listener: String,
        pc_outbound: Arc<LocalAudioTrack>,
        pc_tee: Arc<Mutex<Option<WriteSampleTee>>>,
        queue: Arc<NativeTtsQueue>,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let stats = Arc::new(PumpStats::default());
        let io = PumpIo {
            graph,
            listener,
            queue: Arc::clone(&queue),
            stats: Arc::clone(&stats),
            pc_outbound,
            pc_tee,
        };
        napi::bindgen_prelude::spawn(run_pump(io, cmd_rx));
        Self {
            cmd_tx,
            queue,
            stats,
        }
    }
}

async fn run_pump(io: PumpIo, mut rx: mpsc::UnboundedReceiver<PumpCmd>) {
    let silence = Bytes::from(vec![0u8; FRAME_BYTES]);
    let mut sched = PumpScheduler::new(Instant::now());
    let mut paused = false;
    let mut seen = QueueSeen::default();
    loop {
        let tick = async {
            if paused {
                std::future::pending::<()>().await
            } else {
                tokio::time::sleep(PUMP_FRAME).await
            }
        };
        tokio::select! {
            cmd = rx.recv() => {
                match cmd {
                    None | Some(PumpCmd::Stop) => break,
                    Some(PumpCmd::Pause(ack)) => {
                        paused = true;
                        io.stats.paused.store(true, Ordering::Relaxed);
                        let _ = ack.send(());
                    }
                    Some(PumpCmd::Resume) => {
                        sched.resume(Instant::now());
                        paused = false;
                        io.stats.paused.store(false, Ordering::Relaxed);
                    }
                    Some(PumpCmd::Burst { frames, paced, done }) => {
                        for i in 0..frames {
                            let tts = io.queue.pop().unwrap_or_else(|| silence.clone());
                            io.write_mix(tts, Instant::now()).await;
                            if paced && i + 1 < frames {
                                tokio::time::sleep(PUMP_FRAME).await;
                            }
                        }
                        let _ = done.send(());
                    }
                }
            }
            _ = tick => {
                let actions = plan_from_queue(&mut sched, &mut seen, &io.queue, Instant::now());
                io.stats.slots_skipped.store(sched.skipped, Ordering::Relaxed);
                io.stats.rebases.store(sched.rebases, Ordering::Relaxed);
                for action in actions {
                    match action {
                        SlotAction::Tts { frame, at } => io.write_mix(frame, at).await,
                        SlotAction::Silence { at } => io.write_mix(silence.clone(), at).await,
                        SlotAction::TtsOnly { frame } => io.write_tts_only(frame).await,
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(i: u16) -> Bytes {
        let mut v = vec![0u8; FRAME_BYTES];
        v[0..2].copy_from_slice(&i.to_le_bytes());
        Bytes::from(v)
    }

    fn frame_id(b: &Bytes) -> u16 {
        u16::from_le_bytes([b[0], b[1]])
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn plan(
        s: &mut PumpScheduler,
        now: Instant,
        q: &mut VecDeque<Bytes>,
        active: bool,
    ) -> Vec<SlotAction> {
        let cell = std::cell::RefCell::new(std::mem::take(q));
        let actions = s.plan_tick(now, &mut || cell.borrow_mut().pop_front(), active, &|| {
            cell.borrow().len()
        });
        *q = cell.into_inner();
        actions
    }

    #[test]
    fn due_zero_no_actions() {
        let base = Instant::now();
        let mut s = PumpScheduler::new(base);
        let mut q = VecDeque::from([frame(1)]);
        assert!(plan(&mut s, base + ms(10), &mut q, false).is_empty());
        assert_eq!(q.len(), 1);
        assert_eq!(s.written, 0);
    }

    #[test]
    fn due_one_with_queued_frame_emits_tts_at_slot_time() {
        let base = Instant::now();
        let mut s = PumpScheduler::new(base);
        let mut q = VecDeque::from([frame(7)]);
        let actions = plan(&mut s, base + ms(20), &mut q, false);
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            SlotAction::Tts { frame, at } => {
                assert_eq!(frame_id(frame), 7);
                assert_eq!(*at, base + ms(20));
            }
            _ => panic!("expected tts"),
        }
        assert_eq!(s.written, 1);
    }

    #[test]
    fn due_ten_emits_four_and_keeps_the_anchor() {
        let base = Instant::now();
        let mut s = PumpScheduler::new(base);
        let mut q = VecDeque::new();
        let now = base + ms(200);
        let actions = plan(&mut s, now, &mut q, false);
        assert_eq!(actions.len(), 4);
        let times: Vec<Instant> = actions
            .iter()
            .map(|a| match a {
                SlotAction::Tts { at, .. } | SlotAction::Silence { at } => *at,
                SlotAction::TtsOnly { .. } => panic!("no debt without TTS"),
            })
            .collect();
        assert_eq!(
            times,
            vec![
                base + ms(140),
                base + ms(160),
                base + ms(180),
                base + ms(200)
            ]
        );
        assert_eq!(s.written, 10);
        assert_eq!(s.rebases, 1);
        assert_eq!(s.anchor, base);
    }

    #[test]
    fn one_second_stall_plans_the_newest_four_slots() {
        let base = Instant::now();
        let mut s = PumpScheduler::new(base);
        let mut q = VecDeque::new();
        let actions = plan(&mut s, base + ms(1000), &mut q, false);
        assert_eq!(actions.len(), 4);
        for (i, a) in actions.iter().enumerate() {
            match a {
                SlotAction::Silence { at } => assert_eq!(*at, base + ms(940 + 20 * i as u64)),
                _ => panic!("expected silence"),
            }
        }
        assert_eq!(s.written, 50);
        assert_eq!(s.rebases, 1);
        let mut q: VecDeque<Bytes> = (1..=3).map(frame).collect();
        let actions = plan(&mut s, base + ms(1020), &mut q, false);
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            SlotAction::Tts { frame, .. } => assert_eq!(frame_id(frame), 1),
            _ => panic!("expected tts"),
        }
        assert_eq!(q.len(), 2);
    }

    #[test]
    fn empty_queue_active_stream_skips_three_then_silence() {
        let base = Instant::now();
        let mut s = PumpScheduler::new(base);
        let mut q = VecDeque::new();
        let actions = plan(&mut s, base + ms(80), &mut q, true);
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            SlotAction::Silence { at } => assert_eq!(*at, base + ms(80)),
            _ => panic!("expected silence"),
        }
        assert_eq!(s.skipped, 3);
        assert_eq!(s.written, 4);
        assert_eq!(s.consecutive_skips, 0);
    }

    #[test]
    fn inactive_stream_writes_silence_immediately() {
        let base = Instant::now();
        let mut s = PumpScheduler::new(base);
        let mut q = VecDeque::new();
        let actions = plan(&mut s, base + ms(20), &mut q, false);
        assert!(matches!(actions.as_slice(), [SlotAction::Silence { .. }]));
        assert_eq!(s.skipped, 0);
    }

    #[test]
    fn queue_non_empty_last_tick_keeps_stream_active() {
        let base = Instant::now();
        let mut s = PumpScheduler::new(base);
        let mut q: VecDeque<Bytes> = (0..5).map(frame).collect();
        // Only one slot is due, so 4 frames stay queued: flag set for the next tick.
        let _ = plan(&mut s, base + ms(20), &mut q, false);
        assert!(s.queue_was_non_empty);
        q.clear();
        let actions = plan(&mut s, base + ms(40), &mut q, false);
        assert!(
            actions.is_empty(),
            "slot skipped while the stream is active"
        );
        assert_eq!(s.skipped, 1);
    }

    #[test]
    fn four_hundred_frames_all_come_out_once_in_order() {
        let base = Instant::now();
        let mut s = PumpScheduler::new(base);
        let mut q: VecDeque<Bytes> = (0..400u16).map(frame).collect();
        let mut out = Vec::new();
        let mut tick = 1u64;
        while out.len() < 400 && tick < 2_000 {
            let actions = plan(&mut s, base + ms(20 * tick), &mut q, true);
            assert!(actions.len() <= 4);
            for a in actions {
                if let SlotAction::Tts { frame, .. } | SlotAction::TtsOnly { frame } = a {
                    out.push(frame_id(&frame));
                }
            }
            tick += 1;
        }
        assert_eq!(out, (0..400u16).collect::<Vec<_>>());
        assert!(q.is_empty());
    }

    #[test]
    fn tts_queue_carry_frames_pieces_in_order_and_discard_clears() {
        let q = NativeTtsQueue::new();
        let mut pcm = Vec::new();
        for i in 0..3u16 {
            let mut f = vec![0u8; FRAME_BYTES];
            f[0..2].copy_from_slice(&i.to_le_bytes());
            pcm.extend_from_slice(&f);
        }
        let mut popped = Vec::new();
        for piece in pcm.chunks(1000) {
            q.push_pcm(piece);
            while let Some(f) = q.pop() {
                assert_eq!(f.len(), FRAME_BYTES);
                popped.push(frame_id(&f));
            }
        }
        assert_eq!(popped, vec![0, 1, 2]);
        assert!(q.last_enqueue().is_some());

        q.push_pcm(&vec![1u8; FRAME_BYTES * 2 + 500]);
        assert_eq!(q.len(), 2);
        assert_eq!(q.take_max_depth(), 2);
        assert_eq!(q.discard(), 2);
        assert_eq!(q.len(), 0);
        // Carry was cleared: 3340 bytes alone do not complete a frame.
        q.push_pcm(&vec![1u8; FRAME_BYTES - 500]);
        assert_eq!(q.len(), 0);
    }

    #[test]
    fn sum_pcm_saturates() {
        let a = 30_000i16.to_le_bytes();
        let b = 10_000i16.to_le_bytes();
        let out = sum_pcm(&a, &b);
        assert_eq!(i16::from_le_bytes([out[0], out[1]]), 32_767);
    }

    /// Ids of the TTS frames in `actions` (regular and extra).
    fn tts_ids(actions: &[SlotAction]) -> Vec<u16> {
        actions
            .iter()
            .filter_map(|a| match a {
                SlotAction::Tts { frame, .. } | SlotAction::TtsOnly { frame } => {
                    Some(frame_id(frame))
                }
                SlotAction::Silence { .. } => None,
            })
            .collect()
    }

    fn extras(actions: &[SlotAction]) -> usize {
        actions
            .iter()
            .filter(|a| matches!(a, SlotAction::TtsOnly { .. }))
            .count()
    }

    /// Pump and TTS producer on one fake clock. The producer makes one frame per slot and
    /// catches up fully once it runs, like the TTS drain.
    struct Sim {
        base: Instant,
        sched: PumpScheduler,
        seen: QueueSeen,
        queue: NativeTtsQueue,
        /// Current slot number and the ms since that slot began.
        slot: u64,
        phase: u64,
        /// First slot of the reply, its length and the frames produced so far.
        reply_from: u64,
        reply_len: u64,
        produced: u64,
        heard: Vec<u16>,
        written: u64,
    }

    impl Sim {
        fn new(reply_from: u64, reply_len: u64) -> Self {
            let base = Instant::now();
            Self {
                base,
                sched: PumpScheduler::new(base),
                seen: QueueSeen::default(),
                queue: NativeTtsQueue::new(),
                slot: 0,
                phase: 0,
                reply_from,
                reply_len,
                produced: 0,
                heard: Vec::new(),
                written: 0,
            }
        }

        fn now(&self) -> Instant {
            self.base + ms(self.elapsed_ms())
        }

        fn elapsed_ms(&self) -> u64 {
            20 * self.slot + self.phase
        }

        fn advance_ms(&mut self, n: u64) {
            let t = self.elapsed_ms() + n;
            (self.slot, self.phase) = (t / 20, t % 20);
        }

        fn push(&mut self, n: u64) {
            for _ in 0..n {
                self.queue.push_pcm(&frame(self.produced as u16));
                self.produced += 1;
            }
            if n > 0 {
                self.queue.lock().last_enqueue = Some(self.now());
            }
        }

        fn produce(&mut self) {
            let due = (self.slot + 1)
                .saturating_sub(self.reply_from)
                .min(self.reply_len);
            self.push(due.saturating_sub(self.produced));
        }

        fn pump(&mut self) -> Vec<SlotAction> {
            let now = self.now();
            let actions = plan_from_queue(&mut self.sched, &mut self.seen, &self.queue, now);
            self.heard.extend(tts_ids(&actions));
            self.written += actions.len() as u64;
            assert!(actions.len() <= 4, "burst of {}", actions.len());
            assert!(extras(&actions) <= 1, "more than one extra frame");
            assert!(
                self.written <= self.slot,
                "{} frames in {} slots",
                self.written,
                self.slot
            );
            actions
        }

        /// `slots` slots later both tasks run, the producer first.
        fn step(&mut self, slots: u64) -> Vec<SlotAction> {
            self.slot += slots;
            self.produce();
            self.pump()
        }

        /// Runs to the end of the reply; returns the slot in which its last frame was written.
        fn finish(&mut self) -> u64 {
            while (self.heard.len() as u64) < self.reply_len {
                self.step(1);
                assert!(self.slot < 5_000, "the reply never ends");
            }
            assert_eq!(
                self.heard,
                (0..self.reply_len as u16).collect::<Vec<_>>(),
                "every frame once and in order"
            );
            self.slot
        }
    }

    #[test]
    fn stall_debt_is_paid_back_one_frame_per_tick() {
        let mut sim = Sim::new(1, 200);
        sim.push(20); // the reply is 20 frames ahead of the pump
        sim.reply_from = 0;
        sim.produced = 20;
        // One new frame per slot keeps the depth constant.
        let feed = |sim: &mut Sim, slots: u64| {
            sim.slot += slots;
            sim.push(slots);
            sim.pump()
        };
        feed(&mut sim, 1);
        let depth = sim.queue.len();
        assert_eq!(depth, 20);
        assert_eq!(feed(&mut sim, 10).len(), 4);
        assert_eq!(sim.queue.len(), depth + 6);
        let mut ticks = 0;
        while sim.queue.len() > depth {
            let actions = feed(&mut sim, 1);
            ticks += 1;
            assert!(extras(&actions) <= 1);
            assert!(ticks <= 10, "depth {} after 10 ticks", sim.queue.len());
        }
        assert_eq!(sim.queue.len(), depth);
        // Paid: back to one frame per tick.
        for _ in 0..10 {
            assert_eq!(feed(&mut sim, 1).len(), 1);
        }
        assert_eq!(sim.queue.len(), depth);
        assert_eq!(
            sim.heard,
            (0..sim.heard.len() as u16).collect::<Vec<_>>(),
            "every frame once and in order"
        );
    }

    #[test]
    fn debt_is_recorded_when_the_queue_is_empty_on_the_stall_tick() {
        let mut sim = Sim::new(1, 100);
        for _ in 0..10 {
            sim.step(1);
        }
        assert_eq!(sim.queue.len(), 0, "a paced reply leaves no backlog");
        // The pump wakes first after the stall: nothing is queued yet.
        sim.slot += 10;
        assert!(tts_ids(&sim.pump()).is_empty());
        // The producer has caught up by the next tick.
        sim.step(1);
        let backlog = sim.queue.len();
        assert!(backlog >= 9, "backlog {backlog}");
        for _ in 0..10 {
            sim.step(1);
        }
        // One slot was written as silence, so one frame of delay stays.
        assert_eq!(sim.queue.len(), 1);
        assert_eq!(sim.finish(), 101);
    }

    #[test]
    fn three_stalls_end_no_later_than_one() {
        let end_after = |stalls: &[u64]| {
            let mut sim = Sim::new(1, 120);
            while sim.slot < 90 {
                let stalled = stalls.contains(&sim.slot);
                sim.step(if stalled { 10 } else { 1 });
            }
            sim.finish()
        };
        let one = end_after(&[20]);
        assert_eq!(one, end_after(&[]));
        assert_eq!(end_after(&[20, 40, 60]), one);
    }

    #[test]
    fn many_part_slot_stalls_do_not_add_up() {
        // The pump sleeps 20 ms after every tick; a stall makes one sleep 95 ms longer.
        const REPLY: u64 = 150; // 3 s
        let end_after = |stalls: u64| {
            let mut sim = Sim::new(1, REPLY);
            let (mut ticks, mut stalled) = (0u64, 0);
            while (sim.heard.len() as u64) < REPLY {
                ticks += 1;
                let stall = stalled < stalls && ticks % 2 == 0;
                stalled += u64::from(stall);
                sim.advance_ms(if stall { 115 } else { 20 });
                sim.produce();
                sim.pump();
                assert!(sim.slot < 5_000, "the reply never ends");
            }
            assert_eq!(stalled, stalls, "every stall lies inside the reply");
            assert_eq!(sim.heard, (0..REPLY as u16).collect::<Vec<_>>());
            sim.elapsed_ms()
        };
        let (without, with) = (end_after(0), end_after(20));
        assert_eq!(without, 20 * REPLY);
        assert!(
            with <= without + 40,
            "{with} ms, without stalls {without} ms"
        );
    }

    #[test]
    fn slot_times_stay_on_the_grid_after_a_part_slot_stall() {
        for tts in [false, true] {
            let mut sim = Sim::new(1, if tts { 1_000 } else { 0 });
            sim.step(1);
            let mut times = Vec::new();
            for gap in [115, 20, 20, 20] {
                sim.advance_ms(gap);
                sim.produce();
                for a in sim.pump() {
                    match a {
                        SlotAction::Tts { at, .. } | SlotAction::Silence { at } => {
                            times.push((at - sim.base).as_millis() as u64)
                        }
                        SlotAction::TtsOnly { .. } => {}
                    }
                }
            }
            assert_eq!(times, [60, 80, 100, 120, 140, 160, 180], "tts {tts}");
        }
    }

    #[test]
    fn an_ended_reply_closes_under_back_to_back_stalls() {
        let mut sim = Sim::new(1, 10);
        for _ in 0..10 {
            sim.step(1);
        }
        assert_eq!(sim.heard.len(), 10, "the reply has ended");
        for tick in 1..=12 {
            sim.advance_ms(120);
            let actions = sim.pump();
            if tick >= 2 {
                let silent = |a: &SlotAction| matches!(a, SlotAction::Silence { .. });
                assert_eq!(actions.len(), 4, "tick {tick}");
                assert!(actions.iter().all(silent), "tick {tick}");
                assert_eq!(sim.sched.owed, 0, "tick {tick}");
            }
        }
        // The next reply starts without the old one's debt.
        for tick in 0..10 {
            sim.advance_ms(20);
            if tick == 0 {
                sim.push(30);
            }
            let actions = sim.pump();
            assert_eq!((actions.len(), extras(&actions)), (1, 0), "tick {tick}");
        }
    }

    /// Ten stalls of 120 ms back to back inside a reply. After each stall the pump wakes first
    /// and the producer then writes `after_pump(stall, due)` of its `due` frames.
    fn end_after_back_to_back_stalls(after_pump: impl Fn(u64, u64) -> u64) -> (u64, u64) {
        let mut sim = Sim::new(1, 200);
        for _ in 0..20 {
            sim.step(1);
        }
        let mut silence = 0;
        for stall in 0..10 {
            sim.advance_ms(120);
            let actions = sim.pump();
            silence += (actions.len() - tts_ids(&actions).len()) as u64;
            let due = sim.slot.min(sim.reply_len) - sim.produced;
            sim.push(after_pump(stall, due));
        }
        (sim.finish(), silence)
    }

    #[test]
    fn a_reply_in_progress_keeps_its_debt_under_back_to_back_stalls() {
        // Only the slots written as silence stay as delay.
        let (end, silence) = end_after_back_to_back_stalls(|_, due| due);
        assert_eq!(silence, 1);
        assert_eq!(end, 200 + silence);
    }

    #[test]
    fn a_partial_catch_up_keeps_the_debt() {
        // The producer is cut off after 3 frames once, then catches up fully.
        let (end, silence) =
            end_after_back_to_back_stalls(|stall, due| if stall == 0 { 3 } else { due });
        assert_eq!(silence, 2);
        assert_eq!(end, 200 + silence);
    }

    #[test]
    fn two_empty_stall_ticks_in_a_row_end_the_debt() {
        // Known limit: this looks the same as an ended reply, so the delay of these stalls stays.
        let mut sim = Sim::new(1, 100);
        for _ in 0..10 {
            sim.step(1);
        }
        sim.advance_ms(120);
        assert!(tts_ids(&sim.pump()).is_empty());
        assert_eq!(sim.sched.owed, 5, "2 slots given up and 3 skipped");
        sim.advance_ms(120);
        assert!(tts_ids(&sim.pump()).is_empty());
        assert_eq!(sim.sched.owed, 0);
        // The drain catches up: every frame plays, one per tick, 12 slots late.
        while sim.heard.len() < 100 {
            assert_eq!(extras(&sim.step(1)), 0);
        }
        assert_eq!(sim.finish(), 112);
    }

    #[test]
    fn a_discarded_reply_leaves_no_debt_to_the_next() {
        // Slots between the barge-in and the first frame of the next reply.
        for gap in 1..=6 {
            let mut sim = Sim::new(1, 1_000);
            for _ in 0..10 {
                sim.step(1);
            }
            sim.step(10);
            assert_eq!(sim.sched.owed, 6);
            assert!(sim.queue.discard() > 0);
            for _ in 1..gap {
                sim.slot += 1;
                sim.pump();
            }
            // The next reply arrives in one piece: an extra frame would show at once.
            sim.slot += 1;
            sim.push(30);
            assert_eq!(sim.pump().len(), 1, "gap {gap}");
            for _ in 0..10 {
                sim.slot += 1;
                assert_eq!(sim.pump().len(), 1, "gap {gap}");
            }
        }
    }

    #[test]
    fn resume_forgets_the_debt() {
        let mut sim = Sim::new(1, 1_000);
        for _ in 0..10 {
            sim.step(1);
        }
        sim.step(10);
        assert_eq!(sim.sched.owed, 6);
        sim.slot += 25; // paused
        sim.produce();
        sim.sched.resume(sim.now());
        for _ in 0..20 {
            assert_eq!(sim.step(1).len(), 1);
        }
    }

    #[test]
    fn stall_without_tts_owes_nothing() {
        let mut sim = Sim::new(u64::MAX, 0);
        assert_eq!(sim.step(1).len(), 1);
        let actions = sim.step(10);
        assert_eq!(actions.len(), 4);
        for (i, a) in actions.iter().enumerate() {
            assert!(
                matches!(a, SlotAction::Silence { at } if *at == sim.base + ms(160 + 20 * i as u64))
            );
        }
        assert_eq!(sim.sched.owed, 0);
        assert_eq!(sim.sched.skipped, 0);
        // A reply that starts now is not late.
        sim.slot += 1;
        sim.push(30);
        assert_eq!(sim.pump().len(), 1);
        for _ in 0..10 {
            sim.slot += 1;
            assert_eq!(sim.pump().len(), 1);
        }
    }

    #[test]
    fn random_stalls_never_write_more_frames_than_slots() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for _ in 0..300 {
            let mut sim = Sim::new(1 + rnd(30), 50 + rnd(200));
            while (sim.heard.len() as u64) < sim.reply_len {
                sim.advance_ms(if rnd(6) == 0 { 20 + rnd(800) } else { 20 });
                // Either task can run first; the producer may miss a tick.
                match rnd(4) {
                    0 => {
                        sim.pump();
                        sim.produce();
                    }
                    1 => {
                        sim.pump();
                    }
                    _ => {
                        sim.produce();
                        sim.pump();
                    }
                }
                assert!(sim.slot < 20_000, "the reply never ends");
            }
            // `pump` checks frames <= slots, the burst and the extra frames on every tick.
            assert_eq!(sim.heard, (0..sim.reply_len as u16).collect::<Vec<_>>());
        }
    }

    fn tone(amplitude: i16) -> Bytes {
        Bytes::from(amplitude.to_le_bytes().repeat(FRAME_BYTES / 2))
    }

    /// A talker speaks while the listener's pump stalls for `stall_ms` and pays the reply back.
    /// Returns the talker frames each render carried, the stats and the number of extra frames.
    /// With `driver`, another listener on time keeps the media clock running during the stall.
    fn talker_during_payback(
        stall_ms: u64,
        driver: bool,
    ) -> (Vec<Vec<u64>>, node_webrtc_rust_mixer::SourceStats, usize) {
        const TOTAL: u64 = 120;
        let mut graph = MixGraph::new();
        graph.add_input("talker");
        graph.set_listener_sources("listener", &["talker".to_string()]);
        graph.set_listener_sources("driver", &["talker".to_string()]);
        let amp = |k: u64| 1_000 + 10 * k as i16;
        let table: std::collections::HashMap<u16, u64> = (0..TOTAL)
            .map(|k| {
                let panned = graph.pan_tts_frame(&Frame::new(tone(amp(k)), None), "listener");
                (frame_id(&panned.pcm), k)
            })
            .collect();
        // The reply's PCM is silence, so the output carries only the talker.
        let reply = Bytes::from(vec![0u8; FRAME_BYTES]);
        let mut sched = PumpScheduler::new(Instant::now());
        let base = sched.anchor;
        let mut q = VecDeque::new();
        let mut carried = Vec::new();
        let mut extra = 0;
        let mut next_tick = 20;
        for wall in 1..=20 * (TOTAL + 5) {
            let at = base + ms(wall);
            if wall % 20 == 13 {
                let k = wall / 20;
                if k < TOTAL {
                    graph.push_frame_at("talker", Frame::new(tone(amp(k)), None), at);
                }
                q.push_back(reply.clone());
            }
            if driver && wall % 20 == 17 {
                graph.render_output("driver", at);
            }
            if wall != next_tick {
                continue;
            }
            // The pump sleeps 20 ms after every tick; one sleep takes `stall_ms` longer.
            next_tick += if wall == 780 { 20 + stall_ms } else { 20 };
            for a in plan(&mut sched, at, &mut q, true) {
                match a {
                    SlotAction::Tts { frame, at } => {
                        let out = mix_slot(&mut graph, "listener", frame, at);
                        let mut ids: Vec<u64> = [&out[..2], &out[out.len() - 2..]]
                            .iter()
                            .filter_map(|s| table.get(&u16::from_le_bytes([s[0], s[1]])).copied())
                            .collect();
                        ids.dedup();
                        carried.push(ids);
                    }
                    SlotAction::TtsOnly { frame } => {
                        let out = tts_only(&graph, "listener", frame);
                        assert!(
                            out.iter().all(|b| *b == 0),
                            "talker audio in an extra frame"
                        );
                        extra += 1;
                    }
                    SlotAction::Silence { .. } => panic!("the reply is queued"),
                }
            }
        }
        (carried, graph.source_stats("talker").unwrap(), extra)
    }

    #[test]
    fn a_talker_is_heard_once_during_the_payback() {
        for (stall, driver) in [
            (95, true),
            (95, false),
            (180, true),
            (180, false),
            (215, true),
            (215, false),
            (580, true),
        ] {
            let (carried, stats, extra) = talker_during_payback(stall, driver);
            let case = format!("stall {stall} ms driver {driver}: {stats:?} {carried:?}");
            assert_eq!(extra as u64, (20 + stall) / 20 - 4, "{case}");
            let mut flat: Vec<u64> = carried.into_iter().flatten().collect();
            // Up to the last frame; after it the queue conceals (a counted repeat).
            let end = flat.iter().position(|&k| k == 119).expect("last frame");
            flat.truncate(end + 1);
            assert!(
                flat.windows(2).all(|w| w[0] < w[1]),
                "repeated tick, {case}"
            );
            assert_eq!(stats.listener_repeated, 0, "{case}");
            let unheard = flat[flat.len() - 1] - flat[0] + 1 - flat.len() as u64;
            assert_eq!(unheard, stats.listener_skipped, "{case}");
            assert_eq!(stats.listener_skipped > 0, stall == 580, "{case}");
        }
    }
}
