//! Fish Audio Realtime speech-to-speech (`realtime-1-mini`). The wire protocol is the OpenAI
//! Realtime GA protocol (`session.update`, `input_audio_buffer.append`, ...), so this crate only
//! supplies a [`RealtimeGaProfile`] and a factory; see `README.md`.

mod factory;

pub use factory::{fish_profile, FishAudioS2sFactory};
