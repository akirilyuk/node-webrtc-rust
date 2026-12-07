//! Per-remote-track inbound audio stage: reader task + reorder buffer + codec concealment
//! (Opus, PCMU, PCMA).
//!
//! One [`InboundStage`] is shared by every clone of a `RemoteTrack`. A dedicated task reads
//! raw RTP (webrtc-rs `TrackRemote::read` is not cancel-safe, so it is never wrapped in a
//! timeout) and forwards packets over an unbounded channel; `read_sample` waits on the
//! channel with a deadline from the reorder buffer.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use node_webrtc_rust_mixer::{AudioCodec, Frame, PayloadDecoder};
use tokio::sync::broadcast;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};
use webrtc::api::media_engine::MIME_TYPE_TELEPHONE_EVENT;
use webrtc::rtp_transceiver::rtp_receiver::RTCRtpReceiver;
use webrtc::track::track_remote::TrackRemote;

use super::conceal::conceal_lost;
use super::impair::{Impairment, ImpairmentConfig};
use super::reorder::{InboundReorderBuffer, StageOut};
use super::stats::{InboundAudioStageStats, InboundAudioStatsSnapshot};
use crate::debug_call;
use crate::dtmf::{DtmfDigit, DtmfReceiver};
use crate::error::CoreError;
use crate::media::{PcmSample, RtpPacket};

/// Channel backlog above which one warning per episode is logged.
const BACKLOG_WARN: usize = 500;
/// Backlog below which a new episode may be reported.
const BACKLOG_RESET: usize = 100;
/// Digits buffered per DTMF subscriber before the oldest is dropped.
const DTMF_CHANNEL_CAPACITY: usize = 64;

type RtpMsg = Result<RtpPacket, String>;

/// Reads one raw RTP packet from a webrtc-rs track.
pub(crate) async fn read_raw_rtp(track: &TrackRemote, track_id: &str) -> Result<RtpPacket, String> {
    debug_call!("core::media", "read_rtp", "id={}", track_id);
    let (packet, _) = track.read_rtp().await.map_err(|e| e.to_string())?;
    debug_call!(
        "core::media",
        "read_rtp:packet",
        "id={}, ssrc={}, seq={}, ts={}, pt={}, marker={}, payload_bytes={}",
        track_id,
        packet.header.ssrc,
        packet.header.sequence_number,
        packet.header.timestamp,
        packet.header.payload_type,
        packet.header.marker,
        packet.payload.len()
    );
    Ok(RtpPacket {
        payload: packet.payload,
        sequence_number: packet.header.sequence_number,
        timestamp: packet.header.timestamp,
        payload_type: packet.header.payload_type,
    })
}

struct StageState {
    rx: Option<UnboundedReceiver<RtpMsg>>,
    buffer: InboundReorderBuffer,
    decoder: PayloadDecoder,
    /// Payload type to codec; resolved once on the first read.
    payload_types: Option<PayloadTypeMap>,
    /// `telephone-event` payload types (RFC 4733), resolved with `payload_types`.
    dtmf_payload_types: HashSet<u8>,
    dtmf: DtmfReceiver,
    pending: VecDeque<StageOut>,
    ended: Option<String>,
    /// Disabled (raw) path only: test impairment, applied in arrival order with no reorder
    /// buffer or concealment, so the old behaviour can be measured on the same lossy link.
    raw_impairment: Option<Impairment>,
    raw_impairment_init: bool,
    raw_pending: VecDeque<RtpPacket>,
    raw_ended: Option<String>,
}

pub struct InboundStage {
    track: Arc<TrackRemote>,
    receiver: Option<Arc<RTCRtpReceiver>>,
    track_id: String,
    stats: Arc<InboundAudioStageStats>,
    enabled: AtomicBool,
    impairment: std::sync::Mutex<Option<ImpairmentConfig>>,
    started: AtomicBool,
    backlog: Arc<AtomicUsize>,
    dtmf_tx: broadcast::Sender<DtmfDigit>,
    state: tokio::sync::Mutex<StageState>,
}

/// RTP payload type to codec, from the negotiated receiver codecs.
type PayloadTypeMap = HashMap<u8, AudioCodec>;

fn opus_decoder() -> PayloadDecoder {
    PayloadDecoder::new(AudioCodec::Opus).expect("Opus decoder init")
}

/// Negotiated receive payload types.
#[derive(Debug, Default, PartialEq, Eq)]
struct ResolvedPayloadTypes {
    media: PayloadTypeMap,
    /// First media codec in negotiation order; seeds the decoder so concealment before the
    /// first media packet uses the right codec.
    first_media: Option<AudioCodec>,
    /// `telephone-event` payload types (RFC 4733).
    dtmf: HashSet<u8>,
}

/// Builds the maps from `(payload type, mime type)` pairs in negotiation order. With no
/// decodable codec the static G.711 types (0 PCMU, 8 PCMA) are assumed, plus `track_codec`
/// (the track's own codec) when it is a known media codec.
fn build_payload_types<'a>(
    codecs: impl IntoIterator<Item = (u8, &'a str)>,
    track_codec: Option<(u8, &str)>,
) -> ResolvedPayloadTypes {
    let mut out = ResolvedPayloadTypes::default();
    for (pt, mime) in codecs {
        if mime.eq_ignore_ascii_case(MIME_TYPE_TELEPHONE_EVENT) {
            out.dtmf.insert(pt);
        } else if let Some(codec) = AudioCodec::from_mime(mime) {
            out.media.insert(pt, codec);
            out.first_media.get_or_insert(codec);
        }
    }
    if out.media.is_empty() {
        out.media.insert(0, AudioCodec::Pcmu);
        out.media.insert(8, AudioCodec::Pcma);
        if let Some((pt, mime)) = track_codec {
            if let Some(codec) = AudioCodec::from_mime(mime) {
                out.media.insert(pt, codec);
                out.first_media = Some(codec);
            }
        }
    }
    out
}

/// Resolves the negotiated payload types from the receiver (or the track when absent).
async fn resolve_payload_types(
    track: &TrackRemote,
    receiver: Option<&RTCRtpReceiver>,
) -> ResolvedPayloadTypes {
    let params = match receiver {
        Some(receiver) => receiver.get_parameters().await.codecs,
        None => Vec::new(),
    };
    let c = track.codec();
    build_payload_types(
        params
            .iter()
            .map(|c| (c.payload_type, c.capability.mime_type.as_str())),
        Some((c.payload_type, c.capability.mime_type.as_str())),
    )
}

/// Returns true when `packet` carries a codec in `map`, switching the decoder when the codec
/// differs from the current one (a mid-call PCMU/PCMA switch keeps audio). Other payload
/// types (telephone-event, comfort noise) are counted and dropped; they never fix the codec.
fn admit_packet(
    decoder: &mut PayloadDecoder,
    map: &PayloadTypeMap,
    packet: &RtpPacket,
    stats: &InboundAudioStageStats,
) -> bool {
    match map.get(&packet.payload_type) {
        Some(&codec) => {
            if decoder.codec() != codec {
                *decoder = PayloadDecoder::new(codec).expect("payload decoder init");
            }
            true
        }
        None => {
            InboundAudioStageStats::add(&stats.foreign_payload_type, 1);
            false
        }
    }
}

fn reorder_enabled_from_env() -> bool {
    !matches!(
        std::env::var("NWR_INBOUND_REORDER")
            .ok()
            .as_deref()
            .map(|v| v.trim().to_ascii_lowercase())
            .as_deref(),
        Some("0") | Some("false") | Some("off")
    )
}

fn impairment_from_env() -> Option<ImpairmentConfig> {
    let raw = std::env::var("NWR_TEST_RTP_IMPAIRMENT").ok()?;
    if raw.trim().is_empty() {
        return None;
    }
    match ImpairmentConfig::parse(&raw) {
        Ok(cfg) => Some(cfg),
        Err(e) => {
            log::warn!("NWR_TEST_RTP_IMPAIRMENT ignored: {e}");
            None
        }
    }
}

impl InboundStage {
    pub fn new(
        track: Arc<TrackRemote>,
        receiver: Option<Arc<RTCRtpReceiver>>,
        track_id: String,
    ) -> Self {
        let stats = Arc::new(InboundAudioStageStats::default());
        Self {
            track,
            receiver,
            track_id,
            enabled: AtomicBool::new(reorder_enabled_from_env()),
            impairment: std::sync::Mutex::new(impairment_from_env()),
            started: AtomicBool::new(false),
            backlog: Arc::new(AtomicUsize::new(0)),
            dtmf_tx: broadcast::channel(DTMF_CHANNEL_CAPACITY).0,
            state: tokio::sync::Mutex::new(StageState {
                rx: None,
                buffer: InboundReorderBuffer::new(Arc::clone(&stats)),
                decoder: opus_decoder(),
                payload_types: None,
                dtmf_payload_types: HashSet::new(),
                dtmf: DtmfReceiver::new(),
                pending: VecDeque::new(),
                ended: None,
                raw_impairment: None,
                raw_impairment_init: false,
                raw_pending: VecDeque::new(),
                raw_ended: None,
            }),
            stats,
        }
    }

    pub fn stats(&self) -> Arc<InboundAudioStageStats> {
        Arc::clone(&self.stats)
    }

    pub fn snapshot(&self) -> InboundAudioStatsSnapshot {
        self.stats.snapshot()
    }

    pub fn set_enabled(&self, on: bool) {
        self.enabled.store(on, Ordering::SeqCst);
    }

    pub fn set_impairment(&self, cfg: Option<ImpairmentConfig>) {
        *self.impairment.lock().unwrap_or_else(|e| e.into_inner()) = cfg;
    }

    fn spawn_reader(&self, st: &mut StageState) {
        let (tx, rx) = unbounded_channel::<RtpMsg>();
        st.rx = Some(rx);
        let track = Arc::clone(&self.track);
        let track_id = self.track_id.clone();
        let backlog = Arc::clone(&self.backlog);
        let cfg = self
            .impairment
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        tokio::spawn(async move {
            let mut impairment = cfg.map(|c| {
                log::warn!("inbound RTP impairment active on track {track_id}: {c:?}");
                Impairment::new(c)
            });
            let mut warned = false;
            let send = |msg: RtpMsg, warned: &mut bool| -> bool {
                let n = backlog.fetch_add(1, Ordering::SeqCst) + 1;
                if n > BACKLOG_WARN && !*warned {
                    *warned = true;
                    log::warn!(
                        "inbound audio backlog on track {track_id}: {n} packets queued (consumer is behind)"
                    );
                } else if n < BACKLOG_RESET {
                    *warned = false;
                }
                tx.send(msg).is_ok()
            };
            loop {
                match read_raw_rtp(&track, &track_id).await {
                    Ok(packet) => {
                        let packets = match impairment.as_mut() {
                            Some(imp) => imp.apply(packet),
                            None => vec![packet],
                        };
                        for p in packets {
                            if !send(Ok(p), &mut warned) {
                                return;
                            }
                        }
                    }
                    Err(e) => {
                        if let Some(imp) = impairment.as_mut() {
                            for p in imp.flush() {
                                if !send(Ok(p), &mut warned) {
                                    return;
                                }
                            }
                        }
                        let _ = send(Err(e), &mut warned);
                        return;
                    }
                }
            }
        });
    }

    /// Reads the next PCM sample through the stage (or the raw path when disabled).
    pub async fn read_sample(&self) -> Result<PcmSample, CoreError> {
        let mut guard = self.state.lock().await;
        let st = &mut *guard;
        if st.payload_types.is_none() {
            let resolved = resolve_payload_types(&self.track, self.receiver.as_deref()).await;
            if let Some(codec) = resolved.first_media {
                if st.decoder.codec() != codec {
                    st.decoder = PayloadDecoder::new(codec).expect("payload decoder init");
                }
            }
            st.dtmf_payload_types = resolved.dtmf;
            st.payload_types = Some(resolved.media);
        }

        if !self.enabled.load(Ordering::SeqCst) {
            return self.read_sample_raw(st).await;
        }
        if !self.started.swap(true, Ordering::SeqCst) {
            self.spawn_reader(st);
        }

        loop {
            if let Some(out) = st.pending.pop_front() {
                let (frames, concealed) = match out {
                    StageOut::Packet(packet) => {
                        // Non-media payload types stay in the reorder buffer so events
                        // sharing the sequence space do not look like loss; they produce no
                        // audio. RFC 4733 telephone-event packets go to the DTMF receiver.
                        if self.route_dtmf(st, &packet) {
                            continue;
                        }
                        let map = st.payload_types.get_or_insert_with(PayloadTypeMap::new);
                        if !admit_packet(&mut st.decoder, map, &packet, &self.stats) {
                            continue;
                        }
                        self.decode_packet(&mut st.decoder, &packet)
                    }
                    StageOut::Lost { count, next } => (
                        conceal_lost(
                            &mut st.decoder,
                            count,
                            next.as_ref().map(Bytes::as_ref),
                            &self.stats,
                        ),
                        true,
                    ),
                };
                if frames.is_empty() {
                    continue;
                }
                return Ok(frames_to_sample(&frames, concealed));
            }

            st.pending.extend(st.buffer.poll(Instant::now()));
            if !st.pending.is_empty() {
                continue;
            }

            if let Some(reason) = st.ended.clone() {
                st.pending.extend(st.buffer.flush());
                if !st.pending.is_empty() {
                    continue;
                }
                return Err(CoreError::Track(reason));
            }

            let deadline = st
                .buffer
                .next_deadline()
                .map(tokio::time::Instant::from_std);
            let far = tokio::time::Instant::now() + Duration::from_secs(3600);
            let Some(rx) = st.rx.as_mut() else {
                st.ended = Some("track ended".to_owned());
                continue;
            };
            tokio::select! {
                msg = rx.recv() => {
                    match msg {
                        Some(Ok(p)) => {
                            self.backlog.fetch_sub(1, Ordering::SeqCst);
                            st.buffer.push(p, Instant::now());
                        }
                        Some(Err(e)) => {
                            self.backlog.fetch_sub(1, Ordering::SeqCst);
                            st.ended = Some(e);
                        }
                        None => st.ended = Some("track ended".to_owned()),
                    }
                }
                _ = tokio::time::sleep_until(deadline.unwrap_or(far)), if deadline.is_some() => {}
            }
        }
    }

    /// Subscribes to digits parsed from telephone-event packets.
    pub fn subscribe_dtmf(&self) -> broadcast::Receiver<DtmfDigit> {
        self.dtmf_tx.subscribe()
    }

    /// Consumes a telephone-event packet: emits one digit per tone. Returns true when the
    /// packet is telephone-event (it never reaches the audio decoder or the foreign counter).
    fn route_dtmf(&self, st: &mut StageState, packet: &RtpPacket) -> bool {
        if !st.dtmf_payload_types.contains(&packet.payload_type) {
            return false;
        }
        if let Some(digit) = st.dtmf.on_packet(packet.timestamp, &packet.payload) {
            // No subscriber is not an error.
            let _ = self.dtmf_tx.send(digit);
        }
        true
    }

    /// Old path: arrival order, decode, silence on error.
    async fn read_sample_raw(&self, st: &mut StageState) -> Result<PcmSample, CoreError> {
        if !st.raw_impairment_init {
            st.raw_impairment_init = true;
            let cfg = self
                .impairment
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            st.raw_impairment = cfg.map(|c| {
                log::warn!(
                    "inbound RTP impairment active on track {}: {c:?}",
                    self.track_id
                );
                Impairment::new(c)
            });
        }
        loop {
            if let Some(packet) = st.raw_pending.pop_front() {
                let frames = self.decode_packet_or_silence(&mut st.decoder, &packet);
                if frames.is_empty() {
                    continue;
                }
                return Ok(frames_to_sample(&frames, false));
            }
            if let Some(reason) = st.raw_ended.clone() {
                return Err(CoreError::Track(reason));
            }
            match read_raw_rtp(&self.track, &self.track_id).await {
                Ok(p) => {
                    if self.route_dtmf(st, &p) {
                        continue;
                    }
                    if !admit_packet(
                        &mut st.decoder,
                        st.payload_types.get_or_insert_with(PayloadTypeMap::new),
                        &p,
                        &self.stats,
                    ) {
                        continue;
                    }
                    match st.raw_impairment.as_mut() {
                        Some(imp) => st.raw_pending.extend(imp.apply(p)),
                        None => st.raw_pending.push_back(p),
                    }
                }
                Err(e) => {
                    if let Some(imp) = st.raw_impairment.as_mut() {
                        st.raw_pending.extend(imp.flush());
                    }
                    st.raw_ended = Some(e);
                }
            }
        }
    }

    fn decode_packet_or_silence(
        &self,
        decoder: &mut PayloadDecoder,
        packet: &RtpPacket,
    ) -> Vec<Frame> {
        match decoder.try_decode_payload(&packet.payload) {
            Ok(frames) => self.log_decoded(packet, frames),
            Err(reason) => {
                self.log_decode_failed(packet, &reason.to_string());
                vec![node_webrtc_rust_mixer::silence_frame()]
            }
        }
    }

    /// Returns the frames and whether they were concealed (undecodable payload).
    fn decode_packet(
        &self,
        decoder: &mut PayloadDecoder,
        packet: &RtpPacket,
    ) -> (Vec<Frame>, bool) {
        match decoder.try_decode_payload(&packet.payload) {
            Ok(frames) => (self.log_decoded(packet, frames), false),
            Err(reason) => {
                self.log_decode_failed(packet, &reason.to_string());
                InboundAudioStageStats::add(&self.stats.undecodable, 1);
                let frames = match decoder.conceal_plc(decoder.last_packet_samples()) {
                    Ok(frames) => frames,
                    Err(_) => vec![node_webrtc_rust_mixer::silence_frame()],
                };
                (frames, true)
            }
        }
    }

    fn log_decode_failed(&self, packet: &RtpPacket, reason: &str) {
        debug_call!(
            "core::media",
            "read_sample:decode_failed",
            "id={}, seq={}, payload_bytes={}, reason={}",
            self.track_id,
            packet.sequence_number,
            packet.payload.len(),
            reason
        );
    }

    fn log_decoded(&self, packet: &RtpPacket, frames: Vec<Frame>) -> Vec<Frame> {
        if crate::debug::is_debug_enabled() && !frames.is_empty() {
            let peak = frames
                .iter()
                .flat_map(|f| f.pcm.as_chunks::<2>().0.iter())
                .map(|c| i16::from_le_bytes([c[0], c[1]]).unsigned_abs())
                .max()
                .unwrap_or(0);
            debug_call!(
                "core::media",
                "read_sample:decoded",
                "id={}, seq={}, payload_bytes={}, frames={}, peak={}",
                self.track_id,
                packet.sequence_number,
                packet.payload.len(),
                frames.len(),
                peak
            );
        }
        frames
    }
}

fn frames_to_sample(frames: &[Frame], concealed: bool) -> PcmSample {
    let duration =
        Duration::from_millis(node_webrtc_rust_mixer::FRAME_MS as u64 * frames.len() as u64);
    let pcm = if frames.len() == 1 {
        frames[0].pcm.clone()
    } else {
        let mut all = Vec::with_capacity(frames.len() * node_webrtc_rust_mixer::FRAME_BYTES);
        for f in frames {
            all.extend_from_slice(&f.pcm);
        }
        Bytes::from(all)
    };
    PcmSample {
        pcm,
        duration,
        concealed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;

    fn pkt(seq: u16, pt: u8) -> RtpPacket {
        RtpPacket {
            payload: Bytes::from(vec![0xFF; 160]),
            sequence_number: seq,
            timestamp: u32::from(seq) * 160,
            payload_type: pt,
        }
    }

    fn map(entries: &[(u8, AudioCodec)]) -> PayloadTypeMap {
        entries.iter().copied().collect()
    }

    /// Feeds the PTs through `admit_packet`; returns the decoder codec and foreign count.
    fn run(m: &PayloadTypeMap, pts: &[u8]) -> (AudioCodec, u64, Vec<bool>) {
        let stats = InboundAudioStageStats::default();
        let mut dec = opus_decoder();
        let admitted = pts
            .iter()
            .enumerate()
            .map(|(i, &pt)| admit_packet(&mut dec, m, &pkt(i as u16, pt), &stats))
            .collect();
        (dec.codec(), stats.snapshot().foreign_payload_type, admitted)
    }

    #[test]
    fn first_negotiated_media_codec_seeds_the_decoder_and_dtmf_is_separate() {
        let r = build_payload_types(
            [
                (101, "audio/telephone-event"),
                (8, "audio/PCMA"),
                (0, "audio/PCMU"),
            ],
            None,
        );
        assert_eq!(r.first_media, Some(AudioCodec::Pcma));
        assert_eq!(r.media.len(), 2);
        assert_eq!(r.dtmf, HashSet::from([101]));
    }

    #[test]
    fn no_decodable_codec_falls_back_to_static_g711() {
        let r = build_payload_types([(101, "audio/telephone-event")], None);
        assert_eq!(r.first_media, None);
        assert_eq!(r.media.get(&0), Some(&AudioCodec::Pcmu));
        assert_eq!(r.media.get(&8), Some(&AudioCodec::Pcma));
        assert_eq!(r.dtmf, HashSet::from([101]));
    }

    #[test]
    fn telephone_event_before_pcmu_locks_nothing() {
        let (codec, foreign, admitted) = run(&map(&[(0, AudioCodec::Pcmu)]), &[101, 0]);
        assert_eq!(codec, AudioCodec::Pcmu);
        assert_eq!(foreign, 1);
        assert_eq!(admitted, vec![false, true]);
    }

    #[test]
    fn comfort_noise_first_then_pcma() {
        let (codec, foreign, admitted) = run(&map(&[(8, AudioCodec::Pcma)]), &[13, 8]);
        assert_eq!(codec, AudioCodec::Pcma);
        assert_eq!(foreign, 1);
        assert_eq!(admitted, vec![false, true]);
    }

    #[test]
    fn dynamic_opus_payload_type_is_mapped_and_pt0_is_foreign() {
        let (codec, foreign, admitted) = run(&map(&[(109, AudioCodec::Opus)]), &[109, 0]);
        assert_eq!(codec, AudioCodec::Opus);
        assert_eq!(foreign, 1);
        assert_eq!(admitted, vec![true, false]);
    }

    #[test]
    fn mid_call_pcmu_to_pcma_switch_keeps_audio() {
        let m = map(&[(0, AudioCodec::Pcmu), (8, AudioCodec::Pcma)]);
        let (codec, foreign, admitted) = run(&m, &[0, 8]);
        assert_eq!(codec, AudioCodec::Pcma);
        assert_eq!(foreign, 0);
        assert_eq!(admitted, vec![true, true]);
    }

    #[test]
    fn foreign_packet_in_sequence_is_not_loss() {
        let stats = Arc::new(InboundAudioStageStats::default());
        let mut buf = InboundReorderBuffer::new(Arc::clone(&stats));
        let m = map(&[(0, AudioCodec::Pcmu)]);
        let mut dec = opus_decoder();
        let t0 = Instant::now();
        let mut decoded = 0;
        for (seq, pt) in [(1u16, 0u8), (2, 101), (3, 0)] {
            buf.push(pkt(seq, pt), t0);
            for out in buf.poll(t0) {
                match out {
                    StageOut::Packet(p) => {
                        if admit_packet(&mut dec, &m, &p, &stats) {
                            decoded += 1;
                        }
                    }
                    StageOut::Lost { .. } => panic!("foreign packet became a gap"),
                }
            }
        }
        let s = stats.snapshot();
        assert_eq!(s.lost, 0);
        assert_eq!(s.foreign_payload_type, 1);
        assert_eq!(decoded, 2);
    }
}
