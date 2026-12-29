//! Runs async calls of one object in the order they were made, even when the caller does not
//! await them. The turn is taken synchronously on the calling thread; the work runs later on the
//! tokio runtime, where two calls would otherwise race for the locks they need.

use std::future::Future;

use tokio::sync::oneshot;

/// The tail of the call queue of one object.
#[derive(Default)]
pub(crate) struct CallOrder {
    tail: std::sync::Mutex<Option<oneshot::Receiver<()>>>,
}

impl CallOrder {
    /// Takes the next turn. Call it on the calling thread, before the future is spawned.
    pub(crate) fn ticket(&self) -> CallTurn {
        let (done, next) = oneshot::channel();
        let prev = match self.tail.lock() {
            Ok(mut tail) => tail.replace(next),
            Err(poisoned) => poisoned.into_inner().replace(next),
        };
        CallTurn { prev, done }
    }
}

/// One turn in a [`CallOrder`]. Dropping it without running frees the turn for the next call.
pub(crate) struct CallTurn {
    prev: Option<oneshot::Receiver<()>>,
    done: oneshot::Sender<()>,
}

impl CallTurn {
    /// Waits for the previous turn, runs `call`, then frees this turn. A failed call, or a
    /// previous turn that was dropped, does not stop the later ones.
    pub(crate) async fn run<F: Future>(self, call: F) -> F::Output {
        if let Some(prev) = self.prev {
            // A dropped sender also ends the wait.
            let _ = prev.await;
        }
        let output = call.await;
        drop(self.done);
        output
    }
}
