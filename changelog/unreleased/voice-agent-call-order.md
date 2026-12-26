### Fixed

- **sdk:** Calls to `setSttEnabled`, `setLanguageId`, `beginSttHold` and `cancelSttHold` now take effect in the order they are made, also when they are not awaited. Calls to `setSharedReplyActive` keep their own order and do not wait for the others. Before, `setSttEnabled(false); setSttEnabled(true)` could end with STT off, and `beginSttHold(); cancelSttHold()` could reject the cancel and leave the hold active.
- **speech:** After a `stop()` that gave up on a stuck speech recognition or playback worker, that worker could still act in the next session of the same agent. It could emit a late transcript or STT error of the old call, report the new playback as ended, or flush the new session's audio when its stuck write failed. These late actions are now dropped.
