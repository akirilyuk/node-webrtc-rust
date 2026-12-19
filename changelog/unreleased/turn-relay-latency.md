### Fixed

- **ice:** A peer that can only connect through a TURN server more than about 100 ms away (round trip) never connected over the relay, and its relay sends were dropped while the permission, channel or allocation was refreshed. The agent cancelled each send after 100 ms, and with it the request for the permission that the first send makes. Relay sends now go through a queue and one worker, so a caller that gives up no longer cancels the request. A datagram that waits longer than 3 s in the queue is dropped.
