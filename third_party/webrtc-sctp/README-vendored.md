# Vendored `webrtc-sctp` 0.17.1

- Upstream: https://github.com/webrtc-rs/webrtc, crate `webrtc-sctp` 0.17.1 (as published on crates.io).
- Why vendored: when a peer resets a stream (a data channel `close()`) right after sending a message, the receiving association can process the reset before the data channel's read loop has read that message. `unregister_stream` sets `read_shutdown`, and `Stream::read_sctp` checked `read_shutdown` before reading the reassembly queue, so it returned end of stream and dropped a message that had already arrived. A busy receiver (read loop not yet scheduled) lost the last message a peer sent before closing its channel.
- Change: `Stream::read_sctp` (`src/stream/mod.rs`) reads the reassembly queue first and returns end of stream only when `read_shutdown` is set and the queue is empty.
- Everything else is byte-identical to the published crate.
- Guard: `test_assoc_reset_after_unread_message_still_reads_message` in `src/association/association_test.rs` (send, reset, process the reset with the reader held, then read: the message must come back, then end of stream). It fails every time without the change. Runs in CI by `scripts/ci/run-pr-integration.sh` ("cargo vendored webrtc-sctp").
- The published crate omits the fuzz artifacts, so `fuzz_artifact_test::*` fail when run from this copy (unchanged upstream behaviour); CI runs only the guard above.
- Drop the vendored copy and the `[patch.crates-io]` entry once a `webrtc-sctp` 0.17.x release reads queued data before reporting end of stream and the `webrtc` crate we use resolves to it.
