### Added

- **signaling:** `SignalingServer` option `protectPeerIds`. When `true`, the first join of a peer id that carries a `peerKey` binds the id to that key for the room's lifetime. A later join of that id without the same key is closed with code 1008 (`peer id in use`) and the existing peer is kept. A room records at most 1024 keyed peer ids; a new keyed id beyond that is closed with 1008 (`too many peers`). Default `false`: unchanged.
- **signaling:** `SignalingClient` sends a `peerKey` on every join: the new `peerKey` option, else a random 32-byte hex value made once per client instance, so reconnects of one instance keep the same key. A `peerKey` option outside 16-256 characters from `A-Z a-z 0-9 _ -` throws a `TypeError`. The key is never forwarded to other peers, emitted in events or put in error metadata.

### Security

- **signaling:** With `protectPeerIds`, a client that knows another peer's id (peer ids are announced to every room member) can no longer join with it to close that peer's socket and take its slot.
