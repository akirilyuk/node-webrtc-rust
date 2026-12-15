### Fixed

- **speech:** With `splitOnSpeakerChange`, a short caller phrase right after another voice could stay in the
  other voice's part when it fell across two check windows. When a window scores just under the threshold and the
  search in it finds no caller audio, the next window is now searched as well, whatever it scored.
