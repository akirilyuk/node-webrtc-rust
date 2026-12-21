//! Meta Muse Realtime Voice speech-to-speech adapter (`muse-realtime-voice-1.0`).
//!
//! One WebSocket per session at `wss://api.meta.ai/v1/voice/realtime`. The API key travels in the
//! first JSON frame (`authorization.access_token`), never in the URL or a header. Function tools
//! only work through `delegation` (type `RESPONSES`): `delegation.tool_call` is answered with
//! `delegation.item.create` in arrival order, then one `delegation.response.create`.

mod factory;
pub mod protocol;
mod session;

pub use factory::MetaS2sFactory;
pub use session::MetaSession;
