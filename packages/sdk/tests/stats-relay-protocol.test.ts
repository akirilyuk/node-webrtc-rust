import { describe, expect, test } from 'vitest'

import { RTCPeerConnection } from '../src'
import { defaultIceConfig, waitForConnection, waitForOpen } from './helpers'

/**
 * `relayProtocol` (W3C `RTCIceCandidateStats`) is for local relay candidates only. Candidates that
 * are not relays, local or remote, must not carry the property; the native stats used to report
 * "udp" for every candidate.
 */
describe('getStats relayProtocol', () => {
  test('host candidates of two connected peers have no relayProtocol', async () => {
    const pc1 = new RTCPeerConnection(defaultIceConfig)
    const pc2 = new RTCPeerConnection(defaultIceConfig)
    try {
      const dc1 = pc1.createDataChannel('stats')
      const dc2Promise = new Promise<typeof dc1>((resolve) => {
        pc2.ondatachannel = (event) => resolve(event.channel)
      })
      await pc1.setLocalDescription(await pc1.createOffer())
      await pc1.gatheringComplete()
      await pc2.setRemoteDescription(pc1.localDescription!)
      await pc2.setLocalDescription(await pc2.createAnswer())
      await pc2.gatheringComplete()
      await pc1.setRemoteDescription(pc2.localDescription!)
      await waitForOpen(dc1)
      await waitForOpen(await dc2Promise)
      await waitForConnection(pc1)
      await waitForConnection(pc2)

      let candidates = 0
      for (const pc of [pc1, pc2]) {
        const report = await pc.getStats()
        for (const stat of report.values()) {
          const row = stat as Record<string, unknown>
          if (row.type !== 'local-candidate' && row.type !== 'remote-candidate') continue
          candidates += 1
          expect(row.candidateType).not.toBe('relay')
          expect(row).not.toHaveProperty('relayProtocol')
        }
      }
      expect(candidates).toBeGreaterThanOrEqual(4)
    } finally {
      pc1.close()
      pc2.close()
    }
  })
})
