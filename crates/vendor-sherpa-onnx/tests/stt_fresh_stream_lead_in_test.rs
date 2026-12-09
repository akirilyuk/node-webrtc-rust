//! Every new utterance stream starts with `STREAM_LEAD_IN_MS` of zeros.
//!
//! `fixtures/kilo-no-lead-in-16k-mono.pcm` is a Piper render of "kilo nineteen twenty thirty"
//! whose speech starts at its first sample. Fed to a fresh Kroko English stream with no lead-in,
//! it decodes to no text at all (the model's behaviour); with the lead-in it keeps its words. The
//! product starts streams on speech after a speaker split, a retained short burst or a pre-roll
//! ring that still holds the previous utterance. Each way a session gets a new stream is covered:
//! session open, after `finalize_utterance`, after `abandon_utterance`, unbatched and batched.
//!
//! `#[ignore]` (needs STT weights). Run with `--test-threads=1`: the batch switch is process-wide.

use bytes::Bytes;
use node_webrtc_rust_speech::config::{SttConfig, SttVendor};
use node_webrtc_rust_speech::pipeline::{SttProvider, SttTranscript, VendorFactory};
use node_webrtc_rust_vendor_sherpa_onnx::{set_stt_batch_decode, SherpaFactory};

const CLIP: &[u8] = include_bytes!("fixtures/kilo-no-lead-in-16k-mono.pcm");
/// 600 ms of 16 kHz mono s16le per push (the concurrent batch test's message size).
const CHUNK_BYTES: usize = 19200;

fn stt_config() -> SttConfig {
    SttConfig {
        provider: SttVendor::LocalSherpa,
        model: None,
        model_path: Some(
            std::env::var("SHERPA_STT_MODEL_PATH").expect("set SHERPA_STT_MODEL_PATH"),
        ),
        language: Some("en".into()),
        api_key: None,
        endpoint: None,
        transport: None,
    }
}

/// Feed the clip, finalize, and return the final texts of that utterance.
async fn utterance(stt: &mut Box<dyn SttProvider>) -> Vec<String> {
    let mut transcripts = Vec::new();
    for chunk in CLIP.chunks(CHUNK_BYTES) {
        stt.push_and_poll(Bytes::copy_from_slice(chunk), &mut transcripts)
            .await
            .expect("push_and_poll");
    }
    stt.finalize_utterance().await.expect("finalize_utterance");
    while let Some(transcript) = stt.poll_transcript().await.expect("poll") {
        transcripts.push(transcript);
    }
    transcripts
        .into_iter()
        .filter_map(|t| match t {
            SttTranscript::Final(text) => Some(text.trim().to_lowercase()),
            _ => None,
        })
        .filter(|text| !text.is_empty())
        .collect()
}

fn assert_kept_words(finals: &[String], label: &str) {
    let joined = finals.join(" ");
    assert!(
        joined.contains("nineteen twenty thirty"),
        "{label}: final lost the words of a clip that starts on speech: {finals:?}"
    );
}

async fn every_new_stream_keeps_the_clip(batch: bool) {
    set_stt_batch_decode(batch);
    let mode = if batch { "batched" } else { "unbatched" };
    let mut stt = SherpaFactory.create_stt(&stt_config()).expect("create_stt");
    stt.start().await.expect("stt start");
    // Stream opened by `start`.
    assert_kept_words(&utterance(&mut stt).await, &format!("{mode} session open"));
    // Stream replaced by `finalize_utterance`.
    assert_kept_words(
        &utterance(&mut stt).await,
        &format!("{mode} after finalize"),
    );
    // Stream replaced by `abandon_utterance`.
    stt.push_audio(Bytes::from_static(&CLIP[..CHUNK_BYTES]))
        .await
        .expect("push_audio");
    stt.abandon_utterance().await.expect("abandon_utterance");
    assert_kept_words(&utterance(&mut stt).await, &format!("{mode} after abandon"));
    stt.stop().await.expect("stt stop");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires SHERPA_STT_MODEL_PATH"]
async fn utterance_starting_on_speech_keeps_its_words() {
    every_new_stream_keeps_the_clip(false).await;
    every_new_stream_keeps_the_clip(true).await;
}
