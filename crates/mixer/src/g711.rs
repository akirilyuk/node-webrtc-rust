//! G.711 (PCMU / PCMA) codec: 8 kHz mono payloads to and from 48 kHz stereo 20 ms frames.

use bytes::Bytes;

use crate::decode::DecodeError;
use crate::frame::{Frame, SAMPLES_PER_CHANNEL, SAMPLES_PER_FRAME};

/// G.711 companding law.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum G711Law {
    /// µ-law (PCMU, payload type 0).
    Mu,
    /// A-law (PCMA, payload type 8).
    A,
}

const MULAW_BIAS: i32 = 0x84;
const MULAW_CLIP: i32 = 32_635;

/// Upsampling factor from 8 kHz to 48 kHz.
const RATIO: usize = 6;
/// Longest accepted packet: 120 ms at 8 kHz.
const MAX_PACKET_BYTES: usize = 960;
/// Longest concealment per call, per channel (120 ms at 48 kHz).
const MAX_CONCEAL_SAMPLES: usize = 5_760;
/// Concealment fades to silence after 60 ms (48 kHz samples per channel).
const FADE_SAMPLES: usize = 2_880;

/// Decodes one µ-law byte to a 16-bit sample.
pub fn decode_mulaw(b: u8) -> i16 {
    let b = !b;
    let exp = i32::from((b >> 4) & 0x07);
    let mant = i32::from(b & 0x0F);
    let mag = (((mant << 3) + MULAW_BIAS) << exp) - MULAW_BIAS;
    (if b & 0x80 != 0 { -mag } else { mag }) as i16
}

/// Encodes a 16-bit sample to one µ-law byte.
pub fn encode_mulaw(s: i16) -> u8 {
    let neg = s < 0;
    let mut mag = i32::from(s).abs().min(MULAW_CLIP) + MULAW_BIAS;
    let mut exp = 7;
    let mut mask = 0x4000;
    while exp > 0 && mag & mask == 0 {
        exp -= 1;
        mask >>= 1;
    }
    mag &= 0x7FFF;
    let mant = (mag >> (exp + 3)) & 0x0F;
    let sign = if neg { 0x80 } else { 0 };
    !((sign | (exp << 4) | mant) as u8)
}

/// Decodes one A-law byte to a 16-bit sample.
pub fn decode_alaw(b: u8) -> i16 {
    let b = b ^ 0x55;
    let mut t = i32::from(b & 0x0F) << 4;
    let seg = i32::from((b & 0x70) >> 4);
    match seg {
        0 => t += 8,
        1 => t += 0x108,
        _ => t = (t + 0x108) << (seg - 1),
    }
    (if b & 0x80 != 0 { t } else { -t }) as i16
}

/// Encodes a 16-bit sample to one A-law byte.
pub fn encode_alaw(s: i16) -> u8 {
    let mut v = i32::from(s);
    let mask = if v >= 0 {
        0xD5
    } else {
        v = -v - 1;
        0x55
    };
    v = (v >> 3).min(4095);
    let (seg, shift) = if v < 32 {
        (0, 1)
    } else {
        let seg = (31 - (v as u32).leading_zeros()) as i32 - 4;
        (seg, seg)
    };
    (((seg << 4) | ((v >> shift) & 0x0F)) as u8) ^ mask
}

fn decode_byte(law: G711Law, b: u8) -> i16 {
    match law {
        G711Law::Mu => decode_mulaw(b),
        G711Law::A => decode_alaw(b),
    }
}

fn encode_sample(law: G711Law, s: i16) -> u8 {
    match law {
        G711Law::Mu => encode_mulaw(s),
        G711Law::A => encode_alaw(s),
    }
}

fn mono_to_frame(mono: &[i16]) -> Frame {
    let mut pcm = vec![0u8; SAMPLES_PER_FRAME * 2];
    for (i, s) in mono.iter().take(SAMPLES_PER_CHANNEL).enumerate() {
        let b = s.to_le_bytes();
        pcm[i * 4..i * 4 + 2].copy_from_slice(&b);
        pcm[i * 4 + 2..i * 4 + 4].copy_from_slice(&b);
    }
    Frame::new(Bytes::from(pcm), None)
}

fn frame_left_channel(frame: &Frame) -> Vec<i16> {
    frame
        .pcm
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| i16::from_le_bytes([c[0], c[1]]))
        .collect()
}

/// Decodes RTP G.711 payloads (20 ms to 120 ms, multiples of 1 ms) into 20 ms stereo frames.
pub struct G711Decoder {
    law: G711Law,
    last_sample: i16,
    last_frame: Option<Frame>,
    concealed_per_channel: usize,
    last_packet_samples: usize,
}

impl G711Decoder {
    /// Creates a decoder for the given law.
    pub fn new(law: G711Law) -> Self {
        Self {
            law,
            last_sample: 0,
            last_frame: None,
            concealed_per_channel: 0,
            last_packet_samples: SAMPLES_PER_CHANNEL,
        }
    }

    /// Decodes a payload, returning no frames when it is empty or unsupported.
    pub fn decode_payload(&mut self, payload: &[u8]) -> Vec<Frame> {
        self.try_decode_payload(payload).unwrap_or_default()
    }

    /// Decodes a payload into 20 ms frames; the last one is zero-padded.
    pub fn try_decode_payload(&mut self, payload: &[u8]) -> Result<Vec<Frame>, DecodeError> {
        let len = payload.len();
        if len == 0 {
            return Err(DecodeError::EmptyPayload);
        }
        if !len.is_multiple_of(8) || len > MAX_PACKET_BYTES {
            return Err(DecodeError::Packet(format!(
                "unsupported G.711 packet length: {len} bytes"
            )));
        }
        let mut up: Vec<i16> = Vec::with_capacity(len * RATIO);
        let mut prev = i32::from(self.last_sample);
        for &b in payload {
            let cur = i32::from(decode_byte(self.law, b));
            for k in 1..=RATIO as i32 {
                up.push((prev + (cur - prev) * k / RATIO as i32) as i16);
            }
            prev = cur;
        }
        self.last_sample = prev as i16;
        let frames: Vec<Frame> = up.chunks(SAMPLES_PER_CHANNEL).map(mono_to_frame).collect();
        if up.len() >= SAMPLES_PER_CHANNEL {
            let full = up.len() / SAMPLES_PER_CHANNEL;
            self.last_frame = Some(frames[full - 1].clone());
        } else {
            self.last_frame = frames.last().cloned();
        }
        self.last_packet_samples = up.len();
        self.concealed_per_channel = 0;
        Ok(frames)
    }

    /// Samples per channel (48 kHz) of the last decoded packet (default 960 = 20 ms).
    pub fn last_packet_samples(&self) -> usize {
        self.last_packet_samples
    }

    /// Conceals a lost packet by repeating the last frame with a fade to silence over 60 ms.
    pub fn conceal_plc(&mut self, samples_per_channel: usize) -> Result<Vec<Frame>, DecodeError> {
        let n = samples_per_channel.clamp(1, MAX_CONCEAL_SAMPLES);
        let src = self.last_frame.as_ref().map(frame_left_channel);
        let mut out = Vec::with_capacity(n);
        for j in 0..n {
            let pos = self.concealed_per_channel + j;
            let gain = (1.0 - pos as f32 / FADE_SAMPLES as f32).max(0.0);
            let s = match &src {
                Some(src) => (f32::from(src[pos % SAMPLES_PER_CHANNEL]) * gain) as i16,
                None => 0,
            };
            out.push(s);
        }
        self.concealed_per_channel += n;
        Ok(out.chunks(SAMPLES_PER_CHANNEL).map(mono_to_frame).collect())
    }

    /// G.711 has no in-band FEC: same as [`Self::conceal_plc`].
    pub fn decode_fec(
        &mut self,
        _next_payload: &[u8],
        samples_per_channel: usize,
    ) -> Result<Vec<Frame>, DecodeError> {
        self.conceal_plc(samples_per_channel)
    }
}

/// Encodes 20 ms 48 kHz stereo frames into 160-byte G.711 payloads.
pub struct G711Encoder {
    law: G711Law,
    phase: usize,
}

impl G711Encoder {
    /// Creates an encoder for the given law.
    pub fn new(law: G711Law) -> Self {
        Self { law, phase: 0 }
    }

    /// Number of frames encoded so far.
    pub fn frames_encoded(&self) -> usize {
        self.phase
    }

    /// Downmixes to mono, decimates by 6 (block average) and companding-encodes.
    pub fn encode_frame(&mut self, frame: &Frame) -> Vec<u8> {
        let mono: Vec<i32> = frame
            .pcm
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| {
                (i32::from(i16::from_le_bytes([c[0], c[1]]))
                    + i32::from(i16::from_le_bytes([c[2], c[3]])))
                    / 2
            })
            .collect();
        self.phase += 1;
        mono.chunks(RATIO)
            .map(|blk| {
                let avg = blk.iter().sum::<i32>() / blk.len() as i32;
                encode_sample(self.law, avg as i16)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms(frame: &Frame) -> f64 {
        let l = frame_left_channel(frame);
        (l.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>() / l.len() as f64).sqrt()
    }

    fn sine_payload(law: G711Law, n: usize) -> Vec<u8> {
        (0..n)
            .map(|i| {
                let s = 10_000.0 * (2.0 * std::f64::consts::PI * 1000.0 * i as f64 / 8000.0).sin();
                encode_sample(law, s as i16)
            })
            .collect()
    }

    #[test]
    fn mulaw_round_trip_all_256_codes() {
        for b in 0..=255u8 {
            let back = encode_mulaw(decode_mulaw(b));
            if b == 0x7F {
                // negative zero encodes as positive zero
                assert_eq!(back, 0xFF);
            } else {
                assert_eq!(back, b, "code {b:#x}");
            }
        }
    }

    #[test]
    fn alaw_round_trip_all_256_codes() {
        for b in 0..=255u8 {
            assert_eq!(encode_alaw(decode_alaw(b)), b, "code {b:#x}");
        }
    }

    #[test]
    fn encode_decode_known_values() {
        assert_eq!(encode_mulaw(0), 0xFF);
        assert_eq!(encode_alaw(0), 0xD5);
    }

    #[test]
    fn sine_survives_encode_decode_upsample() {
        for law in [G711Law::Mu, G711Law::A] {
            let mut dec = G711Decoder::new(law);
            let payload = sine_payload(law, 160);
            let frames = dec.try_decode_payload(&payload).unwrap();
            assert_eq!(frames.len(), 1);
            let r = rms(&frames[0]);
            // Expected: RMS of the piecewise-linear reconstruction of the 8 kHz samples
            // (linear interpolation attenuates a 1 kHz tone by about 5 %).
            let src: Vec<f64> = payload
                .iter()
                .map(|&b| f64::from(decode_byte(law, b)))
                .collect();
            let mut acc = 0.0;
            let mut prev = 0.0;
            for &cur in &src {
                for k in 1..=6 {
                    acc += (prev + (cur - prev) * f64::from(k) / 6.0).powi(2);
                }
                prev = cur;
            }
            let expected = (acc / (src.len() * 6) as f64).sqrt();
            assert!(expected > 6_000.0);
            assert!((r - expected).abs() / expected < 0.05, "rms {r}");
            let l = frame_left_channel(&frames[0]);
            let crossings = l.windows(2).filter(|w| w[0] <= 0 && w[1] > 0).count();
            assert!((19..=21).contains(&crossings), "crossings {crossings}");
        }
    }

    #[test]
    fn short_packet_is_one_padded_frame() {
        let mut dec = G711Decoder::new(G711Law::Mu);
        let frames = dec.try_decode_payload(&[0x90; 40]).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(dec.last_packet_samples(), 240);
        let l = frame_left_channel(&frames[0]);
        assert!(l[240..].iter().all(|&s| s == 0));
        assert!(l[..240].iter().any(|&s| s != 0));
    }

    #[test]
    fn bad_lengths_rejected() {
        let mut dec = G711Decoder::new(G711Law::Mu);
        assert!(matches!(
            dec.try_decode_payload(&[0xFF; 7]),
            Err(DecodeError::Packet(_))
        ));
        assert!(matches!(
            dec.try_decode_payload(&[]),
            Err(DecodeError::EmptyPayload)
        ));
        assert!(dec.decode_payload(&[0xFF; 968]).is_empty());
    }

    #[test]
    fn conceal_after_a_frame_fades_to_silence() {
        let mut dec = G711Decoder::new(G711Law::Mu);
        dec.try_decode_payload(&sine_payload(G711Law::Mu, 160))
            .unwrap();
        let mut prev = f64::MAX;
        for _ in 0..3 {
            let f = dec.conceal_plc(960).unwrap();
            let r = rms(&f[0]);
            assert!(r < prev && r > 0.0, "rms {r} prev {prev}");
            prev = r;
        }
        let f = dec.conceal_plc(960).unwrap();
        assert!(f[0].pcm.iter().all(|&b| b == 0));
    }

    #[test]
    fn conceal_with_no_prior_frame_is_silence() {
        let mut dec = G711Decoder::new(G711Law::A);
        let f = dec.conceal_plc(960).unwrap();
        assert_eq!(f.len(), 1);
        assert!(f[0].pcm.iter().all(|&b| b == 0));
        let f = dec.decode_fec(&[0u8; 160], 960).unwrap();
        assert!(f[0].pcm.iter().all(|&b| b == 0));
    }

    #[test]
    fn encoder_frame_is_160_bytes_and_decodes_back() {
        for law in [G711Law::Mu, G711Law::A] {
            let mut samples = Vec::with_capacity(SAMPLES_PER_FRAME);
            for i in 0..SAMPLES_PER_CHANNEL {
                let s = (10_000.0
                    * (2.0 * std::f64::consts::PI * 1000.0 * i as f64 / 48_000.0).sin())
                    as i16;
                samples.push(s);
                samples.push(s);
            }
            let pcm: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
            let frame = Frame::new(Bytes::from(pcm), None);
            let mut enc = G711Encoder::new(law);
            let bytes = enc.encode_frame(&frame);
            assert_eq!(bytes.len(), 160);
            assert_eq!(enc.frames_encoded(), 1);
            let mut dec = G711Decoder::new(law);
            let out = dec.try_decode_payload(&bytes).unwrap();
            let (a, b) = (rms(&frame), rms(&out[0]));
            assert!((a - b).abs() / a < 0.10, "in {a} out {b}");
        }
    }
}
