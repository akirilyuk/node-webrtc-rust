### Fixed

- **core:** A data channel read could wait forever when the peer's stream reset landed between
  the read's empty-queue check and its wait, so the channel's close never completed. The vendored
  `webrtc-sctp` 0.17.1 now registers for the wakeup before checking the queue.
