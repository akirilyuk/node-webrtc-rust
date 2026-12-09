//! Offering toward an ICE-lite answerer (the shape of an external, out-of-band answer such as a
//! telephony provider's media gateway).
//!
//! The nwr `PeerConnection` offers audio (`a=setup:actpass`); a webrtc-rs peer in ICE-lite mode
//! answers. The test asserts the answer's `a=setup` line and that the nwr peer's Opus RTP reaches
//! the answerer (ICE + DTLS-SRTP came up with nwr as the controlling side).
//!
//! Run: `WEBRTC_INCLUDE_LOOPBACK_CANDIDATES=1 cargo test -p node-webrtc-rust-core --test offer_to_ice_lite_answer -- --test-threads=1`

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use node_webrtc_rust_core::{
    LocalAudioTrack, PeerConnection, PeerConnectionConfig, SdpType, SessionDescription,
};
use tokio::time::sleep;
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::MediaEngine;
use webrtc::api::setting_engine::SettingEngine;
use webrtc::api::APIBuilder;
use webrtc::interceptor::registry::Registry;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;

fn enable_loopback_candidates() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| std::env::set_var("WEBRTC_INCLUDE_LOOPBACK_CANDIDATES", "1"));
}

fn setup_line(sdp: &str) -> Option<&str> {
    sdp.lines()
        .find_map(|l| l.trim().strip_prefix("a=setup:"))
        .map(str::trim)
}

fn tone_20ms() -> Bytes {
    let mut pcm = Vec::with_capacity(3840);
    for i in 0..960 {
        let s =
            (10_000.0 * (2.0 * std::f64::consts::PI * 1000.0 * i as f64 / 48_000.0).sin()) as i16;
        pcm.extend_from_slice(&s.to_le_bytes());
        pcm.extend_from_slice(&s.to_le_bytes());
    }
    Bytes::from(pcm)
}

#[tokio::test(flavor = "multi_thread")]
async fn offer_to_ice_lite_answerer_connects_and_media_flows() {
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
    let answerer = Arc::new(
        api.new_peer_connection(RTCConfiguration::default())
            .await
            .unwrap(),
    );
    let packets = Arc::new(AtomicUsize::new(0));
    {
        let packets = Arc::clone(&packets);
        answerer.on_track(Box::new(move |track, _, _| {
            let packets = Arc::clone(&packets);
            Box::pin(async move {
                while track.read_rtp().await.is_ok() {
                    packets.fetch_add(1, Ordering::SeqCst);
                }
            })
        }));
    }

    let offerer = PeerConnection::new(PeerConnectionConfig {
        ice_servers: vec![],
        ..Default::default()
    })
    .await
    .unwrap();
    let track = LocalAudioTrack::new("audio-out", "stream-out");
    offerer.add_track(track.as_track_local()).await.unwrap();
    let offer = offerer.create_offer(None).await.unwrap();
    offerer.set_local_description(offer).await.unwrap();
    offerer.gathering_complete().await;
    let offer_sdp = offerer.local_description().await.unwrap().sdp;
    assert!(offer_sdp.contains("m=audio "), "offer has no audio m-line");
    assert!(
        !offer_sdp.contains("m=application"),
        "offer has a data channel"
    );
    assert_eq!(setup_line(&offer_sdp), Some("actpass"));

    answerer
        .set_remote_description(RTCSessionDescription::offer(offer_sdp).unwrap())
        .await
        .unwrap();
    let answer = answerer.create_answer(None).await.unwrap();
    let mut gathered = answerer.gathering_complete_promise().await;
    answerer.set_local_description(answer).await.unwrap();
    let _ = gathered.recv().await;
    let answer_sdp = answerer.local_description().await.unwrap().sdp;
    assert!(answer_sdp.contains("a=ice-lite"), "answer is not ICE-lite");
    assert_eq!(setup_line(&answer_sdp), Some("active"));
    offerer
        .set_remote_description(SessionDescription {
            sdp_type: SdpType::Answer,
            sdp: answer_sdp,
        })
        .await
        .unwrap();

    let pcm = tone_20ms();
    let mut tick = tokio::time::interval(Duration::from_millis(20));
    let mut seen = 0;
    for _ in 0..1000 {
        tick.tick().await;
        let _ = track
            .write_sample(pcm.clone(), Duration::from_millis(20))
            .await;
        seen = packets.load(Ordering::SeqCst);
        if seen > 10 {
            break;
        }
    }
    assert!(seen > 10, "no media reached the ICE-lite answerer ({seen})");
    // Give in-flight work a moment before closing.
    sleep(Duration::from_millis(50)).await;
    offerer.close().await.unwrap();
    let _ = answerer.close().await;
}
