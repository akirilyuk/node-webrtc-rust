//! WebRTC core engine wrapping webrtc-rs.
//!
//! Manages peer connections, tracks, RTP, DTLS, and ICE.

pub mod config;
pub mod data_channel;
pub mod debug;
pub mod dtmf;
pub mod error;
pub mod events;
pub(crate) mod ice_resolve;
pub mod inbound_audio;
pub mod media;
pub mod offer_answer;
pub mod pcm_audio_track;
pub mod pcm_encoder;
pub mod peer_connection;
pub mod rtp_sender;
pub mod rtp_transceiver;

pub use config::*;
pub use data_channel::*;
pub use debug::{debug_event, debug_fn, is_debug_enabled, set_debug_enabled};
pub use dtmf::{DtmfDigit, DtmfOptions, DtmfSendResult};
pub use error::CoreError;
pub use events::*;
pub use ice_resolve::prewarm_ice_servers;
pub use media::{PcmSample, *};
pub use offer_answer::{AnswerOptions, OfferOptions};
pub use peer_connection::*;
pub use rtp_sender::RtpSender;
pub use rtp_transceiver::{
    rtp_kind_from_str, RtpReceiver, RtpTransceiver, RtpTransceiverDirection, RtpTransceiverInit,
    TransceiverSource,
};

pub use bytes::Bytes;

/// Returns the crate version.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
