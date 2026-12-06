//! Bounded `TtsProgressiveSink`: a full channel stops synthesis without blocking.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use bytes::Bytes;
use node_webrtc_rust_speech::pipeline::{TtsAudioChunk, TtsProgressiveSink};
use tokio::sync::mpsc;

fn chunk() -> TtsAudioChunk {
    TtsAudioChunk {
        pcm: Bytes::from_static(&[0, 0]),
        duration_ms: 10,
    }
}

#[test]
fn bounded_full_sets_overflowed_and_cancel() {
    let (tx, _rx) = mpsc::channel(2);
    let cancel = Arc::new(AtomicBool::new(false));
    let sink = TtsProgressiveSink::bounded(tx, Arc::clone(&cancel));
    assert!(sink.send(chunk()));
    assert!(sink.send(chunk()));
    assert!(!sink.send(chunk()));
    assert!(sink.overflowed());
    assert!(sink.is_cancelled());
    assert!(cancel.load(Ordering::SeqCst));
}

#[test]
fn bounded_with_draining_reader_keeps_sending() {
    let (tx, mut rx) = mpsc::channel(2);
    let sink = TtsProgressiveSink::bounded(tx, Arc::new(AtomicBool::new(false)));
    for _ in 0..10 {
        assert!(sink.send(chunk()));
        assert!(rx.try_recv().is_ok());
    }
    assert!(!sink.overflowed());
    assert!(!sink.is_cancelled());
}

#[test]
fn bounded_dropped_receiver_cancels_without_overflow() {
    let (tx, rx) = mpsc::channel(2);
    let sink = TtsProgressiveSink::bounded(tx, Arc::new(AtomicBool::new(false)));
    drop(rx);
    assert!(!sink.send(chunk()));
    assert!(sink.is_cancelled());
    assert!(!sink.overflowed());
}

#[test]
fn clone_shares_flags() {
    let (tx, _rx) = mpsc::channel(1);
    let sink = TtsProgressiveSink::bounded(tx, Arc::new(AtomicBool::new(false)));
    let other = sink.clone();
    assert!(sink.send(chunk()));
    assert!(!other.send(chunk()));
    assert!(sink.overflowed());
    assert!(sink.is_cancelled());
}

#[test]
fn unbounded_unchanged() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let sink = TtsProgressiveSink::new(tx, Arc::new(AtomicBool::new(false)));
    for _ in 0..1000 {
        assert!(sink.send(chunk()));
    }
    assert!(!sink.overflowed());
    assert!(rx.try_recv().is_ok());
    sink.cancel.store(true, Ordering::SeqCst);
    assert!(!sink.send(chunk()));
}
