//! Relay-only agents whose TURN server answers late. The server is `turn`'s own, in process over UDP or TCP on
//! 127.0.0.1; everything it sends is held back for the whole round trip, and what it receives is not delayed.

use std::collections::HashSet;
use std::net::SocketAddr;

use async_trait::async_trait;
use tokio::net::UdpSocket;
use util::Conn;

use super::agent_gather_turn_stream_test::{stream_turn_server, turn_server_on, turn_url};
use super::agent_vnet_test::gather_and_exchange_candidates;
use super::*;
use crate::url::{ProtoType, SchemeType};

/// STUN message types (RFC 8656), as the first two bytes of a message.
const REFRESH_REQUEST: u16 = 0x0004;
const CREATE_PERMISSION_REQUEST: u16 = 0x0008;
const CREATE_PERMISSION_SUCCESS: u16 = 0x0108;
const CHANNEL_BIND_REQUEST: u16 = 0x0009;

/// How long `dial()` and `accept()` may take together.
const CONNECT_LIMIT: Duration = Duration::from_secs(20);

/// The STUN messages that passed the server's socket.
#[derive(Default)]
pub(super) struct ServerLog {
    /// Type and transaction id.
    messages: std::sync::Mutex<Vec<(u16, [u8; 12])>>,
}

impl ServerLog {
    fn note(&self, raw: &[u8]) {
        if is_message(raw) {
            let typ = u16::from_be_bytes([raw[0], raw[1]]);
            let id = raw[8..20].try_into().unwrap();
            self.messages.lock().unwrap().push((typ, id));
        }
    }

    /// Transactions with a message of this type; a retransmit does not count again.
    fn count(&self, typ: u16) -> usize {
        let messages = self.messages.lock().unwrap();
        let ids: HashSet<_> = messages
            .iter()
            .filter(|m| m.0 == typ)
            .map(|m| m.1)
            .collect();
        ids.len()
    }
}

/// Holds back every datagram sent through it for the round trip, in order. Receiving is not delayed.
pub(super) struct DelayConn {
    inner: Arc<dyn Conn + Send + Sync>,
    round_trip: Arc<std::sync::Mutex<Duration>>,
    queue: mpsc::UnboundedSender<(Instant, Vec<u8>, SocketAddr)>,
    log: Arc<ServerLog>,
}

impl DelayConn {
    pub(super) fn new(
        inner: Arc<dyn Conn + Send + Sync>,
        round_trip: Arc<std::sync::Mutex<Duration>>,
        log: Arc<ServerLog>,
    ) -> Self {
        let (queue, mut queued) = mpsc::unbounded_channel::<(Instant, Vec<u8>, SocketAddr)>();
        let socket = Arc::clone(&inner);
        tokio::spawn(async move {
            while let Some((due, datagram, target)) = queued.recv().await {
                tokio::time::sleep_until(due).await;
                let _ = socket.send_to(&datagram, target).await;
            }
        });
        Self {
            inner,
            round_trip,
            queue,
            log,
        }
    }
}

#[async_trait]
impl Conn for DelayConn {
    async fn connect(&self, addr: SocketAddr) -> std::result::Result<(), util::Error> {
        self.inner.connect(addr).await
    }

    async fn recv(&self, buf: &mut [u8]) -> std::result::Result<usize, util::Error> {
        self.inner.recv(buf).await
    }

    async fn recv_from(
        &self,
        buf: &mut [u8],
    ) -> std::result::Result<(usize, SocketAddr), util::Error> {
        let (n, from) = self.inner.recv_from(buf).await?;
        self.log.note(&buf[..n]);
        Ok((n, from))
    }

    async fn send(&self, buf: &[u8]) -> std::result::Result<usize, util::Error> {
        self.inner.send(buf).await
    }

    async fn send_to(
        &self,
        buf: &[u8],
        target: SocketAddr,
    ) -> std::result::Result<usize, util::Error> {
        self.log.note(buf);
        let due = Instant::now() + *self.round_trip.lock().unwrap();
        let _ = self.queue.send((due, buf.to_vec(), target));
        Ok(buf.len())
    }

    fn local_addr(&self) -> std::result::Result<SocketAddr, util::Error> {
        self.inner.local_addr()
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        None
    }

    async fn close(&self) -> std::result::Result<(), util::Error> {
        self.inner.close().await
    }

    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

/// Two relay-only agents and their TURN server.
struct RelayPair {
    a: Arc<Agent>,
    b: Arc<Agent>,
    log: Arc<ServerLog>,
    round_trip: Arc<std::sync::Mutex<Duration>>,
    _server: Box<dyn std::any::Any + Send + Sync>,
}

impl RelayPair {
    /// Both agents have gathered their relay and know the other's. `keepalive` as in `AgentConfig`.
    async fn new(
        proto: ProtoType,
        round_trip: Duration,
        keepalive: Option<Duration>,
    ) -> Result<Self> {
        let pair = Self::build(proto, round_trip, keepalive, vec![CandidateType::Relay]).await?;
        assert_eq!(
            pair.a.get_local_candidates().await?.len(),
            1,
            "a has a relay"
        );
        assert_eq!(
            pair.b.get_local_candidates().await?.len(),
            1,
            "b has a relay"
        );
        Ok(pair)
    }

    /// As `new`, with agents that gather `candidate_types`.
    async fn build(
        proto: ProtoType,
        round_trip: Duration,
        keepalive: Option<Duration>,
        candidate_types: Vec<CandidateType>,
    ) -> Result<Self> {
        let _ = env_logger::builder().is_test(true).try_init();
        let log = Arc::new(ServerLog::default());
        let round_trip = Arc::new(std::sync::Mutex::new(round_trip));
        let (port, server): (u16, Box<dyn std::any::Any + Send + Sync>) = match proto {
            ProtoType::Udp => {
                let socket = UdpSocket::bind("127.0.0.1:0").await?;
                let port = socket.local_addr()?.port();
                let conn =
                    DelayConn::new(Arc::new(socket), Arc::clone(&round_trip), Arc::clone(&log));
                (
                    port,
                    Box::new(turn_server_on(Arc::new(conn), &Arc::default()).await),
                )
            }
            ProtoType::Tcp | ProtoType::Unknown => {
                let server = stream_turn_server(
                    "127.0.0.1:0",
                    None,
                    Some((Arc::clone(&round_trip), Arc::clone(&log))),
                )
                .await;
                (server.port, Box::new(server))
            }
        };
        let agent = || {
            Agent::new(AgentConfig {
                urls: vec![turn_url(SchemeType::Turn, "127.0.0.1", port, proto)],
                network_types: vec![NetworkType::Udp4],
                candidate_types: candidate_types.clone(),
                // Loopback host pairs work with a firewall that blocks the machine's other addresses.
                include_loopback: candidate_types.contains(&CandidateType::Host),
                multicast_dns_mode: MulticastDnsMode::Disabled,
                keepalive_interval: keepalive,
                ..Default::default()
            })
        };
        let (a, b) = (Arc::new(agent().await?), Arc::new(agent().await?));
        gather_and_exchange_candidates(&a, &b).await?;
        Ok(Self {
            a,
            b,
            log,
            round_trip,
            _server: server,
        })
    }

    /// Runs the connectivity checks. Fails after `CONNECT_LIMIT`, with what the server saw.
    async fn connect(&self) -> Result<(Arc<impl Conn>, Arc<impl Conn>)> {
        let (a_ufrag, a_pwd) = self.a.get_local_user_credentials().await;
        let (b_ufrag, b_pwd) = self.b.get_local_user_credentials().await;
        let (_a_cancel, a_cancelled) = mpsc::channel(1);
        let (_b_cancel, b_cancelled) = mpsc::channel(1);
        let started = Instant::now();
        let connected = tokio::time::timeout(CONNECT_LIMIT, async {
            tokio::try_join!(
                self.a.dial(a_cancelled, b_ufrag, b_pwd),
                self.b.accept(b_cancelled, a_ufrag, a_pwd),
            )
        })
        .await;
        let seen = format!(
            "round trip {:?}, {:?} of checks, CreatePermission transactions: {}, granted: {}, ChannelBind: {}",
            self.round_trip.lock().unwrap(),
            started.elapsed(),
            self.log.count(CREATE_PERMISSION_REQUEST),
            self.log.count(CREATE_PERMISSION_SUCCESS),
            self.log.count(CHANNEL_BIND_REQUEST),
        );
        println!("SEEN connected={} {seen}", connected.is_ok());
        connected.unwrap_or_else(|_| panic!("not connected: {seen}"))
    }

    async fn close(&self) -> Result<()> {
        self.a.close().await?;
        self.b.close().await
    }
}

async fn receive(conn: &Arc<impl Conn>) -> Vec<u8> {
    let mut buf = vec![0; 1500];
    let n = tokio::time::timeout(Duration::from_secs(5), conn.recv(&mut buf))
        .await
        .expect("no message within 5 s")
        .unwrap();
    buf.truncate(n);
    buf
}

async fn relay_only_agents_connect(proto: ProtoType, round_trip: Duration) -> Result<()> {
    let pair = RelayPair::new(proto, round_trip, None).await?;
    let (a_conn, b_conn) = pair.connect().await?;
    for agent in [&pair.a, &pair.b] {
        let selected = agent.internal.agent_conn.get_selected_pair().unwrap();
        assert_eq!(selected.local.candidate_type(), CandidateType::Relay);
        assert_eq!(selected.remote.candidate_type(), CandidateType::Relay);
    }
    a_conn.send(&[0xA1; 100]).await?;
    assert_eq!(receive(&b_conn).await, [0xA1; 100]);
    b_conn.send(&[0xB2; 100]).await?;
    assert_eq!(receive(&a_conn).await, [0xB2; 100]);
    pair.close().await
}

#[tokio::test]
async fn relay_connects_at_50ms() -> Result<()> {
    relay_only_agents_connect(ProtoType::Udp, Duration::from_millis(50)).await
}

#[tokio::test]
async fn relay_connects_at_150ms() -> Result<()> {
    relay_only_agents_connect(ProtoType::Udp, Duration::from_millis(150)).await
}

#[tokio::test]
async fn relay_connects_at_300ms() -> Result<()> {
    relay_only_agents_connect(ProtoType::Udp, Duration::from_millis(300)).await
}

#[tokio::test]
async fn relay_connects_over_tcp_at_50ms() -> Result<()> {
    relay_only_agents_connect(ProtoType::Tcp, Duration::from_millis(50)).await
}

#[tokio::test]
async fn relay_connects_over_tcp_at_150ms() -> Result<()> {
    relay_only_agents_connect(ProtoType::Tcp, Duration::from_millis(150)).await
}

#[tokio::test]
async fn relay_connects_over_tcp_at_300ms() -> Result<()> {
    relay_only_agents_connect(ProtoType::Tcp, Duration::from_millis(300)).await
}

/// Moves tokio's clock on at once, so the TURN client's timers are due. The kernel's sockets and the agents' own
/// consent clock (`SystemTime`) do not notice.
async fn skip(by: Duration) {
    tokio::time::pause();
    tokio::time::advance(by).await;
    tokio::time::resume();
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Overlap {
    Nothing,
    PermissionRefresh,
    /// Both are due 5 min after the relay was set up, so the channel is bound again in the same window.
    AllocationRefresh,
    ChannelRebind,
}

/// 50 numbered datagrams, 10 ms apart, over a relay that connected without delay, while `overlap` is under way at
/// `round_trip`. All must arrive.
async fn sends_survive(overlap: Overlap, round_trip: Duration) -> Result<()> {
    const DATAGRAMS: u8 = 50;
    // Without keepalives, the first datagram is the first send after the skip, and binds the channel again.
    let keepalive = (overlap == Overlap::ChannelRebind).then_some(Duration::ZERO);
    let pair = RelayPair::new(ProtoType::Udp, Duration::ZERO, keepalive).await?;
    let (a_conn, b_conn) = pair.connect().await?;

    if matches!(overlap, Overlap::AllocationRefresh | Overlap::ChannelRebind) {
        // Two permission refreshes come first, and have to be over: the server forgets a permission after 5 min.
        for _ in 0..2 {
            skip(Duration::from_secs(121)).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
    if overlap == Overlap::ChannelRebind {
        // The allocation refresh is due as well. It is over before the delay starts.
        skip(Duration::from_secs(62)).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    *pair.round_trip.lock().unwrap() = round_trip;
    let count = |typ| pair.log.count(typ);
    let before = (
        count(CREATE_PERMISSION_REQUEST),
        count(CHANNEL_BIND_REQUEST),
        count(REFRESH_REQUEST),
    );
    match overlap {
        Overlap::Nothing | Overlap::ChannelRebind => {}
        Overlap::PermissionRefresh => skip(Duration::from_secs(121)).await,
        Overlap::AllocationRefresh => skip(Duration::from_secs(62)).await,
    }
    let sender = async {
        for i in 0..DATAGRAMS {
            a_conn.send(&[i; 100]).await.unwrap();
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let receiver = async {
        let mut arrived = Vec::new();
        let mut buf = vec![0; 1500];
        while arrived.len() < usize::from(DATAGRAMS) {
            match tokio::time::timeout(Duration::from_secs(3), b_conn.recv(&mut buf)).await {
                Ok(n) => {
                    assert_eq!(n.unwrap(), 100);
                    arrived.push(buf[0]);
                }
                Err(_) => break,
            }
        }
        arrived
    };
    let ((), arrived) = tokio::join!(sender, receiver);
    let during = (
        count(CREATE_PERMISSION_REQUEST) - before.0,
        count(CHANNEL_BIND_REQUEST) - before.1,
        count(REFRESH_REQUEST) - before.2,
    );
    let lost: Vec<u8> = (0..DATAGRAMS).filter(|i| !arrived.contains(i)).collect();
    println!(
        "LOST {} sends timed out: {} overlap={overlap:?} round trip {round_trip:?} lost={lost:?} (CreatePermission, ChannelBind, Refresh) during the sends: {during:?}",
        lost.len(),
        pair.a.internal.agent_conn.send_timeouts.load(Ordering::SeqCst),
    );
    match overlap {
        Overlap::Nothing => assert_eq!(during, (0, 0, 0)),
        Overlap::PermissionRefresh => assert!(during.0 > 0, "no permission refresh"),
        Overlap::AllocationRefresh => assert!(during.2 > 0, "no allocation refresh"),
        Overlap::ChannelRebind => assert!(
            during.1 > 0 && during.0 == 0 && during.2 == 0,
            "not a channel bind alone: {during:?}"
        ),
    }
    assert!(lost.is_empty(), "lost while {overlap:?}: {lost:?}");
    pair.close().await
}

#[tokio::test]
async fn sends_without_a_refresh_at_300ms() -> Result<()> {
    sends_survive(Overlap::Nothing, Duration::from_millis(300)).await
}

#[tokio::test]
async fn refresh_does_not_drop_sends_at_20ms() -> Result<()> {
    sends_survive(Overlap::PermissionRefresh, Duration::from_millis(20)).await
}

#[tokio::test]
async fn refresh_does_not_drop_sends_at_50ms() -> Result<()> {
    sends_survive(Overlap::PermissionRefresh, Duration::from_millis(50)).await
}

#[tokio::test]
async fn refresh_does_not_drop_sends_at_300ms() -> Result<()> {
    sends_survive(Overlap::PermissionRefresh, Duration::from_millis(300)).await
}

#[tokio::test]
async fn channel_rebind_does_not_drop_sends_at_50ms() -> Result<()> {
    sends_survive(Overlap::ChannelRebind, Duration::from_millis(50)).await
}

#[tokio::test]
async fn channel_rebind_does_not_drop_sends_at_300ms() -> Result<()> {
    sends_survive(Overlap::ChannelRebind, Duration::from_millis(300)).await
}

#[tokio::test]
async fn allocation_refresh_does_not_drop_sends_at_300ms() -> Result<()> {
    sends_survive(Overlap::AllocationRefresh, Duration::from_millis(300)).await
}

/// The TURN server answers the allocation and then nothing: its answers wait an hour. The agents also have host
/// candidates, and the checks on those must go on while the relay's sends wait in their queue.
#[tokio::test]
async fn silent_turn_server_does_not_block_checks() -> Result<()> {
    let pair = RelayPair::build(
        ProtoType::Udp,
        Duration::ZERO,
        None,
        vec![CandidateType::Host, CandidateType::Relay],
    )
    .await?;
    *pair.round_trip.lock().unwrap() = Duration::from_secs(3600);
    let (a_conn, b_conn) = tokio::time::timeout(Duration::from_secs(5), pair.connect())
        .await
        .expect("connected within 5 s")?;
    for agent in [&pair.a, &pair.b] {
        let selected = agent.internal.agent_conn.get_selected_pair().unwrap();
        assert_eq!(selected.local.candidate_type(), CandidateType::Host);
        assert_eq!(selected.remote.candidate_type(), CandidateType::Host);
    }
    a_conn.send(&[0xA1; 100]).await?;
    assert_eq!(receive(&b_conn).await, [0xA1; 100]);
    pair.close().await
}

/// `PeerConnection::close` sends its last data and then stops ICE: what was sent before `close()` must still arrive.
#[tokio::test]
async fn last_datagram_before_close_arrives() -> Result<()> {
    let pair = RelayPair::new(ProtoType::Udp, Duration::ZERO, None).await?;
    let (a_conn, b_conn) = pair.connect().await?;
    a_conn.send(&[7; 100]).await?;
    pair.a.close().await?;
    let mut buf = vec![0; 1500];
    let n = tokio::time::timeout(Duration::from_secs(1), b_conn.recv(&mut buf))
        .await
        .expect("the datagram sent before close arrives within 1 s")?;
    assert_eq!(&buf[..n], [7; 100]);
    pair.b.close().await
}
