### Fixed

- **bindings:** A data channel's `onclose` could run before `onmessage` for messages that arrived ahead of the close. This happened when the remote peer sent a burst and closed while the JS thread was busy (for example under CPU throttling), because messages and the close were dispatched through separate native queues. The close is now delivered only after every message received before it has reached JS. The wait is bounded at 30 s. If the bound is hit, the close is still delivered and a notice is written to stderr.
