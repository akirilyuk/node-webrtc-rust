use std::collections::VecDeque;
use std::sync::atomic::Ordering;

use portable_atomic::{AtomicBool, AtomicUsize};
use tokio::sync::{Mutex, Semaphore};
use util::sync::RwLock;

use crate::chunk::chunk_payload_data::ChunkPayloadData;

// TODO: benchmark performance between multiple Atomic+Mutex vs one Mutex<PendingQueueInternal>

// Some tests push a lot of data before starting to process any data...
#[cfg(test)]
const QUEUE_BYTES_LIMIT: usize = 128 * 1024 * 1024;
/// Maximum size of the pending queue, in bytes.
#[cfg(not(test))]
const QUEUE_BYTES_LIMIT: usize = 128 * 1024;
/// Production queue size. Tests that need the production limits (and therefore the
/// production `append_large` threshold) install it with [`set_test_queue_bytes_limit`].
#[cfg(test)]
pub(crate) const PRODUCTION_QUEUE_BYTES_LIMIT: usize = 128 * 1024;

/// Total user data size, beyond which the packet will be split into chunks. The chunks will be
/// added to the pending queue one by one.
const fn append_large_threshold(bytes_limit: usize) -> usize {
    (bytes_limit * 2) / 3
}

#[cfg(test)]
thread_local! {
    static TEST_QUEUE_BYTES_LIMIT: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

/// Overrides the byte limit of every [`PendingQueue`] created afterwards on this thread
/// (`None` restores the test default). Lets an association test run with the production limit.
#[cfg(test)]
pub(crate) fn set_test_queue_bytes_limit(limit: Option<usize>) {
    TEST_QUEUE_BYTES_LIMIT.with(|l| l.set(limit));
}

#[cfg(test)]
fn queue_bytes_limit() -> usize {
    TEST_QUEUE_BYTES_LIMIT
        .with(|l| l.get())
        .unwrap_or(QUEUE_BYTES_LIMIT)
}

#[cfg(not(test))]
fn queue_bytes_limit() -> usize {
    QUEUE_BYTES_LIMIT
}

/// Test hook run in `append_large` right before it waits for the permits of the chunk at the
/// given index (after `index` chunks are already queued). Returning `true` parks the append
/// there forever, so a test can cancel the send at exactly that await.
#[cfg(test)]
pub(crate) struct AppendLargeWaitHook(pub(crate) Box<dyn Fn(usize) -> bool + Send + Sync>);

#[cfg(test)]
impl std::fmt::Debug for AppendLargeWaitHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AppendLargeWaitHook")
    }
}

/// Basic queue for either ordered or unordered chunks.
pub(crate) type PendingBaseQueue = VecDeque<ChunkPayloadData>;

/// A queue for both ordered and unordered chunks.
#[derive(Debug)]
pub(crate) struct PendingQueue {
    // These two fields limit appending bytes to the queue
    // This two step process is necessary because
    // A) We need backpressure which the semaphore applies by limiting the total amount of bytes via the permits
    // B) The chunks of one fragmented message need to be put in direct sequence into the queue which the lock guarantees
    //
    // The semaphore is not inside the lock because the permits need to be returned without needing a lock on the semaphore
    semaphore_lock: Mutex<()>,
    semaphore: Semaphore,

    unordered_queue: RwLock<PendingBaseQueue>,
    ordered_queue: RwLock<PendingBaseQueue>,
    queue_len: AtomicUsize,
    n_bytes: AtomicUsize,
    selected: AtomicBool,
    unordered_is_selected: AtomicBool,

    /// Messages of at least this many bytes are appended chunk by chunk (`append_large`).
    append_large_threshold: usize,
    /// Bytes queued without permits by a cancelled `append_large` (see [`AppendLargeGuard`]).
    /// `pop` repays this debt before it returns permits to the semaphore, so the queue never
    /// grants more than its limit once the debt is paid.
    permit_debt: AtomicUsize,

    #[cfg(test)]
    pub(crate) append_large_wait_hook: std::sync::Mutex<Option<AppendLargeWaitHook>>,
}

impl Default for PendingQueue {
    fn default() -> Self {
        PendingQueue::new()
    }
}

impl PendingQueue {
    pub(crate) fn new() -> Self {
        let bytes_limit = queue_bytes_limit();
        Self {
            semaphore_lock: Mutex::default(),
            semaphore: Semaphore::new(bytes_limit),
            unordered_queue: Default::default(),
            ordered_queue: Default::default(),
            queue_len: Default::default(),
            n_bytes: Default::default(),
            selected: Default::default(),
            unordered_is_selected: Default::default(),
            append_large_threshold: append_large_threshold(bytes_limit),
            permit_debt: Default::default(),
            #[cfg(test)]
            append_large_wait_hook: std::sync::Mutex::new(None),
        }
    }

    #[cfg(test)]
    pub(crate) async fn lock_for_test(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.semaphore_lock.lock().await
    }

    /// Queue a zero-byte reset marker in order with writes. Only claim the
    /// reset after the last await, so cancellation leaves it retryable.
    pub(crate) async fn push_reset(&self, stream_identifier: u16, handled: &AtomicBool) {
        let _sem_lock = self.semaphore_lock.lock().await;
        if handled.swap(true, Ordering::SeqCst) {
            return;
        }
        self.ordered_queue.write().push_back(ChunkPayloadData {
            stream_identifier,
            beginning_fragment: true,
            ending_fragment: true,
            ..Default::default()
        });
        self.queue_len.fetch_add(1, Ordering::SeqCst);
    }

    /// Appends a chunk to the back of the pending queue.
    pub(crate) async fn push(&self, c: ChunkPayloadData) {
        let user_data_len = c.user_data.len();

        {
            let _sem_lock = self.semaphore_lock.lock().await;
            let permits = self.semaphore.acquire_many(user_data_len as u32).await;
            // unwrap ok because we never close the semaphore unless we have dropped self
            permits.unwrap().forget();

            if c.unordered {
                let mut unordered_queue = self.unordered_queue.write();
                unordered_queue.push_back(c);
            } else {
                let mut ordered_queue = self.ordered_queue.write();
                ordered_queue.push_back(c);
            }
        }

        self.n_bytes.fetch_add(user_data_len, Ordering::SeqCst);
        self.queue_len.fetch_add(1, Ordering::SeqCst);
    }

    /// Appends chunks to the back of the pending queue.
    ///
    /// # Panics
    ///
    /// If it's a mix of unordered and ordered chunks.
    pub(crate) async fn append(&self, chunks: Vec<ChunkPayloadData>) {
        if chunks.is_empty() {
            return;
        }

        let total_user_data_len = chunks.iter().fold(0, |acc, c| acc + c.user_data.len());

        if total_user_data_len >= self.append_large_threshold {
            self.append_large(chunks).await
        } else {
            let _sem_lock = self.semaphore_lock.lock().await;
            let permits = self
                .semaphore
                .acquire_many(total_user_data_len as u32)
                .await;
            // unwrap ok because we never close the semaphore unless we have dropped self
            permits.unwrap().forget();
            self.append_unlimited(chunks, total_user_data_len);
        }
    }

    // If this is a very large message we append chunks one by one to allow progress while we are appending
    //
    // A message can be larger than the whole queue (`max_message_size` is negotiated by the peer
    // and may exceed the byte limit), so the permits for all chunks can not be acquired up front.
    // Instead the append is made cancellation-safe: if the future is dropped at an await after
    // the first chunk was queued, `AppendLargeGuard` queues the remaining chunks synchronously
    // (as permit debt). The ordered queue therefore holds either all fragments of the message or
    // none, and a beginning fragment can never wait for an ending fragment that will not come
    // (which would keep `selected` set and starve every other stream on the association).
    async fn append_large(&self, chunks: Vec<ChunkPayloadData>) {
        // lock this for the whole duration
        let _sem_lock = self.semaphore_lock.lock().await;

        // Declared after `_sem_lock`, so on cancellation it is dropped (and queues the rest)
        // while the lock is still held: no other append can interleave its chunks.
        let mut guard = AppendLargeGuard {
            queue: self,
            remaining: chunks.into(),
            queued: 0,
        };

        while let Some(user_data_len) = guard.remaining.front().map(|c| c.user_data.len()) {
            #[cfg(test)]
            self.run_append_large_wait_hook(guard.queued).await;

            let permits = self.semaphore.acquire_many(user_data_len as u32).await;
            // unwrap ok because we never close the semaphore unless we have dropped self
            permits.unwrap().forget();

            let chunk = guard
                .remaining
                .pop_front()
                .expect("front was checked above");
            self.push_back_acquired(chunk);
            guard.queued += 1;
        }
    }

    /// Queues one chunk whose permits are already accounted for.
    fn push_back_acquired(&self, chunk: ChunkPayloadData) {
        let user_data_len = chunk.user_data.len();
        if chunk.unordered {
            let mut unordered_queue = self.unordered_queue.write();
            unordered_queue.push_back(chunk);
        } else {
            let mut ordered_queue = self.ordered_queue.write();
            ordered_queue.push_back(chunk);
        }
        self.n_bytes.fetch_add(user_data_len, Ordering::SeqCst);
        self.queue_len.fetch_add(1, Ordering::SeqCst);
    }

    #[cfg(test)]
    async fn run_append_large_wait_hook(&self, chunk_index: usize) {
        let park = {
            let hook = self.append_large_wait_hook.lock().unwrap();
            hook.as_ref().is_some_and(|h| (h.0)(chunk_index))
        };
        if park {
            std::future::pending::<()>().await;
        }
    }

    /// Returns `n` permits to the semaphore, after first repaying permit debt left by a
    /// cancelled `append_large`.
    fn release_permits(&self, n: usize) {
        let mut give_back = n;
        let _ = self
            .permit_debt
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |debt| {
                let repay = debt.min(n);
                give_back = n - repay;
                Some(debt - repay)
            });
        if give_back > 0 {
            self.semaphore.add_permits(give_back);
        }
    }

    /// Assumes that A) enough permits have been acquired and forget from the semaphore and that the semaphore_lock is held
    fn append_unlimited(&self, chunks: Vec<ChunkPayloadData>, total_user_data_len: usize) {
        let chunks_len = chunks.len();
        let unordered = chunks
            .first()
            .expect("chunks to not be empty because of the above check")
            .unordered;
        if unordered {
            let mut unordered_queue = self.unordered_queue.write();
            assert!(
                chunks.iter().all(|c| c.unordered),
                "expected all chunks to be unordered"
            );
            unordered_queue.extend(chunks);
        } else {
            let mut ordered_queue = self.ordered_queue.write();
            assert!(
                chunks.iter().all(|c| !c.unordered),
                "expected all chunks to be ordered"
            );
            ordered_queue.extend(chunks);
        }

        self.n_bytes
            .fetch_add(total_user_data_len, Ordering::SeqCst);
        self.queue_len.fetch_add(chunks_len, Ordering::SeqCst);
    }

    pub(crate) fn peek(&self) -> Option<ChunkPayloadData> {
        if self.selected.load(Ordering::SeqCst) {
            if self.unordered_is_selected.load(Ordering::SeqCst) {
                let unordered_queue = self.unordered_queue.read();
                return unordered_queue.front().cloned();
            } else {
                let ordered_queue = self.ordered_queue.read();
                return ordered_queue.front().cloned();
            }
        }

        let c = {
            let unordered_queue = self.unordered_queue.read();
            unordered_queue.front().cloned()
        };

        if c.is_some() {
            return c;
        }

        let ordered_queue = self.ordered_queue.read();
        ordered_queue.front().cloned()
    }

    pub(crate) fn pop(
        &self,
        beginning_fragment: bool,
        unordered: bool,
    ) -> Option<ChunkPayloadData> {
        let popped = if self.selected.load(Ordering::SeqCst) {
            let popped = if self.unordered_is_selected.load(Ordering::SeqCst) {
                let mut unordered_queue = self.unordered_queue.write();
                unordered_queue.pop_front()
            } else {
                let mut ordered_queue = self.ordered_queue.write();
                ordered_queue.pop_front()
            };
            if let Some(p) = &popped {
                if p.ending_fragment {
                    self.selected.store(false, Ordering::SeqCst);
                }
            }
            popped
        } else {
            if !beginning_fragment {
                return None;
            }
            if unordered {
                let popped = {
                    let mut unordered_queue = self.unordered_queue.write();
                    unordered_queue.pop_front()
                };
                if let Some(p) = &popped {
                    if !p.ending_fragment {
                        self.selected.store(true, Ordering::SeqCst);
                        self.unordered_is_selected.store(true, Ordering::SeqCst);
                    }
                }
                popped
            } else {
                let popped = {
                    let mut ordered_queue = self.ordered_queue.write();
                    ordered_queue.pop_front()
                };
                if let Some(p) = &popped {
                    if !p.ending_fragment {
                        self.selected.store(true, Ordering::SeqCst);
                        self.unordered_is_selected.store(false, Ordering::SeqCst);
                    }
                }
                popped
            }
        };

        if let Some(p) = &popped {
            let user_data_len = p.user_data.len();
            self.n_bytes.fetch_sub(user_data_len, Ordering::SeqCst);
            self.queue_len.fetch_sub(1, Ordering::SeqCst);
            self.release_permits(user_data_len);
        }

        popped
    }

    pub(crate) fn get_num_bytes(&self) -> usize {
        self.n_bytes.load(Ordering::SeqCst)
    }

    pub(crate) fn len(&self) -> usize {
        self.queue_len.load(Ordering::SeqCst)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Keeps a large append all-or-nothing when its future is dropped (see `append_large`).
struct AppendLargeGuard<'a> {
    queue: &'a PendingQueue,
    remaining: VecDeque<ChunkPayloadData>,
    /// Chunks of this message already queued.
    queued: usize,
}

impl Drop for AppendLargeGuard<'_> {
    fn drop(&mut self) {
        if self.queued == 0 || self.remaining.is_empty() {
            // Nothing of this message is queued yet (all of it is dropped with the guard), or
            // all of it is queued.
            return;
        }
        let owed: usize = self.remaining.iter().map(|c| c.user_data.len()).sum();
        // Record the debt before the chunks become poppable, so `pop` repays it.
        self.queue.permit_debt.fetch_add(owed, Ordering::SeqCst);
        log::debug!(
            "append_large cancelled mid-message: queueing the last {} chunks ({owed} bytes) without permits",
            self.remaining.len()
        );
        for chunk in self.remaining.drain(..) {
            self.queue.push_back_acquired(chunk);
        }
    }
}
