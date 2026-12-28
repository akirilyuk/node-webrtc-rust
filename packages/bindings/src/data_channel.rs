//! RTCDataChannel NAPI bindings.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use napi::bindgen_prelude::*;
use napi::threadsafe_function::ThreadsafeFunctionCallMode;
use napi::JsFunction;
use napi::JsObject;
use napi::JsUnknown;
use napi_derive::napi;
use node_webrtc_rust_core::{
    debug_call, CoreError, DataChannel, DataChannelMessage, DataChannelOptions, DataChannelState,
};
use tokio::sync::{mpsc, oneshot, watch, Mutex};

use crate::config::{core_err, to_js_unknown};
use crate::events::{
    create_error_callback, create_event_callback, create_void_callback, next_or_shutdown,
    wire_error_channel, wire_void_channel, EventsShutdown,
};

/// Upper bound on how long `onclose` waits for earlier messages to reach JS.
///
/// Messages are counted as delivered when their threadsafe-function call runs on the JS thread,
/// so the wait only outlasts this bound when the JS thread is stalled for that long or the
/// environment is tearing down. On timeout the close is delivered anyway and logged.
const CLOSE_AFTER_MESSAGES_BOUND: Duration = Duration::from_secs(30);

/// Orders a data channel's `onclose` after every `onmessage` received before the close.
///
/// Messages and the close reach JS through separate threadsafe functions. Node dispatches at
/// most 1000 queued calls of one threadsafe function per event-loop turn before it services the
/// next pending one, and the two forwarder tasks are scheduled independently, so without this
/// gate a close could run before messages that arrived ahead of it (`rt.dc-close-overtakes-message`).
/// The close forwarder records how many messages were queued when the close happened and waits
/// until that many have been handed to JS.
struct MessageDeliveryGate {
    queued: AtomicU64,
    delivered: watch::Sender<u64>,
}

impl MessageDeliveryGate {
    fn new() -> Self {
        Self {
            queued: AtomicU64::new(0),
            delivered: watch::Sender::new(0),
        }
    }

    fn mark_queued(&self) {
        self.queued.fetch_add(1, Ordering::SeqCst);
    }

    /// Counts a message as delivered (run on the JS thread) or dropped (never will be).
    fn mark_delivered(&self) {
        self.delivered.send_modify(|count| *count += 1);
    }

    fn queued(&self) -> u64 {
        self.queued.load(Ordering::SeqCst)
    }

    /// Waits until `target` messages were delivered. Returns false when the bound elapsed.
    async fn wait_delivered(&self, target: u64, bound: Duration) -> bool {
        let mut rx = self.delivered.subscribe();
        let reached = tokio::time::timeout(bound, rx.wait_for(|count| *count >= target)).await;
        reached.is_ok()
    }
}

/// Upper bound on how long `close()` waits for earlier `send()` calls to reach the native channel.
///
/// The wait covers the queued sends and the drain of the SCTP send buffer, so it only outlasts
/// this bound when the peer stops acknowledging. On timeout the close proceeds and is logged.
const CLOSE_AFTER_SENDS_BOUND: Duration = Duration::from_secs(5);
/// How often `close()` re-reads the send buffer while it waits for it to drain.
const CLOSE_DRAIN_POLL: Duration = Duration::from_millis(5);
/// How often a pending send or close re-reads whether the channel is still open. The bindings own
/// the channel's only `on_close` handler (it forwards to JS), so the state is polled instead.
const OPEN_STATE_POLL: Duration = Duration::from_millis(5);

enum SendPayload {
    Text(String),
    Binary(Bytes),
}

enum SendOp {
    Send {
        payload: SendPayload,
        done: oneshot::Sender<std::result::Result<(), CoreError>>,
    },
    /// Reached once every op queued before it has finished.
    Barrier { reached: oneshot::Sender<()> },
}

/// Runs a data channel's sends in call order, and orders `close()` after them.
///
/// Each NAPI async call runs as its own task, so two sends, or a send and a close, used to reach
/// the native channel in any order. A `session_close` sent right before `close()` was lost when
/// the close won (`rt.fire-and-forget-dependent-call`). Ops are queued synchronously on the JS
/// thread, in call order, and one worker hands them to the native channel one at a time.
struct SendQueue {
    tx: mpsc::UnboundedSender<SendOp>,
    /// Sends queued and not yet finished.
    pending: Arc<AtomicU64>,
    close_requested: AtomicBool,
}

impl SendQueue {
    fn new(inner: Arc<DataChannel>) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<SendOp>();
        let pending = Arc::new(AtomicU64::new(0));
        let worker_pending = Arc::clone(&pending);
        napi::bindgen_prelude::spawn(async move {
            while let Some(op) = rx.recv().await {
                match op {
                    SendOp::Send { payload, done } => {
                        let send = async {
                            match payload {
                                SendPayload::Text(text) => inner.send_text(&text).await,
                                SendPayload::Binary(bytes) => inner.send_binary(bytes).await,
                            }
                        };
                        let result = match inner.ready_state() {
                            // A native send on a dead association never returns: race it against
                            // the channel leaving open, and reject it then.
                            DataChannelState::Open => tokio::select! {
                                result = send => result,
                                () = wait_until_not_open(&inner) => Err(closed_for_send(inner.label())),
                            },
                            // Core rejects a send on a channel that is not open yet.
                            DataChannelState::Connecting => send.await,
                            // Every send queued behind a close is rejected without touching the
                            // native channel, so the queue drains at once.
                            DataChannelState::Closing | DataChannelState::Closed => {
                                Err(closed_for_send(inner.label()))
                            }
                        };
                        worker_pending.fetch_sub(1, Ordering::SeqCst);
                        let _ = done.send(result);
                    }
                    SendOp::Barrier { reached } => {
                        let _ = reached.send(());
                    }
                }
            }
        });
        Self {
            tx,
            pending,
            close_requested: AtomicBool::new(false),
        }
    }

    /// Queues a send. `None` when the channel was already closed by `close()`.
    fn enqueue_send(
        &self,
        payload: SendPayload,
    ) -> Option<oneshot::Receiver<std::result::Result<(), CoreError>>> {
        if self.close_requested.load(Ordering::SeqCst) {
            return None;
        }
        let (done, rx) = oneshot::channel();
        self.pending.fetch_add(1, Ordering::SeqCst);
        if self.tx.send(SendOp::Send { payload, done }).is_err() {
            self.pending.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(rx)
    }

    /// Marks the channel closed for new sends and queues a barrier behind every earlier send.
    fn enqueue_close(&self) -> oneshot::Receiver<()> {
        self.close_requested.store(true, Ordering::SeqCst);
        let (reached, rx) = oneshot::channel();
        let _ = self.tx.send(SendOp::Barrier { reached });
        rx
    }
}

/// Resolves once the channel is no longer open (closing, closed, or its transport died).
async fn wait_until_not_open(inner: &DataChannel) {
    while inner.ready_state() == DataChannelState::Open {
        tokio::time::sleep(OPEN_STATE_POLL).await;
    }
}

fn closed_for_send(label: &str) -> CoreError {
    CoreError::InvalidState(format!("data channel '{label}' is closed"))
}

/// WebRTC data channel exposed to JavaScript.
#[napi]
pub struct JsRTCDataChannel {
    inner: Arc<DataChannel>,
    open_wired: Mutex<bool>,
    message_wired: Mutex<bool>,
    close_wired: Mutex<bool>,
    error_wired: Mutex<bool>,
    buffered_amount_low_wired: Mutex<bool>,
    message_gate: Arc<MessageDeliveryGate>,
    send_queue: SendQueue,
    /// Triggered once this channel's close event reached JS, or when its peer connection
    /// closed. The event forwarders then release their ThreadsafeFunctions (see
    /// `EventsShutdown`).
    shutdown: EventsShutdown,
}

impl JsRTCDataChannel {
    pub(crate) fn new(inner: DataChannel, peer_shutdown: &EventsShutdown) -> Self {
        let inner = Arc::new(inner);
        let send_queue = SendQueue::new(Arc::clone(&inner));
        Self {
            inner,
            open_wired: Mutex::new(false),
            message_wired: Mutex::new(false),
            close_wired: Mutex::new(false),
            error_wired: Mutex::new(false),
            buffered_amount_low_wired: Mutex::new(false),
            message_gate: Arc::new(MessageDeliveryGate::new()),
            send_queue,
            shutdown: peer_shutdown.child(),
        }
    }
}

#[napi]
impl JsRTCDataChannel {
    #[napi(getter)]
    pub fn label(&self) -> String {
        self.inner.label().to_string()
    }

    /// Sub-protocol of the channel; empty when none was set.
    #[napi(getter)]
    pub fn protocol(&self) -> String {
        self.inner.protocol().to_string()
    }

    #[napi(getter)]
    pub fn id(&self) -> u16 {
        self.inner.id()
    }

    #[napi(getter)]
    pub fn ready_state(&self) -> String {
        match self.inner.ready_state() {
            DataChannelState::Connecting => "connecting".to_string(),
            DataChannelState::Open => "open".to_string(),
            DataChannelState::Closing => "closing".to_string(),
            DataChannelState::Closed => "closed".to_string(),
        }
    }

    #[napi]
    pub async fn buffered_amount(&self) -> Result<u32> {
        Ok(self.inner.buffered_amount().await as u32)
    }

    /// Sends a message. Sends reach the native channel in call order.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn send(&self, env: Env, data: Either<String, Buffer>) -> Result<JsObject> {
        let payload = match data {
            Either::A(text) => {
                debug_call!(
                    "bindings::data_channel",
                    "send",
                    "label={}, text_bytes={}",
                    self.inner.label(),
                    text.len()
                );
                SendPayload::Text(text)
            }
            Either::B(buffer) => {
                debug_call!(
                    "bindings::data_channel",
                    "send",
                    "label={}, binary_bytes={}",
                    self.inner.label(),
                    buffer.len()
                );
                SendPayload::Binary(Bytes::copy_from_slice(buffer.as_ref()))
            }
        };
        let label = self.inner.label().to_string();
        let queued = self.send_queue.enqueue_send(payload);
        env.execute_tokio_future(
            async move {
                let Some(done) = queued else {
                    return Err(core_err(closed_for_send(&label)));
                };
                match done.await {
                    Ok(result) => result.map_err(core_err),
                    Err(_) => Err(core_err(closed_for_send(&label))),
                }
            },
            |env, ()| env.get_undefined(),
        )
    }

    /// Closes the channel after every earlier `send()` reached the native channel (bounded).
    #[napi(ts_return_type = "Promise<void>")]
    pub fn close(&self, env: Env) -> Result<JsObject> {
        debug_call!(
            "bindings::data_channel",
            "close",
            "label={}",
            self.inner.label()
        );
        let barrier = self.send_queue.enqueue_close();
        let pending = Arc::clone(&self.send_queue.pending);
        let inner = Arc::clone(&self.inner);
        env.execute_tokio_future(
            async move {
                let started = Instant::now();
                // Closing resets the SCTP stream, which drops data the peer has not acknowledged,
                // so the close also waits for the send buffer to drain. One bound covers both.
                // Last buffered amount the drain read, for the timeout notice. The notice never
                // reads it again: on a dead transport that read can block.
                let last_buffered = AtomicU64::new(0);
                let drained = tokio::time::timeout(CLOSE_AFTER_SENDS_BOUND, async {
                    // A channel that is no longer open cannot deliver anything: stop waiting.
                    // This is not a timeout, so no notice.
                    tokio::select! {
                        _ = barrier => {}
                        () = wait_until_not_open(&inner) => return,
                    }
                    // Only an open channel can still deliver its buffer. A channel the peer or
                    // the peer connection already closed goes straight to the core close.
                    while inner.ready_state() == DataChannelState::Open {
                        let buffered = inner.buffered_amount().await;
                        last_buffered.store(buffered as u64, Ordering::SeqCst);
                        if buffered == 0 {
                            break;
                        }
                        tokio::time::sleep(CLOSE_DRAIN_POLL).await;
                    }
                })
                .await
                .is_ok();
                if !drained {
                    // Same shape as the close-after-messages notice: stderr is always on
                    // (container logs), `log::warn!` reaches the opt-in native trace.
                    let notice = format!(
                        "data channel {}: close proceeding before {} earlier sends finished, {} bytes buffered (waitedMs={})",
                        inner.label(),
                        pending.load(Ordering::SeqCst),
                        last_buffered.load(Ordering::SeqCst),
                        started.elapsed().as_millis()
                    );
                    eprintln!("{notice}");
                    log::warn!("{notice}");
                }
                match inner.close().await {
                    // Core already logged the timeout with waitedMs; the channel is being torn
                    // down either way, so the JS close resolves as it does on a teardown error.
                    Err(CoreError::DataChannelCloseTimeout { .. }) => Ok(()),
                    other => other.map_err(core_err),
                }
            },
            |env, ()| env.get_undefined(),
        )
    }

    #[napi]
    pub fn set_buffered_amount_low_threshold(&self, threshold: u32) {
        debug_call!(
            "bindings::data_channel",
            "set_buffered_amount_low_threshold",
            "label={}, threshold={}",
            self.inner.label(),
            threshold
        );
        self.inner
            .set_buffered_amount_low_threshold(threshold as usize);
    }

    #[napi]
    pub fn set_on_buffered_amount_low(&self, env: Env, callback: JsFunction) -> Result<()> {
        debug_call!(
            "bindings::data_channel",
            "set_on_buffered_amount_low",
            "label={}",
            self.inner.label()
        );
        let mut wired = self.buffered_amount_low_wired.blocking_lock();
        if *wired {
            return Ok(());
        }
        *wired = true;

        let (tx, rx) = mpsc::unbounded_channel();
        let tsfn = create_void_callback(&env, callback)?;
        wire_void_channel(rx, tsfn, self.shutdown.clone());

        let inner = Arc::clone(&self.inner);
        inner.on_buffered_amount_low(move || {
            let _ = tx.send(());
        });

        Ok(())
    }

    #[napi]
    pub fn set_on_open(&self, env: Env, callback: JsFunction) -> Result<()> {
        debug_call!(
            "bindings::data_channel",
            "set_on_open",
            "label={}",
            self.inner.label()
        );
        let mut wired = self.open_wired.blocking_lock();
        if *wired {
            return Ok(());
        }
        *wired = true;

        let (tx, rx) = mpsc::unbounded_channel();
        let tsfn = create_void_callback(&env, callback)?;
        wire_void_channel(rx, tsfn, self.shutdown.clone());

        let inner = Arc::clone(&self.inner);
        inner.on_open(move || {
            let _ = tx.send(());
        });

        Ok(())
    }

    #[napi]
    pub fn set_on_message(&self, env: Env, callback: JsFunction) -> Result<()> {
        debug_call!(
            "bindings::data_channel",
            "set_on_message",
            "label={}",
            self.inner.label()
        );
        let mut wired = self.message_wired.blocking_lock();
        if *wired {
            return Ok(());
        }
        *wired = true;

        let (tx, mut rx) = mpsc::unbounded_channel::<DataChannelMessage>();
        let js_gate = Arc::clone(&self.message_gate);
        let tsfn = create_event_callback(&env, callback, move |ctx| -> Result<Vec<JsUnknown>> {
            // Runs on the JS thread right before the JS callback; a close waiting on this count
            // is dispatched in a later call, so it cannot run ahead of this message.
            js_gate.mark_delivered();
            let message: DataChannelMessage = ctx.value;
            if message.is_string {
                let text = std::str::from_utf8(&message.data).map_err(|err| {
                    Error::from_reason(format!("invalid UTF-8 in data channel message: {err}"))
                })?;
                to_js_unknown(&ctx.env, ctx.env.create_string(text)?).map(|value| vec![value])
            } else {
                // Move webrtc-rs Bytes into a Node Buffer; use `.into()` to avoid napi `into_vec` name clash.
                let vec: Vec<u8> = message.data.into();
                let buffer = Buffer::from(vec);
                to_js_unknown(&ctx.env, buffer).map(|value| vec![value])
            }
        })?;
        let forward_gate = Arc::clone(&self.message_gate);
        let shutdown = self.shutdown.clone();
        napi::bindgen_prelude::spawn(async move {
            while let Some(message) = next_or_shutdown(&mut rx, &shutdown).await {
                if tsfn.call(Ok(message), ThreadsafeFunctionCallMode::NonBlocking) != Status::Ok {
                    // The JS side will never see it; do not let a close wait for it.
                    forward_gate.mark_delivered();
                }
            }
        });

        let inner = Arc::clone(&self.inner);
        let queue_gate = Arc::clone(&self.message_gate);
        inner.on_message(move |message| {
            queue_gate.mark_queued();
            if tx.send(message).is_err() {
                queue_gate.mark_delivered();
            }
        });

        Ok(())
    }

    #[napi]
    pub fn set_on_close(&self, env: Env, callback: JsFunction) -> Result<()> {
        debug_call!(
            "bindings::data_channel",
            "set_on_close",
            "label={}",
            self.inner.label()
        );
        let mut wired = self.close_wired.blocking_lock();
        if *wired {
            return Ok(());
        }
        *wired = true;

        // Each close carries the number of messages queued before it; the forwarder delivers
        // the close only after that many messages reached JS.
        let (tx, mut rx) = mpsc::unbounded_channel::<u64>();
        let tsfn = create_void_callback(&env, callback)?;
        let gate = Arc::clone(&self.message_gate);
        let label = self.inner.label().to_string();
        let shutdown = self.shutdown.clone();
        napi::bindgen_prelude::spawn(async move {
            while let Some(queued_before_close) = next_or_shutdown(&mut rx, &shutdown).await {
                if !gate
                    .wait_delivered(queued_before_close, CLOSE_AFTER_MESSAGES_BOUND)
                    .await
                {
                    // Same shape as the core ICE notices: stderr is always on (container logs),
                    // `log::warn!` reaches the opt-in native trace.
                    let notice = format!(
                        "data channel {label}: close delivered before {} earlier messages reached JS (waitedMs={})",
                        queued_before_close.saturating_sub(*gate.delivered.borrow()),
                        CLOSE_AFTER_MESSAGES_BOUND.as_millis()
                    );
                    eprintln!("{notice}");
                    log::warn!("{notice}");
                }
                let _ = tsfn.call(Ok(()), ThreadsafeFunctionCallMode::NonBlocking);
                // A closed channel emits nothing more: release every forwarder of it.
                shutdown.trigger();
            }
        });

        let inner = Arc::clone(&self.inner);
        let close_gate = Arc::clone(&self.message_gate);
        inner.on_close(move || {
            let _ = tx.send(close_gate.queued());
        });

        Ok(())
    }

    #[napi]
    pub fn set_on_error(&self, env: Env, callback: JsFunction) -> Result<()> {
        debug_call!(
            "bindings::data_channel",
            "set_on_error",
            "label={}",
            self.inner.label()
        );
        let mut wired = self.error_wired.blocking_lock();
        if *wired {
            return Ok(());
        }
        *wired = true;

        let (tx, rx) = mpsc::unbounded_channel();
        let tsfn = create_error_callback(&env, callback)?;
        wire_error_channel(rx, tsfn, self.shutdown.clone());

        let inner = Arc::clone(&self.inner);
        inner.on_error(move |err| {
            let _ = tx.send(err.to_string());
        });

        Ok(())
    }
}

/// Options for creating a data channel from JavaScript.
#[napi(object)]
#[derive(Debug, Clone, Default)]
pub struct JsRTCDataChannelInit {
    pub ordered: Option<bool>,
    pub max_packet_life_time: Option<u16>,
    pub max_retransmits: Option<u16>,
    pub protocol: Option<String>,
    pub negotiated: Option<u16>,
}

impl From<JsRTCDataChannelInit> for DataChannelOptions {
    fn from(value: JsRTCDataChannelInit) -> Self {
        Self {
            ordered: value.ordered,
            max_packet_life_time: value.max_packet_life_time,
            max_retransmits: value.max_retransmits,
            protocol: value.protocol,
            negotiated: value.negotiated,
        }
    }
}
