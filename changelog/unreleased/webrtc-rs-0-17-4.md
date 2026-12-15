### Changed

- **core:** Updated webrtc-rs from 0.17.1 to 0.17.4. The vendored `dtls`, `webrtc`, `webrtc-ice` and
  `webrtc-sctp` copies under `third_party/` are rebased on 0.17.4 and now carry only the changes the
  published crates still lack. The DTLS final-flight resend and the bound on STUN writes are upstream.
- **core:** The SDP now advertises `a=max-message-size:65536`, and a data channel message of 65,536 bytes
  is accepted (65,535 was the limit before).
- **core:** SCTP packets are at most 1191 bytes (was 1228), so they fit paths with a 1280-byte MTU.
- **core:** `turn:` ICE servers with `?transport=tcp` now produce relay candidates. `turns:` servers are
  still skipped, because no TLS configuration is set.
- **core:** ICE servers passed to `setConfiguration` apply at the next gathering, for example an ICE restart.
  They were stored but never used.
- **core:** ICE consent checks are now sent while media flows.
- **core:** TURN servers that have only an IPv6 address now work over UDP.
- **security:** The DTLS crate uses p256 and p384 0.14, which fixes RUSTSEC-2026-0387.

### Fixed

- **core:** A data channel message that arrived before a local `close()` is now delivered before the
  `close` event. It could be dropped before.
- **core:** An empty data channel message no longer closes the channel.
- **core:** An offer without a BUNDLE group is no longer answered with every media section rejected. The
  first section is accepted if it is audio or video with `a=rtcp-mux`, or a data channel; the others are
  rejected.
- **core:** With trickle ICE, a connection no longer waits about one second for nomination when the peer's
  checks arrive before its candidates.
