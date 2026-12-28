### Added

- **sdk:** `RealtimeVoiceAgent.detachMedia()` and `resume({ outboundTrack, inboundTrack, ... })` move a running speech-to-speech session to a new peer connection. The provider session and the conversation are kept, and agent audio that was not played yet plays after the resume. `isRunning()` tells whether the session is still open.
