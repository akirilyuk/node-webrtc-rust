mod factory;
mod flux;
mod matrix;
mod stt;
mod tts;
mod tts_matrix;
#[cfg(feature = "live")]
mod ws_connect;

pub use factory::DeepgramFactory;
pub use flux::DeepgramFluxStt;
pub use matrix::{
    default_listen_model, flux_websocket_url_at, implemented_stt_transports, is_flux_model,
    listen_websocket_url, validate_listen_model, DOCUMENTED_LISTEN_MODELS, LISTEN_DOC,
};
pub use tts_matrix::{
    default_speak_model, implemented_tts_transports, validate_speak_model, DEFAULT_AURA_MODEL,
    DEFAULT_FLUX_MODEL, V1_SPEAK_DOC, V2_SPEAK_DOC,
};
