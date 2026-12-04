/**
 * Pins what the native peer connection does with ICE candidates a remote peer can send that are
 * not valid: an unparsable candidate line and a non-numeric `sdpMLineIndex`. The session host
 * (`addRemoteIce`) relies on a refusal arriving as a rejected promise, never as a synchronous
 * throw out of `addIceCandidate`, and handles that rejection itself.
 */
import { afterAll, beforeAll, describe, expect, it } from 'vitest'

import { RTCIceCandidate, RTCPeerConnection } from '@node-webrtc-rust/sdk'

type Outcome = { kind: 'resolved' } | { kind: 'rejected'; error: unknown } | { kind: 'threw' }

function settle(call: () => Promise<void>): Promise<Outcome> {
  let pending: Promise<void>
  try {
    pending = call()
  } catch {
    return Promise.resolve({ kind: 'threw' })
  }
  return pending.then(
    () => ({ kind: 'resolved' }) as Outcome,
    (error: unknown) => ({ kind: 'rejected', error }) as Outcome,
  )
}

describe.skipIf(typeof RTCPeerConnection !== 'function')(
  'native addIceCandidate with malformed remote candidates',
  () => {
    let offerer: RTCPeerConnection
    let answerer: RTCPeerConnection

    beforeAll(async () => {
      offerer = new RTCPeerConnection({ iceServers: [] })
      answerer = new RTCPeerConnection({ iceServers: [] })
      offerer.createDataChannel('probe')
      const offer = await offerer.createOffer()
      await offerer.setLocalDescription(offer)
      await answerer.setRemoteDescription(offer)
    })

    afterAll(async () => {
      await Promise.allSettled([offerer.closeAsync(), answerer.closeAsync()])
    })

    it('an unparsable candidate line is a rejected promise, not a synchronous throw', async () => {
      const outcome = await settle(() =>
        answerer.addIceCandidate(
          new RTCIceCandidate({ candidate: 'candidate:x', sdpMid: '0', sdpMLineIndex: 0 }),
        ),
      )
      expect(outcome.kind).toBe('rejected')
    })

    it('a non-numeric sdpMLineIndex is a rejected promise, not a synchronous throw', async () => {
      const outcome = await settle(() =>
        answerer.addIceCandidate(
          new RTCIceCandidate({
            candidate: 'candidate:1 1 udp 2130706431 127.0.0.1 50000 typ host',
            sdpMid: '0',
            sdpMLineIndex: 'zero' as unknown as number,
          }),
        ),
      )
      expect(outcome.kind).toBe('rejected')
    })
  },
)
