//! OpenAI speech-to-speech adapter. The Realtime GA protocol lives in [`realtime`] and is shared
//! with the Fish Audio adapter through [`RealtimeGaProfile`].

mod factory;
pub mod realtime;
mod ws;

pub use factory::OpenAiS2sFactory;
pub use realtime::{openai_profile, RealtimeGaProfile, RealtimeGaSession};
