### Fixed

- **speech:** `stop()` now discards the utterance that was still open. Before, a voice agent that was stopped and started again finished that old utterance and emitted its final. A final that was already waiting for its speaker verdict, and a language-ID result that was already running, still arrive.
