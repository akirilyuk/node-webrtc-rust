//! A relay conn whose sends go through a queue, so a caller that gives up does not cancel the TURN client's request.
//!
//! The published `turn` 0.17.4 asks the server for a permission (and later binds a channel, refreshes the permission and the
//! allocation) inside `send_to`. The agent bounds each send with a timeout of 100 ms and drops the future when it
//! passes, which cancels the request: with a TURN server further away than that, the permission is never recorded and
//! the relay never sends. [`QueuedRelayConn`] hands the datagram to one worker task that does the send, so the caller's
//! bound only limits the wait for room in the queue.
//!
//! The vendored `turn` (`third_party/turn`) keeps the permission request alive by itself. The queue is still needed: a
//! send that overlaps a channel bind waits for it inside the caller's future and would be dropped after 100 ms.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use util::Conn;

/// Datagrams that may wait for the worker.
pub(crate) const RELAY_QUEUE_LEN: usize = 256;

/// A datagram that waited longer than this is dropped, like one lost on the way. An allocation refresh plus a channel
/// bind block the worker for four round trips (1.2 s at 300 ms); ICE forgets its own request after 4 s.
pub(crate) const RELAY_QUEUE_MAX_AGE: Duration = Duration::from_secs(3);

/// One send may take this long: more than the 8 s in which the TURN client retransmits a request.
pub(crate) const RELAY_SEND_TIMEOUT: Duration = Duration::from_secs(10);

/// How long `close()` waits for the datagrams already queued to go out.
pub(crate) const RELAY_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);

/// How long closing the inner conn may take.
pub(crate) const RELAY_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

struct Queued {
    data: Vec<u8>,
    target: SocketAddr,
    queued_at: Instant,
    /// Room in the queue, given back when the worker takes the datagram.
    _room: OwnedSemaphorePermit,
}

/// A relay [`Conn`] that sends through a queue and one worker (see the module's docs).
pub(crate) struct QueuedRelayConn {
    inner: Arc<dyn Conn + Send + Sync>,
    /// One permit per free queue slot; closed by `close()`, which ends the waiters.
    room: Arc<Semaphore>,
    /// Taken by `close()`: the worker ends by itself once the sender is gone and the queue is empty.
    queue: Mutex<Option<mpsc::UnboundedSender<Queued>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
    close_timeout: Duration,
}

impl QueuedRelayConn {
    pub(crate) fn new(
        inner: Arc<dyn Conn + Send + Sync>,
        len: usize,
        max_age: Duration,
        send_timeout: Duration,
        close_timeout: Duration,
    ) -> Self {
        let (queue, mut queued) = mpsc::unbounded_channel::<Queued>();
        // The worker holds the inner conn, never the wrapper: dropping the wrapper must end it.
        let target_conn = Arc::clone(&inner);
        let worker = tokio::spawn(async move {
            while let Some(item) = queued.recv().await {
                let Queued {
                    data,
                    target,
                    queued_at,
                    _room,
                } = item;
                drop(_room);
                let waited = queued_at.elapsed();
                if waited > max_age {
                    log::debug!("relay send dropped after waiting {waited:?} in the queue");
                    continue;
                }
                match tokio::time::timeout(send_timeout, target_conn.send_to(&data, target)).await {
                    Ok(Ok(_)) => {}
                    Ok(Err(err)) => log::debug!("relay send to {target} failed: {err}"),
                    Err(_) => log::debug!("relay send to {target} stalled for {send_timeout:?}"),
                }
            }
        });
        Self {
            inner,
            room: Arc::new(Semaphore::new(len)),
            queue: Mutex::new(Some(queue)),
            worker: Mutex::new(Some(worker)),
            close_timeout,
        }
    }

    /// `inner` wrapped with the production limits.
    pub(crate) fn wrap(inner: Arc<dyn Conn + Send + Sync>) -> Arc<dyn Conn + Send + Sync> {
        Arc::new(Self::new(
            inner,
            RELAY_QUEUE_LEN,
            RELAY_QUEUE_MAX_AGE,
            RELAY_SEND_TIMEOUT,
            RELAY_CLOSE_TIMEOUT,
        ))
    }

    fn abort_worker(&self) {
        if let Some(handle) = self
            .worker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            handle.abort();
        }
    }

    fn closed_error() -> util::Error {
        util::Error::Other("relay conn is closed".into())
    }
}

impl Drop for QueuedRelayConn {
    fn drop(&mut self) {
        self.room.close();
        self.abort_worker();
    }
}

#[async_trait]
impl Conn for QueuedRelayConn {
    async fn connect(&self, addr: SocketAddr) -> util::Result<()> {
        self.inner.connect(addr).await
    }

    async fn recv(&self, buf: &mut [u8]) -> util::Result<usize> {
        self.inner.recv(buf).await
    }

    async fn recv_from(&self, buf: &mut [u8]) -> util::Result<(usize, SocketAddr)> {
        self.inner.recv_from(buf).await
    }

    async fn send(&self, buf: &[u8]) -> util::Result<usize> {
        self.inner.send(buf).await
    }

    /// Queues the datagram and returns; waits only while the queue is full. The send's result is logged, not returned.
    async fn send_to(&self, buf: &[u8], target: SocketAddr) -> util::Result<usize> {
        let room = Arc::clone(&self.room)
            .acquire_owned()
            .await
            .map_err(|_| Self::closed_error())?;
        self.queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .ok_or_else(Self::closed_error)?
            .send(Queued {
                data: buf.to_vec(),
                target,
                queued_at: Instant::now(),
                _room: room,
            })
            .map_err(|_| Self::closed_error())?;
        Ok(buf.len())
    }

    fn local_addr(&self) -> util::Result<SocketAddr> {
        self.inner.local_addr()
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        self.inner.remote_addr()
    }

    /// Accepts no new send (a caller waiting for room gets an error), gives the datagrams already queued up to
    /// `RELAY_DRAIN_TIMEOUT` to go out, then ends the worker.
    ///
    /// If this future is dropped during the drain, the worker still ends by itself: the queue's only sender is gone, so
    /// it stops after the datagrams left (each bounded by the age and send limits).
    async fn close(&self) -> util::Result<()> {
        self.room.close();
        drop(
            self.queue
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take(),
        );
        let worker = self
            .worker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(mut worker) = worker {
            if tokio::time::timeout(RELAY_DRAIN_TIMEOUT, &mut worker)
                .await
                .is_err()
            {
                worker.abort();
            }
        }
        match tokio::time::timeout(self.close_timeout, self.inner.close()).await {
            Ok(result) => result,
            Err(_) => Err(util::Error::Other(format!(
                "relay conn close stalled for {:?}",
                self.close_timeout
            ))),
        }
    }

    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self.inner.as_any()
    }
}
