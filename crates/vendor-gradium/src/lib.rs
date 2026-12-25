mod client;
mod factory;
mod matrix;
mod tts;

pub use factory::GradiumFactory;
pub use matrix::{
    default_tts_model, tts_url, validate_tts_model, DEFAULT_BASE_URL, TTS_DOC, VOICES_DOC,
};
pub use tts::GradiumTts;
