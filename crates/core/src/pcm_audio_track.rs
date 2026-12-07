//! Local audio track that accepts PCM and encodes to the negotiated RTP codec.

use std::any::Any;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use media::Sample;
use node_webrtc_rust_mixer::AudioCodec;
use tokio::sync::Mutex;
use webrtc::api::media_engine::{MIME_TYPE_OPUS, MIME_TYPE_PCMA, MIME_TYPE_PCMU};
use webrtc::error::{Error as WebRtcError, Result as WebRtcResult};
use webrtc::rtp_transceiver::rtp_codec::RTCRtpCodecCapability;
use webrtc::rtp_transceiver::rtp_codec::RTCRtpCodecParameters;
use webrtc::rtp_transceiver::rtp_codec::RTPCodecType;
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;
use webrtc::track::track_local::{TrackLocal, TrackLocalContext};

use crate::debug_call;
use crate::error::CoreError;
use crate::pcm_encoder::{opus_sdp_fmtp_line, NegotiatedAudioFormat, PcmEncoder};

/// Inner sample track plus the format negotiated for it.
type BoundCodec = (Arc<TrackLocalStaticSample>, NegotiatedAudioFormat);

/// Underlying track local: PCM in, negotiated codec out.
///
/// One inner sample track per supported codec (Opus, PCMU, PCMA). `bind` picks the inner track
/// for the negotiated send codec; only that one ever writes RTP (one writer per track).
pub struct PcmAudioTrackLocal {
    /// Opus inner track; also the identity (`id`, `stream_id`) of the whole track.
    sample: Arc<TrackLocalStaticSample>,
    pcmu: Arc<TrackLocalStaticSample>,
    pcma: Arc<TrackLocalStaticSample>,
    /// Inner track and negotiated format of the last successful `bind`, set and read together
    /// so a write never pairs one codec's encoder with another codec's track.
    bound: Arc<Mutex<Option<BoundCodec>>>,
    encoder: PcmEncoder,
}

impl PcmAudioTrackLocal {
    pub fn new(id: &str, stream_id: &str) -> Result<Self, CoreError> {
        let sample = Arc::new(TrackLocalStaticSample::new(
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
            Arc::new(TrackLocalStaticSample::new(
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
            sample,
            pcmu: g711(MIME_TYPE_PCMU),
            pcma: g711(MIME_TYPE_PCMA),
            bound: Arc::new(Mutex::new(None)),
            encoder: PcmEncoder::new()?,
        })
    }

    pub fn id(&self) -> &str {
        self.sample.id()
    }

    pub fn stream_id(&self) -> &str {
        self.sample.stream_id()
    }

    /// Returns the negotiated audio format after SDP bind, if available.
    pub async fn negotiated_format(&self) -> Option<NegotiatedAudioFormat> {
        self.bound.lock().await.as_ref().map(|(_, f)| f.clone())
    }

    /// Encodes PCM to the negotiated codec and writes one RTP sample.
    pub async fn write_pcm_sample(&self, pcm: Bytes, duration: Duration) -> Result<(), CoreError> {
        debug_call!(
            "core::pcm_audio_track",
            "write_pcm_sample",
            "id={}, pcm_bytes={}, duration_ms={}",
            self.id(),
            pcm.len(),
            duration.as_millis()
        );

        let (inner, format) = self.bound.lock().await.clone().unwrap_or_else(|| {
            (
                Arc::clone(&self.sample),
                NegotiatedAudioFormat::advertised_opus(),
            )
        });

        let (payload, duration) = self.encoder.encode(&format, &pcm, duration)?;
        debug_call!(
            "core::pcm_audio_track",
            "write_pcm_sample",
            "id={}, codec={}, payload_bytes={}",
            self.id(),
            format.mime_type,
            payload.len()
        );

        let sample = Sample {
            data: payload,
            duration,
            ..Default::default()
        };

        inner
            .write_sample(&sample)
            .await
            .map_err(|e| CoreError::Track(e.to_string()))
    }

    fn inner_for(&self, codec: AudioCodec) -> &Arc<TrackLocalStaticSample> {
        match codec {
            AudioCodec::Opus => &self.sample,
            AudioCodec::Pcmu => &self.pcmu,
            AudioCodec::Pcma => &self.pcma,
        }
    }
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
        let mut bound = None;
        for audio in order {
            let inner = Arc::clone(self.inner_for(audio));
            if let Ok(codec) = inner.bind(context).await {
                bound = Some((inner, codec));
                break;
            }
        }
        let Some((inner, codec)) = bound else {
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
        debug_call!(
            "core::pcm_audio_track",
            "bind",
            "id={}, codec={}",
            self.id(),
            format.mime_type
        );
        *self.bound.lock().await = Some((inner, format));
        Ok(codec)
    }

    async fn unbind(&self, context: &TrackLocalContext) -> WebRtcResult<()> {
        let bound = self.bound.lock().await.take();
        if let Some((inner, _)) = bound {
            inner.unbind(context).await?;
        }
        Ok(())
    }

    fn id(&self) -> &str {
        self.sample.id()
    }

    fn rid(&self) -> Option<&str> {
        self.sample.rid()
    }

    fn stream_id(&self) -> &str {
        self.sample.stream_id()
    }

    fn kind(&self) -> RTPCodecType {
        self.sample.kind()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}
