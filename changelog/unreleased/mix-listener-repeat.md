### Fixed

- **mixer:** After a gap the mix clock resynced off its 20 ms grid, so a listener pump on another render phase could
  render the same tick twice and play a frame again. The clock now keeps its grid when it resyncs.

### Added

- **mixer / bindings / sdk / helpers:** A render that finds no new tick (a pump that runs ahead of the clock) is
  counted as `listenerRepeated` in the mix stats and as the `listener_repeated` outcome of
  `voice_mix_frames_total`, instead of repeating the previous frame uncounted.
