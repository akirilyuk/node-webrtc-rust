### Added

- **helpers:** answer mode. `VoiceAgentSessionHost.acceptOffer(peerId, offerSdp, { dtlsRole, gatherTimeoutMs })` (and `SessionPod.acceptOffer(sessionId, …)`) answers a remote SDP offer, for example a telephony gateway's call, with no signaling and no data channels. ICE is gathered fully (bounded, default 5 s) and the answer SDP is returned, so the caller sends one non-trickle answer. The agent starts on `connected` once the outbound gate is open: answer-mode peers start with the gate closed (no RTP is sent and the agent produces nothing, so the greeting is not lost) until `setOutboundEnabled(peerId, true)`. An answer-mode peer is never re-offered; a transport loss past `transportDisconnectGraceMs` closes it. `hangup(peerId)` ends it with reason `hangup`. Failures throw a typed `AcceptOfferError` (`host_closing`, `peer_exists`, `data_only`, `rejected`, `gather_timeout`) after closing anything half-built. Offer-mode peers are unchanged.
- **sdk / bindings / core:** `RTCConfiguration.dtlsRole` (`auto` | `client` | `server`, default `auto`) sets the DTLS role used when the peer answers (`a=setup:active` for `client`, `passive` for `server`; `auto` keeps the stack default, `passive` to an ICE-lite offer). An unknown value throws `InvalidDtlsRoleError` in the SDK and an `InvalidArg` error at the native boundary.
- **examples:** `voice-agent-echo-pod` `start:answer-mode` shows `acceptOffer`, the outbound gate and `hangup` against a local peer that plays the gateway.

### Changed

- **sdk:** `RTCPeerConnection.gatheringComplete()` on a local **answer** without ICE credentials throws `AnswerIceCredentialsMissingError` instead of retrying with an ICE restart (an answerer cannot restart ICE). Offers still retry as before.
