### Fixed

- **speech:** `RealtimeVoiceAgent` dropped caller audio that arrived while the provider session
  was still opening (`processInboundPcm` / `pushInboundPcm` rejected it as not running). It now
  holds up to 5 s of that audio, dropping the oldest frames past that with one warning, and sends
  it to the vendor first and in order once the session is open. `stop()` or a failed `start()`
  discards it.
- **sdk:** `RealtimeVoiceAgent.start()` began reading the caller only after the provider session
  had opened, which can take seconds. The audio queued behind the receiver meanwhile then reached
  the mix graph in one burst ("source queue full … merging oldest frames") and the vendor late.
  Reading now starts together with the open; a failed start stops the inbound loop again.
