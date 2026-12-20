### Fixed

- **core:** A `LocalAudioTrack` added to a second `RTCPeerConnection` while the first one was still open sent no audio on the second connection, also after the first had closed, and the remote `ontrack` never fired. The newest connection now gets the audio, and closing or removing the track from one connection does not affect the others. An older connection that is still open is silent meanwhile. It continues, without a gap in its RTP sequence numbers, when the newest one closes or the track is removed from it.
- **core:** `replaceTrack` on a connection that was never negotiated no longer takes the audio of a track that is playing on another connection.
