### Fixed

- **stats:** `getStats()` reported `relayProtocol: "udp"` for every candidate. A local relay candidate now reports how it reaches its TURN server: `udp` or `tcp`. Other candidates, local and remote, no longer have the `relayProtocol` field.
