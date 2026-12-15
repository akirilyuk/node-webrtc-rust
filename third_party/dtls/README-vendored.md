# Vendored `dtls` 0.17.4

- Upstream: https://github.com/webrtc-rs/webrtc, crate `dtls` 0.17.4 (as published on crates.io, upstream sha `e3bc8a6b`).
- Why still vendored: only to run our seeded loss test (below) against the crate. No behaviour change is left; the published `dtls` 0.17.4 works the same.
- The crate source (`src/`, apart from the test below) is now identical to the published crate. The final-flight resend we carried against 0.17.1 (the side that sends the last handshake flight keeps it and resends it when the peer retransmits its previous flight, RFC 6347 section 4.2.4) was taken upstream in https://github.com/webrtc-rs/webrtc/pull/921 and ships in 0.17.4. Its two tests (`test_server_final_flight_lost_once_client_completes`, `test_server_final_flight_resend_is_bounded`) come from upstream too.

## What is still local

1. `src/conn/conn_test.rs`: `test_handshakes_complete_under_seeded_loss_and_reorder` and its helpers (`seeded_datagram_fate`, `SeededLossyConn`). Many handshake pairs run over a conn that drops and reorders datagrams from a fixed seed; every handshake must complete and carry a payload round trip. It guards the final-flight resend end to end.
2. `Cargo.toml`: a `[profile.dev]` block with `debug = "line-tables-only"` (same as the workspace root; keeps test binaries small in CI). Cargo ignores profiles of non-root manifests when the crate is built through the workspace; the block only matters when the tests run from this directory, as `scripts/ci/run-pr-integration.sh` does.

CI runs the whole crate test suite by `scripts/ci/run-pr-integration.sh` ("cargo vendored dtls").

The copy stays only for the seeded loss test. It can be dropped, together with its `[patch.crates-io]` entry, in a separate change that moves the test elsewhere or retires it.
