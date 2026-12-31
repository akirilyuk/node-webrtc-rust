### Fixed

- **speech:** `gemini-live-duplex-1` now emits `agent_speaking_end`. The model streams audio without a break, also while it is silent, and that silence was played as speech, so the agent counted as speaking until the session ended. The adapter now drops the silence between two answers: after 400 ms once the transcript of the answer is complete, after 3 s when it is still open. Pauses inside an answer are kept.
