//! A write to a TURN stream that its caller (or its bound) gives up on must still leave whole frames on the stream.

use std::time::{Duration, Instant};

use tokio::io::AsyncReadExt;
use turn::stream::stream_conn;

use super::agent_gather::ReachedTurnServer;
use super::turn_stream_conn::WholeWriteConn;
use super::*;

fn addr(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

/// A ChannelData message on channel 0x4000 with `len` bytes (a multiple of four, so nothing is padded) of `fill`.
fn channel_data(len: usize, fill: u8) -> Vec<u8> {
    let mut msg = vec![0x40, 0x00];
    msg.extend_from_slice(&(len as u16).to_be_bytes());
    msg.extend(std::iter::repeat(fill).take(len));
    msg
}

/// The conn under test over `stream`, with `bound` as its write bound.
fn conn_over(
    stream: tokio::io::DuplexStream,
    bound: Duration,
) -> Arc<dyn util::Conn + Send + Sync> {
    let inner = stream_conn(stream, addr(1), addr(2));
    Arc::new(WholeWriteConn::new(inner, bound))
}

#[tokio::test]
async fn cancelled_write_still_puts_the_whole_frame_on_the_stream() {
    let (a, b) = tokio::io::duplex(16);
    let conn = conn_over(a, Duration::from_secs(10));
    let peer = stream_conn(b, addr(2), addr(1));
    let (first, second) = (channel_data(200, 0xaa), channel_data(100, 0xbb));

    // The pipe holds 16 bytes and nobody reads, so the caller gives up with the frame half written.
    let cancelled = tokio::time::timeout(Duration::from_millis(50), conn.send(&first)).await;
    assert!(cancelled.is_err(), "the write cannot finish unread");

    let reader = async {
        let mut buf = [0u8; 512];
        let mut got = Vec::new();
        for _ in 0..2 {
            let n = tokio::time::timeout(Duration::from_secs(5), peer.recv(&mut buf))
                .await
                .expect("a whole frame arrives")
                .expect("a frame is read");
            got.push(buf[..n].to_vec());
        }
        got
    };
    let (sent, got) = tokio::join!(conn.send(&second), reader);
    sent.expect("the second write goes through");
    assert_eq!(got, vec![first, second], "both frames, whole and in order");
}

#[tokio::test]
async fn stalled_stream_write_returns_within_its_bound() {
    let (a, _b) = tokio::io::duplex(16);
    let bound = Duration::from_millis(100);
    let conn = conn_over(a, bound);
    let frame = channel_data(200, 0xaa);

    for write in 0..2 {
        let started = Instant::now();
        let result = conn.send(&frame).await;
        assert!(
            result.is_err(),
            "write {write} stalls: an error, not a hang"
        );
        assert!(
            started.elapsed() < bound * 5,
            "write {write} took {:?}",
            started.elapsed()
        );
    }
}

#[tokio::test]
async fn dropping_the_conn_ends_a_stalled_write() {
    let (a, mut b) = tokio::io::duplex(16);
    let conn = conn_over(a, Duration::from_secs(10));
    let frame = channel_data(200, 0xaa);
    let cancelled = tokio::time::timeout(Duration::from_millis(50), conn.send(&frame)).await;
    assert!(cancelled.is_err(), "the write cannot finish unread");

    drop(conn);

    // The peer reads what was written, then the end of the stream: the detached write does not keep the socket open.
    let mut rest = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), b.read_to_end(&mut rest))
        .await
        .expect("the stream ends once the conn is dropped")
        .expect("reading to the end");
    assert!(
        rest.len() < frame.len(),
        "only part of the frame was written"
    );
}

#[tokio::test]
async fn closing_the_conn_ends_a_stalled_write() {
    let (a, mut b) = tokio::io::duplex(16);
    let conn = conn_over(a, Duration::from_secs(10));
    let frame = channel_data(200, 0xaa);
    let cancelled = tokio::time::timeout(Duration::from_millis(50), conn.send(&frame)).await;
    assert!(cancelled.is_err(), "the write cannot finish unread");

    tokio::time::timeout(Duration::from_secs(5), conn.close())
        .await
        .expect("close does not wait for the stalled write")
        .expect("the stream is shut down");
    let late = tokio::time::timeout(Duration::from_secs(1), conn.send(&frame))
        .await
        .expect("a write after close returns at once");
    assert!(late.is_err(), "a write after close is refused");

    let mut rest = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), b.read_to_end(&mut rest))
        .await
        .expect("the stream ends once the conn is closed")
        .expect("reading to the end");
    assert!(
        rest.len() < frame.len(),
        "only part of the frame was written"
    );
}

#[tokio::test]
async fn turn_servers_over_tcp_are_reached_through_whole_writes() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepted = tokio::spawn(async move { listener.accept().await });
    let a = Agent::new(AgentConfig {
        multicast_dns_mode: MulticastDnsMode::Disabled,
        ..Default::default()
    })
    .await
    .unwrap();
    let url = Url {
        scheme: SchemeType::Turn,
        host: "127.0.0.1".to_owned(),
        port,
        username: "user".to_owned(),
        password: "pass".to_owned(),
        proto: ProtoType::Tcp,
    };
    let reached: ReachedTurnServer = Agent::reach_turn_server(&url, &a.net, &a.internal)
        .await
        .expect("the server is reached");
    assert!(
        reached
            .conn
            .as_any()
            .downcast_ref::<WholeWriteConn>()
            .is_some(),
        "the TURN client gets a conn that writes whole frames"
    );
    let _ = accepted.await;
    a.close().await.unwrap();
}
