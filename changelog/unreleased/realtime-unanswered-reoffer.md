### Fixed

- **helpers:** A speech-to-speech session whose caller never answered the server's re-offer ran until the answer timeout, and its `SessionPod` slot stayed open for the never-connected grace after that (about 90 s after the loss with the defaults). The session now stops 8 seconds after its reconnect window (`transportDisconnectGraceMs` + `realtimeParkMs` after the loss, so 23 s after the loss with the defaults) and the empty slot closes right away. A caller who joins again and answers late still continues the conversation.
