//! Codec-agnostic RTP payload decoding (Opus, PCMU, PCMA).

use crate::decode::{DecodeError, OpusDecoder};
use crate::frame::Frame;
use crate::g711::{G711Decoder, G711Law};

/// Audio codecs the inbound path can decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioCodec {
    Opus,
    Pcmu,
    Pcma,
}

impl AudioCodec {
    /// Maps an SDP/RTP codec MIME type (case-insensitive) to a codec.
    pub fn from_mime(mime: &str) -> Option<Self> {
        match mime.to_ascii_lowercase().as_str() {
            "audio/opus" => Some(Self::Opus),
            "audio/pcmu" => Some(Self::Pcmu),
            "audio/pcma" => Some(Self::Pcma),
            _ => None,
        }
    }
}

/// Decodes RTP payloads of one codec into 20 ms stereo frames.
pub enum PayloadDecoder {
    Opus(OpusDecoder),
    G711(G711Decoder, AudioCodec),
}

impl PayloadDecoder {
    /// Creates a decoder for `codec`.
    pub fn new(codec: AudioCodec) -> Result<Self, DecodeError> {
        Ok(match codec {
            AudioCodec::Opus => Self::Opus(OpusDecoder::new()?),
            AudioCodec::Pcmu => Self::G711(G711Decoder::new(G711Law::Mu), codec),
            AudioCodec::Pcma => Self::G711(G711Decoder::new(G711Law::A), codec),
        })
    }

    /// The codec this decoder handles.
    pub fn codec(&self) -> AudioCodec {
        match self {
            Self::Opus(_) => AudioCodec::Opus,
            Self::G711(_, c) => *c,
        }
    }

    pub fn try_decode_payload(&mut self, payload: &[u8]) -> Result<Vec<Frame>, DecodeError> {
        match self {
            Self::Opus(d) => d.try_decode_payload(payload),
            Self::G711(d, _) => d.try_decode_payload(payload),
        }
    }

    pub fn decode_payload(&mut self, payload: &[u8]) -> Vec<Frame> {
        match self {
            Self::Opus(d) => d.decode_payload(payload),
            Self::G711(d, _) => d.decode_payload(payload),
        }
    }

    pub fn last_packet_samples(&self) -> usize {
        match self {
            Self::Opus(d) => d.last_packet_samples(),
            Self::G711(d, _) => d.last_packet_samples(),
        }
    }

    pub fn conceal_plc(&mut self, samples_per_channel: usize) -> Result<Vec<Frame>, DecodeError> {
        match self {
            Self::Opus(d) => d.conceal_plc(samples_per_channel),
            Self::G711(d, _) => d.conceal_plc(samples_per_channel),
        }
    }

    pub fn decode_fec(
        &mut self,
        next_payload: &[u8],
        samples_per_channel: usize,
    ) -> Result<Vec<Frame>, DecodeError> {
        match self {
            Self::Opus(d) => d.decode_fec(next_payload, samples_per_channel),
            Self::G711(d, _) => d.decode_fec(next_payload, samples_per_channel),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_mime_maps_known_codecs() {
        assert_eq!(AudioCodec::from_mime("audio/PCMU"), Some(AudioCodec::Pcmu));
        assert_eq!(AudioCodec::from_mime("audio/pcma"), Some(AudioCodec::Pcma));
        assert_eq!(AudioCodec::from_mime("audio/opus"), Some(AudioCodec::Opus));
        assert_eq!(AudioCodec::from_mime("audio/G722"), None);
    }

    #[test]
    fn pcmu_decodes_160_bytes_to_one_frame() {
        let mut d = PayloadDecoder::new(AudioCodec::Pcmu).unwrap();
        assert_eq!(d.codec(), AudioCodec::Pcmu);
        assert_eq!(d.try_decode_payload(&[0xFF; 160]).unwrap().len(), 1);
    }
}
