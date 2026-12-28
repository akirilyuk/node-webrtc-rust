### Fixed

- **sdk:** A data channel received through `ondatachannel` always reported `protocol === ""`, even
  when the remote peer had created it with a sub-protocol. It now reports the value the remote
  announced. Channels you create keep reporting the `protocol` you passed.
