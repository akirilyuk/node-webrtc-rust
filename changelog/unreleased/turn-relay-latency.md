### Fixed

- **ice:** A peer that can only connect through a TURN server more than about 100 ms away (round trip) never connected. A relay that did connect could lose datagrams while its permission, channel or allocation was refreshed, from a round trip of about 50 ms. The agent cancelled each send after 100 ms, and with it the request to the TURN server that the send was waiting for. Relay sends now go through a queue and one worker, so a caller that gives up no longer cancels the request. A datagram that waits longer than 3 s in the queue is dropped.
