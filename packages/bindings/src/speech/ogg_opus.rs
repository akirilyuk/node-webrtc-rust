//! Encode s16le PCM to, and decode it from, a standalone Ogg/Opus file (e.g. voice-note style
//! messages). Both run on the libuv thread pool so a long file never blocks the event loop.

use napi::bindgen_prelude::{AsyncTask, Buffer};
use napi::{Env, Error, Result, Status, Task};
use napi_derive::napi;
use node_webrtc_rust_speech::{
    OggOpusDecodeError, OggOpusEncodeError, OggOpusEncodeOptions, OGG_OPUS_DEFAULT_BITRATE_BPS,
    OGG_OPUS_DEFAULT_CHANNELS, OGG_OPUS_DEFAULT_DECODE_RATE, OGG_OPUS_FRAME_MS,
    OGG_OPUS_MAX_INPUT_BYTES,
};

fn encode_err(err: OggOpusEncodeError) -> Error {
    let status = match err {
        OggOpusEncodeError::Encode(_) | OggOpusEncodeError::Mux(_) => Status::GenericFailure,
        _ => Status::InvalidArg,
    };
    Error::new(status, format!("{}: {err}", err.code()))
}

fn decode_err(err: OggOpusDecodeError) -> Error {
    let status = match err {
        OggOpusDecodeError::Decode(_) => Status::GenericFailure,
        _ => Status::InvalidArg,
    };
    Error::new(status, format!("{}: {err}", err.code()))
}

fn channel_count(channels: Option<u32>, default: u16) -> u16 {
    channels.map_or(default, |c| u16::try_from(c).unwrap_or(u16::MAX))
}

/// Background encode for {@link encodeOggOpus}.
pub struct EncodeOggOpusTask {
    pcm: Vec<u8>,
    sample_rate: u32,
    opts: OggOpusEncodeOptions,
}

impl Task for EncodeOggOpusTask {
    type Output = Vec<u8>;
    type JsValue = Buffer;

    fn compute(&mut self) -> Result<Self::Output> {
        node_webrtc_rust_speech::encode_ogg_opus(&self.pcm, self.sample_rate, self.opts)
            .map_err(encode_err)
    }

    fn resolve(&mut self, _env: Env, output: Self::Output) -> Result<Self::JsValue> {
        Ok(Buffer::from(output))
    }
}

/// Encodes interleaved s16le PCM to an Ogg/Opus file, off the event loop. `channels` defaults
/// to 1, `bitrateBps` to 24000, `frameMs` to 20 (the only supported value). `sampleRate` is
/// 8000, 12000, 16000, 24000 or 48000; at most 10 minutes of audio. Rejects with
/// `<code>: <message>`.
#[napi(ts_return_type = "Promise<Buffer>")]
pub fn encode_ogg_opus(
    pcm: Buffer,
    sample_rate: u32,
    channels: Option<u32>,
    bitrate_bps: Option<u32>,
    frame_ms: Option<u32>,
) -> AsyncTask<EncodeOggOpusTask> {
    AsyncTask::new(EncodeOggOpusTask {
        pcm: pcm.to_vec(),
        sample_rate,
        opts: OggOpusEncodeOptions {
            channels: channel_count(channels, OGG_OPUS_DEFAULT_CHANNELS),
            bitrate_bps: bitrate_bps.unwrap_or(OGG_OPUS_DEFAULT_BITRATE_BPS),
            frame_ms: frame_ms.unwrap_or(OGG_OPUS_FRAME_MS),
        },
    })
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

/// Background decode for {@link decodeOggOpus}.
pub struct DecodeOggOpusTask {
    /// Set when the input is over the size limit; the bytes are then never copied.
    too_large: Option<usize>,
    ogg: Vec<u8>,
    sample_rate: u32,
    channels: u16,
}

impl Task for DecodeOggOpusTask {
    type Output = (Vec<u8>, u32, u32);
    type JsValue = JsOggOpusDecoded;

    fn compute(&mut self) -> Result<Self::Output> {
        if let Some(len) = self.too_large {
            return Err(decode_err(OggOpusDecodeError::InputTooLarge(len)));
        }
        let out =
            node_webrtc_rust_speech::decode_ogg_opus(&self.ogg, self.sample_rate, self.channels)
                .map_err(decode_err)?;
        let mut bytes = Vec::with_capacity(out.pcm.len() * 2);
        for s in &out.pcm {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        Ok((bytes, out.sample_rate, out.duration_ms))
    }

    fn resolve(&mut self, _env: Env, output: Self::Output) -> Result<Self::JsValue> {
        let (pcm, sample_rate, duration_ms) = output;
        Ok(JsOggOpusDecoded {
            pcm: Buffer::from(pcm),
            sample_rate,
            channels: 1,
            duration_ms,
        })
    }
}

/// Decodes an Ogg/Opus file (mono or stereo) to mono s16le PCM at `sampleRate` (16000 default,
/// 24000 or 48000), off the event loop. `channels` must be 1. Input is at most 16 MiB and
/// 10 minutes of audio. Rejects with `<code>: <message>`.
#[napi(ts_return_type = "Promise<JsOggOpusDecoded>")]
pub fn decode_ogg_opus(
    ogg: Buffer,
    sample_rate: Option<u32>,
    channels: Option<u32>,
) -> AsyncTask<DecodeOggOpusTask> {
    let too_large = (ogg.len() > OGG_OPUS_MAX_INPUT_BYTES).then_some(ogg.len());
    AsyncTask::new(DecodeOggOpusTask {
        too_large,
        ogg: if too_large.is_some() {
            Vec::new()
        } else {
            ogg.to_vec()
        },
        sample_rate: sample_rate.unwrap_or(OGG_OPUS_DEFAULT_DECODE_RATE),
        channels: channel_count(channels, 1),
    })
}
