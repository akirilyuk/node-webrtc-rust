//! OpenAI speech-to-speech adapter. The Realtime GA protocol lives in [`realtime`] and is shared
//! with the Fish Audio adapter through [`RealtimeGaProfile`]; the Live protocol is in [`live`].

mod factory;
pub mod live;
pub mod realtime;
mod ws;

pub use factory::OpenAiS2sFactory;
pub use live::LiveSession;
pub use realtime::{openai_profile, RealtimeGaProfile, RealtimeGaSession};
