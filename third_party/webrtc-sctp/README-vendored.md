# Vendored `webrtc-sctp` 0.17.1

- Upstream: https://github.com/webrtc-rs/webrtc, crate `webrtc-sctp` 0.17.1 (as published on crates.io).
- Why vendored: two read-path fixes the published crate lacks. Everything not listed under "Local patches" is byte-identical to the published crate.

## Local patches

1. **Read queued data before end of stream** (nwr#691), `Stream::read_sctp` in `src/stream/mod.rs`. When a peer resets a stream (a data channel `close()`) right after sending a message, the receiving association can process the reset before the data channel's read loop has read that message. `unregister_stream` sets `read_shutdown`, and upstream `read_sctp` checked `read_shutdown` before reading the reassembly queue, so it returned end of stream and dropped a message that had already arrived. Now it reads the queue first and returns end of stream only when `read_shutdown` is set and the queue is empty. Guard: `test_assoc_reset_after_unread_message_still_reads_message` in `src/association/association_test.rs` (send, reset, process the reset with the reader held, then read: the message must come back, then end of stream).
2. **No lost wakeup on reset**, `Stream::read_sctp`. `unregister_stream` and `shutdown` wake readers with `Notify::notify_waiters`, which stores no permit. Upstream created the `notified()` future only after the queue and `read_shutdown` checks, so a reset landing between the check and the wait was missed and the reader waited forever (a data channel close that never completes). Now `read_sctp` creates and `enable()`s the `Notified` future before the checks and awaits that one. Guard: `test_stream_reset_between_check_and_wait_wakes_reader` in `src/association/association_internal/association_internal_test.rs`, which runs `unregister_stream` from a `#[cfg(test)]` hook (`Stream::read_wait_hook`) exactly between the check and the wait, 300 times; it fails at the first iteration (2 s timeout) without the fix.
3. **Doc comments** on `Stream::read`, `Stream::read_sctp` and `Stream::shutdown` describe the patched behaviour: queued messages first, then end of stream.

Both guards run in CI by `scripts/ci/run-pr-integration.sh` ("cargo vendored webrtc-sctp").

- The published crate omits the fuzz artifacts, so `fuzz_artifact_test::*` fail when run from this copy (unchanged upstream behaviour); CI runs only the guards above.
- Drop the vendored copy and the `[patch.crates-io]` entry once a `webrtc-sctp` 0.17.x release has both read fixes (queued data before end of stream, no lost wakeup) and the `webrtc` crate we use resolves to it.
