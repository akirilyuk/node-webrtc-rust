/**
 * Regression: a data channel's `onclose` must follow every `onmessage` for messages received
 * before the close.
 *
 * The bindings deliver messages and the close through separate threadsafe functions. Node
 * dispatches at most 1000 queued calls of one threadsafe function per event-loop turn and then
 * moves on to the next pending handle, so when the JS thread is busy while a remote peer sends a
 * burst of more than 1000 messages and closes, the close used to run after only the first 1000
 * messages (`rt.dc-close-overtakes-message`). The test reproduces that by blocking the JS thread
 * synchronously while the native side receives the burst and the close.
 */
import { afterAll, beforeAll, describe, expect, test } from 'vitest'

import type { JsRTCDataChannel as NativeDataChannel } from '@node-webrtc-rust/bindings'
import { autoNegotiate, SignalingClient, SignalingServer } from '@node-webrtc-rust/signaling'

import { RTCPeerConnection, type RTCDataChannel } from '../src'
import { defaultIceConfig, waitForConnection, waitForOpen } from './helpers'

/** More than Node's per-turn threadsafe-function dispatch limit (1000). */
const BURST = 2500
/** Long enough for the native side to send, receive and close the whole burst over loopback. */
const BLOCK_JS_MS = 3000
const ROUNDS = 3

function nativeOf(channel: RTCDataChannel): NativeDataChannel {
  const native = (channel as unknown as { native: NativeDataChannel | null }).native
  if (!native) throw new Error('native data channel not attached')
  return native
}

function blockJsThread(ms: number): void {
  const until = Date.now() + ms
  while (Date.now() < until) {
    // Busy wait: native threads keep running, JS callbacks queue up.
  }
}

describe('RTCDataChannel close ordering', () => {
  let server: SignalingServer

  beforeAll(async () => {
    server = new SignalingServer({ port: 0 })
    await server.listen(0, '127.0.0.1')
  })

  afterAll(async () => {
    await server.close()
  })

  for (let round = 0; round < ROUNDS; round += 1) {
    test(`onclose follows every message sent before a remote close (burst ${BURST}, round ${round})`, async () => {
      const pc1 = new RTCPeerConnection(defaultIceConfig)
      const pc2 = new RTCPeerConnection(defaultIceConfig)
      const room = `dc-close-order-${round}-${Date.now()}`
      const sig1 = new SignalingClient({
        url: `ws://127.0.0.1:${server.port}`,
        room,
        peerId: 'pc1',
      })
      const sig2 = new SignalingClient({
        url: `ws://127.0.0.1:${server.port}`,
        room,
        peerId: 'pc2',
      })

      try {
        const dc1 = pc1.createDataChannel('close-order')
        autoNegotiate({ pc: pc1, signaling: sig1, polite: false })
        autoNegotiate({ pc: pc2, signaling: sig2, polite: true })
        const dc2Promise = new Promise<RTCDataChannel>((resolve) => {
          pc2.ondatachannel = (event) => resolve(event.channel)
        })
        await sig1.connect()
        await sig2.connect()
        const dc2 = await dc2Promise
        await waitForOpen(dc1)
        await waitForOpen(dc2)
        await waitForConnection(pc1)
        await waitForConnection(pc2)

        let received = 0
        let receivedAfterClose = 0
        let closed = false
        let receivedAtClose = -1
        const closedPromise = new Promise<void>((resolve) => {
          dc2.onclose = () => {
            closed = true
            receivedAtClose = received
            resolve()
          }
        })
        dc2.onmessage = () => {
          if (closed) receivedAfterClose += 1
          received += 1
        }

        const sender = nativeOf(dc1)
        // All sends and the close are issued in one synchronous block; the JS thread then stays
        // busy so every receive-side callback queues before any of them runs.
        // Native send/close run as separate tasks, so a send can lose the race with the close.
        const sends = Array.from({ length: BURST }, (_, i) => sender.send(`m${i}`))
        // Attach handlers now: sends that lose the race with the close reject.
        const settled = Promise.allSettled(sends)
        const closing = sender.close().catch(() => undefined)
        blockJsThread(BLOCK_JS_MS)

        await closedPromise
        await closing
        const sent = (await settled).filter((r) => r.status === 'fulfilled').length
        // Let any message that was queued behind the close arrive.
        await new Promise((resolve) => setTimeout(resolve, 500))

        // A send that resolved while the close was resetting the stream can still be lost on
        // the wire, so the oracle is the receiver's own count: nothing arrives after onclose,
        // and the burst that arrived exceeds the per-turn dispatch limit (else the test proves
        // nothing).
        expect(sent).toBeGreaterThan(1000)
        expect(receivedAtClose).toBeGreaterThan(1000)
        expect(receivedAfterClose).toBe(0)
        expect(received).toBe(receivedAtClose)
      } finally {
        pc1.close()
        pc2.close()
        sig1.disconnect()
        sig2.disconnect()
      }
    })
  }
})
