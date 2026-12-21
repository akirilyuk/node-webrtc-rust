### Fixed

- **bindings / sdk / helpers:** `pauseNativePump` queued its pause only when the returned promise was first polled, while `resumeNativePump` queued synchronously. Calling `pauseNativePump` and then `resumeNativePump` without awaiting the pause could deliver the resume first and leave the pump paused for good (also through `AudioMixGraph.pauseNativePump` and `ClientAudioMixer.pauseMixPump` / `pauseAllMixPumps`). The pause is now queued when `pauseNativePump` is called; only the wait for its acknowledgement is asynchronous. The TypeScript signature is unchanged.
