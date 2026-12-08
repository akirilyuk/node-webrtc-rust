//! Answering an ICE-lite offerer with each `DtlsRole` option.
//!
//! A media gateway (for example a WhatsApp Calling offer) can be an ICE-lite agent that offers
//! `a=setup:actpass`. webrtc-rs then answers `passive` (DTLS server) by default; some gateways
//! expect `active`. `PeerConnectionConfig::dtls_role` forces the answer's role. This test drives
//! a real ICE-lite webrtc-rs offerer against the nwr `PeerConnection` answerer for each option,
//! asserts the answer's `a=setup` line, and checks that the offerer's Opus RTP reaches the
//! answerer's inbound audio stage (DTLS-SRTP really came up in that role).
//!
//! Run: `WEBRTC_INCLUDE_LOOPBACK_CANDIDATES=1 cargo test -p node-webrtc-rust-core --test answer_dtls_role -- --test-threads=1`

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use node_webrtc_rust_core::{
    ConnectionState, DtlsRole, PeerConnection, PeerConnectionConfig, SdpType, SessionDescription,
};
use tokio::sync::mpsc;
use tokio::time::timeout;
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::{MediaEngine, MIME_TYPE_OPUS};
use webrtc::api::setting_engine::SettingEngine;
use webrtc::api::APIBuilder;
use webrtc::interceptor::registry::Registry;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::rtp::header::Header;
use webrtc::rtp::packet::Packet;
use webrtc::rtp_transceiver::rtp_codec::RTCRtpCodecCapability;
use webrtc::track::track_local::track_local_static_rtp::TrackLocalStaticRTP;
use webrtc::track::track_local::{TrackLocal, TrackLocalWriter};

fn enable_loopback_candidates() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| std::env::set_var("WEBRTC_INCLUDE_LOOPBACK_CANDIDATES", "1"));
}

fn setup_line(sdp: &str) -> Option<&str> {
    sdp.lines()
        .find_map(|l| l.trim().strip_prefix("a=setup:"))
        .map(str::trim)
}

/// Runs one ICE-lite offer → nwr answer exchange and returns the answer's `a=setup` value
/// once Opus RTP from the offerer was read on the answerer.
async fn answer_lite_offer(role: DtlsRole) -> String {
    enable_loopback_candidates();

    let mut engine = MediaEngine::default();
    engine.register_default_codecs().unwrap();
    let registry = register_default_interceptors(Registry::new(), &mut engine).unwrap();
    let mut setting = SettingEngine::default();
    setting.set_lite(true);
    setting.set_include_loopback_candidate(true);
    let api = APIBuilder::new()
        .with_media_engine(engine)
        .with_interceptor_registry(registry)
        .with_setting_engine(setting)
        .build();
    let offerer = Arc::new(
        api.new_peer_connection(RTCConfiguration::default())
            .await
            .unwrap(),
    );
    let track = Arc::new(TrackLocalStaticRTP::new(
        RTCRtpCodecCapability {
            mime_type: MIME_TYPE_OPUS.to_owned(),
            clock_rate: 48_000,
            channels: 2,
            ..Default::default()
        },
        "audio".to_owned(),
        "gateway".to_owned(),
    ));
    offerer
        .add_track(Arc::clone(&track) as Arc<dyn TrackLocal + Send + Sync>)
        .await
        .unwrap();

    let answerer = PeerConnection::new(PeerConnectionConfig {
        dtls_role: role,
        ..Default::default()
    })
    .await
    .unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    answerer.on_track(move |t| {
        let _ = tx.send(t);
    });

    let offer = offerer.create_offer(None).await.unwrap();
    let mut gathered = offerer.gathering_complete_promise().await;
    offerer.set_local_description(offer).await.unwrap();
    let _ = gathered.recv().await;
    let offer_sdp = offerer.local_description().await.unwrap().sdp;
    assert!(offer_sdp.contains("a=ice-lite"), "offer is not ICE-lite");
    assert_eq!(setup_line(&offer_sdp), Some("actpass"));

    answerer
        .set_remote_description(SessionDescription {
            sdp_type: SdpType::Offer,
            sdp: offer_sdp,
        })
        .await
        .unwrap();
    let answer = answerer.create_answer(None).await.unwrap();
    answerer.set_local_description(answer).await.unwrap();
    answerer.gathering_complete().await;
    let answer_sdp = answerer.local_description().await.unwrap().sdp;
    let setup = setup_line(&answer_sdp)
        .expect("answer has no a=setup")
        .to_owned();
    offerer
        .set_remote_description(RTCSessionDescription::answer(answer_sdp).unwrap())
        .await
        .unwrap();

    let writer = tokio::spawn(async move {
        let _keep = Arc::clone(&offerer);
        let mut tick = tokio::time::interval(Duration::from_millis(20));
        for i in 0..400u32 {
            tick.tick().await;
            let packet = Packet {
                header: Header {
                    version: 2,
                    payload_type: 111,
                    sequence_number: i as u16,
                    timestamp: i * 960,
                    ssrc: 0x5151,
                    ..Default::default()
                },
                // Valid 20 ms Opus silence (DTX) frame.
                payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE]),
            };
            let _ = track.write_rtp(&packet).await;
        }
        let _ = offerer.close().await;
    });

    let remote_track = timeout(Duration::from_secs(20), rx.recv())
        .await
        .unwrap_or_else(|_| panic!("{role:?}: no remote track (DTLS-SRTP did not come up)"))
        .expect("track channel closed");
    let sample = timeout(Duration::from_secs(5), remote_track.read_sample())
        .await
        .unwrap_or_else(|_| panic!("{role:?}: no inbound sample"))
        .unwrap_or_else(|e| panic!("{role:?}: read_sample failed: {e}"));
    assert!(!sample.pcm.is_empty(), "{role:?}: empty inbound sample");
    assert_eq!(
        answerer.connection_state(),
        ConnectionState::Connected,
        "{role:?}: answerer not connected"
    );

    writer.abort();
    let _ = answerer.close().await;
    setup
}

#[tokio::test(flavor = "multi_thread")]
async fn auto_answers_passive_to_ice_lite_offer() {
    assert_eq!(answer_lite_offer(DtlsRole::Auto).await, "passive");
}

#[tokio::test(flavor = "multi_thread")]
async fn client_answers_active_to_ice_lite_offer() {
    assert_eq!(answer_lite_offer(DtlsRole::Client).await, "active");
}

#[tokio::test(flavor = "multi_thread")]
async fn server_answers_passive_to_ice_lite_offer() {
    assert_eq!(answer_lite_offer(DtlsRole::Server).await, "passive");
}

#[test]
fn dtls_role_defaults_to_auto() {
    assert_eq!(PeerConnectionConfig::default().dtls_role, DtlsRole::Auto);
}
