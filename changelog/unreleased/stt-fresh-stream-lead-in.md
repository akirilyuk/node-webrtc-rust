### Fixed

- **core (sherpa):** every new local Sherpa STT utterance stream now starts with 100 ms of silence (`STREAM_LEAD_IN_MS`). The Kroko English streaming model could return no text for an utterance whose speech began at the stream's first sample, which happens after a speaker split, a retained short burst or a quick follow-up. The first partial of an utterance now needs 100 ms more audio; finals are unchanged beyond at most one decode step.
