//! Outbound audio is encoded for the negotiated send codec: PCMU/PCMA toward a peer that
//! accepts only that codec, Opus unchanged toward a default peer.
//!
//! The local side is the nwr `PeerConnection` (offerer) with a `LocalAudioTrack`; the remote
//! side is a real webrtc-rs peer connection over loopback that records the RTP it receives.
//! The test paces one 20 ms frame per tick, as the production writer does.
//!
//! Run: `WEBRTC_INCLUDE_LOOPBACK_CANDIDATES=1 cargo test -p node-webrtc-rust-core --test g711_outbound -- --test-threads=1`

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use node_webrtc_rust_core::{
    LocalAudioTrack, PeerConnection, PeerConnectionConfig, SdpType, SessionDescription,
};
use node_webrtc_rust_mixer::{G711Decoder, G711Law};
use tokio::time::sleep;
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::MediaEngine;
use webrtc::api::setting_engine::SettingEngine;
use webrtc::api::APIBuilder;
use webrtc::interceptor::registry::Registry;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::rtp_transceiver::rtp_codec::{
    RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType,
};

#[derive(Clone)]
struct Received {
    at: Instant,
    payload_type: u8,
    timestamp: u32,
    payload: Bytes,
}

struct Codec {
    mime: &'static str,
    clock_rate: u32,
    channels: u16,
    payload_type: u8,
}

const PCMU: Codec = Codec {
    mime: "audio/PCMU",
    clock_rate: 8000,
    channels: 0,
    payload_type: 0,
};
const PCMA: Codec = Codec {
    mime: "audio/PCMA",
    clock_rate: 8000,
    channels: 0,
    payload_type: 8,
};

fn enable_loopback_candidates() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| std::env::set_var("WEBRTC_INCLUDE_LOOPBACK_CANDIDATES", "1"));
}

/// 20 ms of a 1 kHz sine (amplitude 10000), 48 kHz stereo s16le: 20 whole periods.
fn tone_20ms() -> Vec<u8> {
    let mut pcm = Vec::with_capacity(3840);
    for i in 0..960 {
        let s =
            (10_000.0 * (2.0 * std::f64::consts::PI * 1000.0 * i as f64 / 48_000.0).sin()) as i16;
        pcm.extend_from_slice(&s.to_le_bytes());
        pcm.extend_from_slice(&s.to_le_bytes());
    }
    pcm
}

/// Runs one call: remote registers only `only` (or the defaults), nwr sends ~2.5 s of tone.
async fn run(only: Option<&Codec>) -> (Vec<Received>, String) {
    enable_loopback_candidates();
    let mut engine = MediaEngine::default();
    match only {
        Some(c) => engine
            .register_codec(
                RTCRtpCodecParameters {
                    capability: RTCRtpCodecCapability {
                        mime_type: c.mime.to_owned(),
                        clock_rate: c.clock_rate,
                        channels: c.channels,
                        sdp_fmtp_line: String::new(),
                        rtcp_feedback: vec![],
                    },
                    payload_type: c.payload_type,
                    ..Default::default()
                },
                RTPCodecType::Audio,
            )
            .unwrap(),
        None => engine.register_default_codecs().unwrap(),
    }
    let registry = register_default_interceptors(Registry::new(), &mut engine).unwrap();
    let mut setting = SettingEngine::default();
    setting.set_include_loopback_candidate(true);
    let api = APIBuilder::new()
        .with_media_engine(engine)
        .with_interceptor_registry(registry)
        .with_setting_engine(setting)
        .build();
    let remote = Arc::new(
        api.new_peer_connection(RTCConfiguration::default())
            .await
            .unwrap(),
    );
    let received: Arc<Mutex<Vec<Received>>> = Arc::default();
    {
        let received = Arc::clone(&received);
        remote.on_track(Box::new(move |track, _, _| {
            let received = Arc::clone(&received);
            Box::pin(async move {
                while let Ok((packet, _)) = track.read_rtp().await {
                    received.lock().unwrap().push(Received {
                        at: Instant::now(),
                        payload_type: packet.header.payload_type,
                        timestamp: packet.header.timestamp,
                        payload: packet.payload.clone(),
                    });
                }
            })
        }));
    }

    let local = PeerConnection::new(PeerConnectionConfig {
        ice_servers: vec![],
        ..Default::default()
    })
    .await
    .unwrap();
    let track = LocalAudioTrack::new("audio-out", "stream-out");
    local.add_track(track.as_track_local()).await.unwrap();

    let offer = local.create_offer(None).await.unwrap();
    local.set_local_description(offer).await.unwrap();
    local.gathering_complete().await;
    let offer_sdp = local.local_description().await.unwrap().sdp;
    remote
        .set_remote_description(RTCSessionDescription::offer(offer_sdp).unwrap())
        .await
        .unwrap();
    let answer = remote.create_answer(None).await.unwrap();
    let mut gathered = remote.gathering_complete_promise().await;
    remote.set_local_description(answer).await.unwrap();
    let _ = gathered.recv().await;
    let answer_sdp = remote.local_description().await.unwrap().sdp;
    local
        .set_remote_description(SessionDescription {
            sdp_type: SdpType::Answer,
            sdp: answer_sdp.clone(),
        })
        .await
        .unwrap();

    // One 20 ms frame per tick; the first writes before DTLS completes are dropped.
    let pcm = Bytes::from(tone_20ms());
    let mut tick = tokio::time::interval(Duration::from_millis(20));
    for _ in 0..125 {
        tick.tick().await;
        track
            .write_sample(pcm.clone(), Duration::from_millis(20))
            .await
            .unwrap();
    }
    sleep(Duration::from_millis(300)).await;
    let negotiated = track
        .negotiated_format()
        .await
        .map(|f| f.mime_type)
        .unwrap_or_default();
    let packets = received.lock().unwrap().clone();
    local.close().await.unwrap();
    let _ = remote.close().await;
    (packets, negotiated)
}

/// Packets that arrived within the first second after the first one.
fn first_second(packets: &[Received]) -> Vec<Received> {
    let start = packets.first().expect("no RTP received").at;
    packets
        .iter()
        .filter(|p| p.at.duration_since(start) < Duration::from_secs(1))
        .cloned()
        .collect()
}

async fn g711_case(codec: &Codec, law: G711Law) {
    let (packets, negotiated) = run(Some(codec)).await;
    assert_eq!(negotiated, codec.mime);
    let window = first_second(&packets);
    assert!(
        (45..=55).contains(&window.len()),
        "{} packets in 1 s",
        window.len()
    );
    for p in &window {
        assert_eq!(p.payload_type, codec.payload_type);
        assert_eq!(p.payload.len(), 160);
    }
    for p in &packets {
        assert_eq!(
            p.payload_type, codec.payload_type,
            "payload type on every packet"
        );
        assert_eq!(p.payload.len(), 160, "payload length on every packet");
    }
    for pair in packets.windows(2) {
        assert_eq!(
            pair[1].timestamp.wrapping_sub(pair[0].timestamp),
            160,
            "timestamp step"
        );
    }
    // Decode the received payloads and measure the tone.
    let mut decoder = G711Decoder::new(law);
    let mut left = Vec::new();
    for p in &window {
        for frame in decoder.decode_payload(&p.payload) {
            left.extend(
                frame
                    .pcm
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|c| i16::from_le_bytes([c[0], c[1]])),
            );
        }
    }
    let rising = left.windows(2).filter(|w| w[0] <= 0 && w[1] > 0).count();
    let freq = rising as f64 / (left.len() as f64 / 48_000.0);
    assert!(
        (freq - 1000.0).abs() <= 50.0,
        "dominant frequency {freq} Hz"
    );
    let rms = (left.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>() / left.len() as f64).sqrt();
    assert!(rms > 5_000.0, "rms {rms}");
}

#[tokio::test]
async fn pcmu_only_peer_receives_160_byte_pcmu_tone() {
    g711_case(&PCMU, G711Law::Mu).await;
}

#[tokio::test]
async fn pcma_only_peer_receives_160_byte_pcma_tone() {
    g711_case(&PCMA, G711Law::A).await;
}

#[tokio::test]
async fn default_peer_still_receives_opus() {
    let (packets, negotiated) = run(None).await;
    assert_eq!(negotiated, "audio/opus");
    assert!(!packets.is_empty());
    for p in &packets {
        assert_eq!(p.payload_type, 111);
        assert_ne!(p.payload.len(), 160, "opus payload must not be G.711-sized");
    }
    for pair in packets.windows(2) {
        assert_eq!(
            pair[1].timestamp.wrapping_sub(pair[0].timestamp),
            960,
            "opus timestamp step"
        );
    }
}
