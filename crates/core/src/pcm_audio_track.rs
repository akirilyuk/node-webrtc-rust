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

/// Underlying track local: PCM in, negotiated codec out.
///
/// One inner sample track per supported codec (Opus, PCMU, PCMA). `bind` picks the inner track
/// for the negotiated send codec; only that one ever writes RTP (one writer per track).
pub struct PcmAudioTrackLocal {
    /// Opus inner track; also the identity (`id`, `stream_id`) of the whole track.
    sample: Arc<TrackLocalStaticSample>,
    pcmu: Arc<TrackLocalStaticSample>,
    pcma: Arc<TrackLocalStaticSample>,
    /// Inner track bound by the last successful `bind`.
    active: Arc<Mutex<Option<Arc<TrackLocalStaticSample>>>>,
    negotiated: Arc<Mutex<Option<NegotiatedAudioFormat>>>,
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
            active: Arc::new(Mutex::new(None)),
            negotiated: Arc::new(Mutex::new(None)),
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
        self.negotiated.lock().await.clone()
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

        let format = self
            .negotiated
            .lock()
            .await
            .clone()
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

        let sample = Sample {
            data: payload,
            duration,
            ..Default::default()
        };

        let inner = self
            .active
            .lock()
            .await
            .clone()
            .unwrap_or_else(|| Arc::clone(&self.sample));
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
        *self.active.lock().await = Some(inner);
        match NegotiatedAudioFormat::from_codec(&codec) {
            Ok(format) => {
                debug_call!(
                    "core::pcm_audio_track",
                    "bind",
                    "id={}, codec={}",
                    self.id(),
                    format.mime_type
                );
                *self.negotiated.lock().await = Some(format);
            }
            Err(error) => {
                debug_call!(
                    "core::pcm_audio_track",
                    "bind",
                    "id={}, codec_parse_error={error}",
                    self.id()
                );
            }
        }
        Ok(codec)
    }

    async fn unbind(&self, context: &TrackLocalContext) -> WebRtcResult<()> {
        let active = self.active.lock().await.take();
        if let Some(inner) = active {
            inner.unbind(context).await?;
        }
        *self.negotiated.lock().await = None;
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
