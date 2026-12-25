#[cfg(feature = "live")]
mod dialogue;
mod factory;
mod matrix;
mod stt;
mod stt_matrix;
mod tts;
#[cfg(feature = "live")]
mod ws_connect;

pub use factory::ElevenLabsFactory;
pub use matrix::{
    dialogue_websocket_url, full_body_url, http_stream_url, implemented_tts_transports,
    is_v4_model, tts_delivery_plan, tts_progressive_transport, tts_progressive_transport_for,
    tts_websocket_allowed, websocket_stream_input_url, DEFAULT_MODEL_ID, DIALOGUE_WS_DOC,
    HTTP_STREAM_DOC, WS_STREAM_INPUT_DOC,
};
pub use stt_matrix::{
    default_stt_model, implemented_stt_transports, realtime_websocket_url,
    realtime_websocket_url_at, validate_stt_model, DEFAULT_STT_MODEL, REALTIME_STT_DOC,
};
pub use tts::ElevenLabsTts;
