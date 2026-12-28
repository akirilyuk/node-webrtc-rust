/**
 * A data channel reports its sub-protocol on both sides: the creating peer keeps the value it
 * passed in, and the peer that receives the channel through `ondatachannel` reads the value the
 * remote announced (it used to always see an empty string).
 */
import { afterAll, beforeAll, describe, expect, test } from 'vitest'

import { autoNegotiate, SignalingClient, SignalingServer } from '@node-webrtc-rust/signaling'

import { RTCPeerConnection, type RTCDataChannel } from '../src'
import { defaultIceConfig, waitForConnection, waitForOpen } from './helpers'

describe('RTCDataChannel protocol', () => {
  let server: SignalingServer

  beforeAll(async () => {
    server = new SignalingServer({ port: 0 })
    await server.listen(0, '127.0.0.1')
  })

  afterAll(async () => {
    await server.close()
  })

  async function connectWithChannel(
    name: string,
    init?: { protocol?: string },
  ): Promise<{ created: RTCDataChannel; received: RTCDataChannel; close: () => void }> {
    const pc1 = new RTCPeerConnection(defaultIceConfig)
    const pc2 = new RTCPeerConnection(defaultIceConfig)
    const room = `dc-protocol-${name}-${Date.now()}`
    const url = `ws://127.0.0.1:${server.port}`
    const sig1 = new SignalingClient({ url, room, peerId: 'pc1' })
    const sig2 = new SignalingClient({ url, room, peerId: 'pc2' })
    const created = pc1.createDataChannel('control', init)
    autoNegotiate({ pc: pc1, signaling: sig1, polite: false })
    autoNegotiate({ pc: pc2, signaling: sig2, polite: true })
    const receivedPromise = new Promise<RTCDataChannel>((resolve) => {
      pc2.ondatachannel = (event) => resolve(event.channel)
    })
    await sig1.connect()
    await sig2.connect()
    const received = await receivedPromise
    await waitForOpen(created)
    await waitForOpen(received)
    await waitForConnection(pc1)
    await waitForConnection(pc2)
    return {
      created,
      received,
      close: () => {
        pc1.close()
        pc2.close()
        sig1.disconnect()
        sig2.disconnect()
      },
    }
  }

  test('a received channel reports the protocol the remote created it with', async () => {
    const { created, received, close } = await connectWithChannel('set', {
      protocol: 'client-ready',
    })
    try {
      expect(created.protocol).toBe('client-ready')
      expect(received.protocol).toBe('client-ready')
    } finally {
      await close()
    }
  }, 30_000)

  test('a channel created without a protocol reports an empty string on both sides', async () => {
    const { created, received, close } = await connectWithChannel('none')
    try {
      expect(created.protocol).toBe('')
      expect(received.protocol).toBe('')
    } finally {
      await close()
    }
  }, 30_000)
})
