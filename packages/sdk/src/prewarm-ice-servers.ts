import { prewarmIceServers as nativePrewarmIceServers } from '@node-webrtc-rust/bindings'

import type { RTCIceServer } from './types'

/**
 * Resolves the hostnames of `iceServers` into the process-wide ICE resolve cache, so the next
 * `RTCPeerConnection` created with the same servers does no DNS lookup for them.
 *
 * Call it at process start, before the first session, and again while the process lives to
 * refresh it. `skipped` holds one notice per url that could not be resolved (a peer connection
 * created now would drop that url); an empty list means every hostname is cached.
 */
export async function prewarmIceServers(
  iceServers: RTCIceServer[],
): Promise<{ skipped: string[] }> {
  const skipped = await nativePrewarmIceServers(
    iceServers.map((server) => ({
      urls: Array.isArray(server.urls) ? server.urls : [server.urls],
      username: server.username,
      credential: server.credential,
      credentialType: server.credentialType,
    })),
  )
  return { skipped }
}
