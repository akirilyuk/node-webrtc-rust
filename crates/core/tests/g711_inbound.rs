//! Inbound audio decodes the negotiated codec: PCMU and PCMA from a webrtc-rs peer that
//! offers only that codec, and Opus unchanged for a default peer.
//!
//! Both sides are real webrtc-rs peer connections over loopback; the local side is the nwr
//! `PeerConnection` (answerer) and reads through the inbound audio stage.
//!
//! Run: `WEBRTC_INCLUDE_LOOPBACK_CANDIDATES=1 cargo test -p node-webrtc-rust-core --test g711_inbound -- --test-threads=1`

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use node_webrtc_rust_core::{
    PeerConnection, PeerConnectionConfig, RemoteTrack, SdpType, SessionDescription,
};
use node_webrtc_rust_mixer::{Frame, G711Encoder, G711Law};
use tokio::sync::mpsc;
use tokio::time::timeout;
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::MediaEngine;
use webrtc::api::setting_engine::SettingEngine;
use webrtc::api::APIBuilder;
use webrtc::interceptor::registry::Registry;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::rtp::header::Header;
use webrtc::rtp::packet::Packet;
use webrtc::rtp_transceiver::rtp_codec::{
    RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType,
};
use webrtc::track::track_local::track_local_static_rtp::TrackLocalStaticRTP;
use webrtc::track::track_local::{TrackLocal, TrackLocalWriter};

// More than the 40 loud frames asserted: the sender's first writes happen before ICE/DTLS
// connects and are lost.
const PACKETS: usize = 80;

fn enable_loopback_candidates() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| std::env::set_var("WEBRTC_INCLUDE_LOOPBACK_CANDIDATES", "1"));
}

/// 20 ms of a 1 kHz sine (amplitude 10000) as a 48 kHz stereo frame: 20 whole periods, so
/// every frame is identical and phase-continuous.
fn tone_frame() -> Frame {
    let mut pcm = Vec::with_capacity(3840);
    for i in 0..960 {
        let s =
            (10_000.0 * (2.0 * std::f64::consts::PI * 1000.0 * i as f64 / 48_000.0).sin()) as i16;
        pcm.extend_from_slice(&s.to_le_bytes());
        pcm.extend_from_slice(&s.to_le_bytes());
    }
    Frame::new(Bytes::from(pcm), None)
}

/// What the remote peer sends.
enum Source {
    G711(G711Law),
    /// Valid 20 ms Opus silence (DTX) packets.
    OpusSilence,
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

/// Remote peer: `only` registers just that codec, `None` registers the defaults (Opus first).
async fn connect(
    only: Option<&Codec>,
    source: Source,
) -> (PeerConnection, RemoteTrack, tokio::task::JoinHandle<()>) {
    enable_loopback_candidates();
    let mut engine = MediaEngine::default();
    let capability = match only {
        Some(c) => {
            let capability = RTCRtpCodecCapability {
                mime_type: c.mime.to_owned(),
                clock_rate: c.clock_rate,
                channels: c.channels,
                sdp_fmtp_line: String::new(),
                rtcp_feedback: vec![],
            };
            engine
                .register_codec(
                    RTCRtpCodecParameters {
                        capability: capability.clone(),
                        payload_type: c.payload_type,
                        ..Default::default()
                    },
                    RTPCodecType::Audio,
                )
                .unwrap();
            capability
        }
        None => {
            engine.register_default_codecs().unwrap();
            RTCRtpCodecCapability {
                mime_type: "audio/opus".to_owned(),
                clock_rate: 48_000,
                channels: 2,
                sdp_fmtp_line: String::new(),
                rtcp_feedback: vec![],
            }
        }
    };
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
    let track = Arc::new(TrackLocalStaticRTP::new(
        capability,
        "audio".to_owned(),
        "stream".to_owned(),
    ));
    remote
        .add_track(Arc::clone(&track) as Arc<dyn TrackLocal + Send + Sync>)
        .await
        .unwrap();

    let local = PeerConnection::new(PeerConnectionConfig {
        ice_servers: vec![],
        ..Default::default()
    })
    .await
    .unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    local.on_track(move |t| {
        let _ = tx.send(t);
    });

    let offer = remote.create_offer(None).await.unwrap();
    let mut gathered = remote.gathering_complete_promise().await;
    remote.set_local_description(offer).await.unwrap();
    let _ = gathered.recv().await;
    let sdp = remote.local_description().await.unwrap().sdp;
    local
        .set_remote_description(SessionDescription {
            sdp_type: SdpType::Offer,
            sdp,
        })
        .await
        .unwrap();
    let answer = local.create_answer(None).await.unwrap();
    local.set_local_description(answer).await.unwrap();
    local.gathering_complete().await;
    let answer_sdp = local.local_description().await.unwrap().sdp;
    remote
        .set_remote_description(RTCSessionDescription::answer(answer_sdp).unwrap())
        .await
        .unwrap();

    let (payload_type, samples_per_packet) = match &source {
        Source::G711(_) => (only.unwrap().payload_type, 160u32),
        Source::OpusSilence => (111, 960),
    };
    let writer = tokio::spawn(async move {
        let _keep = remote; // keep the peer alive while sending
        let frame = tone_frame();
        let mut encoder = match &source {
            Source::G711(law) => Some(G711Encoder::new(*law)),
            Source::OpusSilence => None,
        };
        let mut tick = tokio::time::interval(Duration::from_millis(20));
        for i in 0..PACKETS as u32 {
            tick.tick().await;
            let payload = match encoder.as_mut() {
                Some(e) => Bytes::from(e.encode_frame(&frame)),
                None => Bytes::from_static(&[0xF8, 0xFF, 0xFE]),
            };
            let packet = Packet {
                header: Header {
                    version: 2,
                    payload_type,
                    sequence_number: i as u16,
                    timestamp: i * samples_per_packet,
                    ssrc: 0x1234,
                    ..Default::default()
                },
                payload,
            };
            let _ = track.write_rtp(&packet).await;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    });

    let remote_track = timeout(Duration::from_secs(20), rx.recv())
        .await
        .expect("timed out waiting for the remote track")
        .expect("track channel closed");
    (local, remote_track, writer)
}

fn left_channel(pcm: &[u8]) -> Vec<i16> {
    pcm.as_chunks::<4>()
        .0
        .iter()
        .map(|c| i16::from_le_bytes([c[0], c[1]]))
        .collect()
}

fn rms(samples: &[i16]) -> f64 {
    let sum: f64 = samples.iter().map(|&s| f64::from(s).powi(2)).sum();
    (sum / samples.len().max(1) as f64).sqrt()
}

/// Reads samples until `want` loud frames are seen or the stream stalls; returns the loud
/// samples' left channel concatenated and the number of loud 20 ms frames.
async fn read_tone(track: &RemoteTrack, want: usize) -> (Vec<i16>, usize) {
    let mut loud = Vec::new();
    let mut frames = 0;
    while frames < want {
        let sample = match timeout(Duration::from_secs(3), track.read_sample()).await {
            Ok(Ok(s)) => s,
            _ => break,
        };
        for chunk in left_channel(&sample.pcm).as_chunks::<960>().0 {
            if rms(chunk) > 1000.0 {
                frames += 1;
                loud.extend_from_slice(chunk);
            }
        }
    }
    (loud, frames)
}

async fn tone_case(codec: &Codec, law: G711Law) {
    let (local, track, writer) = connect(Some(codec), Source::G711(law)).await;
    let (loud, frames) = read_tone(&track, 40).await;
    // The negotiated codec is read from the local answer: webrtc-rs `TrackRemote::codec()`
    // reports an empty codec for payload type 0 (PCMU), so the stage picks the decoder from
    // the first packet's payload type there.
    let answer = local.local_description().await.unwrap().sdp;
    let rtpmap = format!("{}/{}", &codec.mime[6..], codec.clock_rate);
    assert!(answer.contains(&rtpmap), "answer lacks {rtpmap}: {answer}");
    assert!(
        !answer.to_ascii_lowercase().contains("opus"),
        "answer offers opus"
    );
    assert!(frames >= 40, "only {frames} loud frames");
    let rising = loud.windows(2).filter(|w| w[0] <= 0 && w[1] > 0).count();
    let freq = rising as f64 / (loud.len() as f64 / 48_000.0);
    assert!(
        (freq - 1000.0).abs() <= 50.0,
        "dominant frequency {freq} Hz"
    );
    // `TrackLocalStaticRTP` overwrites the payload type, so foreign-PT handling is covered by
    // the unit tests in `inbound_audio/stage.rs`; here nothing may be counted foreign.
    assert_eq!(track.inbound_stats().foreign_payload_type, 0);
    writer.abort();
    local.close().await.unwrap();
}

#[tokio::test]
async fn pcmu_only_peer_is_decoded_as_1khz_tone() {
    tone_case(&PCMU, G711Law::Mu).await;
}

#[tokio::test]
async fn pcma_only_peer_is_decoded_as_1khz_tone() {
    tone_case(&PCMA, G711Law::A).await;
}

#[tokio::test]
async fn default_peer_still_negotiates_opus() {
    let (local, track, writer) = connect(None, Source::OpusSilence).await;
    let sample = timeout(Duration::from_secs(3), track.read_sample())
        .await
        .expect("read timed out")
        .expect("read failed");
    assert_eq!(track.codec().mime_type, "audio/opus");
    assert_eq!(sample.pcm.len() % 3840, 0);
    assert_eq!(track.inbound_stats().foreign_payload_type, 0);
    writer.abort();
    local.close().await.unwrap();
}
