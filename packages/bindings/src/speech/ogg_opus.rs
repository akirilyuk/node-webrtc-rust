//! Encode s16le PCM to a standalone Ogg/Opus file (e.g. voice-note style messages).

use napi::bindgen_prelude::Buffer;
use napi::{Error, Result, Status};
use napi_derive::napi;
use node_webrtc_rust_speech::{
    OggOpusDecodeError, OggOpusEncodeError, OggOpusEncodeOptions, OGG_OPUS_DEFAULT_BITRATE_BPS,
    OGG_OPUS_DEFAULT_CHANNELS, OGG_OPUS_DEFAULT_DECODE_RATE, OGG_OPUS_FRAME_MS,
};

fn to_napi(err: OggOpusEncodeError) -> Error {
    let status = match err {
        OggOpusEncodeError::Encode(_) | OggOpusEncodeError::Mux(_) => Status::GenericFailure,
        _ => Status::InvalidArg,
    };
    Error::new(status, format!("{}: {err}", err.code()))
}

/// Encodes interleaved s16le PCM to an Ogg/Opus file. `channels` defaults to 1, `bitrateBps`
/// to 24000, `frameMs` to 20 (the only supported value). `sampleRate` is 8000, 12000, 16000,
/// 24000 or 48000; at most 10 minutes of audio. Errors are `<code>: <message>`.
#[napi]
pub fn encode_ogg_opus(
    pcm: Buffer,
    sample_rate: u32,
    channels: Option<u32>,
    bitrate_bps: Option<u32>,
    frame_ms: Option<u32>,
) -> Result<Buffer> {
    let channels = match channels {
        None => OGG_OPUS_DEFAULT_CHANNELS,
        Some(c) => u16::try_from(c).unwrap_or(u16::MAX),
    };
    let opts = OggOpusEncodeOptions {
        channels,
        bitrate_bps: bitrate_bps.unwrap_or(OGG_OPUS_DEFAULT_BITRATE_BPS),
        frame_ms: frame_ms.unwrap_or(OGG_OPUS_FRAME_MS),
    };
    node_webrtc_rust_speech::encode_ogg_opus(pcm.as_ref(), sample_rate, opts)
        .map(Buffer::from)
        .map_err(to_napi)
}

fn decode_err(err: OggOpusDecodeError) -> Error {
    let status = match err {
        OggOpusDecodeError::Decode(_) => Status::GenericFailure,
        _ => Status::InvalidArg,
    };
    Error::new(status, format!("{}: {err}", err.code()))
}

/// Mono PCM decoded by {@link decodeOggOpus}.
#[napi(object)]
pub struct JsOggOpusDecoded {
    /// Mono s16le samples.
    pub pcm: Buffer,
    pub sample_rate: u32,
    pub channels: u32,
    pub duration_ms: u32,
}

/// Decodes an Ogg/Opus file (mono or stereo) to mono s16le PCM at `sampleRate` (16000 default,
/// 24000 or 48000). `channels` must be 1. Input is at most 16 MiB and 10 minutes of audio.
/// Errors are `<code>: <message>`.
#[napi]
pub fn decode_ogg_opus(
    ogg: Buffer,
    sample_rate: Option<u32>,
    channels: Option<u32>,
) -> Result<JsOggOpusDecoded> {
    let channels = channels.map_or(1, |c| u16::try_from(c).unwrap_or(u16::MAX));
    let out = node_webrtc_rust_speech::decode_ogg_opus(
        ogg.as_ref(),
        sample_rate.unwrap_or(OGG_OPUS_DEFAULT_DECODE_RATE),
        channels,
    )
    .map_err(decode_err)?;
    let mut bytes = Vec::with_capacity(out.pcm.len() * 2);
    for s in &out.pcm {
        bytes.extend_from_slice(&s.to_le_bytes());
    }
    Ok(JsOggOpusDecoded {
        pcm: Buffer::from(bytes),
        sample_rate: out.sample_rate,
        channels: 1,
        duration_ms: out.duration_ms,
    })
}
