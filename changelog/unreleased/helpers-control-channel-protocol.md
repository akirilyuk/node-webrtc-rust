### Added

- **helpers:** `VoiceAgentSessionHost` takes a new option, `controlChannelProtocol`. It sets the
  sub-protocol of the control data channel the host creates for each client. The client reads it as
  `RTCDataChannel.protocol` when the channel arrives, before any message, so a host can announce a
  capability that way. Without the option the protocol stays empty, as before.
