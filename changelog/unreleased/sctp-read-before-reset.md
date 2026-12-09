### Fixed

- **core:** A message sent right before a data channel close could be dropped by the receiver.
  When the peer's stream reset was processed before the receiving channel read the message
  that had already arrived, the read reported end of stream and the message was lost (for
  example a final "goodbye" sent just before `close()`). The vendored `webrtc-sctp` 0.17.1 now
  reads every message already received before it reports end of stream.
