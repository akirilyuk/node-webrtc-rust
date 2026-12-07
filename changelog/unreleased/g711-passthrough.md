### Added

- **core:** G.711 (PCMU/PCMA) audio passthrough. Inbound audio is decoded by the payload type negotiated for the remote track, so a peer that sends only PCMU or PCMA is decoded instead of being treated as Opus. Foreign payload types stay in sequence and do not break loss concealment.
- **core:** Outbound audio is encoded for the negotiated send codec. `LocalAudioTrack.writeSample` still takes 48 kHz stereo PCM and now produces PCMU or PCMA (8 kHz, 20 ms per 160 bytes) toward a peer that accepts only G.711, and Opus as before toward a default peer.
