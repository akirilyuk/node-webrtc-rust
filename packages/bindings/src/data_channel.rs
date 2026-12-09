//! RTCDataChannel NAPI bindings.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use napi::bindgen_prelude::*;
use napi::threadsafe_function::ThreadsafeFunctionCallMode;
use napi::JsFunction;
use napi::JsUnknown;
use napi_derive::napi;
use node_webrtc_rust_core::{
    debug_call, DataChannel, DataChannelMessage, DataChannelOptions, DataChannelState,
};
use tokio::sync::{mpsc, watch, Mutex};

use crate::config::{core_err, to_js_unknown};
use crate::events::{
    create_error_callback, create_event_callback, create_void_callback, wire_error_channel,
    wire_void_channel,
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
}

impl JsRTCDataChannel {
    pub(crate) fn new(inner: DataChannel) -> Self {
        Self {
            inner: Arc::new(inner),
            open_wired: Mutex::new(false),
            message_wired: Mutex::new(false),
            close_wired: Mutex::new(false),
            error_wired: Mutex::new(false),
            buffered_amount_low_wired: Mutex::new(false),
            message_gate: Arc::new(MessageDeliveryGate::new()),
        }
    }
}

#[napi]
impl JsRTCDataChannel {
    #[napi(getter)]
    pub fn label(&self) -> String {
        self.inner.label().to_string()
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

    #[napi]
    pub async fn send(&self, data: Either<String, Buffer>) -> Result<()> {
        match &data {
            Either::A(text) => debug_call!(
                "bindings::data_channel",
                "send",
                "label={}, text_bytes={}",
                self.inner.label(),
                text.len()
            ),
            Either::B(buffer) => debug_call!(
                "bindings::data_channel",
                "send",
                "label={}, binary_bytes={}",
                self.inner.label(),
                buffer.len()
            ),
        }
        match data {
            Either::A(text) => self.inner.send_text(&text).await.map_err(core_err),
            Either::B(buffer) => {
                let bytes = Bytes::copy_from_slice(buffer.as_ref());
                self.inner.send_binary(bytes).await.map_err(core_err)
            }
        }
    }

    #[napi]
    pub async fn close(&self) -> Result<()> {
        debug_call!(
            "bindings::data_channel",
            "close",
            "label={}",
            self.inner.label()
        );
        self.inner.close().await.map_err(core_err)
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
        wire_void_channel(rx, tsfn);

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
        wire_void_channel(rx, tsfn);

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
        napi::bindgen_prelude::spawn(async move {
            while let Some(message) = rx.recv().await {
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
        napi::bindgen_prelude::spawn(async move {
            while let Some(queued_before_close) = rx.recv().await {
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
        wire_error_channel(rx, tsfn);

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
