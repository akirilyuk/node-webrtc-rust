/**
 * Regression: messages sent before a local `close()` reach the remote peer, in call order.
 *
 * Each native `send()` and `close()` used to run as its own task, so a close issued right after a
 * send could reach the native channel first and the send failed with "data channel is closed".
 * A client that sent `session_close` and then closed its control channel lost the signal, and the
 * session ended as a plain disconnect (`rt.fire-and-forget-dependent-call`). Two rapid sends could
 * likewise reach the channel out of order.
 *
 * `DC_CLOSE_AFTER_SENDS_ROUNDS` repeats the close test (default 3).
 */
import { afterAll, beforeAll, describe, expect, test } from 'vitest'

import type { JsRTCDataChannel as NativeDataChannel } from '@node-webrtc-rust/bindings'
import { autoNegotiate, SignalingClient, SignalingServer } from '@node-webrtc-rust/signaling'

import { RTCPeerConnection, type RTCDataChannel } from '../src'
import { defaultIceConfig, waitForConnection, waitForOpen } from './helpers'

const SENDS_BEFORE_CLOSE = 200
/** JS stays busy while the native side runs the sends and the close. */
const BLOCK_JS_MS = 1500
const ROUNDS = Number(process.env.DC_CLOSE_AFTER_SENDS_ROUNDS ?? 3)
const ORDERED_SENDS = 2000
/** Far below the 5 s close bound: a close with nothing pending does not wait for it. */
const IDLE_CLOSE_MAX_MS = 1000
/** Sends pending on a channel the remote closed settle within this of the channel leaving open. */
const SENDS_SETTLE_MAX_MS = 1000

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

interface Pair {
  dc1: RTCDataChannel
  dc2: RTCDataChannel
  dispose: () => void
}

describe('RTCDataChannel sends before close', () => {
  let server: SignalingServer

  beforeAll(async () => {
    server = new SignalingServer({ port: 0 })
    await server.listen(0, '127.0.0.1')
  })

  afterAll(async () => {
    await server.close()
  })

  async function openPair(name: string): Promise<Pair> {
    const pc1 = new RTCPeerConnection(defaultIceConfig)
    const pc2 = new RTCPeerConnection(defaultIceConfig)
    const room = `${name}-${Date.now()}-${Math.random().toString(36).slice(2)}`
    const sig1 = new SignalingClient({ url: `ws://127.0.0.1:${server.port}`, room, peerId: 'pc1' })
    const sig2 = new SignalingClient({ url: `ws://127.0.0.1:${server.port}`, room, peerId: 'pc2' })
    const dispose = Object.assign(
      (): void => {
        pc1.close()
        pc2.close()
        sig1.disconnect()
        sig2.disconnect()
      },
      { remotePc: pc2 },
    )
    try {
      const dc1 = pc1.createDataChannel(name)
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
      return { dc1, dc2, dispose }
    } catch (error) {
      dispose()
      throw error
    }
  }

  for (let round = 0; round < ROUNDS; round += 1) {
    test(`every message sent before close() arrives before the remote onclose (round ${round})`, async () => {
      const { dc1, dc2, dispose } = await openPair(`close-after-sends-${round}`)
      try {
        const received: string[] = []
        let receivedAtClose = -1
        const closed = new Promise<void>((resolve) => {
          dc2.onclose = () => {
            receivedAtClose = received.length
            resolve()
          }
        })
        dc2.onmessage = (event) => {
          received.push(String(event.data))
        }
        const sendErrors: string[] = []
        dc1.onerror = (event) => {
          sendErrors.push((event as { message?: string }).message ?? 'error')
        }

        // The customer path: sends, then close, in one synchronous block.
        for (let i = 0; i < SENDS_BEFORE_CLOSE; i += 1) dc1.send(`m${i}`)
        dc1.close()
        expect(dc1.readyState).toBe('closing')
        blockJsThread(BLOCK_JS_MS)

        await closed
        expect(sendErrors).toEqual([])
        expect(receivedAtClose).toBe(SENDS_BEFORE_CLOSE)
        expect(received).toEqual(Array.from({ length: SENDS_BEFORE_CLOSE }, (_, i) => `m${i}`))
        expect(dc1.readyState).toBe('closed')
      } finally {
        dispose()
      }
    })
  }

  test('rapid sends arrive in call order', async () => {
    const { dc1, dc2, dispose } = await openPair('send-order')
    try {
      const received: number[] = []
      const all = new Promise<void>((resolve) => {
        dc2.onmessage = (event) => {
          received.push(Number(String(event.data)))
          if (received.length === ORDERED_SENDS) resolve()
        }
      })
      const sender = nativeOf(dc1)
      const sends = Array.from({ length: ORDERED_SENDS }, (_, seq) => sender.send(String(seq)))
      await Promise.all(sends)
      await all
      expect(received).toEqual(Array.from({ length: ORDERED_SENDS }, (_, seq) => seq))
    } finally {
      dispose()
    }
  })

  test('a send after close() rejects with the closed-state error', async () => {
    const { dc1, dispose } = await openPair('send-after-close')
    try {
      const sender = nativeOf(dc1)
      const closing = sender.close()
      await expect(sender.send('late')).rejects.toThrow(/is closed/)
      await closing
    } finally {
      dispose()
    }
  })

  test('close() on a channel the remote already closed is not delayed', async () => {
    const { dc1, dispose } = await openPair('remote-closed')
    try {
      const sender = nativeOf(dc1)
      // Large sends so bytes may still sit in the send buffer when the remote goes away.
      const chunk = Buffer.alloc(16 * 1024, 7)
      const sends = Array.from({ length: 64 }, () => sender.send(chunk))
      // Attach handlers now: sends rejected when the channel leaves open must not go unhandled.
      const settled = Promise.allSettled(sends)
      const remotePc = (dispose as unknown as { remotePc?: RTCPeerConnection }).remotePc
      if (!remotePc) throw new Error('remote pc not exposed')
      remotePc.close()
      const leftOpenBy = Date.now() + 10_000
      while (sender.readyState === 'open') {
        if (Date.now() > leftOpenBy) throw new Error('local channel stayed open after remote close')
        await new Promise((resolve) => setTimeout(resolve, 10))
      }
      const leftOpenAt = Date.now()
      const started = Date.now()
      await sender.close().catch(() => undefined)
      expect(Date.now() - started).toBeLessThan(IDLE_CLOSE_MAX_MS)

      // Every send settles soon after the channel left open: resolved, or rejected as closed.
      const outcome = await Promise.race([
        settled,
        new Promise<'pending'>((resolve) =>
          setTimeout(
            () => resolve('pending'),
            Math.max(0, leftOpenAt + SENDS_SETTLE_MAX_MS - Date.now()),
          ),
        ),
      ])
      expect(outcome).not.toBe('pending')
      for (const result of outcome as PromiseSettledResult<void>[]) {
        if (result.status === 'rejected') expect(String(result.reason)).toMatch(/is closed/)
      }
    } finally {
      dispose()
    }
  })

  test('close() with nothing pending is not delayed', async () => {
    const { dc1, dispose } = await openPair('idle-close')
    try {
      const sender = nativeOf(dc1)
      const started = Date.now()
      await sender.close()
      expect(Date.now() - started).toBeLessThan(IDLE_CLOSE_MAX_MS)
    } finally {
      dispose()
    }
  })
})
