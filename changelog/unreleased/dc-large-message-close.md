### Fixed

- **core:** A large ordered data channel message (87,381 bytes or more) whose send was cancelled
  part-way, because its channel closed, could leave the start of the message in the association's
  send queue without its end. Once sent, it held back the unordered messages of every other channel
  on the same peer connection until another ordered message ended. The vendored `webrtc-sctp` 0.17.1 now queues either the whole message or none of it.
- **core:** `DataChannel::close` on a channel whose transport stopped draining could wait forever.
  The native close is now bounded by `DATA_CHANNEL_CLOSE_BOUND` (5 s) and returns
  `CoreError::DataChannelCloseTimeout`, logged with `waitedMs`. The JS `close()` still resolves.
