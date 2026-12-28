### Fixed

- **core:** The offering side waited 500 ms (the webrtc-rs default) before it nominated an ICE pair
  with a server-reflexive candidate, so a client behind NAT took about 600 ms from ICE `checking` to
  `connected`. nwr now sets that wait to 0 for every peer connection; a working host pair still wins
  on priority. `NWR_ICE_SRFLX_ACCEPTANCE_MIN_WAIT_MS` (integer, 0 to 5000) overrides it; any other
  value logs a warning and uses 0. Host, peer-reflexive and relay waits keep their defaults.
