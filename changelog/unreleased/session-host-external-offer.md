### Added

- **helpers:** `VoiceAgentSessionHost.createOfferForExternal` / `applyExternalAnswer` (and the same on `SessionPod`) offer to a remote peer that answers out of band, for example a business-initiated phone call. The offer is audio only with no data channels, and transport-ready and the agent wait for `setOutboundEnabled(true)`. The answer is bounded by `answerTimeoutMs` (default `EXTERNAL_OFFER_ANSWER_TIMEOUT_MS`, 90 s). New `AcceptOfferError` codes: `no_session`, `not_offering`, `already_applied`.
