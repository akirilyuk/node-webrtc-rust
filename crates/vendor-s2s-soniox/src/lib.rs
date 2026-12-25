//! Soniox Omnio speech-to-speech adapter (`omnio-v1`).
//!
//! One WebSocket per interaction at `wss://interactions-rt.soniox.com/v1/interactions-websocket`
//! with `Authorization: Bearer`. The first message is `create` (voice is required, no default),
//! then `interaction_ready`. Audio goes in as binary frames of 20 to 100 ms, output arrives as
//! base64 in `agent_output_audio`. The client must send `position` reports while it plays.

mod factory;
pub mod protocol;
mod session;

pub use factory::SonioxS2sFactory;
pub use session::SonioxSession;
