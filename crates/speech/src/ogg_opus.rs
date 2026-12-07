//! Encode s16le PCM to a standalone Ogg/Opus file (RFC 7845), mono or stereo.
//!
//! Meant for short voice-note style messages: mono speech at a low bitrate. Uses the same
//! libopus binding and Ogg muxer as the session recorder. libopus encodes 8, 12, 16, 24 and
//! 48 kHz input natively, so no resampling is done; other rates are rejected.

use audiopus::coder::Encoder;
use audiopus::{Application, Bitrate, Channels, SampleRate};
use ogg::{PacketWriteEndInfo, PacketWriter};
use thiserror::Error;

use crate::session_recorder::{build_opus_head, build_opus_tags};

/// Default channel count for [`encode_ogg_opus`].
pub const OGG_OPUS_DEFAULT_CHANNELS: u16 = 1;
/// Default Opus bitrate for [`encode_ogg_opus`] (24 kbps).
pub const OGG_OPUS_DEFAULT_BITRATE_BPS: u32 = 24_000;
/// Only supported Opus frame duration.
pub const OGG_OPUS_FRAME_MS: u32 = 20;
/// Longest input accepted, in seconds (10 minutes).
pub const OGG_OPUS_MAX_DURATION_SECS: u64 = 600;
/// Lowest bitrate libopus accepts.
pub const OGG_OPUS_MIN_BITRATE_BPS: u32 = 6_000;
/// Highest bitrate libopus accepts.
pub const OGG_OPUS_MAX_BITRATE_BPS: u32 = 510_000;
/// Input sample rates libopus encodes without resampling.
pub const OGG_OPUS_SUPPORTED_SAMPLE_RATES: [u32; 5] = [8_000, 12_000, 16_000, 24_000, 48_000];

/// Ogg granule positions are always counted at 48 kHz.
const GRANULE_RATE: u32 = 48_000;
/// Most audio packets per Ogg page (1 s of 20 ms frames).
const MAX_PACKETS_PER_PAGE: usize = 50;
/// Most lacing segments per Ogg page.
const MAX_SEGMENTS_PER_PAGE: usize = 255;
const OGG_SERIAL: u32 = 0x4F50_5553; // "OPUS"
const OPUS_TAGS_VENDOR: &str = "node-webrtc-rust";

/// Options for [`encode_ogg_opus`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OggOpusEncodeOptions {
    /// 1 (mono) or 2 (interleaved stereo).
    pub channels: u16,
    /// Opus target bitrate in bits per second.
    pub bitrate_bps: u32,
    /// Opus frame duration; only 20 is supported.
    pub frame_ms: u32,
}

impl Default for OggOpusEncodeOptions {
    fn default() -> Self {
        Self {
            channels: OGG_OPUS_DEFAULT_CHANNELS,
            bitrate_bps: OGG_OPUS_DEFAULT_BITRATE_BPS,
            frame_ms: OGG_OPUS_FRAME_MS,
        }
    }
}

/// Failure of [`encode_ogg_opus`].
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum OggOpusEncodeError {
    #[error("pcm is empty")]
    EmptyPcm,
    #[error("pcm byte length {0} is not a whole number of s16le samples")]
    OddByteLength(usize),
    #[error("pcm sample count {samples} is not a multiple of the channel count {channels}")]
    PartialFrame { samples: usize, channels: u16 },
    #[error("unsupported sample rate {0}; expected one of 8000, 12000, 16000, 24000, 48000")]
    UnsupportedSampleRate(u32),
    #[error("unsupported channel count {0}; expected 1 or 2")]
    UnsupportedChannels(u16),
    #[error("unsupported frame duration {0} ms; expected 20")]
    UnsupportedFrameMs(u32),
    #[error("bitrate {0} bps is outside 6000..=510000")]
    InvalidBitrate(u32),
    #[error("pcm is {duration_ms} ms long; the limit is {max_ms} ms")]
    TooLong { duration_ms: u64, max_ms: u64 },
    #[error("opus encode failed: {0}")]
    Encode(String),
    #[error("ogg mux failed: {0}")]
    Mux(String),
}

impl OggOpusEncodeError {
    /// Stable error code for JS callers.
    pub fn code(&self) -> &'static str {
        match self {
            Self::EmptyPcm => "empty_pcm",
            Self::OddByteLength(_) | Self::PartialFrame { .. } => "invalid_pcm_length",
            Self::UnsupportedSampleRate(_) => "unsupported_sample_rate",
            Self::UnsupportedChannels(_) => "unsupported_channels",
            Self::UnsupportedFrameMs(_) => "unsupported_frame_ms",
            Self::InvalidBitrate(_) => "invalid_bitrate",
            Self::TooLong { .. } => "too_long",
            Self::Encode(_) | Self::Mux(_) => "encode_failed",
        }
    }
}

fn opus_sample_rate(sample_rate: u32) -> Option<SampleRate> {
    match sample_rate {
        8_000 => Some(SampleRate::Hz8000),
        12_000 => Some(SampleRate::Hz12000),
        16_000 => Some(SampleRate::Hz16000),
        24_000 => Some(SampleRate::Hz24000),
        48_000 => Some(SampleRate::Hz48000),
        _ => None,
    }
}

/// Encode interleaved s16le PCM to a complete Ogg/Opus file.
///
/// The OpusHead carries the channel count and the input sample rate; granule positions are at
/// 48 kHz and the last page is marked end-of-stream with the exact input duration.
pub fn encode_ogg_opus(
    pcm: &[u8],
    sample_rate: u32,
    opts: OggOpusEncodeOptions,
) -> Result<Vec<u8>, OggOpusEncodeError> {
    let opus_rate = opus_sample_rate(sample_rate)
        .ok_or(OggOpusEncodeError::UnsupportedSampleRate(sample_rate))?;
    let channels = match opts.channels {
        1 => Channels::Mono,
        2 => Channels::Stereo,
        other => return Err(OggOpusEncodeError::UnsupportedChannels(other)),
    };
    if opts.frame_ms != OGG_OPUS_FRAME_MS {
        return Err(OggOpusEncodeError::UnsupportedFrameMs(opts.frame_ms));
    }
    if !(OGG_OPUS_MIN_BITRATE_BPS..=OGG_OPUS_MAX_BITRATE_BPS).contains(&opts.bitrate_bps) {
        return Err(OggOpusEncodeError::InvalidBitrate(opts.bitrate_bps));
    }
    if pcm.is_empty() {
        return Err(OggOpusEncodeError::EmptyPcm);
    }
    if !pcm.len().is_multiple_of(2) {
        return Err(OggOpusEncodeError::OddByteLength(pcm.len()));
    }
    let channel_count = usize::from(opts.channels);
    let sample_count = pcm.len() / 2;
    if !sample_count.is_multiple_of(channel_count) {
        return Err(OggOpusEncodeError::PartialFrame {
            samples: sample_count,
            channels: opts.channels,
        });
    }
    let frames = (sample_count / channel_count) as u64;
    let max_frames = u64::from(sample_rate) * OGG_OPUS_MAX_DURATION_SECS;
    if frames > max_frames {
        return Err(OggOpusEncodeError::TooLong {
            duration_ms: frames * 1000 / u64::from(sample_rate),
            max_ms: OGG_OPUS_MAX_DURATION_SECS * 1000,
        });
    }

    let samples: Vec<i16> = pcm
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect();

    let mut encoder = Encoder::new(opus_rate, channels, Application::Voip)
        .map_err(|e| OggOpusEncodeError::Encode(e.to_string()))?;
    encoder
        .set_bitrate(Bitrate::BitsPerSecond(opts.bitrate_bps as i32))
        .map_err(|e| OggOpusEncodeError::Encode(e.to_string()))?;

    let frame_samples = (sample_rate * OGG_OPUS_FRAME_MS / 1000) as usize * channel_count;
    let mut packets: Vec<Vec<u8>> = Vec::with_capacity(samples.len().div_ceil(frame_samples));
    let mut buf = vec![0_u8; 4_000];
    let mut frame = vec![0_i16; frame_samples];
    for chunk in samples.chunks(frame_samples) {
        frame[..chunk.len()].copy_from_slice(chunk);
        frame[chunk.len()..].fill(0);
        let len = encoder
            .encode(&frame, &mut buf)
            .map_err(|e| OggOpusEncodeError::Encode(e.to_string()))?;
        if len == 0 {
            return Err(OggOpusEncodeError::Encode(
                "encoder produced an empty packet".into(),
            ));
        }
        packets.push(buf[..len].to_vec());
    }

    // Lookahead is reported at the input rate; OpusHead pre-skip is at 48 kHz.
    let lookahead = encoder
        .lookahead()
        .map_err(|e| OggOpusEncodeError::Encode(e.to_string()))?;
    let preskip = (u64::from(lookahead) * u64::from(GRANULE_RATE / sample_rate))
        .min(u64::from(u16::MAX)) as u16;
    let total_granule = frames * u64::from(GRANULE_RATE / sample_rate);

    // RFC 7845: granules count every decoded sample including pre-skip, so the stream must
    // hold preskip + input samples. Flush the encoder lookahead with silence frames.
    let end_granule = u64::from(preskip) + total_granule;
    let needed = end_granule.div_ceil(u64::from(GRANULE_RATE * OGG_OPUS_FRAME_MS / 1000)) as usize;
    frame.fill(0);
    while packets.len() < needed {
        let len = encoder
            .encode(&frame, &mut buf)
            .map_err(|e| OggOpusEncodeError::Encode(e.to_string()))?;
        if len == 0 {
            return Err(OggOpusEncodeError::Encode(
                "encoder produced an empty packet".into(),
            ));
        }
        packets.push(buf[..len].to_vec());
    }

    mux(
        &packets,
        opts.channels as u8,
        preskip,
        sample_rate,
        end_granule,
    )
}

fn lacing_segments(len: usize) -> usize {
    len / 255 + 1
}

fn mux(
    packets: &[Vec<u8>],
    channels: u8,
    preskip: u16,
    input_sample_rate: u32,
    end_granule: u64,
) -> Result<Vec<u8>, OggOpusEncodeError> {
    let mut out = Vec::new();
    let mut writer = PacketWriter::new(&mut out);
    let mux_err = |e: std::io::Error| OggOpusEncodeError::Mux(e.to_string());

    writer
        .write_packet(
            build_opus_head(channels, preskip, input_sample_rate),
            OGG_SERIAL,
            PacketWriteEndInfo::EndPage,
            0,
        )
        .map_err(mux_err)?;
    writer
        .write_packet(
            build_opus_tags(OPUS_TAGS_VENDOR),
            OGG_SERIAL,
            PacketWriteEndInfo::EndPage,
            0,
        )
        .map_err(mux_err)?;

    let granule_per_packet = u64::from(GRANULE_RATE * OGG_OPUS_FRAME_MS / 1000);
    let mut page_packets = 0usize;
    let mut page_segments = 0usize;
    for (idx, packet) in packets.iter().enumerate() {
        page_packets += 1;
        page_segments += lacing_segments(packet.len());
        // Granules include pre-skip (RFC 7845); the last page's granule trims the padded tail.
        let granule = ((idx as u64 + 1) * granule_per_packet).min(end_granule);
        let end_info = match packets.get(idx + 1) {
            None => PacketWriteEndInfo::EndStream,
            Some(next)
                if page_packets >= MAX_PACKETS_PER_PAGE
                    || page_segments + lacing_segments(next.len()) > MAX_SEGMENTS_PER_PAGE =>
            {
                PacketWriteEndInfo::EndPage
            }
            Some(_) => PacketWriteEndInfo::NormalPacket,
        };
        if end_info != PacketWriteEndInfo::NormalPacket {
            page_packets = 0;
            page_segments = 0;
        }
        writer
            .write_packet(packet.as_slice(), OGG_SERIAL, end_info, granule)
            .map_err(mux_err)?;
    }
    drop(writer);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use audiopus::coder::Decoder;
    use std::io::Cursor;

    fn sine_mono(sample_rate: u32, secs: f64, freq: f64) -> Vec<u8> {
        let n = (f64::from(sample_rate) * secs) as usize;
        let mut out = Vec::with_capacity(n * 2);
        for i in 0..n {
            let t = i as f64 / f64::from(sample_rate);
            let v = (8_000.0 * (2.0 * std::f64::consts::PI * freq * t).sin()) as i16;
            out.extend_from_slice(&v.to_le_bytes());
        }
        out
    }

    struct Parsed {
        head: Vec<u8>,
        tags: Vec<u8>,
        audio: Vec<Vec<u8>>,
        last_granule: u64,
        saw_eos: bool,
    }

    fn parse(bytes: &[u8]) -> Parsed {
        let mut reader = ogg::PacketReader::new(Cursor::new(bytes));
        let head = reader.read_packet_expected().unwrap().data;
        let tags = reader.read_packet_expected().unwrap().data;
        let mut audio = Vec::new();
        let mut last_granule = 0;
        let mut saw_eos = false;
        while let Some(p) = reader.read_packet().unwrap() {
            if p.last_in_page() {
                last_granule = p.absgp_page();
            }
            saw_eos |= p.last_in_stream();
            audio.push(p.data);
        }
        Parsed {
            head,
            tags,
            audio,
            last_granule,
            saw_eos,
        }
    }

    #[test]
    fn one_second_24khz_mono_sine_round_trips() {
        let pcm = sine_mono(24_000, 1.0, 440.0);
        let ogg = encode_ogg_opus(&pcm, 24_000, OggOpusEncodeOptions::default()).unwrap();
        let parsed = parse(&ogg);

        assert_eq!(&parsed.head[..8], b"OpusHead");
        assert_eq!(parsed.head[9], 1, "channel count");
        let preskip = u16::from_le_bytes([parsed.head[10], parsed.head[11]]);
        let input_rate = u32::from_le_bytes(parsed.head[12..16].try_into().unwrap());
        assert_eq!(input_rate, 24_000);
        assert_eq!(&parsed.tags[..8], b"OpusTags");
        assert!(parsed.saw_eos, "last page is end-of-stream");

        // Container duration from the final granule.
        let granule_ms = (parsed.last_granule - u64::from(preskip)) as f64 / 48.0;
        assert!(
            (granule_ms - 1000.0).abs() <= 20.0,
            "granule duration {granule_ms} ms"
        );

        // Decode every packet back to PCM at 48 kHz.
        let mut decoder = Decoder::new(SampleRate::Hz48000, Channels::Mono).unwrap();
        let mut out = vec![0_i16; 5_760];
        let mut decoded = 0usize;
        for packet in &parsed.audio {
            let p = audiopus::packet::Packet::try_from(packet.as_slice()).unwrap();
            let s = audiopus::MutSignals::try_from(&mut out[..]).unwrap();
            decoded += decoder.decode(Some(p), s, false).unwrap();
        }
        let decoded_ms = (decoded as f64 - f64::from(preskip)) / 48.0;
        assert!(
            (decoded_ms - 1000.0).abs() <= 20.0,
            "decoded duration {decoded_ms} ms"
        );

        // 24 kbps for 1 s is 3000 bytes of audio; allow container overhead and rate variance.
        assert!(
            (1_500..=5_000).contains(&ogg.len()),
            "size {} bytes is not in line with 24 kbps",
            ogg.len()
        );
    }

    #[test]
    fn stereo_head_carries_two_channels() {
        let mono = sine_mono(48_000, 0.1, 300.0);
        let mut stereo = Vec::with_capacity(mono.len() * 2);
        for s in mono.chunks(2) {
            stereo.extend_from_slice(s);
            stereo.extend_from_slice(s);
        }
        let opts = OggOpusEncodeOptions {
            channels: 2,
            ..Default::default()
        };
        let parsed = parse(&encode_ogg_opus(&stereo, 48_000, opts).unwrap());
        assert_eq!(parsed.head[9], 2);
    }

    #[test]
    fn rejects_invalid_input() {
        let opts = OggOpusEncodeOptions::default();
        assert_eq!(
            encode_ogg_opus(&[], 24_000, opts),
            Err(OggOpusEncodeError::EmptyPcm)
        );
        assert_eq!(
            encode_ogg_opus(&[0, 0, 0], 24_000, opts),
            Err(OggOpusEncodeError::OddByteLength(3))
        );
        assert_eq!(
            encode_ogg_opus(&[0, 0], 44_100, opts),
            Err(OggOpusEncodeError::UnsupportedSampleRate(44_100))
        );
        let stereo = OggOpusEncodeOptions {
            channels: 2,
            ..opts
        };
        assert!(matches!(
            encode_ogg_opus(&[0, 0], 24_000, stereo),
            Err(OggOpusEncodeError::PartialFrame { .. })
        ));
        let three = OggOpusEncodeOptions {
            channels: 3,
            ..opts
        };
        assert_eq!(
            encode_ogg_opus(&[0, 0], 24_000, three),
            Err(OggOpusEncodeError::UnsupportedChannels(3))
        );
        let frame = OggOpusEncodeOptions {
            frame_ms: 40,
            ..opts
        };
        assert_eq!(
            encode_ogg_opus(&[0, 0], 24_000, frame),
            Err(OggOpusEncodeError::UnsupportedFrameMs(40))
        );
        let low = OggOpusEncodeOptions {
            bitrate_bps: 1_000,
            ..opts
        };
        assert_eq!(
            encode_ogg_opus(&[0, 0], 24_000, low),
            Err(OggOpusEncodeError::InvalidBitrate(1_000))
        );
    }

    #[test]
    fn rejects_more_than_ten_minutes() {
        let frames = 8_000 * 600 + 1;
        let pcm = vec![0_u8; frames * 2];
        let err = encode_ogg_opus(&pcm, 8_000, OggOpusEncodeOptions::default()).unwrap_err();
        assert_eq!(err.code(), "too_long");
    }
}

/// Largest Ogg/Opus input accepted by [`decode_ogg_opus`] (16 MiB).
pub const OGG_OPUS_MAX_INPUT_BYTES: usize = 16 * 1024 * 1024;
/// Default output rate of [`decode_ogg_opus`].
pub const OGG_OPUS_DEFAULT_DECODE_RATE: u32 = 16_000;
/// Output rates [`decode_ogg_opus`] supports.
pub const OGG_OPUS_DECODE_RATES: [u32; 3] = [16_000, 24_000, 48_000];

/// Mono PCM decoded by [`decode_ogg_opus`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OggOpusDecoded {
    /// Mono samples at `sample_rate`.
    pub pcm: Vec<i16>,
    pub sample_rate: u32,
    pub duration_ms: u32,
}

/// Failure of [`decode_ogg_opus`].
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum OggOpusDecodeError {
    #[error("input is {0} bytes; the limit is 16777216")]
    InputTooLarge(usize),
    #[error("input is not an Ogg stream")]
    NotOgg,
    #[error("first Ogg packet is not a valid OpusHead")]
    MissingOpusHead,
    #[error("unsupported Opus channel layout: {channels} channels, mapping family {family}")]
    UnsupportedChannels { channels: u8, family: u8 },
    #[error("unsupported output sample rate {0}; expected 16000, 24000 or 48000")]
    UnsupportedSampleRate(u32),
    #[error("unsupported output channel count {0}; expected 1")]
    UnsupportedOutputChannels(u16),
    #[error("audio is longer than the limit of {max_ms} ms")]
    TooLong { max_ms: u64 },
    #[error("opus decode failed: {0}")]
    Decode(String),
}

impl OggOpusDecodeError {
    /// Stable error code for JS callers.
    pub fn code(&self) -> &'static str {
        match self {
            Self::InputTooLarge(_) => "input_too_large",
            Self::NotOgg => "not_ogg",
            Self::MissingOpusHead => "missing_opus_head",
            Self::UnsupportedChannels { .. } | Self::UnsupportedOutputChannels(_) => {
                "unsupported_channels"
            }
            Self::UnsupportedSampleRate(_) => "unsupported_sample_rate",
            Self::TooLong { .. } => "too_long",
            Self::Decode(_) => "decode_failed",
        }
    }
}

/// Decode an Ogg/Opus file (mono or stereo, mapping family 0) to mono s16 PCM.
///
/// libopus decodes straight to `sample_rate` (16, 24 or 48 kHz) and downmixes a stereo stream
/// to mono. Pre-skip is dropped and the last page's granule trims the padded tail.
pub fn decode_ogg_opus(
    ogg: &[u8],
    sample_rate: u32,
    channels: u16,
) -> Result<OggOpusDecoded, OggOpusDecodeError> {
    if channels != 1 {
        return Err(OggOpusDecodeError::UnsupportedOutputChannels(channels));
    }
    if !OGG_OPUS_DECODE_RATES.contains(&sample_rate) {
        return Err(OggOpusDecodeError::UnsupportedSampleRate(sample_rate));
    }
    let opus_rate = opus_sample_rate(sample_rate)
        .ok_or(OggOpusDecodeError::UnsupportedSampleRate(sample_rate))?;
    if ogg.len() > OGG_OPUS_MAX_INPUT_BYTES {
        return Err(OggOpusDecodeError::InputTooLarge(ogg.len()));
    }
    if ogg.len() < 4 || &ogg[..4] != b"OggS" {
        return Err(OggOpusDecodeError::NotOgg);
    }

    let mut reader = ogg::PacketReader::new(std::io::Cursor::new(ogg));
    let head = reader
        .read_packet()
        .map_err(|_| OggOpusDecodeError::NotOgg)?
        .ok_or(OggOpusDecodeError::NotOgg)?;
    let head = head.data;
    if head.len() < 19 || &head[..8] != b"OpusHead" || head[8] & 0xF0 != 0 {
        return Err(OggOpusDecodeError::MissingOpusHead);
    }
    let stream_channels = head[9];
    let family = head[18];
    if family != 0 || !(1..=2).contains(&stream_channels) {
        return Err(OggOpusDecodeError::UnsupportedChannels {
            channels: stream_channels,
            family,
        });
    }
    let preskip_48k = u64::from(u16::from_le_bytes([head[10], head[11]]));
    // OpusTags packet: required, contents ignored.
    reader
        .read_packet()
        .map_err(|_| OggOpusDecodeError::NotOgg)?
        .ok_or(OggOpusDecodeError::MissingOpusHead)?;

    let ratio = u64::from(GRANULE_RATE / sample_rate);
    let max_samples = (u64::from(sample_rate) * OGG_OPUS_MAX_DURATION_SECS) as usize;
    let preskip = (preskip_48k / ratio) as usize;
    let mut decoder = audiopus::coder::Decoder::new(opus_rate, Channels::Mono)
        .map_err(|e| OggOpusDecodeError::Decode(e.to_string()))?;
    // 120 ms is the longest Opus packet.
    let mut frame = vec![0_i16; sample_rate as usize * 120 / 1000];
    let mut pcm: Vec<i16> = Vec::new();
    let mut last_granule: Option<u64> = None;
    while let Some(packet) = reader
        .read_packet()
        .map_err(|e| OggOpusDecodeError::Decode(e.to_string()))?
    {
        if packet.last_in_page() {
            last_granule = Some(packet.absgp_page());
        }
        if packet.data.is_empty() {
            continue;
        }
        let p = audiopus::packet::Packet::try_from(packet.data.as_slice())
            .map_err(|e| OggOpusDecodeError::Decode(e.to_string()))?;
        let out = audiopus::MutSignals::try_from(&mut frame[..])
            .map_err(|e| OggOpusDecodeError::Decode(e.to_string()))?;
        let n = decoder
            .decode(Some(p), out, false)
            .map_err(|e| OggOpusDecodeError::Decode(e.to_string()))?;
        pcm.extend_from_slice(&frame[..n]);
        if pcm.len() > max_samples + preskip + frame.len() {
            return Err(OggOpusDecodeError::TooLong {
                max_ms: OGG_OPUS_MAX_DURATION_SECS * 1000,
            });
        }
    }

    let mut pcm = pcm.split_off(preskip.min(pcm.len()));
    if let Some(granule) = last_granule {
        let end = (granule.saturating_sub(preskip_48k) / ratio) as usize;
        if end < pcm.len() {
            pcm.truncate(end);
        }
    }
    if pcm.len() > max_samples {
        return Err(OggOpusDecodeError::TooLong {
            max_ms: OGG_OPUS_MAX_DURATION_SECS * 1000,
        });
    }
    let duration_ms = (pcm.len() as u64 * 1000 / u64::from(sample_rate)) as u32;
    Ok(OggOpusDecoded {
        pcm,
        sample_rate,
        duration_ms,
    })
}

#[cfg(test)]
mod decode_tests {
    use super::*;

    fn sine_mono(sample_rate: u32, secs: f64) -> Vec<u8> {
        let n = (f64::from(sample_rate) * secs) as usize;
        let mut out = Vec::with_capacity(n * 2);
        for i in 0..n {
            let t = i as f64 / f64::from(sample_rate);
            let v = (8_000.0 * (2.0 * std::f64::consts::PI * 440.0 * t).sin()) as i16;
            out.extend_from_slice(&v.to_le_bytes());
        }
        out
    }

    #[test]
    fn encode_then_decode_keeps_duration_and_is_mono() {
        let ogg = encode_ogg_opus(
            &sine_mono(24_000, 1.0),
            24_000,
            OggOpusEncodeOptions::default(),
        )
        .unwrap();
        for rate in OGG_OPUS_DECODE_RATES {
            let out = decode_ogg_opus(&ogg, rate, 1).unwrap();
            assert_eq!(out.sample_rate, rate);
            assert!(
                out.duration_ms.abs_diff(1000) <= 20,
                "{rate}: {} ms",
                out.duration_ms
            );
            assert_eq!(
                out.pcm.len() as u64 * 1000 / u64::from(rate),
                u64::from(out.duration_ms)
            );
            let peak = out.pcm.iter().map(|s| s.unsigned_abs()).max().unwrap();
            assert!(peak > 2_000, "decoded audio is not silent (peak {peak})");
        }
    }

    #[test]
    fn recorder_stereo_output_downmixes_to_mono() {
        let mono = sine_mono(48_000, 0.5);
        let mut stereo = Vec::with_capacity(mono.len() * 2);
        for s in mono.chunks(2) {
            stereo.extend_from_slice(s);
            stereo.extend_from_slice(s);
        }
        let ogg = crate::session_recorder::encode_opus_ogg(&stereo, 48_000, 2, 64_000).unwrap();
        let mut reader = ogg::PacketReader::new(std::io::Cursor::new(&ogg));
        assert_eq!(
            reader.read_packet_expected().unwrap().data[9],
            2,
            "source is stereo"
        );
        let out = decode_ogg_opus(&ogg, 16_000, 1).unwrap();
        assert!(
            out.duration_ms.abs_diff(500) <= 20,
            "{} ms",
            out.duration_ms
        );
        assert_eq!(
            out.pcm.len() as u64 * 1000 / 16_000,
            u64::from(out.duration_ms)
        );
    }

    #[test]
    fn rejects_bad_input() {
        let err = |bytes: &[u8]| decode_ogg_opus(bytes, 16_000, 1).unwrap_err().code();
        assert_eq!(err(b"definitely not ogg"), "not_ogg");
        assert_eq!(err(&[]), "not_ogg");
        // A valid Ogg page whose first packet is not an OpusHead.
        let mut buf = Vec::new();
        {
            let mut w = ogg::PacketWriter::new(&mut buf);
            w.write_packet(
                &b"VorbisHeadxxxxxxxxxxxx"[..],
                1,
                PacketWriteEndInfo::EndStream,
                0,
            )
            .unwrap();
        }
        assert_eq!(err(&buf), "missing_opus_head");
        assert_eq!(
            err(&vec![0_u8; OGG_OPUS_MAX_INPUT_BYTES + 1]),
            "input_too_large"
        );
        let ogg = encode_ogg_opus(
            &sine_mono(16_000, 0.1),
            16_000,
            OggOpusEncodeOptions::default(),
        )
        .unwrap();
        assert_eq!(
            decode_ogg_opus(&ogg, 44_100, 1).unwrap_err().code(),
            "unsupported_sample_rate"
        );
        assert_eq!(
            decode_ogg_opus(&ogg, 16_000, 2).unwrap_err().code(),
            "unsupported_channels"
        );
    }

    #[test]
    fn rejects_more_than_ten_minutes() {
        // 10 min + 1 s of silence at 8 kHz encodes to a few hundred KB.
        let pcm = vec![0_u8; 8_000 * 601 * 2];
        let opts = OggOpusEncodeOptions::default();
        // The encoder refuses more than 10 min, so join a 10 min and a 1 s encode.
        let ten = encode_ogg_opus(&pcm[..8_000 * 600 * 2], 8_000, opts).unwrap();
        let one = encode_ogg_opus(&pcm[..8_000 * 2], 8_000, opts).unwrap();
        // Re-mux: all audio packets of both files under one header, with growing granules.
        let mut packets = Vec::new();
        for file in [&ten, &one] {
            let mut r = ogg::PacketReader::new(std::io::Cursor::new(file));
            r.read_packet_expected().unwrap();
            r.read_packet_expected().unwrap();
            while let Some(p) = r.read_packet().unwrap() {
                packets.push(p.data);
            }
        }
        let total = packets.len() as u64 * 960;
        let joined = mux(&packets, 1, 0, 8_000, total).unwrap();
        assert_eq!(
            decode_ogg_opus(&joined, 16_000, 1).unwrap_err().code(),
            "too_long"
        );
    }

    /// Granule position of every page carrying audio, in stream order.
    fn audio_page_granules(ogg: &[u8]) -> (Vec<u64>, usize, u16) {
        let mut reader = ogg::PacketReader::new(std::io::Cursor::new(ogg));
        let head = reader.read_packet_expected().unwrap().data;
        let preskip = u16::from_le_bytes([head[10], head[11]]);
        reader.read_packet_expected().unwrap();
        let mut granules = Vec::new();
        let mut packets = 0usize;
        while let Some(p) = reader.read_packet().unwrap() {
            packets += 1;
            if p.last_in_page() {
                granules.push(p.absgp_page());
            }
        }
        (granules, packets, preskip)
    }

    #[test]
    fn granules_follow_rfc7845() {
        let ogg = encode_ogg_opus(
            &sine_mono(24_000, 2.0),
            24_000,
            OggOpusEncodeOptions::default(),
        )
        .unwrap();
        let (granules, packets, preskip) = audio_page_granules(&ogg);
        assert_eq!(
            granules[0],
            50 * 960,
            "first audio page holds 50 packets, pre-skip included"
        );
        let last = *granules.last().unwrap();
        assert_eq!(last, u64::from(preskip) + 96_000);
        assert!(
            packets as u64 * 960 >= last,
            "stream holds every sample the granule claims"
        );
        assert_eq!(decode_ogg_opus(&ogg, 24_000, 1).unwrap().pcm.len(), 48_000);
        assert_eq!(decode_ogg_opus(&ogg, 16_000, 1).unwrap().pcm.len(), 32_000);
    }

    #[test]
    fn truncated_or_corrupt_input_never_panics() {
        let ogg = encode_ogg_opus(
            &sine_mono(24_000, 2.0),
            24_000,
            OggOpusEncodeOptions::default(),
        )
        .unwrap();
        for cut in (0..ogg.len()).step_by(7) {
            let result = std::panic::catch_unwind(|| decode_ogg_opus(&ogg[..cut], 16_000, 1));
            assert!(
                result.is_ok(),
                "decode panicked on input cut at {cut} bytes"
            );
        }

        // Page 3 is the first audio page: skip the OpusHead and OpusTags pages.
        let page_len = |at: usize| {
            let segments = ogg[at + 26] as usize;
            27 + segments
                + ogg[at + 27..at + 27 + segments]
                    .iter()
                    .map(|&b| b as usize)
                    .sum::<usize>()
        };
        let audio_page = page_len(0) + page_len(page_len(0));
        assert_eq!(&ogg[audio_page..audio_page + 4], b"OggS");
        let body = audio_page + 27 + ogg[audio_page + 26] as usize;
        let mut corrupt = ogg.clone();
        corrupt[body + 5] ^= 0xFF;
        assert_eq!(
            decode_ogg_opus(&corrupt, 16_000, 1).unwrap_err().code(),
            "decode_failed"
        );
    }
}
