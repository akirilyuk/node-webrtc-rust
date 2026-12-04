### Security

- **helpers, signaling, sdk:** A malformed ICE candidate or answer from a peer, or an application
  data-channel handler that throws, no longer raises an unhandled promise rejection that stops the
  Node process (and every session it hosts). `VoiceAgentSessionHost` logs a refused candidate with
  metadata only (first 3 per peer, a total on close) and closes a peer after 8 refused candidates;
  a candidate refused while the queue is flushed after the answer no longer drops the answer.
  Application handler errors (`onDataChannelMessage`, `onDataChannelBinary`, `onSpeakRequest`) are
  logged once per peer and the peer stays connected. A rejecting `serveHttp` in
  `startMultiClientVoiceServer` now answers 500. Candidates a peer sends before its answer are
  queued up to 64; the overflow counts as refused, so a flood closes the peer instead of growing
  memory.
- **sdk:** The conference signaling bridge no longer turns a refused offer or candidate into an
  unhandled rejection when the `ConferenceServer` has no `'error'` listener: it logs one line
  (no SDP or candidate text) instead. Native room errors with no `'error'` listener are logged the
  same way instead of throwing. A failing silence tail after the remote ends its audio stream no
  longer stops the process.

### Added

- **signaling:** `autoNegotiate` takes an optional `onError(error, context)` callback
  (`context`: `'peer-joined' | 'offer' | 'answer' | 'ice-candidate'`) for offers, answers and
  candidates the peer connection refused. Default: one `console.warn` line with the error name and
  message only.
