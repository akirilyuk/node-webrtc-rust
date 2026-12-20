### Fixed

- **stats:** `getStats()` reported `relayProtocol: "udp"` for every candidate. A local relay candidate now reports how it reaches its TURN server: `udp`, `tcp` or `tls`. Other candidates no longer claim a relay protocol.
