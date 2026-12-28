### Fixed

- **helpers:** `SessionPod` now accepts `controlChannelProtocol` and passes it to the session host of every room. The option already existed on `VoiceAgentSessionHost`, but a server built on `SessionPod` had no way to set it, so clients always saw an empty protocol on the control data channel.
