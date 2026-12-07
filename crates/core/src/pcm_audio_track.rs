//! Local audio track that accepts PCM and encodes to the negotiated RTP codec.
//!
//! The track owns packetization: one RTP sequence space and one timestamp clock per bound
//! codec, shared by audio and RFC 4733 telephone-event packets (one writer per track).

use std::any::Any;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use node_webrtc_rust_mixer::AudioCodec;
use tokio::sync::Mutex;
use webrtc::api::media_engine::{
    MIME_TYPE_OPUS, MIME_TYPE_PCMA, MIME_TYPE_PCMU, MIME_TYPE_TELEPHONE_EVENT,
};
use webrtc::error::{Error as WebRtcError, Result as WebRtcResult};
use webrtc::rtp::packet::Packet;
use webrtc::rtp::packetizer::{new_packetizer, Packetizer};
use webrtc::rtp::sequence::{new_random_sequencer, Sequencer};
use webrtc::rtp_transceiver::rtp_codec::RTCRtpCodecCapability;
use webrtc::rtp_transceiver::rtp_codec::RTCRtpCodecParameters;
use webrtc::rtp_transceiver::rtp_codec::RTPCodecType;
use webrtc::track::track_local::track_local_static_rtp::TrackLocalStaticRTP;
use webrtc::track::track_local::{TrackLocal, TrackLocalContext, TrackLocalWriter};

use crate::debug_call;
use crate::dtmf::{
    parse_digit_string, DtmfOptions, DtmfPayload, DtmfSendResult, DtmfStep, DTMF_COMMA_PAUSE,
    DTMF_END_PACKETS, DTMF_PACKET_INTERVAL, DTMF_SAMPLES_PER_PACKET, DTMF_VOLUME,
    TELEPHONE_EVENT_CLOCK_RATE,
};
use crate::error::CoreError;
use crate::pcm_encoder::{opus_sdp_fmtp_line, NegotiatedAudioFormat, PcmEncoder};

/// Clears the flag when dropped.
struct ActiveGuard<'a>(&'a AtomicBool);

impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Same MTU `TrackLocalStaticSample` packetizes with.
const RTP_OUTBOUND_MTU: usize = 1200;

type BoxedPacketizer = Box<dyn Packetizer + Send + Sync>;

/// How telephone-event packets reach the wire for the current bind.
struct DtmfBinding {
    payload_type: u8,
    ssrc: u32,
    writer: Arc<dyn TrackLocalWriter + Send + Sync>,
    /// SDES MID header extension (id, value) the audio packets of this SSRC carry.
    mid_extension: Option<(u8, Bytes)>,
    /// True while the sender is paused (the track's own `paused` flag, read through a closure).
    is_paused: Arc<dyn Fn() -> bool + Send + Sync>,
}

/// State of the last successful `bind`, replaced and cleared as one unit so a write never
/// pairs one codec's encoder with another codec's track, and DTMF never outlives its bind.
struct Bound {
    generation: u64,
    inner: Arc<TrackLocalStaticRTP>,
    format: NegotiatedAudioFormat,
    codec: AudioCodec,
    clock_rate: f64,
    dtmf: Option<DtmfBinding>,
}

#[derive(Clone)]
struct BoundSnapshot {
    generation: u64,
    inner: Arc<TrackLocalStaticRTP>,
    format: NegotiatedAudioFormat,
}

struct TxState {
    /// One sequence space for the whole track, shared by every codec's packetizer.
    sequencer: Box<dyn Sequencer + Send + Sync>,
    /// Created at the first bind of a codec and kept across rebinds (continuous seq and ts).
    packetizers: Vec<(AudioCodec, BoxedPacketizer)>,
    bound: Option<Bound>,
    next_generation: u64,
}

impl TxState {
    fn packetizer(&mut self, codec: AudioCodec) -> Option<&mut BoxedPacketizer> {
        self.packetizers
            .iter_mut()
            .find(|(c, _)| *c == codec)
            .map(|(_, p)| p)
    }
}

/// Underlying track local: PCM in, negotiated codec out.
///
/// One inner RTP track per supported codec (Opus, PCMU, PCMA). `bind` picks the inner track
/// for the negotiated send codec; only that one ever writes RTP (one writer per track).
pub struct PcmAudioTrackLocal {
    /// Opus inner track; also the identity (`id`, `stream_id`) of the whole track.
    opus: Arc<TrackLocalStaticRTP>,
    pcmu: Arc<TrackLocalStaticRTP>,
    pcma: Arc<TrackLocalStaticRTP>,
    tx: Arc<Mutex<TxState>>,
    encoder: PcmEncoder,
    /// Set for the whole of a `send_dtmf` call: audio frames are dropped (not queued) so the
    /// writer never bursts after the event.
    dtmf_active: AtomicBool,
    /// One DTMF request at a time.
    dtmf_gate: Mutex<()>,
}

impl PcmAudioTrackLocal {
    pub fn new(id: &str, stream_id: &str) -> Result<Self, CoreError> {
        let opus = Arc::new(TrackLocalStaticRTP::new(
            RTCRtpCodecCapability {
                mime_type: MIME_TYPE_OPUS.to_owned(),
                clock_rate: 48_000,
                channels: 2,
                sdp_fmtp_line: opus_sdp_fmtp_line(),
                ..Default::default()
            },
            id.to_owned(),
            stream_id.to_owned(),
        ));

        let g711 = |mime: &str| {
            Arc::new(TrackLocalStaticRTP::new(
                RTCRtpCodecCapability {
                    mime_type: mime.to_owned(),
                    clock_rate: 8_000,
                    channels: 0,
                    ..Default::default()
                },
                id.to_owned(),
                stream_id.to_owned(),
            ))
        };

        Ok(Self {
            opus,
            pcmu: g711(MIME_TYPE_PCMU),
            pcma: g711(MIME_TYPE_PCMA),
            tx: Arc::new(Mutex::new(TxState {
                sequencer: Box::new(new_random_sequencer()),
                packetizers: Vec::new(),
                bound: None,
                next_generation: 0,
            })),
            encoder: PcmEncoder::new()?,
            dtmf_active: AtomicBool::new(false),
            dtmf_gate: Mutex::new(()),
        })
    }

    pub fn id(&self) -> &str {
        self.opus.id()
    }

    pub fn stream_id(&self) -> &str {
        self.opus.stream_id()
    }

    /// Returns the negotiated audio format after SDP bind, if available.
    pub async fn negotiated_format(&self) -> Option<NegotiatedAudioFormat> {
        self.tx
            .lock()
            .await
            .bound
            .as_ref()
            .map(|b| b.format.clone())
    }

    async fn snapshot(&self) -> Option<BoundSnapshot> {
        self.tx.lock().await.bound.as_ref().map(|b| BoundSnapshot {
            generation: b.generation,
            inner: Arc::clone(&b.inner),
            format: b.format.clone(),
        })
    }

    /// Encodes PCM to the negotiated codec and writes one RTP sample.
    ///
    /// Dropped (returns `Ok`) while a DTMF send is in progress.
    pub async fn write_pcm_sample(&self, pcm: Bytes, duration: Duration) -> Result<(), CoreError> {
        debug_call!(
            "core::pcm_audio_track",
            "write_pcm_sample",
            "id={}, pcm_bytes={}, duration_ms={}",
            self.id(),
            pcm.len(),
            duration.as_millis()
        );

        if self.dtmf_active.load(Ordering::SeqCst) {
            return Ok(());
        }

        let snapshot = self.snapshot().await;
        let format = snapshot
            .as_ref()
            .map(|s| s.format.clone())
            .unwrap_or_else(NegotiatedAudioFormat::advertised_opus);

        let (payload, duration) = self.encoder.encode(&format, &pcm, duration)?;
        debug_call!(
            "core::pcm_audio_track",
            "write_pcm_sample",
            "id={}, codec={}, payload_bytes={}",
            self.id(),
            format.mime_type,
            payload.len()
        );

        let Some(snapshot) = snapshot else {
            // Not bound yet: nothing to send to.
            return Ok(());
        };

        // The lock is held across the send: sequence numbers and wire order must match, and a
        // DTMF request (which starts after setting `dtmf_active`) waits for a frame in flight.
        let mut tx = self.tx.lock().await;
        let Some(bound) = tx.bound.as_ref() else {
            return Ok(());
        };
        if bound.generation != snapshot.generation || self.dtmf_active.load(Ordering::SeqCst) {
            // Rebound (or a DTMF send began) while encoding: this frame belongs to the
            // previous codec/bind, drop it.
            return Ok(());
        }
        if bound.inner.all_binding_paused().await {
            // Do not consume sequence numbers while every binding is paused.
            return Ok(());
        }
        let codec = bound.codec;
        let samples = (duration.as_secs_f64() * bound.clock_rate) as u32;
        let Some(packetizer) = tx.packetizer(codec) else {
            return Ok(());
        };
        let packets = packetizer
            .packetize(&payload, samples)
            .map_err(|e| CoreError::Track(e.to_string()))?;
        for p in packets {
            snapshot
                .inner
                .write_rtp_with_extensions(&p, &[])
                .await
                .map_err(|e| CoreError::Track(e.to_string()))?;
        }
        Ok(())
    }

    /// Sends `digits` as RFC 4733 events on this track's SSRC and sequence space.
    ///
    /// `Unsupported` unless the bound codec is PCMU/PCMA and `telephone-event/8000` was
    /// negotiated for this sender. Audio frames written meanwhile are dropped.
    pub async fn send_dtmf(
        &self,
        digits: &str,
        options: DtmfOptions,
    ) -> Result<DtmfSendResult, CoreError> {
        let Some(steps) = parse_digit_string(digits) else {
            return Ok(DtmfSendResult::InvalidDigits);
        };
        let options = options.clamped();
        let _gate = self.dtmf_gate.lock().await;
        {
            let tx = self.tx.lock().await;
            if tx.bound.as_ref().and_then(|b| b.dtmf.as_ref()).is_none() {
                return Ok(DtmfSendResult::Unsupported);
            }
        }
        // Cleared on every exit, including this future being dropped mid-send (timeout).
        self.dtmf_active.store(true, Ordering::SeqCst);
        let _active = ActiveGuard(&self.dtmf_active);
        self.run_dtmf(&steps, options)
            .await
            .map(|()| DtmfSendResult::Sent)
    }

    async fn run_dtmf(&self, steps: &[DtmfStep], options: DtmfOptions) -> Result<(), CoreError> {
        let last = steps.len() - 1;
        let gap_units = options.gap_ms * (TELEPHONE_EVENT_CLOCK_RATE / 1000);
        for (i, step) in steps.iter().enumerate() {
            match *step {
                DtmfStep::Pause => {
                    tokio::time::sleep(DTMF_COMMA_PAUSE).await;
                    self.skip_samples(
                        DTMF_COMMA_PAUSE.as_millis() as u32 * (TELEPHONE_EVENT_CLOCK_RATE / 1000),
                    )
                    .await;
                }
                DtmfStep::Digit(event) => {
                    self.send_event(event, options.duration_ms).await?;
                    if i != last && options.gap_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(u64::from(options.gap_ms))).await;
                        self.skip_samples(gap_units).await;
                    }
                }
            }
        }
        Ok(())
    }

    async fn skip_samples(&self, samples: u32) {
        let mut tx = self.tx.lock().await;
        let Some(codec) = tx.bound.as_ref().map(|b| b.codec) else {
            return;
        };
        if let Some(p) = tx.packetizer(codec) {
            p.skip_samples(samples);
        }
    }

    /// One tone: a packet every 20 ms with the duration so far, the last one repeated
    /// [`DTMF_END_PACKETS`] times with the end bit. All packets carry the event's start
    /// timestamp; the media clock then moves past the whole tone.
    async fn send_event(&self, event: u8, duration_ms: u32) -> Result<(), CoreError> {
        let packets = duration_ms.div_ceil(20);
        let mut ticker = tokio::time::interval_at(
            tokio::time::Instant::now() + DTMF_PACKET_INTERVAL,
            DTMF_PACKET_INTERVAL,
        );
        for k in 1..=packets {
            ticker.tick().await;
            let end = k == packets;
            let payload = DtmfPayload {
                event,
                end,
                volume: DTMF_VOLUME,
                duration: (k * DTMF_SAMPLES_PER_PACKET) as u16,
            };
            self.write_event_packet(payload, k == 1).await?;
            if end {
                // End packets repeat at the update interval (RFC 4733 §2.5.1.4).
                for _ in 1..DTMF_END_PACKETS {
                    ticker.tick().await;
                    self.write_event_packet(payload, false).await?;
                }
            }
        }
        let total = packets + DTMF_END_PACKETS as u32 - 1;
        self.skip_samples(total * DTMF_SAMPLES_PER_PACKET).await;
        Ok(())
    }

    async fn write_event_packet(
        &self,
        payload: DtmfPayload,
        marker: bool,
    ) -> Result<(), CoreError> {
        let (packet, writer) = {
            let mut tx = self.tx.lock().await;
            let Some(bound) = tx.bound.as_ref() else {
                return Err(CoreError::Track("track unbound during DTMF".to_owned()));
            };
            let Some(dtmf) = bound.dtmf.as_ref() else {
                return Err(CoreError::Track("DTMF no longer negotiated".to_owned()));
            };
            if (dtmf.is_paused)() {
                return Err(CoreError::Track("sender paused during DTMF".to_owned()));
            }
            let (pt, ssrc, writer) = (dtmf.payload_type, dtmf.ssrc, Arc::clone(&dtmf.writer));
            let mid_extension = dtmf.mid_extension.clone();
            let codec = bound.codec;
            let Some(packetizer) = tx.packetizer(codec) else {
                return Err(CoreError::Track("no packetizer for DTMF".to_owned()));
            };
            // Zero samples: takes the next sequence number and the current timestamp, which
            // is the same for every packet of the event (the clock moves after it).
            let mut packet: Packet = packetizer
                .packetize(&Bytes::copy_from_slice(&payload.to_bytes()), 0)
                .map_err(|e| CoreError::Track(e.to_string()))?
                .pop()
                .ok_or_else(|| CoreError::Track("empty DTMF packet".to_owned()))?;
            packet.header.payload_type = pt;
            packet.header.ssrc = ssrc;
            packet.header.marker = marker;
            if let Some((id, value)) = mid_extension {
                packet
                    .header
                    .set_extension(id, value)
                    .map_err(|e| CoreError::Track(e.to_string()))?;
            }
            (packet, writer)
        };
        writer
            .write_rtp(&packet)
            .await
            .map_err(|e| CoreError::Track(e.to_string()))?;
        Ok(())
    }

    fn inner_for(&self, codec: AudioCodec) -> &Arc<TrackLocalStaticRTP> {
        match codec {
            AudioCodec::Opus => &self.opus,
            AudioCodec::Pcmu => &self.pcmu,
            AudioCodec::Pcma => &self.pcma,
        }
    }
}

/// `telephone-event/8000` payload type negotiated for this sender, if any.
fn telephone_event_payload_type(context: &TrackLocalContext) -> Option<u8> {
    context
        .codec_parameters()
        .iter()
        .find(|c| {
            c.capability
                .mime_type
                .eq_ignore_ascii_case(MIME_TYPE_TELEPHONE_EVENT)
                && c.capability.clock_rate == TELEPHONE_EVENT_CLOCK_RATE
        })
        .map(|c| c.payload_type)
}

#[async_trait]
impl TrackLocal for PcmAudioTrackLocal {
    async fn bind(&self, context: &TrackLocalContext) -> WebRtcResult<RTCRtpCodecParameters> {
        // Opus wins whenever it was negotiated (browsers: unchanged). Otherwise the first
        // negotiated PCMU/PCMA.
        let negotiated: Vec<AudioCodec> = context
            .codec_parameters()
            .iter()
            .filter_map(|c| AudioCodec::from_mime(&c.capability.mime_type))
            .collect();
        let order: Vec<AudioCodec> = if negotiated.contains(&AudioCodec::Opus) {
            vec![AudioCodec::Opus]
        } else {
            negotiated
        };
        let mut chosen = None;
        for audio in order {
            let inner = Arc::clone(self.inner_for(audio));
            if let Ok(codec) = inner.bind(context).await {
                chosen = Some((audio, inner, codec));
                break;
            }
        }
        let Some((audio, inner, codec)) = chosen else {
            return Err(WebRtcError::ErrUnsupportedCodec);
        };
        let format = match NegotiatedAudioFormat::from_codec(&codec) {
            Ok(format) => format,
            Err(error) => {
                debug_call!(
                    "core::pcm_audio_track",
                    "bind",
                    "id={}, codec_parse_error={error}",
                    self.id()
                );
                let _ = inner.unbind(context).await;
                return Err(WebRtcError::ErrUnsupportedCodec);
            }
        };
        let payloader = match codec.capability.payloader_for_codec() {
            Ok(p) => p,
            Err(error) => {
                let _ = inner.unbind(context).await;
                return Err(error);
            }
        };
        debug_call!(
            "core::pcm_audio_track",
            "bind",
            "id={}, codec={}",
            self.id(),
            format.mime_type
        );

        let mut tx = self.tx.lock().await;
        // A rebind without an unbind first drops the previous bind (and its DTMF writer).
        if let Some(old) = tx.bound.take() {
            let _ = old.inner.unbind(context).await;
        }
        if tx.packetizer(audio).is_none() {
            let packetizer: BoxedPacketizer = Box::new(new_packetizer(
                RTP_OUTBOUND_MTU,
                0, // payload type and SSRC are set per binding when writing
                0,
                payloader,
                tx.sequencer.clone(),
                codec.capability.clock_rate,
            ));
            tx.packetizers.push((audio, packetizer));
        }
        // DTMF rides the 8 kHz telephone-event clock, so only G.711 binds can send it.
        let dtmf = match audio {
            AudioCodec::Pcmu | AudioCodec::Pcma => {
                telephone_event_payload_type(context).map(|payload_type| {
                    let paused = context.paused();
                    let mid_extension = context
                        .header_extensions()
                        .iter()
                        .find(|e| e.uri == webrtc::sdp::extmap::SDES_MID_URI)
                        .zip(context.mid())
                        .map(|(e, mid)| (e.id as u8, Bytes::copy_from_slice(mid.as_bytes())));
                    DtmfBinding {
                        mid_extension,
                        payload_type,
                        ssrc: context.ssrc(),
                        writer: context.write_stream(),
                        is_paused: Arc::new(move || paused.load(Ordering::SeqCst)),
                    }
                })
            }
            AudioCodec::Opus => None,
        };
        tx.next_generation += 1;
        let generation = tx.next_generation;
        tx.bound = Some(Bound {
            generation,
            inner,
            format,
            codec: audio,
            clock_rate: f64::from(codec.capability.clock_rate),
            dtmf,
        });
        Ok(codec)
    }

    async fn unbind(&self, context: &TrackLocalContext) -> WebRtcResult<()> {
        let bound = self.tx.lock().await.bound.take();
        if let Some(bound) = bound {
            bound.inner.unbind(context).await?;
        }
        Ok(())
    }

    fn id(&self) -> &str {
        self.opus.id()
    }

    fn rid(&self) -> Option<&str> {
        self.opus.rid()
    }

    fn stream_id(&self) -> &str {
        self.opus.stream_id()
    }

    fn kind(&self) -> RTPCodecType {
        self.opus.kind()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}
