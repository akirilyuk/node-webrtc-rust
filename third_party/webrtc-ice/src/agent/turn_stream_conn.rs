//! A TURN stream connection (TCP or TLS) whose writes put a whole frame on the stream, or none of it.
//!
//! `turn::stream::StreamConn` writes a frame with `write_all`. Dropping that future midway leaves part of a frame on
//! the stream, and a TURN server that reads the stream loses its framing for good. Callers do drop it: the agent bounds
//! each data write and each STUN write with a timeout. [`WholeWriteConn`] runs each write as its own task, so a caller
//! that gives up (or a bound that passes) leaves the task writing the rest of the frame. The next write waits for it,
//! so frames never overlap and at most one write is detached.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::Semaphore;
use tokio::task::AbortHandle;
use util::Conn;

/// How long a write to a TURN stream may take, the wait for the write before it included.
pub(crate) const TURN_STREAM_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// A [`Conn`] over a TURN stream that keeps its frames whole when a write is cancelled (see the module's docs).
pub(crate) struct WholeWriteConn {
    inner: Arc<dyn Conn + Send + Sync>,
    /// One permit: held by the write in flight, moved into its task.
    permit: Arc<Semaphore>,
    /// The write in flight, to end it when the stream is over.
    in_flight: Mutex<Option<AbortHandle>>,
    bound: Duration,
}

impl WholeWriteConn {
    pub(crate) fn new(inner: Arc<dyn Conn + Send + Sync>, bound: Duration) -> Self {
        Self {
            inner,
            permit: Arc::new(Semaphore::new(1)),
            in_flight: Mutex::new(None),
            bound,
        }
    }

    /// `inner` wrapped with the production bound.
    pub(crate) fn wrap(inner: Arc<dyn Conn + Send + Sync>) -> Arc<dyn Conn + Send + Sync> {
        Arc::new(Self::new(inner, TURN_STREAM_WRITE_TIMEOUT))
    }

    fn abort_in_flight(&self) {
        if let Some(handle) = self
            .in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            handle.abort();
        }
    }

    async fn write(&self, buf: &[u8], target: Option<SocketAddr>) -> util::Result<usize> {
        let work = async {
            let permit = Arc::clone(&self.permit)
                .acquire_owned()
                .await
                .map_err(|_| util::Error::Other("TURN stream is closed".into()))?;
            let data = buf.to_vec();
            let inner = Arc::clone(&self.inner);
            // Spawned and stored under one lock: a write that ends at once lets the next one start, and storing this
            // handle after that one's would leave the next write without an end.
            let task = {
                let mut in_flight = self
                    .in_flight
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if self.permit.is_closed() {
                    return Err(util::Error::Other("TURN stream is closed".into()));
                }
                let task = tokio::spawn(async move {
                    let result = match target {
                        Some(target) => inner.send_to(&data, target).await,
                        None => inner.send(&data).await,
                    };
                    drop(permit);
                    result
                });
                *in_flight = Some(task.abort_handle());
                task
            };
            match task.await {
                Ok(result) => result,
                Err(err) => Err(util::Error::Other(format!(
                    "TURN stream write ended: {err}"
                ))),
            }
        };
        match tokio::time::timeout(self.bound, work).await {
            Ok(result) => result,
            Err(_) => Err(util::Error::Other(format!(
                "TURN stream write stalled for {:?}",
                self.bound
            ))),
        }
    }
}

impl Drop for WholeWriteConn {
    fn drop(&mut self) {
        self.abort_in_flight();
    }
}

#[async_trait]
impl Conn for WholeWriteConn {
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
        self.write(buf, None).await
    }

    async fn send_to(&self, buf: &[u8], target: SocketAddr) -> util::Result<usize> {
        self.write(buf, Some(target)).await
    }

    fn local_addr(&self) -> util::Result<SocketAddr> {
        self.inner.local_addr()
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        self.inner.remote_addr()
    }

    /// The stream is over, so a write in flight no longer needs to finish its frame, and no write starts after this.
    async fn close(&self) -> util::Result<()> {
        self.permit.close();
        self.abort_in_flight();
        match tokio::time::timeout(self.bound, self.inner.close()).await {
            Ok(result) => result,
            Err(_) => Err(util::Error::Other(format!(
                "TURN stream close stalled for {:?}",
                self.bound
            ))),
        }
    }

    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}
