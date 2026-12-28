//! The controlling ICE agent nominates a server-reflexive pair without webrtc-rs's 500 ms
//! acceptance wait.
//!
//! Setup: a real STUN server on loopback (the vendored `turn` server, which answers Binding
//! requests) and two peer connections of this crate with `stun:127.0.0.1:<port>`, built with
//! `PeerConnection::new_for_ice_test(.., host_candidates: false)`: no host candidate is gathered,
//! so each side has only its server-reflexive socket and the only pair is srflx/srflx (no
//! peer-reflexive pair can appear either). Server-reflexive candidates are trickled. The test
//! reads both candidate types from the offerer's stats instead of assuming.
//!
//! Host candidates stay off for a measured reason: with them (macOS, real interfaces), the
//! answerer's srflx socket also answers the offerer's LAN host address, and after that its sends
//! to the offerer stalled past the 100 ms STUN send timeout for up to seconds, so the nomination
//! response was dropped and the 500 ms control took 1 to 2 s or never connected. With loopback
//! host candidates instead, peer-reflexive pairs win and the 1000 ms prflx wait is measured.
//!
//! Timed part: offerer ICE `checking` → `connected`. Server, peer connections, offer/answer and
//! gathering all happen before the offerer's remote description starts the checks.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use node_webrtc_rust_core::{
    IceCandidate, IceConnectionState, IceServer, PeerConnection, PeerConnectionConfig,
};
use serde_json::Value;
use tokio::net::UdpSocket;
use tokio::time::{sleep, timeout};
use webrtc::turn::auth::AuthHandler;
use webrtc::turn::relay::relay_static::RelayAddressGeneratorStatic;
use webrtc::turn::server::config::{ConnConfig, ServerConfig};
use webrtc::turn::server::Server;
use webrtc::util::vnet::net::Net;

/// STUN only: no TURN allocation may succeed, so no relay candidate exists.
struct RejectAllAuth;

impl AuthHandler for RejectAllAuth {
    fn auth_handle(
        &self,
        _username: &str,
        _realm: &str,
        _src_addr: SocketAddr,
    ) -> Result<Vec<u8>, webrtc::turn::Error> {
        Err(webrtc::turn::Error::ErrNoSuchUser)
    }
}

async fn start_stun_server() -> (Server, SocketAddr) {
    let conn = Arc::new(
        UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .await
            .expect("bind stun socket"),
    );
    let addr = conn.local_addr().expect("stun addr");
    let server = Server::new(ServerConfig {
        conn_configs: vec![ConnConfig {
            conn,
            relay_addr_generator: Box::new(RelayAddressGeneratorStatic {
                relay_address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                address: "127.0.0.1".to_owned(),
                net: Arc::new(Net::new(None)),
            }),
        }],
        realm: "nwr-test".to_owned(),
        auth_handler: Arc::new(RejectAllAuth),
        channel_bind_timeout: Duration::from_secs(0),
        alloc_close_notify: None,
    })
    .await
    .expect("start stun server");
    (server, addr)
}

fn is_srflx(c: &IceCandidate) -> bool {
    c.candidate.split_whitespace().any(|w| w == "srflx")
}

/// Collects this peer's server-reflexive candidates; every other type is dropped.
fn collect_srflx(pc: &PeerConnection) -> Arc<Mutex<Vec<IceCandidate>>> {
    let out = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&out);
    pc.on_ice_candidate(move |c| {
        if let Some(c) = c.filter(is_srflx) {
            sink.lock().unwrap().push(c);
        }
    });
    out
}

#[derive(Default)]
struct IceTimes {
    checking: Option<Instant>,
    connected: Option<Instant>,
}

fn record_ice_times(pc: &PeerConnection) -> Arc<Mutex<IceTimes>> {
    let times = Arc::new(Mutex::new(IceTimes::default()));
    let sink = Arc::clone(&times);
    pc.on_ice_connection_state_change(move |state| {
        let now = Instant::now();
        let mut t = sink.lock().unwrap();
        match state {
            IceConnectionState::Checking => {
                t.checking.get_or_insert(now);
            }
            IceConnectionState::Connected => {
                t.connected.get_or_insert(now);
            }
            _ => {}
        }
    });
    times
}

/// `(local, remote)` candidate types of the offerer's nominated, succeeded pair.
async fn selected_pair_types(pc: &PeerConnection) -> (String, String) {
    let stats: HashMap<String, Value> =
        serde_json::from_str(&pc.get_stats_json().await.expect("stats")).expect("stats json");
    let pair = stats
        .values()
        .find(|s| {
            s["type"] == "candidate-pair" && s["nominated"] == true && s["state"] == "succeeded"
        })
        .unwrap_or_else(|| panic!("no nominated succeeded pair in stats: {stats:#?}"));
    let kind = |id: &Value| {
        let id = id.as_str().expect("candidate id");
        stats[id]["candidateType"]
            .as_str()
            .expect("candidateType")
            .to_owned()
    };
    (
        kind(&pair["localCandidateId"]),
        kind(&pair["remoteCandidateId"]),
    )
}

/// Connects an offerer/answerer pair over server-reflexive candidates only and returns the
/// offerer's ICE `checking` → `connected` time plus its selected pair's candidate types.
async fn connect_over_srflx(srflx_wait: Option<Duration>) -> (Duration, (String, String)) {
    let (server, stun_addr) = start_stun_server().await;
    let config = PeerConnectionConfig {
        ice_servers: vec![IceServer {
            urls: vec![format!("stun:{stun_addr}")],
            ..Default::default()
        }],
        ..Default::default()
    };
    let new_pc = |config: PeerConnectionConfig| async move {
        // `None` keeps the production wait path (env override, default 0).
        PeerConnection::new_for_ice_test(config, srflx_wait, false)
            .await
            .expect("peer connection")
    };
    let offer = new_pc(config.clone()).await;
    let answer = new_pc(config).await;
    let offer_srflx = collect_srflx(&offer);
    let answer_srflx = collect_srflx(&answer);
    let times = record_ice_times(&offer);

    offer
        .create_data_channel("srflx", None)
        .await
        .expect("data channel");
    // The descriptions are passed as created: they carry no candidates, so the only candidates
    // either side learns are the trickled server-reflexive ones below.
    let offer_desc = offer.create_offer(None).await.expect("offer");
    offer
        .set_local_description(offer_desc.clone())
        .await
        .expect("offer local");
    timeout(Duration::from_secs(10), offer.gathering_complete())
        .await
        .expect("offer gathering");
    answer
        .set_remote_description(offer_desc)
        .await
        .expect("answer remote");
    let answer_desc = answer.create_answer(None).await.expect("answer");
    answer
        .set_local_description(answer_desc.clone())
        .await
        .expect("answer local");
    timeout(Duration::from_secs(10), answer.gathering_complete())
        .await
        .expect("answer gathering");
    let offer_srflx = offer_srflx.lock().unwrap().clone();
    let answer_srflx = answer_srflx.lock().unwrap().clone();
    assert!(
        !offer_srflx.is_empty(),
        "offerer gathered no srflx candidate"
    );
    assert!(
        !answer_srflx.is_empty(),
        "answerer gathered no srflx candidate"
    );
    for pc in [&offer, &answer] {
        let sdp = pc.local_description().await.expect("local description").sdp;
        assert!(
            !sdp.contains(" typ host"),
            "host candidate gathered:\n{sdp}"
        );
    }

    // Starts the offerer's checks. It learns the answerer's candidates before any packet from
    // the answerer can reach it (the answerer knows no offerer address yet), so the offerer
    // never sees a peer-reflexive remote candidate.
    offer
        .set_remote_description(answer_desc)
        .await
        .expect("offer remote");
    for c in answer_srflx {
        offer
            .add_ice_candidate(c)
            .await
            .expect("offer add candidate");
    }
    for c in offer_srflx {
        answer
            .add_ice_candidate(c)
            .await
            .expect("answer add candidate");
    }

    let elapsed = timeout(Duration::from_secs(10), async {
        loop {
            {
                let t = times.lock().unwrap();
                if let (Some(checking), Some(connected)) = (t.checking, t.connected) {
                    return connected.duration_since(checking);
                }
            }
            if offer.ice_connection_state() == IceConnectionState::Failed {
                panic!("offerer ICE failed");
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("offerer ICE never reached connected");
    let types = selected_pair_types(&offer).await;

    offer.close().await.expect("close offer");
    answer.close().await.expect("close answer");
    server.close().await.expect("close stun server");
    (elapsed, types)
}

fn assert_srflx_pair(types: &(String, String)) {
    assert_eq!(
        (types.0.as_str(), types.1.as_str()),
        ("srflx", "srflx"),
        "offerer selected pair (local, remote)"
    );
}

#[tokio::test]
async fn srflx_pair_connects_without_the_nomination_wait() {
    let (elapsed, types) = connect_over_srflx(None).await;
    eprintln!("srflx default: checking->connected {elapsed:?}, pair {types:?}");
    assert_srflx_pair(&types);
    assert!(
        elapsed < Duration::from_millis(450),
        "checking->connected {elapsed:?} (pair {types:?})"
    );
}

#[tokio::test]
async fn the_override_restores_a_wait() {
    let (elapsed, types) = connect_over_srflx(Some(Duration::from_millis(500))).await;
    eprintln!("srflx 500 ms: checking->connected {elapsed:?}, pair {types:?}");
    assert_srflx_pair(&types);
    assert!(
        elapsed >= Duration::from_millis(500),
        "checking->connected {elapsed:?} (pair {types:?})"
    );
}
