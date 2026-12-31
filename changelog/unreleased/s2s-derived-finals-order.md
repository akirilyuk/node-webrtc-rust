### Fixed

- **speech:** Realtime voice agents of a vendor without transcript finals (OpenAI Live): a tool call that came while the answer to the previous question was still playing no longer merges both questions into one user final, and a late word joins the question it belongs to instead of the newest one. The record of finals already sent follows the history cap.
- **speech:** Realtime voice agents of every vendor: the conversation items of an interruption are emitted before the playback report, so they are no longer lost when the session stops while the report is stalled.
