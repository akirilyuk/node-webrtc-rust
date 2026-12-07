//! RFC 4733 DTMF over real webrtc-rs peers on loopback.
//!
//! * send: the nwr `LocalAudioTrack` (offerer) against a webrtc-rs peer that accepts only
//!   PCMU + telephone-event; the peer records every RTP packet.
//! * receive: a webrtc-rs peer writes PCMU and telephone-event packets in one sequence space
//!   to the nwr `PeerConnection` (answerer); the track is read through `read_sample`.
//!
//! Run: `WEBRTC_INCLUDE_LOOPBACK_CANDIDATES=1 cargo test -p node-webrtc-rust-core --test dtmf -- --test-threads=1`

use std::any::Any;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::Bytes;
use node_webrtc_rust_core::{
    DtmfOptions, DtmfSendResult, LocalAudioTrack, PeerConnection, PeerConnectionConfig,
    RemoteTrack, SdpType, SessionDescription,
};
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::MediaEngine;
use webrtc::api::setting_engine::SettingEngine;
use webrtc::api::APIBuilder;
use webrtc::interceptor::registry::Registry;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::rtp::header::Header;
use webrtc::rtp::packet::Packet;
use webrtc::rtp_transceiver::rtp_codec::{
    RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType,
};
use webrtc::track::track_local::{TrackLocal, TrackLocalContext, TrackLocalWriter};

const PCMU_PT: u8 = 0;
const TE_PT: u8 = 101;

fn enable_loopback_candidates() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| std::env::set_var("WEBRTC_INCLUDE_LOOPBACK_CANDIDATES", "1"));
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

fn pcmu_params() -> RTCRtpCodecParameters {
    RTCRtpCodecParameters {
        capability: RTCRtpCodecCapability {
            mime_type: "audio/PCMU".to_owned(),
            clock_rate: 8000,
            channels: 0,
            sdp_fmtp_line: String::new(),
            rtcp_feedback: vec![],
        },
        payload_type: PCMU_PT,
        ..Default::default()
    }
}

fn telephone_event_params() -> RTCRtpCodecParameters {
    RTCRtpCodecParameters {
        capability: RTCRtpCodecCapability {
            mime_type: "audio/telephone-event".to_owned(),
            clock_rate: 8000,
            channels: 0,
            sdp_fmtp_line: "0-16".to_owned(),
            rtcp_feedback: vec![],
        },
        payload_type: TE_PT,
        ..Default::default()
    }
}

async fn build_peer(codecs: Vec<RTCRtpCodecParameters>, defaults: bool) -> Arc<RTCPeerConnection> {
    enable_loopback_candidates();
    let mut engine = MediaEngine::default();
    if defaults {
        engine.register_default_codecs().unwrap();
    }
    for c in codecs {
        engine.register_codec(c, RTPCodecType::Audio).unwrap();
    }
    let registry = register_default_interceptors(Registry::new(), &mut engine).unwrap();
    let mut setting = SettingEngine::default();
    setting.set_include_loopback_candidate(true);
    let api = APIBuilder::new()
        .with_media_engine(engine)
        .with_interceptor_registry(registry)
        .with_setting_engine(setting)
        .build();
    Arc::new(
        api.new_peer_connection(RTCConfiguration::default())
            .await
            .unwrap(),
    )
}

#[derive(Clone, Debug)]
struct Received {
    at: Instant,
    payload_type: u8,
    marker: bool,
    seq: u16,
    timestamp: u32,
    ssrc: u32,
    payload: Bytes,
    /// Header extensions as (id, value).
    mid: Option<(u8, Bytes)>,
}

/// Sender side under test: the nwr offerer with a `LocalAudioTrack` against a webrtc-rs peer
/// registering `remote_codecs` (and the defaults when `defaults`). Returns the connected
/// track, the remote's recorded packets and both peers.
async fn connect_sender(
    remote_codecs: Vec<RTCRtpCodecParameters>,
    defaults: bool,
) -> (
    PeerConnection,
    LocalAudioTrack,
    Arc<Mutex<Vec<Received>>>,
    Arc<RTCPeerConnection>,
) {
    let remote = build_peer(remote_codecs, defaults).await;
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
                        marker: packet.header.marker,
                        seq: packet.header.sequence_number,
                        timestamp: packet.header.timestamp,
                        ssrc: packet.header.ssrc,
                        payload: packet.payload.clone(),
                        mid: packet
                            .header
                            .extensions
                            .first()
                            .map(|e| (e.id, e.payload.clone())),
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
            sdp: answer_sdp,
        })
        .await
        .unwrap();
    (local, track, received, remote)
}

/// Writes 20 ms tone frames at 50 pps until `stop` is set.
fn spawn_audio(
    track: LocalAudioTrack,
    stop: Arc<std::sync::atomic::AtomicBool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let pcm = tone_20ms();
        let mut tick = tokio::time::interval(Duration::from_millis(20));
        while !stop.load(std::sync::atomic::Ordering::SeqCst) {
            tick.tick().await;
            let _ = track
                .write_sample(pcm.clone(), Duration::from_millis(20))
                .await;
        }
    })
}

async fn wait_for_media(received: &Arc<Mutex<Vec<Received>>>) {
    for _ in 0..200 {
        if received.lock().unwrap().len() > 10 {
            return;
        }
        sleep(Duration::from_millis(50)).await;
    }
    panic!("no media reached the remote peer");
}

#[tokio::test]
async fn send_dtmf_rejects_bad_input_before_touching_the_wire() {
    let track = LocalAudioTrack::new("a", "s");
    let o = DtmfOptions::default();
    assert_eq!(
        track.send_dtmf("12x", o).await.unwrap(),
        DtmfSendResult::InvalidDigits
    );
    assert_eq!(
        track.send_dtmf("", o).await.unwrap(),
        DtmfSendResult::InvalidDigits
    );
    assert_eq!(
        track.send_dtmf(&"1".repeat(33), o).await.unwrap(),
        DtmfSendResult::InvalidDigits
    );
    // Valid digits on an unbound track: nothing negotiated.
    assert_eq!(
        track.send_dtmf("1", o).await.unwrap(),
        DtmfSendResult::Unsupported
    );
}

#[tokio::test]
async fn send_dtmf_produces_rfc4733_packets_in_the_audio_sequence_space() {
    let (local, track, received, remote) =
        connect_sender(vec![pcmu_params(), telephone_event_params()], false).await;
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let audio = spawn_audio(track.clone(), Arc::clone(&stop));
    wait_for_media(&received).await;

    let result = track
        .send_dtmf("12,#", DtmfOptions::default())
        .await
        .unwrap();
    assert_eq!(result, DtmfSendResult::Sent);
    // Audio resumes afterwards.
    sleep(Duration::from_millis(400)).await;
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    audio.await.unwrap();
    sleep(Duration::from_millis(300)).await;
    let packets = received.lock().unwrap().clone();
    local.close().await.unwrap();
    let _ = remote.close().await;

    let events: Vec<&Received> = packets.iter().filter(|p| p.payload_type == TE_PT).collect();
    let audio_pkts: Vec<&Received> = packets
        .iter()
        .filter(|p| p.payload_type == PCMU_PT)
        .collect();
    assert!(!audio_pkts.is_empty());
    // Group by event timestamp, in order.
    let mut groups: Vec<Vec<&Received>> = Vec::new();
    for e in &events {
        match groups.last_mut() {
            Some(g) if g[0].timestamp == e.timestamp => g.push(e),
            _ => groups.push(vec![e]),
        }
    }
    let codes: Vec<u8> = groups.iter().map(|g| g[0].payload[0]).collect();
    assert_eq!(codes, vec![1, 2, 11], "event codes of 1, 2, #");
    for g in &groups {
        // 100 ms at 20 ms per packet: durations 160..=800, the last (end) one sent 3 times.
        let durations: Vec<u16> = g
            .iter()
            .map(|p| u16::from_be_bytes([p.payload[2], p.payload[3]]))
            .collect();
        assert_eq!(durations, vec![160, 320, 480, 640, 800, 800, 800]);
        let ends: Vec<bool> = g.iter().map(|p| p.payload[1] & 0x80 != 0).collect();
        assert_eq!(ends, vec![false, false, false, false, true, true, true]);
        assert_eq!(
            g.iter().filter(|p| p.marker).count(),
            1,
            "marker on the first packet only"
        );
        assert!(g[0].marker);
        assert!(g.iter().all(|p| p.payload.len() == 4));
    }
    for g in &groups {
        for pair in g[4..].windows(2) {
            let step = pair[1].at.duration_since(pair[0].at);
            assert!(
                step >= Duration::from_millis(15),
                "end packets back to back: {step:?}"
            );
        }
    }
    let mid_of = |p: &Received| p.mid.clone();
    let audio_mid = mid_of(audio_pkts[0]);
    // Guard: nwr registers no SDES MID today (both None). If MID registration is added, audio packets gain it via TrackLocalStaticRTP and this fails until DTMF copies it too.
    for e in &events {
        assert_eq!(
            mid_of(e),
            audio_mid,
            "telephone-event MID differs from audio"
        );
    }
    // A >= 500 ms pause between "2" and "#".
    let gap = groups[2][0].at.duration_since(groups[1].last().unwrap().at);
    assert!(gap >= Duration::from_millis(500), "pause {gap:?}");
    // No audio frame arrives while any event is in progress (first to last event packet).
    let (first, last) = (events.first().unwrap().at, events.last().unwrap().at);
    for a in &audio_pkts {
        assert!(
            a.at < first || a.at > last,
            "audio packet interleaved with an event"
        );
    }
    // One SSRC and one gap-free sequence space across audio and events.
    let ssrc = packets[0].ssrc;
    assert!(packets.iter().all(|p| p.ssrc == ssrc));
    let mut by_arrival = packets.clone();
    by_arrival.sort_by_key(|p| p.at);
    for pair in by_arrival.windows(2) {
        assert_eq!(
            pair[1].seq.wrapping_sub(pair[0].seq),
            1,
            "sequence gap between {:?} and {:?}",
            (pair[0].payload_type, pair[0].seq),
            (pair[1].payload_type, pair[1].seq)
        );
    }
    // The media clock moved past the events: audio after them is later than the last event.
    let last_event_ts = events.last().unwrap().timestamp;
    let after = audio_pkts
        .iter()
        .find(|a| a.at > last)
        .expect("audio resumed");
    assert!(
        after.timestamp.wrapping_sub(last_event_ts) >= 800,
        "media clock did not skip the tone"
    );
}

#[tokio::test]
async fn send_dtmf_is_unsupported_without_telephone_event() {
    let (local, track, received, remote) = connect_sender(vec![pcmu_params()], false).await;
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let audio = spawn_audio(track.clone(), Arc::clone(&stop));
    wait_for_media(&received).await;
    // nwr always offers telephone-event; the remote did not register it, so it is not in the
    // answer and nothing was negotiated.
    let result = track.send_dtmf("1", DtmfOptions::default()).await.unwrap();
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    audio.await.unwrap();
    assert_eq!(result, DtmfSendResult::Unsupported);
    assert!(received
        .lock()
        .unwrap()
        .iter()
        .all(|p| p.payload_type == PCMU_PT));
    local.close().await.unwrap();
    let _ = remote.close().await;
}

#[tokio::test]
async fn send_dtmf_is_unsupported_when_opus_is_negotiated() {
    let (local, track, received, remote) =
        connect_sender(vec![telephone_event_params()], true).await;
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let audio = spawn_audio(track.clone(), Arc::clone(&stop));
    wait_for_media(&received).await;
    let result = track.send_dtmf("1", DtmfOptions::default()).await.unwrap();
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    audio.await.unwrap();
    assert_eq!(
        track.negotiated_format().await.unwrap().mime_type,
        "audio/opus"
    );
    assert_eq!(result, DtmfSendResult::Unsupported);
    local.close().await.unwrap();
    let _ = remote.close().await;
}

/// Local track that exposes the bound writer so the test can send any payload type.
struct RawTrack {
    bound: tokio::sync::Mutex<Option<(u32, Arc<dyn TrackLocalWriter + Send + Sync>)>>,
}

#[async_trait]
impl TrackLocal for RawTrack {
    async fn bind(&self, t: &TrackLocalContext) -> webrtc::error::Result<RTCRtpCodecParameters> {
        let codec = t
            .codec_parameters()
            .iter()
            .find(|c| c.capability.mime_type.eq_ignore_ascii_case("audio/PCMU"))
            .cloned()
            .ok_or(webrtc::error::Error::ErrUnsupportedCodec)?;
        *self.bound.lock().await = Some((t.ssrc(), t.write_stream()));
        Ok(codec)
    }

    async fn unbind(&self, _t: &TrackLocalContext) -> webrtc::error::Result<()> {
        *self.bound.lock().await = None;
        Ok(())
    }

    fn id(&self) -> &str {
        "raw"
    }

    fn rid(&self) -> Option<&str> {
        None
    }

    fn stream_id(&self) -> &str {
        "raw-stream"
    }

    fn kind(&self) -> RTPCodecType {
        RTPCodecType::Audio
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

async fn connect_receiver() -> (
    PeerConnection,
    RemoteTrack,
    Arc<RawTrack>,
    Arc<RTCPeerConnection>,
) {
    let remote = build_peer(vec![pcmu_params(), telephone_event_params()], false).await;
    let raw = Arc::new(RawTrack {
        bound: tokio::sync::Mutex::new(None),
    });
    remote
        .add_track(Arc::clone(&raw) as Arc<dyn TrackLocal + Send + Sync>)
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
    // The track exists only after the first RTP packet: the caller writes while waiting.
    let raw2 = Arc::clone(&raw);
    let kick = tokio::spawn(async move {
        let mut seq = 60_000u16;
        for _ in 0..200 {
            sleep(Duration::from_millis(20)).await;
            let bound = raw2.bound.lock().await.clone();
            if let Some((ssrc, w)) = bound {
                let _ = w
                    .write_rtp(&Packet {
                        header: Header {
                            version: 2,
                            payload_type: PCMU_PT,
                            sequence_number: seq,
                            timestamp: 0,
                            ssrc,
                            ..Default::default()
                        },
                        payload: Bytes::from(vec![0xFFu8; 160]),
                    })
                    .await;
                seq = seq.wrapping_add(1);
            }
        }
    });
    let track = timeout(Duration::from_secs(20), rx.recv())
        .await
        .expect("timed out waiting for the remote track")
        .expect("track channel closed");
    kick.abort();
    (local, track, raw, remote)
}

#[tokio::test]
async fn received_digits_are_reported_once_per_tone_and_cause_no_loss() {
    let (local, track, raw, remote) = connect_receiver().await;
    let mut digits = track.subscribe_dtmf();
    // Drive the stage like production does.
    let reader = {
        let track = track.clone();
        tokio::spawn(async move { while track.read_sample().await.is_ok() {} })
    };
    let (ssrc, writer) = raw.bound.lock().await.clone().expect("bound");
    let mut seq = 1_000u16;
    let mut ts = 160_000u32;
    let send = |pt: u8, ts: u32, payload: Vec<u8>, seq: &mut u16| {
        let packet = Packet {
            header: Header {
                version: 2,
                payload_type: pt,
                sequence_number: *seq,
                timestamp: ts,
                ssrc,
                ..Default::default()
            },
            payload: Bytes::from(payload),
        };
        *seq = seq.wrapping_add(1);
        let w = Arc::clone(&writer);
        async move { w.write_rtp(&packet).await.unwrap() }
    };
    let event = |code: u8, end: bool, duration: u16| {
        let d = duration.to_be_bytes();
        vec![code, (u8::from(end) << 7) | 10, d[0], d[1]]
    };
    let mut tick = tokio::time::interval(Duration::from_millis(20));
    for _ in 0..10 {
        tick.tick().await;
        send(PCMU_PT, ts, vec![0xFF; 160], &mut seq).await;
        ts += 160;
    }
    for code in [1u8, 2, 3, 11] {
        let event_ts = ts;
        for d in [160u16, 320] {
            tick.tick().await;
            send(TE_PT, event_ts, event(code, false, d), &mut seq).await;
        }
        for _ in 0..3 {
            send(TE_PT, event_ts, event(code, true, 480), &mut seq).await;
        }
        ts += 480;
        // A media packet between events, in sequence.
        tick.tick().await;
        send(PCMU_PT, ts, vec![0xFF; 160], &mut seq).await;
        ts += 160;
    }
    for _ in 0..10 {
        tick.tick().await;
        send(PCMU_PT, ts, vec![0xFF; 160], &mut seq).await;
        ts += 160;
    }
    let mut got = String::new();
    while got.len() < 4 {
        match timeout(Duration::from_secs(2), digits.recv()).await {
            Ok(Ok(d)) => got.push(d.digit),
            other => panic!("digits so far {got:?}: {other:?}"),
        }
    }
    // Nothing more arrives for the repeats.
    assert!(timeout(Duration::from_millis(300), digits.recv())
        .await
        .is_err());
    assert_eq!(got, "123#");
    let stats = track.inbound_stats();
    assert_eq!(
        stats.lost, 0,
        "telephone-event packets must not look like loss"
    );
    assert_eq!(
        stats.foreign_payload_type, 0,
        "telephone-event is not foreign"
    );
    reader.abort();
    local.close().await.unwrap();
    let _ = remote.close().await;
}

#[tokio::test]
async fn cancelled_send_dtmf_resumes_audio() {
    let (local, track, received, remote) =
        connect_sender(vec![pcmu_params(), telephone_event_params()], false).await;
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let audio = spawn_audio(track.clone(), Arc::clone(&stop));
    wait_for_media(&received).await;
    let timed_out = timeout(
        Duration::from_millis(50),
        track.send_dtmf("1234", DtmfOptions::default()),
    )
    .await;
    assert!(timed_out.is_err(), "send finished inside 50 ms");
    let cancelled_at = Instant::now();
    sleep(Duration::from_millis(200)).await;
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    audio.await.unwrap();
    let resumed = received.lock().unwrap().iter().any(|p| {
        p.payload_type == PCMU_PT
            && p.at > cancelled_at
            && p.at < cancelled_at + Duration::from_millis(200)
    });
    assert!(resumed, "audio did not resume after the cancelled send");
    // The media clock moved past what the cancelled event used: no stall or backwards jump.
    {
        let got = received.lock().unwrap();
        let last_event = got
            .iter()
            .rposition(|p| p.payload_type == TE_PT)
            .expect("event packets were sent");
        let duration = u32::from(u16::from_be_bytes([
            got[last_event].payload[2],
            got[last_event].payload[3],
        ]));
        let first_audio = got[last_event + 1..]
            .iter()
            .find(|p| p.payload_type == PCMU_PT)
            .expect("audio after the cancelled event");
        let delta = first_audio
            .timestamp
            .wrapping_sub(got[last_event].timestamp);
        assert!(
            delta >= duration && delta <= duration + 160,
            "first audio ts is {delta} after the event start, event duration {duration} (expected duration, or +160 if the last stamped packet was cut mid-write)"
        );
    }
    // The gate is free again: a new send is not blocked.
    let again = timeout(
        Duration::from_secs(3),
        track.send_dtmf("1", DtmfOptions::default()),
    )
    .await;
    assert_eq!(again.unwrap().unwrap(), DtmfSendResult::Sent);
    local.close().await.unwrap();
    let _ = remote.close().await;
}
