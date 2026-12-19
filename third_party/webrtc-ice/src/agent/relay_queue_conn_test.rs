//! `QueuedRelayConn` over a fake inner conn. Time is paused, so the waits cost nothing.

use std::sync::Mutex as StdMutex;

use async_trait::async_trait;
use util::Conn;

use super::relay_queue_conn::{
    QueuedRelayConn, RELAY_CLOSE_TIMEOUT, RELAY_DRAIN_TIMEOUT, RELAY_QUEUE_LEN,
    RELAY_QUEUE_MAX_AGE, RELAY_SEND_TIMEOUT,
};
use super::*;

/// How long the fake's send takes, by the datagram's first byte.
const SLOW: u8 = 1;
const SLOWER: u8 = 2;
const NEVER: u8 = 3;

#[derive(Default)]
struct FakeConn {
    sent: StdMutex<Vec<Vec<u8>>>,
    hang_on_close: AtomicBool,
}

use std::sync::atomic::AtomicBool;

#[async_trait]
impl Conn for FakeConn {
    async fn connect(&self, _addr: SocketAddr) -> std::result::Result<(), util::Error> {
        Ok(())
    }
    async fn recv(&self, _buf: &mut [u8]) -> std::result::Result<usize, util::Error> {
        std::future::pending().await
    }
    async fn recv_from(
        &self,
        _buf: &mut [u8],
    ) -> std::result::Result<(usize, SocketAddr), util::Error> {
        std::future::pending().await
    }
    async fn send(&self, buf: &[u8]) -> std::result::Result<usize, util::Error> {
        Ok(buf.len())
    }
    async fn send_to(
        &self,
        buf: &[u8],
        _target: SocketAddr,
    ) -> std::result::Result<usize, util::Error> {
        match buf[0] {
            SLOW => tokio::time::sleep(Duration::from_millis(1500)).await,
            SLOWER => tokio::time::sleep(Duration::from_secs(4)).await,
            NEVER => std::future::pending().await,
            0x7f => tokio::time::sleep(Duration::from_millis(300)).await,
            _ => {}
        }
        self.sent.lock().unwrap().push(buf.to_vec());
        Ok(buf.len())
    }
    fn local_addr(&self) -> std::result::Result<SocketAddr, util::Error> {
        Ok(SocketAddr::from(([127, 0, 0, 1], 1)))
    }
    fn remote_addr(&self) -> Option<SocketAddr> {
        None
    }
    async fn close(&self) -> std::result::Result<(), util::Error> {
        if self.hang_on_close.load(Ordering::SeqCst) {
            std::future::pending().await
        }
        Ok(())
    }
    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

fn target() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 2))
}

fn queued(fake: &Arc<FakeConn>) -> Arc<dyn Conn + Send + Sync> {
    QueuedRelayConn::wrap(Arc::clone(fake) as Arc<dyn Conn + Send + Sync>)
}

fn sent(fake: &FakeConn) -> Vec<u8> {
    fake.sent.lock().unwrap().iter().map(|d| d[0]).collect()
}

#[tokio::test(start_paused = true)]
async fn a_send_the_caller_gave_up_on_is_still_sent_once() {
    let fake = Arc::new(FakeConn::default());
    let conn = queued(&fake);
    // The inner send takes 300 ms; the caller's bound is 100 ms.
    let result = tokio::time::timeout(
        Duration::from_millis(100),
        conn.send_to(&[0x7f; 10], target()),
    )
    .await;
    assert_eq!(result.expect("queued within the bound").unwrap(), 10);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(sent(&fake), vec![0x7f], "sent once");
}

#[tokio::test(start_paused = true)]
async fn datagrams_go_out_in_order() {
    let fake = Arc::new(FakeConn::default());
    let conn = queued(&fake);
    for i in 10..20u8 {
        conn.send_to(&[i], target()).await.unwrap();
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(sent(&fake), (10..20u8).collect::<Vec<_>>());
}

#[tokio::test(start_paused = true)]
async fn a_full_queue_ends_the_callers_wait_and_close_returns() {
    let fake = Arc::new(FakeConn::default());
    let conn = queued(&fake);
    conn.send_to(&[NEVER], target()).await.unwrap();
    // The worker takes the first and sticks in it.
    tokio::time::sleep(Duration::from_millis(1)).await;
    for _ in 0..RELAY_QUEUE_LEN {
        conn.send_to(&[9], target()).await.unwrap();
    }
    let full = tokio::time::timeout(Duration::from_millis(100), conn.send_to(&[9], target())).await;
    assert!(full.is_err(), "the caller's own bound ends the wait");
    fake.hang_on_close.store(true, Ordering::SeqCst);
    let closed = tokio::time::timeout(Duration::from_secs(6), conn.close())
        .await
        .expect("close returns within 6 s");
    assert!(closed.is_err(), "the inner close stalled");
}

#[tokio::test(start_paused = true)]
async fn an_old_datagram_is_dropped_and_a_fresh_one_is_sent() {
    let fake = Arc::new(FakeConn::default());
    let conn = queued(&fake);
    // Waits 1.5 s behind a slow send: still sent.
    conn.send_to(&[SLOW], target()).await.unwrap();
    conn.send_to(&[0x20], target()).await.unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(sent(&fake), vec![SLOW, 0x20]);
    // Waits 4 s behind a slower one: dropped. One queued at 3.9 s waits 0.1 s: sent.
    conn.send_to(&[SLOWER], target()).await.unwrap();
    conn.send_to(&[0x21], target()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(3900)).await;
    conn.send_to(&[0x22], target()).await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(RELAY_QUEUE_MAX_AGE < Duration::from_secs(4));
    assert_eq!(sent(&fake), vec![SLOW, 0x20, SLOWER, 0x22]);
}

#[tokio::test(start_paused = true)]
async fn a_send_after_close_is_an_error() {
    let fake = Arc::new(FakeConn::default());
    let conn = queued(&fake);
    conn.close().await.unwrap();
    assert!(conn.send_to(&[1, 2, 3], target()).await.is_err());
}

#[tokio::test(start_paused = true)]
async fn a_caller_waiting_for_room_gets_an_error_when_close_comes() {
    let fake = Arc::new(FakeConn::default());
    let conn = queued(&fake);
    conn.send_to(&[NEVER], target()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1)).await;
    for _ in 0..RELAY_QUEUE_LEN {
        conn.send_to(&[9], target()).await.unwrap();
    }
    let waiter = {
        let conn = Arc::clone(&conn);
        tokio::spawn(async move { conn.send_to(&[9], target()).await })
    };
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert!(!waiter.is_finished(), "waits for room");
    conn.close().await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(1), waiter)
        .await
        .expect("the waiter ends")
        .unwrap();
    assert!(result.is_err(), "the waiter gets an error");
}

#[tokio::test(start_paused = true)]
async fn dropping_the_conn_ends_the_worker() {
    let fake = Arc::new(FakeConn::default());
    let conn = queued(&fake);
    conn.send_to(&[1], target()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert!(
        Arc::strong_count(&fake) > 1,
        "the conn and its worker hold the inner conn"
    );
    drop(conn);
    for _ in 0..10 {
        tokio::time::sleep(Duration::from_millis(1)).await;
        if Arc::strong_count(&fake) == 1 {
            return;
        }
    }
    panic!("the worker still holds the inner conn");
}

#[test]
fn the_limits_fit_together() {
    // Below ICE's 4 s request limit; above the 8 s of the TURN client's retransmits for a send.
    assert!(RELAY_QUEUE_MAX_AGE < Duration::from_secs(4));
    assert!(RELAY_SEND_TIMEOUT > Duration::from_secs(8));
    assert!(RELAY_CLOSE_TIMEOUT < Duration::from_secs(6));
}

#[tokio::test(start_paused = true)]
async fn close_sends_what_is_already_queued() {
    let fake = Arc::new(FakeConn::default());
    let conn = queued(&fake);
    conn.send_to(&[0x30], target()).await.unwrap();
    conn.send_to(&[0x31], target()).await.unwrap();
    conn.close().await.unwrap();
    assert_eq!(sent(&fake), vec![0x30, 0x31]);
    assert!(RELAY_DRAIN_TIMEOUT < RELAY_CLOSE_TIMEOUT);
}
