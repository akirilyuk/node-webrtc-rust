//! Gemini Live speech-to-speech adapter. `gemini-live-1` uses the raw BidiGenerateContent
//! WebSocket ([`bidi`]); `gemini-live-duplex-1` uses Live Interactions ([`interactions`]). Both
//! run on the shared socket engine in `session`.

pub mod bidi;
mod factory;
pub mod interactions;
mod session;
mod speech_gate;

pub use factory::GeminiS2sFactory;
pub use session::GeminiSession;
