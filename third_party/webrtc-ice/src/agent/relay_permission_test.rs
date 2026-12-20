//! A TURN request that gets no answer must not count as answered. `turn` 0.17.4 ignores the error of a request
//! whose retransmits failed (`TransactionResult::err`): the relay conn records an unanswered CreatePermission as
//! granted, and treats an unanswered ChannelBind as an unexpected response, which leaves the binding `Failed` for
//! good. The first datagrams are then lost (the server drops Send indications without a permission); when the
//! ChannelBind went unanswered too, nothing is ever sent as ChannelData and the peer stays unreachable until the
//! next permission refresh (https://github.com/webrtc-rs/webrtc/issues/1012, fixed by #1013).
//! The relay conn here is wrapped in the `QueuedRelayConn` that gathering uses, because its worker may keep a send
//! going for longer than the client's retransmits.

use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Instant as StdInstant;

use async_trait::async_trait;
use tokio::net::UdpSocket;
use util::Conn;

use super::agent_gather_turn_stream_test::turn_server_on;
use super::relay_queue_conn::QueuedRelayConn;
use super::*;

/// STUN methods, request class, as the first two bytes of a message.
const CREATE_PERMISSION_REQUEST: u16 = 0x0008;
const CHANNEL_BIND_REQUEST: u16 = 0x0009;

/// `Fault::stage`.
const NOT_ARMED: u8 = 0;
const SWALLOW_FIRST: u8 = 1;
const FAIL_RETRANSMIT: u8 = 2;
const NORMAL: u8 = 3;

/// What happens to the datagrams of one request type: once armed, the first is swallowed (the write succeeds,
/// nothing is sent), the write of its first retransmission fails, and then all pass.
struct Fault {
    typ: u16,
    stage: AtomicU8,
}

impl Fault {
    fn new(typ: u16) -> Self {
        Self {
            typ,
            stage: AtomicU8::new(NOT_ARMED),
        }
    }

    fn arm(&self) {
        self.stage.store(SWALLOW_FIRST, Ordering::SeqCst);
    }

    fn injected(&self) -> bool {
        self.stage.load(Ordering::SeqCst) == NORMAL
    }

    fn intercept(&self, buf: &[u8]) -> Option<std::result::Result<usize, util::Error>> {
        if buf.len() < 20 || u16::from_be_bytes([buf[0], buf[1]]) != self.typ {
            return None;
        }
        match self.stage.load(Ordering::SeqCst) {
            SWALLOW_FIRST => {
                self.stage.store(FAIL_RETRANSMIT, Ordering::SeqCst);
                Some(Ok(buf.len()))
            }
            FAIL_RETRANSMIT => {
                self.stage.store(NORMAL, Ordering::SeqCst);
                Some(Err(util::Error::Other("injected write failure".to_owned())))
            }
            _ => None,
        }
    }
}

/// The client's socket, with the faults above and an optional outage: from the first CreatePermission request on,
/// nothing is sent and everything received is discarded for `outage`.
pub(super) struct FaultyConn {
    inner: UdpSocket,
    faults: Vec<Fault>,
    outage: Duration,
    outage_ends: std::sync::Mutex<Option<StdInstant>>,
}

impl FaultyConn {
    pub(super) async fn new(faults: &[u16], outage: Duration) -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            inner: UdpSocket::bind("127.0.0.1:0").await?,
            faults: faults.iter().map(|t| Fault::new(*t)).collect(),
            outage,
            outage_ends: std::sync::Mutex::new(None),
        }))
    }

    pub(super) fn arm(&self) {
        self.faults.iter().for_each(Fault::arm);
    }

    pub(super) fn all_injected(&self) -> bool {
        self.faults.iter().all(Fault::injected)
    }

    /// When the outage ends, once it has started.
    pub(super) fn outage_ends(&self) -> Option<StdInstant> {
        *self.outage_ends.lock().unwrap()
    }

    fn in_outage(&self) -> bool {
        self.outage_ends()
            .is_some_and(|ends| StdInstant::now() < ends)
    }

    fn intercept(&self, buf: &[u8]) -> Option<std::result::Result<usize, util::Error>> {
        if !self.outage.is_zero()
            && buf.len() >= 20
            && u16::from_be_bytes([buf[0], buf[1]]) == CREATE_PERMISSION_REQUEST
        {
            self.outage_ends
                .lock()
                .unwrap()
                .get_or_insert_with(|| StdInstant::now() + self.outage);
        }
        if self.in_outage() {
            return Some(Ok(buf.len()));
        }
        self.faults.iter().find_map(|f| f.intercept(buf))
    }
}

#[async_trait]
impl Conn for FaultyConn {
    async fn connect(&self, addr: SocketAddr) -> std::result::Result<(), util::Error> {
        Ok(self.inner.connect(addr).await?)
    }

    async fn recv(&self, buf: &mut [u8]) -> std::result::Result<usize, util::Error> {
        loop {
            let n = self.inner.recv(buf).await?;
            if !self.in_outage() {
                return Ok(n);
            }
        }
    }

    async fn recv_from(
        &self,
        buf: &mut [u8],
    ) -> std::result::Result<(usize, SocketAddr), util::Error> {
        loop {
            let got = self.inner.recv_from(buf).await?;
            if !self.in_outage() {
                return Ok(got);
            }
        }
    }

    async fn send(&self, buf: &[u8]) -> std::result::Result<usize, util::Error> {
        if let Some(result) = self.intercept(buf) {
            return result;
        }
        Ok(self.inner.send(buf).await?)
    }

    async fn send_to(
        &self,
        buf: &[u8],
        target: SocketAddr,
    ) -> std::result::Result<usize, util::Error> {
        if let Some(result) = self.intercept(buf) {
            return result;
        }
        Ok(self.inner.send_to(buf, target).await?)
    }

    fn local_addr(&self) -> std::result::Result<SocketAddr, util::Error> {
        Ok(self.inner.local_addr()?)
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        None
    }

    async fn close(&self) -> std::result::Result<(), util::Error> {
        Ok(())
    }

    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

/// A relay through an in-process TURN server on loopback, and a peer socket to send to.
pub(super) struct Rig {
    pub(super) conn: Arc<FaultyConn>,
    pub(super) relay: Arc<dyn Conn + Send + Sync>,
    pub(super) peer: UdpSocket,
    pub(super) peer_addr: SocketAddr,
    client: turn::client::Client,
    _server: turn::server::Server,
}

impl Rig {
    pub(super) async fn new(faults: &[u16], outage: Duration) -> Result<Self> {
        let _ = env_logger::builder().is_test(true).try_init();
        let server_socket = UdpSocket::bind("127.0.0.1:0").await?;
        let server_addr = server_socket.local_addr()?;
        let server = turn_server_on(Arc::new(server_socket), &Arc::default()).await;
        let conn = FaultyConn::new(faults, outage).await?;
        let other = |e: turn::Error| Error::Other(e.to_string());
        let client = turn::client::Client::new(turn::client::ClientConfig {
            stun_serv_addr: String::new(),
            turn_serv_addr: server_addr.to_string(),
            username: "user".to_owned(),
            password: "pass".to_owned(),
            realm: String::new(),
            software: String::new(),
            rto_in_ms: 0,
            conn: Arc::clone(&conn) as Arc<dyn Conn + Send + Sync>,
            vnet: Some(Arc::new(Net::new(None))),
        })
        .await
        .map_err(other)?;
        client.listen().await.map_err(other)?;
        let relay = client.allocate().await.map_err(other)?;
        let peer = UdpSocket::bind("127.0.0.1:0").await?;
        let peer_addr = peer.local_addr()?;
        Ok(Self {
            conn,
            relay: QueuedRelayConn::wrap(Arc::new(relay)),
            peer,
            peer_addr,
            client,
            _server: server,
        })
    }

    /// Sends one datagram every 200 ms for up to `limit` and returns when the peer got its first; with `stop` the
    /// pinging ends there, without it goes on to the end of `limit`.
    pub(super) async fn ping(&self, limit: Duration, stop: bool) -> Result<Option<StdInstant>> {
        let mut first = None;
        let mut buf = [0u8; 64];
        let end = StdInstant::now() + limit;
        while StdInstant::now() < end {
            self.relay.send_to(b"ping", self.peer_addr).await?;
            let got =
                tokio::time::timeout(Duration::from_millis(200), self.peer.recv_from(&mut buf))
                    .await;
            if let Ok(Ok(_)) = got {
                first.get_or_insert_with(StdInstant::now);
                if stop {
                    break;
                }
            }
        }
        Ok(first)
    }

    pub(super) async fn close(&self) {
        let _ = self.relay.close().await;
        let _ = self.client.close().await;
    }
}

/// Both the CreatePermission and the ChannelBind that follows it go unanswered once: without the fix the peer gets
/// nothing (the permission counts as granted, the binding as failed); with it the next datagram asks again.
#[tokio::test]
async fn unanswered_permission_and_channel_bind_do_not_leave_the_peer_unreachable() -> Result<()> {
    let rig = Rig::new(
        &[CREATE_PERMISSION_REQUEST, CHANNEL_BIND_REQUEST],
        Duration::ZERO,
    )
    .await?;
    rig.conn.arm();
    // The whole 5 s: with the fix the first datagrams get through at once, and the ChannelBind that follows still
    // has to be sent, lost and retransmitted for the second fault to happen.
    let arrived = rig.ping(Duration::from_secs(5), false).await?;
    assert!(
        rig.conn.all_injected(),
        "both the lost CreatePermission and the lost ChannelBind were injected"
    );
    assert!(
        arrived.is_some(),
        "the peer got nothing in 5 s: the unanswered requests were taken as answered"
    );
    rig.close().await;
    Ok(())
}

/// The first CreatePermission alone goes unanswered: the first datagrams are lost, then the channel bind heals it.
#[tokio::test]
async fn unanswered_permission_alone_is_healed_by_the_channel_bind() -> Result<()> {
    let rig = Rig::new(&[CREATE_PERMISSION_REQUEST], Duration::ZERO).await?;
    rig.conn.arm();
    let arrived = rig.ping(Duration::from_secs(5), true).await?;
    assert!(
        rig.conn.all_injected(),
        "the lost CreatePermission was injected"
    );
    assert!(arrived.is_some(), "the peer got nothing in 5 s");
    rig.close().await;
    Ok(())
}
