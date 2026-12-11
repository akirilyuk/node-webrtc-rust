//! Helpers for wiring core mpsc channels to NAPI ThreadsafeFunctions.

use napi::bindgen_prelude::*;
use napi::threadsafe_function::{
    ThreadSafeCallContext, ThreadsafeFunction, ThreadsafeFunctionCallMode,
};
use napi::JsFunction;
use napi::JsUnknown;
use std::sync::Arc;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::watch;

/// End of an object's event delivery (peer connection closed, data channel closed).
///
/// A ThreadsafeFunction is referenced: while one exists, Node's event loop stays alive. The
/// forwarders below own their ThreadsafeFunction and used to end only when the core dropped the
/// event sender, which a closed peer connection never does (webrtc-rs keeps its handlers). So a
/// closed connection kept the process alive forever. Once this is triggered, each forwarder
/// delivers what is already queued, stops, and drops (releases) its ThreadsafeFunction.
#[derive(Clone)]
pub struct EventsShutdown {
    tx: Arc<watch::Sender<bool>>,
}

impl Default for EventsShutdown {
    fn default() -> Self {
        Self::new()
    }
}

impl EventsShutdown {
    pub fn new() -> Self {
        let (tx, _rx) = watch::channel(false);
        Self { tx: Arc::new(tx) }
    }

    /// A shutdown that is triggered on its own or when `self` is triggered.
    pub fn child(&self) -> Self {
        let child = Self::new();
        let parent = self.clone();
        let linked = child.clone();
        spawn(async move {
            tokio::select! {
                () = parent.triggered() => linked.trigger(),
                () = linked.triggered() => {}
            }
        });
        child
    }

    pub fn trigger(&self) {
        self.tx.send_replace(true);
    }

    pub fn is_triggered(&self) -> bool {
        *self.tx.borrow()
    }

    pub async fn triggered(&self) {
        let mut rx = self.tx.subscribe();
        let _ = rx.wait_for(|done| *done).await;
    }
}

/// Next event to forward, or `None` once the sender is gone or `shutdown` was triggered and
/// every event queued before it has been returned. Queued events always win over the shutdown.
pub async fn next_or_shutdown<T>(
    rx: &mut UnboundedReceiver<T>,
    shutdown: &EventsShutdown,
) -> Option<T> {
    if !shutdown.is_triggered() {
        tokio::select! {
            biased;
            value = rx.recv() => return value,
            () = shutdown.triggered() => {}
        }
    }
    rx.close();
    rx.try_recv().ok()
}

/// Spawns a Tokio task that reads from an mpsc channel and invokes a ThreadsafeFunction until
/// the channel ends or `shutdown` is triggered.
pub fn wire_event_channel<T>(
    mut rx: UnboundedReceiver<T>,
    tsfn: ThreadsafeFunction<T>,
    shutdown: EventsShutdown,
) where
    T: Send + 'static,
{
    spawn(async move {
        while let Some(value) = next_or_shutdown(&mut rx, &shutdown).await {
            let _ = tsfn.call(Ok(value), ThreadsafeFunctionCallMode::NonBlocking);
        }
    });
}

/// Creates a ThreadsafeFunction that forwards mapped values to a JS callback.
pub fn create_event_callback<T, V, F>(
    env: &Env,
    callback: JsFunction,
    callback_fn: F,
) -> Result<ThreadsafeFunction<T>>
where
    T: Send + 'static,
    V: ToNapiValue,
    F: 'static + Send + FnMut(ThreadSafeCallContext<T>) -> Result<Vec<V>>,
{
    env.create_threadsafe_function(&callback, 0, callback_fn)
}

/// Creates a ThreadsafeFunction for callbacks with no arguments.
pub fn create_void_callback(env: &Env, callback: JsFunction) -> Result<ThreadsafeFunction<()>> {
    env.create_threadsafe_function(
        &callback,
        0,
        |_ctx: ThreadSafeCallContext<()>| -> Result<Vec<JsUnknown>> { Ok(vec![]) },
    )
}

/// Creates a ThreadsafeFunction for error-only callbacks.
pub fn create_error_callback(
    env: &Env,
    callback: JsFunction,
) -> Result<ThreadsafeFunction<String>> {
    env.create_threadsafe_function(&callback, 0, |ctx: ThreadSafeCallContext<String>| {
        Ok(vec![ctx.env.create_string(ctx.value.as_str())?])
    })
}

/// Spawns a Tokio task for void ThreadsafeFunction invocations.
pub fn wire_void_channel(
    mut rx: UnboundedReceiver<()>,
    tsfn: ThreadsafeFunction<()>,
    shutdown: EventsShutdown,
) {
    spawn(async move {
        while next_or_shutdown(&mut rx, &shutdown).await.is_some() {
            let _ = tsfn.call(Ok(()), ThreadsafeFunctionCallMode::NonBlocking);
        }
    });
}

/// Spawns a Tokio task for error ThreadsafeFunction invocations.
pub fn wire_error_channel(
    mut rx: UnboundedReceiver<String>,
    tsfn: ThreadsafeFunction<String>,
    shutdown: EventsShutdown,
) {
    spawn(async move {
        while let Some(message) = next_or_shutdown(&mut rx, &shutdown).await {
            let _ = tsfn.call(Ok(message), ThreadsafeFunctionCallMode::NonBlocking);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn next_or_shutdown_delivers_queued_events_in_order_then_ends() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let shutdown = EventsShutdown::new();
        for value in 1..=3 {
            tx.send(value).unwrap();
        }
        shutdown.trigger();
        assert_eq!(next_or_shutdown(&mut rx, &shutdown).await, Some(1));
        assert_eq!(next_or_shutdown(&mut rx, &shutdown).await, Some(2));
        assert_eq!(next_or_shutdown(&mut rx, &shutdown).await, Some(3));
        assert_eq!(next_or_shutdown(&mut rx, &shutdown).await, None);
        // The sender is still alive: the end came from the shutdown, and later sends fail.
        assert!(tx.send(4).is_err());
    }

    #[tokio::test]
    async fn next_or_shutdown_ends_on_shutdown_without_waiting_for_the_sender() {
        let (tx, mut rx) = mpsc::unbounded_channel::<u32>();
        let shutdown = EventsShutdown::new();
        let waiter = shutdown.clone();
        let next = tokio::spawn(async move { next_or_shutdown(&mut rx, &waiter).await });
        tokio::task::yield_now().await;
        shutdown.trigger();
        let result = tokio::time::timeout(Duration::from_secs(5), next)
            .await
            .expect("next_or_shutdown waited for the sender to drop")
            .unwrap();
        assert_eq!(result, None);
        drop(tx);
    }
}
