//! Integration tests for peer connections.
//!
//! Run serially in CI/local integration (`--test-threads=1`) — parallel runs flake on shared ICE.

use std::any::Any;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use node_webrtc_rust_core::{
    ConnectionState, DataChannelState, DtmfOptions, LocalAudioTrack, OfferOptions, PeerConnection,
    PeerConnectionConfig, RtpTransceiverDirection, RtpTransceiverInit, SdpType, SessionDescription,
    TrackKind, TransceiverSource,
};
use tokio::time::{sleep, timeout};
use webrtc::api::media_engine::MediaEngine;
use webrtc::api::setting_engine::SettingEngine;
use webrtc::api::APIBuilder;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::rtp::packet::Packet;
use webrtc::rtp_transceiver::rtp_codec::{
    RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType,
};
use webrtc::track::track_local::{TrackLocal, TrackLocalContext};

/// Gather loopback candidates (see `WEBRTC_INCLUDE_LOOPBACK_CANDIDATES`); must run before the first
/// `PeerConnection::new` in this process because the setting engine is built once.
fn enable_loopback_candidates() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| std::env::set_var("WEBRTC_INCLUDE_LOOPBACK_CANDIDATES", "1"));
}

fn test_config() -> PeerConnectionConfig {
    enable_loopback_candidates();
    // Loopback peers use host candidates only, no STUN: a STUN hostname makes gathering wait on an unbounded DNS lookup (webrtc-ice), which hung CI when the resolver stalled (2026-10-08). They also gather loopback candidates: with the macOS application firewall on, inbound UDP on en0 to an unsigned test binary is dropped, while lo0 is exempt.
    PeerConnectionConfig {
        ice_servers: vec![],
        ..Default::default()
    }
}

async fn signal_pair(offer: &PeerConnection, answer: &PeerConnection) {
    let _ = offer
        .create_data_channel("_signal", None)
        .await
        .expect("create signal channel");

    let offer_desc = offer.create_offer(None).await.expect("create offer");
    offer
        .set_local_description(offer_desc)
        .await
        .expect("set local offer");
    offer.gathering_complete().await;

    let local_offer = offer
        .local_description()
        .await
        .expect("local offer missing");
    answer
        .set_remote_description(local_offer)
        .await
        .expect("set remote offer");

    let answer_desc = answer.create_answer(None).await.expect("create answer");
    answer
        .set_local_description(answer_desc)
        .await
        .expect("set local answer");
    answer.gathering_complete().await;

    let local_answer = answer
        .local_description()
        .await
        .expect("local answer missing");
    offer
        .set_remote_description(local_answer)
        .await
        .expect("set remote answer");
}

/// Pause so the next test in the same process can bind ICE ports (serial test harness).
async fn settle_after_peer_activity() {
    sleep(Duration::from_millis(1_000)).await;
}

async fn close_single_peer(pc: &PeerConnection) {
    pc.close().await.expect("close pc");
    pc.close().await.expect("idempotent close pc");
    settle_after_peer_activity().await;
}

async fn close_peer_pair(pc1: &PeerConnection, pc2: &PeerConnection) {
    pc1.close().await.expect("close pc1");
    pc2.close().await.expect("close pc2");
    settle_after_peer_activity().await;
}

async fn wait_for_connection(pc: &PeerConnection) {
    const PER_ATTEMPT: Duration = Duration::from_secs(25);
    for attempt in 1..=2u32 {
        let result = timeout(PER_ATTEMPT, async {
            loop {
                match pc.connection_state() {
                    ConnectionState::Connected => return,
                    ConnectionState::Failed | ConnectionState::Closed => {
                        panic!("connection failed: {:?}", pc.connection_state());
                    }
                    _ => sleep(Duration::from_millis(50)).await,
                }
            }
        })
        .await;
        if result.is_ok() {
            return;
        }
        if attempt < 2 {
            sleep(Duration::from_millis(500)).await;
            continue;
        }
        result.expect("timed out waiting for connection");
    }
}

async fn wait_for_data_channel_open(dc: &node_webrtc_rust_core::DataChannel) {
    timeout(Duration::from_secs(10), async {
        loop {
            if dc.ready_state() == DataChannelState::Open {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("timed out waiting for data channel open");
}

#[tokio::test]
async fn test_two_peers_connect() {
    let config = test_config();
    let pc1 = PeerConnection::new(config.clone())
        .await
        .expect("create pc1");
    let pc2 = PeerConnection::new(config).await.expect("create pc2");

    signal_pair(&pc1, &pc2).await;

    wait_for_connection(&pc1).await;
    wait_for_connection(&pc2).await;

    close_peer_pair(&pc1, &pc2).await;
}

#[tokio::test]
async fn test_data_channel_round_trip() {
    let config = test_config();
    let pc1 = PeerConnection::new(config.clone())
        .await
        .expect("create pc1");
    let pc2 = PeerConnection::new(config).await.expect("create pc2");

    let mut pc2_events = pc2.subscribe_events();

    let dc1 = pc1
        .create_data_channel("chat", None)
        .await
        .expect("create data channel");

    signal_pair(&pc1, &pc2).await;

    let dc2 = timeout(Duration::from_secs(10), pc2_events.data_channels.recv())
        .await
        .expect("timed out waiting for dc2")
        .expect("no data channel received");

    let (msg_tx, mut msg_rx) = tokio::sync::mpsc::channel(4);
    dc2.on_message(move |msg| {
        let _ = msg_tx.try_send(msg);
    });

    wait_for_data_channel_open(&dc1).await;

    dc1.send_text("hello").await.expect("send text");
    dc1.send_binary_slice(&[1, 2, 3])
        .await
        .expect("send binary");

    let text_msg = timeout(Duration::from_secs(10), msg_rx.recv())
        .await
        .expect("timed out waiting for text")
        .expect("no text message");

    assert!(text_msg.is_string);
    assert_eq!(text_msg.data.as_ref(), b"hello");

    let binary_msg = timeout(Duration::from_secs(10), msg_rx.recv())
        .await
        .expect("timed out waiting for binary")
        .expect("no binary message");
    assert!(!binary_msg.is_string);
    assert_eq!(binary_msg.data.as_ref(), &[1, 2, 3]);

    close_peer_pair(&pc1, &pc2).await;
}

#[tokio::test]
async fn test_messages_before_on_message_are_buffered_in_order() {
    let config = test_config();
    let pc1 = PeerConnection::new(config.clone())
        .await
        .expect("create pc1");
    let pc2 = PeerConnection::new(config).await.expect("create pc2");

    let slot: std::sync::Arc<std::sync::Mutex<Option<node_webrtc_rust_core::DataChannel>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    let slot_in = std::sync::Arc::clone(&slot);
    pc2.on_data_channel(move |dc| {
        if dc.label() == "early" {
            *slot_in.lock().unwrap() = Some(dc);
        }
    });

    let dc1 = pc1
        .create_data_channel("early", None)
        .await
        .expect("create data channel");
    let dc1_sender = std::sync::Arc::new(dc1);
    let sender = std::sync::Arc::clone(&dc1_sender);
    let handle = tokio::runtime::Handle::current();
    dc1_sender.on_open(move || {
        let sender = sender;
        handle.spawn(async move {
            for i in 0..5 {
                sender.send_text(&format!("m{i}")).await.expect("send");
            }
        });
    });

    signal_pair(&pc1, &pc2).await;
    wait_for_connection(&pc1).await;
    wait_for_connection(&pc2).await;

    let dc2 = timeout(Duration::from_secs(10), async {
        loop {
            if let Some(dc) = slot.lock().unwrap().take() {
                return dc;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("timed out waiting for dc2");

    // All five have arrived by now, with no handler registered.
    sleep(Duration::from_millis(500)).await;

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    dc2.on_message(move |msg| {
        let _ = tx.send(String::from_utf8(msg.data.to_vec()).unwrap());
    });

    for i in 0..5 {
        let got = timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out waiting for buffered message")
            .expect("channel closed");
        assert_eq!(got, format!("m{i}"));
    }

    dc1_sender.send_text("m5").await.expect("send m5");
    let got = timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for m5")
        .expect("channel closed");
    assert_eq!(got, "m5");

    close_peer_pair(&pc1, &pc2).await;
}

#[tokio::test]
async fn test_close_before_data_channel_established() {
    let config = test_config();
    let pc1 = PeerConnection::new(config.clone())
        .await
        .expect("create pc1");
    let pc2 = PeerConnection::new(config).await.expect("create pc2");

    let _dc1 = pc1
        .create_data_channel("chat", None)
        .await
        .expect("create data channel");

    signal_pair(&pc1, &pc2).await;

    pc1.close().await.expect("close pc1 before dc open");
    pc2.close().await.expect("close pc2 before dc open");
    settle_after_peer_activity().await;
}

#[tokio::test]
async fn test_add_audio_track() {
    let config = test_config();
    let pc1 = PeerConnection::new(config).await.expect("create pc1");

    let track = LocalAudioTrack::new("audio-1", "stream-1");
    pc1.add_track(track.as_track_local())
        .await
        .expect("add track");

    close_single_peer(&pc1).await;
}

#[tokio::test]
async fn test_audio_track_exchange() {
    let config = test_config();
    let pc1 = PeerConnection::new(config.clone())
        .await
        .expect("create pc1");
    let pc2 = PeerConnection::new(config).await.expect("create pc2");

    let mut pc2_events = pc2.subscribe_events();

    let track = LocalAudioTrack::new("audio-1", "stream-1");
    pc1.add_track(track.as_track_local())
        .await
        .expect("add track");

    signal_pair(&pc1, &pc2).await;

    wait_for_connection(&pc1).await;
    wait_for_connection(&pc2).await;

    track
        .write_sample_slice(&[0u8; 960], Duration::from_millis(5))
        .await
        .expect("write sample");

    let remote = timeout(Duration::from_secs(10), pc2_events.tracks.recv())
        .await
        .expect("timed out waiting for remote track")
        .expect("no remote track received");

    assert_eq!(remote.kind(), node_webrtc_rust_core::TrackKind::Audio);
    assert_eq!(remote.id(), "audio-1");

    track
        .write_sample_slice(&[0u8; 3_840], Duration::from_millis(20))
        .await
        .expect("stream pcm");

    let sample = timeout(Duration::from_secs(10), remote.read_sample())
        .await
        .expect("timed out waiting for pcm")
        .expect("read sample");
    assert_eq!(sample.pcm.len(), 3_840);

    close_peer_pair(&pc1, &pc2).await;
}

#[tokio::test]
async fn test_write_sample_with_shared_bytes() {
    let track = LocalAudioTrack::new("audio-1", "stream-1");
    let payload = Bytes::from_static(&[0u8; 3_840]);
    track
        .write_sample(payload, Duration::from_millis(20))
        .await
        .expect("write sample");
}

#[tokio::test]
async fn test_ice_candidate_generation() {
    let config = test_config();
    let pc = PeerConnection::new(config).await.expect("create pc");

    let mut events = pc.subscribe_events();
    let _ = pc
        .create_data_channel("ice-test", None)
        .await
        .expect("create dc");

    let offer = pc.create_offer(None).await.expect("create offer");
    pc.set_local_description(offer).await.expect("set local");

    let mut saw_candidate = false;
    let gather_timeout = timeout(Duration::from_secs(10), async {
        while let Some(candidate) = events.ice_candidates.recv().await {
            if let Some(c) = candidate {
                assert!(!c.candidate.is_empty());
                saw_candidate = true;
            } else {
                break;
            }
        }
    })
    .await;

    assert!(gather_timeout.is_ok(), "ICE gathering timed out");
    assert!(saw_candidate, "expected at least one ICE candidate");

    close_single_peer(&pc).await;
}

#[tokio::test]
async fn test_replace_track_swaps_outbound_audio() {
    let config = test_config();
    let pc1 = PeerConnection::new(config.clone())
        .await
        .expect("create pc1");
    let pc2 = PeerConnection::new(config).await.expect("create pc2");

    let mut pc2_events = pc2.subscribe_events();

    let track_a = LocalAudioTrack::new("audio-a", "stream-a");
    let sender = pc1
        .add_track(track_a.as_track_local())
        .await
        .expect("add track a");

    signal_pair(&pc1, &pc2).await;
    wait_for_connection(&pc1).await;
    wait_for_connection(&pc2).await;

    track_a
        .write_sample_slice(&[0u8; 960], Duration::from_millis(5))
        .await
        .expect("prime track a");

    let remote_a = timeout(Duration::from_secs(10), pc2_events.tracks.recv())
        .await
        .expect("timed out waiting for remote track")
        .expect("no remote track");
    assert_eq!(remote_a.id(), "audio-a");

    let track_b = LocalAudioTrack::new("audio-b", "stream-b");
    sender
        .replace_track(Some(track_b.as_track_local()))
        .await
        .expect("replace track");

    track_b
        .write_sample_slice(&[0u8; 960], Duration::from_millis(5))
        .await
        .expect("prime track b");

    // Same transceiver — track id on the wire stays the initial id; remote still receives RTP.
    let packet = timeout(Duration::from_secs(10), remote_a.read_rtp())
        .await
        .expect("timed out waiting for rtp after replace")
        .expect("read rtp");
    assert!(!packet.payload.is_empty());

    close_peer_pair(&pc1, &pc2).await;
}

#[tokio::test]
async fn test_offer_to_receive_audio_adds_audio_mline() {
    let pc = PeerConnection::new(test_config()).await.expect("create pc");
    let desc = pc
        .create_offer(Some(OfferOptions {
            offer_to_receive_audio: true,
            ..Default::default()
        }))
        .await
        .expect("create offer");
    assert!(desc.sdp.contains("m=audio"));
    close_single_peer(&pc).await;
}

#[tokio::test]
async fn test_offer_sdp_opus_fmtp_without_maxaveragebitrate_when_env_unset() {
    let pc = PeerConnection::new(test_config()).await.expect("create pc");
    let track = LocalAudioTrack::new("audio-1", "stream-1");
    pc.add_track(track.as_track_local())
        .await
        .expect("add track");
    let desc = pc.create_offer(None).await.expect("create offer");
    assert!(
        !desc.sdp.contains("maxaveragebitrate"),
        "offer SDP must omit maxaveragebitrate when WEBRTC_OPUS_BITRATE_BPS is unset (got fmtp lines: {:?})",
        desc.sdp
            .lines()
            .filter(|l| l.contains("fmtp") || l.contains("opus"))
            .collect::<Vec<_>>(),
    );
    assert!(desc.sdp.contains("stereo=1"));
    assert!(desc.sdp.contains("useinbandfec=1"));
    close_single_peer(&pc).await;
}

#[tokio::test]
async fn test_offer_to_receive_video_returns_error() {
    let pc = PeerConnection::new(test_config()).await.expect("create pc");
    let err = pc
        .create_offer(Some(OfferOptions {
            offer_to_receive_video: true,
            ..Default::default()
        }))
        .await
        .expect_err("video receive should fail");
    assert!(err.to_string().contains("offerToReceiveVideo"));
    close_single_peer(&pc).await;
}

#[tokio::test]
async fn test_remove_track_detaches_sender() {
    let config = test_config();
    let pc1 = PeerConnection::new(config.clone())
        .await
        .expect("create pc1");
    let pc2 = PeerConnection::new(config).await.expect("create pc2");

    let track = LocalAudioTrack::new("audio-1", "stream-1");
    let sender = pc1
        .add_track(track.as_track_local())
        .await
        .expect("add track");

    signal_pair(&pc1, &pc2).await;
    wait_for_connection(&pc1).await;

    pc1.remove_track(&sender).await.expect("remove track");

    close_peer_pair(&pc1, &pc2).await;
}

#[tokio::test]
async fn test_add_transceiver_recvonly_audio() {
    let pc = PeerConnection::new(test_config()).await.expect("create pc");
    let transceiver = pc
        .add_transceiver(
            TransceiverSource::Kind(TrackKind::Audio),
            Some(RtpTransceiverInit {
                direction: RtpTransceiverDirection::Recvonly,
            }),
        )
        .await
        .expect("add transceiver");

    assert_eq!(transceiver.kind(), TrackKind::Audio);
    assert_eq!(transceiver.direction(), RtpTransceiverDirection::Recvonly);
    assert!(!transceiver.stopped());

    let listed = pc.get_transceivers().await;
    assert_eq!(listed.len(), 1);
    assert_eq!(pc.get_senders().await.len(), 1);
    assert_eq!(pc.get_receivers().await.len(), 1);

    let offer = pc.create_offer(None).await.expect("create offer");
    assert!(offer.sdp.contains("m=audio"));

    close_single_peer(&pc).await;
}

#[tokio::test]
async fn test_add_transceiver_from_local_track() {
    let pc = PeerConnection::new(test_config()).await.expect("create pc");
    let track = LocalAudioTrack::new("tx-a1", "stream-1");
    let transceiver = pc
        .add_transceiver(TransceiverSource::Track(track.as_track_local()), None)
        .await
        .expect("add transceiver from track");

    assert_eq!(transceiver.kind(), TrackKind::Audio);
    assert_eq!(transceiver.direction(), RtpTransceiverDirection::Sendrecv);

    close_single_peer(&pc).await;
}

#[tokio::test]
async fn test_transceiver_set_direction_and_stop() {
    let pc = PeerConnection::new(test_config()).await.expect("create pc");
    let transceiver = pc
        .add_transceiver(
            TransceiverSource::Kind(TrackKind::Audio),
            Some(RtpTransceiverInit {
                direction: RtpTransceiverDirection::Recvonly,
            }),
        )
        .await
        .expect("add transceiver");

    transceiver
        .set_direction(RtpTransceiverDirection::Inactive)
        .await;
    assert_eq!(transceiver.direction(), RtpTransceiverDirection::Inactive);

    transceiver.stop().await.expect("stop transceiver");
    assert!(transceiver.stopped());

    close_single_peer(&pc).await;
}

#[tokio::test]
async fn test_connection_close() {
    let config = test_config();
    let pc1 = PeerConnection::new(config.clone())
        .await
        .expect("create pc1");
    let pc2 = PeerConnection::new(config).await.expect("create pc2");

    signal_pair(&pc1, &pc2).await;
    wait_for_connection(&pc1).await;

    close_peer_pair(&pc1, &pc2).await;

    assert_eq!(pc1.connection_state(), ConnectionState::Closed);
    assert_eq!(pc2.connection_state(), ConnectionState::Closed);
}

#[tokio::test]
async fn test_unresolvable_stun_host_does_not_stall_gathering() {
    enable_loopback_candidates();
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // Process-global; read by the first resolution, so set it before any peer in this test.
        std::env::set_var("WEBRTC_ICE_RESOLVE_TIMEOUT_MS", "300");
    });
    let config = PeerConnectionConfig {
        ice_servers: vec![node_webrtc_rust_core::IceServer {
            urls: vec!["stun:does-not-exist.invalid:19302".to_owned()],
            ..Default::default()
        }],
        ..Default::default()
    };
    let pc1 = PeerConnection::new(config.clone())
        .await
        .expect("create pc1");
    let pc2 = PeerConnection::new(config).await.expect("create pc2");
    assert_eq!(
        pc1.get_configuration().await.ice_servers[0].urls,
        vec!["stun:does-not-exist.invalid:19302"]
    );

    let mut pc2_events = pc2.subscribe_events();
    let dc1 = pc1
        .create_data_channel("chat", None)
        .await
        .expect("create data channel");

    let started = std::time::Instant::now();
    signal_pair(&pc1, &pc2).await;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "gathering took {:?}",
        started.elapsed()
    );

    let dc2 = timeout(Duration::from_secs(10), pc2_events.data_channels.recv())
        .await
        .expect("timed out waiting for dc2")
        .expect("no data channel received");
    let (msg_tx, mut msg_rx) = tokio::sync::mpsc::channel(4);
    dc2.on_message(move |msg| {
        let _ = msg_tx.try_send(msg);
    });
    wait_for_connection(&pc1).await;
    wait_for_connection(&pc2).await;
    wait_for_data_channel_open(&dc1).await;
    dc1.send_text("hello").await.expect("send text");
    let msg = timeout(Duration::from_secs(10), msg_rx.recv())
        .await
        .expect("timed out waiting for text")
        .expect("no text message");
    assert_eq!(msg.data.as_ref(), b"hello");

    close_peer_pair(&pc1, &pc2).await;
}

/// One connection of a track that is shared by several: the local nwr side, the remote
/// webrtc-rs side, and the RTP packets that reached the remote.
struct SharedTrackLink {
    local: PeerConnection,
    remote: Arc<RTCPeerConnection>,
    received: Arc<Mutex<Vec<Packet>>>,
}

impl SharedTrackLink {
    /// Connects `track` to a new remote that accepts only `codecs`.
    async fn connect(track: &LocalAudioTrack, codecs: &[(&str, u8, u32, u16)]) -> Self {
        Self::connect_local(track.as_track_local(), codecs).await
    }

    async fn connect_local(
        track: Arc<dyn TrackLocal + Send + Sync>,
        codecs: &[(&str, u8, u32, u16)],
    ) -> Self {
        let local = PeerConnection::new(test_config()).await.expect("local pc");
        let mut engine = MediaEngine::default();
        for (mime, payload_type, clock_rate, channels) in codecs {
            engine
                .register_codec(
                    RTCRtpCodecParameters {
                        capability: RTCRtpCodecCapability {
                            mime_type: (*mime).to_owned(),
                            clock_rate: *clock_rate,
                            channels: *channels,
                            ..Default::default()
                        },
                        payload_type: *payload_type,
                        ..Default::default()
                    },
                    RTPCodecType::Audio,
                )
                .expect("register codec");
        }
        let mut setting = SettingEngine::default();
        setting.set_include_loopback_candidate(true);
        let api = APIBuilder::new()
            .with_media_engine(engine)
            .with_setting_engine(setting)
            .build();
        let remote = Arc::new(
            api.new_peer_connection(RTCConfiguration::default())
                .await
                .expect("remote pc"),
        );
        let received: Arc<Mutex<Vec<Packet>>> = Arc::default();
        let sink = Arc::clone(&received);
        remote.on_track(Box::new(move |track, _, _| {
            let sink = Arc::clone(&sink);
            Box::pin(async move {
                while let Ok((packet, _)) = track.read_rtp().await {
                    sink.lock().unwrap().push(packet);
                }
            })
        }));

        local.add_track(track).await.expect("add track");
        let offer = local.create_offer(None).await.expect("create offer");
        local.set_local_description(offer).await.expect("set offer");
        local.gathering_complete().await;
        let offer_sdp = local.local_description().await.expect("offer").sdp;
        remote
            .set_remote_description(RTCSessionDescription::offer(offer_sdp).unwrap())
            .await
            .expect("remote offer");
        let answer = remote.create_answer(None).await.expect("create answer");
        let mut gathered = remote.gathering_complete_promise().await;
        remote
            .set_local_description(answer)
            .await
            .expect("set answer");
        let _ = gathered.recv().await;
        let answer_sdp = remote.local_description().await.expect("answer").sdp;
        local
            .set_remote_description(SessionDescription {
                sdp_type: SdpType::Answer,
                sdp: answer_sdp,
            })
            .await
            .expect("remote answer");
        wait_for_connection(&local).await;
        Self {
            local,
            remote,
            received,
        }
    }

    fn count(&self) -> usize {
        self.received.lock().unwrap().len()
    }

    fn packets(&self) -> Vec<Packet> {
        self.received.lock().unwrap().clone()
    }

    fn has_dtmf(&self) -> bool {
        let events = |p: &Packet| p.header.payload_type == TELEPHONE_EVENT.1;
        self.received.lock().unwrap().iter().any(events)
    }

    /// Asserts that every packet so far is the next one in a single sequence space and SSRC.
    fn assert_continuous(&self) {
        for pair in self.packets().windows(2) {
            let (a, b) = (&pair[0].header, &pair[1].header);
            assert_eq!(b.sequence_number, a.sequence_number.wrapping_add(1));
            assert_eq!(b.ssrc, a.ssrc);
        }
    }

    /// Waits until 10 more packets arrive. `what` names the failed expectation.
    async fn expect_audio(&self, what: &str) {
        let start = self.count();
        let arrived = timeout(Duration::from_secs(5), async {
            while self.count() < start + 10 {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(
            arrived.is_ok(),
            "{what}: only {} packets in 5 s",
            self.count() - start
        );
    }

    async fn close(&self) {
        self.local.close().await.expect("close local");
        self.remote.close().await.expect("close remote");
    }
}

const OPUS: (&str, u8, u32, u16) = ("audio/opus", 111, 48_000, 2);
const PCMU: (&str, u8, u32, u16) = ("audio/PCMU", 0, 8_000, 0);
const TELEPHONE_EVENT: (&str, u8, u32, u16) = ("audio/telephone-event", 101, 8_000, 0);

/// One writer at 50 frames/s until dropped. Records every `write_sample` error.
struct ToneWriter {
    task: tokio::task::JoinHandle<()>,
    errors: Arc<Mutex<Vec<String>>>,
}

impl ToneWriter {
    fn spawn(track: &LocalAudioTrack) -> Self {
        let track = track.clone();
        let errors: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink = Arc::clone(&errors);
        let pcm: Vec<u8> = (0..960)
            .flat_map(|i| {
                let phase = 2.0 * std::f64::consts::PI * 1_000.0 * f64::from(i) / 48_000.0;
                let s = ((10_000.0 * phase.sin()) as i16).to_le_bytes();
                [s[0], s[1], s[0], s[1]]
            })
            .collect();
        let pcm = Bytes::from(pcm);
        let task = tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(20));
            loop {
                tick.tick().await;
                let written = track.write_sample(pcm.clone(), Duration::from_millis(20));
                if let Err(error) = written.await {
                    sink.lock().unwrap().push(error.to_string());
                }
            }
        });
        Self { task, errors }
    }

    fn errors(&self) -> Vec<String> {
        self.errors.lock().unwrap().clone()
    }
}

impl Drop for ToneWriter {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The 1 kHz tone of [`ToneWriter`] as 20 ms of mu-law: 160 bytes that are not near-silence.
fn assert_pcmu_tone(packet: &Packet) {
    let payload = &packet.payload;
    assert_eq!(packet.header.payload_type, PCMU.1);
    assert_eq!(payload.len(), 160);
    // mu-law bytes are sent inverted; an exponent of 5 or more means a loud sample.
    let loud = payload.iter().filter(|b| (!**b >> 4) & 0x07 >= 5).count();
    assert!(loud > 80, "only {loud} of 160 samples are loud");
}

#[tokio::test]
async fn test_track_on_second_connection_is_heard_while_the_first_is_open() {
    let track = LocalAudioTrack::new("shared", "stream");
    let writer = ToneWriter::spawn(&track);
    let a = SharedTrackLink::connect(&track, &[OPUS]).await;
    a.expect_audio("first connection").await;

    let b = SharedTrackLink::connect(&track, &[OPUS]).await;
    b.expect_audio("second connection, first still open").await;
    // Only the newest connection is written to; the first one is idle.
    sleep(Duration::from_millis(200)).await;
    let idle = a.count();
    b.expect_audio("second connection").await;
    assert_eq!(a.count(), idle, "the older connection was written to");

    a.close().await;
    b.expect_audio("second connection after the first closed")
        .await;
    assert_eq!(writer.errors(), Vec::<String>::new());
    b.close().await;
    settle_after_peer_activity().await;
}

#[tokio::test]
async fn test_track_keeps_playing_when_the_first_remote_closes_before_the_local_side() {
    let track = LocalAudioTrack::new("shared", "stream");
    let writer = ToneWriter::spawn(&track);
    let a = SharedTrackLink::connect(&track, &[OPUS]).await;
    a.expect_audio("first connection").await;
    // The remote end is gone, the local side stays open with its binding.
    a.remote.close().await.expect("close remote a");

    let b = SharedTrackLink::connect(&track, &[OPUS]).await;
    b.expect_audio("second connection, first one dead").await;
    a.local.close().await.expect("close local a");
    b.expect_audio("second connection after the local close")
        .await;
    assert_eq!(writer.errors(), Vec::<String>::new());
    b.close().await;
    settle_after_peer_activity().await;
}

/// Delegates to a nwr track and keeps the context of its bind.
struct ContextProbe {
    track: Arc<dyn TrackLocal + Send + Sync>,
    context: Mutex<Option<TrackLocalContext>>,
}

#[async_trait]
impl TrackLocal for ContextProbe {
    async fn bind(&self, t: &TrackLocalContext) -> webrtc::error::Result<RTCRtpCodecParameters> {
        *self.context.lock().unwrap() = Some(t.clone());
        self.track.bind(t).await
    }

    async fn unbind(&self, t: &TrackLocalContext) -> webrtc::error::Result<()> {
        self.track.unbind(t).await
    }

    fn id(&self) -> &str {
        self.track.id()
    }

    fn rid(&self) -> Option<&str> {
        None
    }

    fn stream_id(&self) -> &str {
        self.track.stream_id()
    }

    fn kind(&self) -> RTPCodecType {
        self.track.kind()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[tokio::test]
async fn test_track_write_error_of_a_dead_older_connection_is_not_returned() {
    // The context of a connection that is closed: every write to it fails.
    let probe = Arc::new(ContextProbe {
        track: LocalAudioTrack::new("probe", "stream").as_track_local(),
        context: Mutex::new(None),
    });
    let dead = SharedTrackLink::connect_local(Arc::clone(&probe) as _, &[OPUS]).await;
    dead.close().await;
    drop(dead);
    let dead_context = probe.context.lock().unwrap().take().expect("bound once");

    let track = LocalAudioTrack::new("shared", "stream");
    track
        .as_track_local()
        .bind(&dead_context)
        .await
        .expect("bind the dead connection");
    let frame = Bytes::from(vec![0u8; 3_840]);
    let write = || track.write_sample(frame.clone(), Duration::from_millis(20));
    write().await.expect_err("only a dead connection is bound");

    let live = SharedTrackLink::connect(&track, &[OPUS]).await;
    let writer = ToneWriter::spawn(&track);
    live.expect_audio("live connection next to a dead one")
        .await;
    assert_eq!(writer.errors(), Vec::<String>::new());
    live.close().await;
    write().await.expect_err("the live connection is gone");
    settle_after_peer_activity().await;
}

#[tokio::test]
async fn test_track_resumes_on_the_first_connection_without_a_sequence_gap() {
    let track = LocalAudioTrack::new("shared", "stream");
    let writer = ToneWriter::spawn(&track);
    let a = SharedTrackLink::connect(&track, &[OPUS]).await;
    a.expect_audio("first connection").await;
    let b = SharedTrackLink::connect(&track, &[OPUS]).await;
    for _ in 0..3 {
        b.expect_audio("second connection").await;
    }
    let before = a.count();
    b.close().await;
    a.expect_audio("first connection after the second closed")
        .await;
    assert!(before > 0);
    a.assert_continuous();
    b.assert_continuous();
    assert_eq!(writer.errors(), Vec::<String>::new());
    a.close().await;
    settle_after_peer_activity().await;
}

#[tokio::test]
async fn test_replace_track_with_the_same_track_keeps_the_sequence() {
    let track = LocalAudioTrack::new("shared", "stream");
    let _writer = ToneWriter::spawn(&track);
    let a = SharedTrackLink::connect(&track, &[OPUS]).await;
    a.expect_audio("before replaceTrack").await;
    let senders = a.local.get_senders().await;
    senders[0]
        .replace_track(Some(track.as_track_local()))
        .await
        .expect("replace track");
    a.expect_audio("after replaceTrack").await;
    a.assert_continuous();
    a.close().await;
    settle_after_peer_activity().await;
}

#[tokio::test]
async fn test_replace_track_before_negotiation_does_not_take_the_audio() {
    let track = LocalAudioTrack::new("shared", "stream");
    let _writer = ToneWriter::spawn(&track);
    let a = SharedTrackLink::connect(&track, &[PCMU]).await;
    a.expect_audio("negotiated connection").await;

    let never_negotiated = PeerConnection::new(test_config()).await.expect("pc");
    let other = LocalAudioTrack::new("other", "stream");
    let sender = never_negotiated
        .add_track(other.as_track_local())
        .await
        .expect("add other track");
    sender
        .replace_track(Some(track.as_track_local()))
        .await
        .expect("replace track");
    a.expect_audio("after replaceTrack elsewhere").await;
    never_negotiated.close().await.expect("close");
    a.expect_audio("after the other connection closed").await;
    let format = track.negotiated_format().await.expect("bound format");
    assert_eq!(format.mime_type.to_ascii_lowercase(), "audio/pcmu");
    a.close().await;
    settle_after_peer_activity().await;
}

#[tokio::test]
async fn test_track_with_different_codecs_plays_on_the_newest_connection() {
    let track = LocalAudioTrack::new("shared", "stream");
    let writer = ToneWriter::spawn(&track);
    let opus = SharedTrackLink::connect(&track, &[OPUS]).await;
    opus.expect_audio("opus connection").await;

    let pcmu = SharedTrackLink::connect(&track, &[PCMU]).await;
    pcmu.expect_audio("newer pcmu connection").await;
    assert_pcmu_tone(pcmu.packets().last().unwrap());
    let format = track.negotiated_format().await.expect("bound format");
    assert_eq!(format.mime_type.to_ascii_lowercase(), "audio/pcmu");
    // The older connection is silent: it never gets the other codec's payload.
    sleep(Duration::from_millis(200)).await;
    let while_pcmu = opus.count();
    pcmu.expect_audio("pcmu connection").await;
    assert_eq!(opus.count(), while_pcmu);

    pcmu.close().await;
    opus.expect_audio("opus connection after pcmu closed").await;
    assert!(opus
        .packets()
        .iter()
        .all(|p| p.header.payload_type == OPUS.1));

    // Same the other way round: the older, idle connection closing changes nothing.
    let pcmu = SharedTrackLink::connect(&track, &[PCMU]).await;
    pcmu.expect_audio("second pcmu connection").await;
    opus.close().await;
    pcmu.expect_audio("pcmu connection after opus closed").await;
    assert_pcmu_tone(pcmu.packets().last().unwrap());
    assert_eq!(writer.errors(), Vec::<String>::new());
    pcmu.close().await;
    settle_after_peer_activity().await;
}

#[tokio::test]
async fn test_dtmf_stays_on_its_connection_and_fails_when_that_closes() {
    let track = LocalAudioTrack::new("shared", "stream");
    let _writer = ToneWriter::spawn(&track);
    let a = SharedTrackLink::connect(&track, &[PCMU, TELEPHONE_EVENT]).await;
    let b = SharedTrackLink::connect(&track, &[PCMU, TELEPHONE_EVENT]).await;
    b.expect_audio("second connection").await;

    let sending = {
        let track = track.clone();
        tokio::spawn(async move {
            track
                .send_dtmf(&"1".repeat(32), DtmfOptions::default())
                .await
        })
    };
    timeout(Duration::from_secs(5), async {
        while !b.has_dtmf() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("no DTMF on the newest connection");
    b.close().await;
    let result = timeout(Duration::from_secs(5), sending)
        .await
        .expect("DTMF went on after its connection closed")
        .unwrap();
    assert!(result.is_err(), "{result:?}");
    a.expect_audio("first connection after the DTMF ended")
        .await;
    assert!(!a.has_dtmf(), "the tone moved to the other connection");
    a.close().await;
    settle_after_peer_activity().await;
}

#[tokio::test]
async fn test_new_connection_is_heard_while_dtmf_runs_on_the_older_one() {
    let track = LocalAudioTrack::new("shared", "stream");
    let _writer = ToneWriter::spawn(&track);
    let a = SharedTrackLink::connect(&track, &[PCMU, TELEPHONE_EVENT]).await;
    a.expect_audio("first connection").await;
    let sending = {
        let track = track.clone();
        let options = DtmfOptions {
            duration_ms: 500,
            ..Default::default()
        };
        tokio::spawn(async move { track.send_dtmf(&"1".repeat(32), options).await })
    };
    let b = SharedTrackLink::connect(&track, &[PCMU, TELEPHONE_EVENT]).await;
    b.expect_audio("new connection during DTMF").await;
    assert!(!sending.is_finished());
    assert!(a.has_dtmf() && !b.has_dtmf());
    a.close().await;
    let result = timeout(Duration::from_secs(5), sending)
        .await
        .expect("DTMF went on after its connection closed")
        .unwrap();
    assert!(result.is_err(), "{result:?}");
    b.expect_audio("new connection after the old one closed")
        .await;
    b.assert_continuous();
    b.close().await;
    settle_after_peer_activity().await;
}
