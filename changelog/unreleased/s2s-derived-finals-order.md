### Fixed

- **speech:** Realtime voice agents of a vendor without transcript finals: a tool call that came while the answer to the previous question was still playing no longer merges both questions into one user final. The items of an interruption are now emitted before the playback report, so a stalled report cannot put them after `Closed`. The record of finals already sent follows the history cap.
