### Fixed

- **bindings:** A message sent right before `RTCDataChannel.close()` could be lost, and two quick
  sends could arrive out of order. Each native `send()` and `close()` ran as its own task, so the
  close could reach the channel first. Sends now run in call order, and `close()` waits (at most
  5 s, then logs a notice) until every earlier send was handed to the channel and the send buffer
  drained. The SDK channel reports `closing` until the native close finishes. A send after
  `close()` rejects with the closed-state error.
- **bindings:** A `send()` on a data channel whose transport died (the peer closed its connection
  while messages were unacknowledged) never settled. Pending and queued sends now reject with the
  closed-state error as soon as the channel leaves `open`, and `close()` on such a channel returns
  at once instead of waiting.
