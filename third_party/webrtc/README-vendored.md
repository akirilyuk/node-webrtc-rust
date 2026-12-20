# Vendored `webrtc` 0.17.4

- Upstream: https://github.com/webrtc-rs/webrtc, crate `webrtc` 0.17.4 (as published on crates.io, vcs sha `e3bc8a6b`, path `webrtc`).
- License: MIT or Apache-2.0 (dual), as upstream. The published crate ships no license files; `LICENSE-MIT` and `LICENSE-APACHE` are copied from the same upstream repository (identical to `third_party/webrtc-sctp`).
- Why vendored: `RTCPeerConnection::add_track` only reused a transceiver whose sender had carried the same track before (`initial_track_id` match, the re-add after `remove_track` case). A transceiver created by `set_remote_description(offer)` has a sender with no track and no initial track id, so `add_track` after applying an offer created a second transceiver, and the answer kept the offered m-line `recvonly`. The answerer never sent audio. W3C `addTrack` reuses such a transceiver, so browsers answer `sendrecv` in this order. Reusing it cannot be done from outside the crate: `replace_track` fails on a sender with no encodings, and a new sender needs the connection's own DTLS transport, media engine, setting engine and interceptor, which are private.

## Local changes

1. `src/peer_connection/mod.rs` › `RTCPeerConnection::add_track`: after the upstream re-add loop, reuse any transceiver that is not stopped, has the track's kind, and whose sender has no track, has never sent and has no initial track id (W3C semantics, no origin check). It builds a new `RTCRtpSender` with the track from the connection's own transport/engines/interceptor, swaps it in with `set_sender`, stops the old unused sender, sets the direction to send plus the existing receive direction, and triggers negotiation-needed as the upstream re-add path does.
2. `src/peer_connection/mod.rs`: registers the test module below (`#[cfg(test)]`).
3. `src/peer_connection/add_track_reuse_test.rs` (new): guards.
   - `test_add_track_after_remote_offer_reuses_offered_transceiver`: offer applied, `add_track`, `create_answer` → audio m-line `sendrecv`, transceiver count unchanged. Fails without change 1.
   - `test_second_add_track_same_kind_creates_new_transceiver`: fails without change 1 (upstream creates two extra transceivers, three in total).
   - `test_add_track_before_remote_offer_unchanged`: track added before the offer still answers `sendrecv` on one transceiver.
   - `test_readd_after_remove_track_keeps_upstream_behaviour`: pins upstream's re-add path as is. In 0.17.4 a re-add after `remove_track` matches the original transceiver but fails with `ErrRTPSenderNewTrackHasIncorrectEnvelope` (`remove_track` emptied the sender's encodings). The patch does not touch that path.

4. `src/stats/mod.rs` › `ICECandidateStats::relay_protocol`: `#[serde(default, skip_serializing_if = "String::is_empty")]`, so the field is left out of a candidate's stats unless it is set. W3C's `RTCIceCandidateStats.relayProtocol` exists for local relay candidates only; upstream 0.17.4 serialises an empty string for every other candidate (with `webrtc-ice` 0.17.4, `"udp"` for all). The vendored `webrtc-ice` now fills it for local relay candidates only (`third_party/webrtc-ice/README-vendored.md`). Guard: `relay_protocol_stats_test` in the same file (`tcp` present, empty absent, absent reads back as empty). Not filed upstream.
5. `Cargo.toml`: a `[patch.crates-io]` entry `turn = { path = "../turn" }`, because CI builds this crate on its own (see `third_party/turn/README-vendored.md`).

Everything else is byte-identical to the published crate. CI runs the guards in `scripts/ci/run-pr-integration.sh` ("cargo vendored webrtc").

Drop the vendored copy and the `[patch.crates-io]` entry once a `webrtc` release reuses never-used transceivers in `add_track` and leaves an empty `relayProtocol` out of candidate stats. The patch could be offered upstream to webrtc-rs (not filed).
