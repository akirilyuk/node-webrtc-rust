import { describe, expect, test } from 'vitest'

import { RTCPeerConnection, type RTCDataChannel } from '../src'
import { defaultIceConfig, delay, waitForOpen } from './helpers'

/** Non-trickle loopback: each side sends its description once gathering is complete. */
async function connectLoopback(a: RTCPeerConnection, b: RTCPeerConnection): Promise<void> {
  await a.setLocalDescription(await a.createOffer())
  await a.gatheringComplete()
  await b.setRemoteDescription(a.localDescription!)
  await b.setLocalDescription(await b.createAnswer())
  await b.gatheringComplete()
  await a.setRemoteDescription(b.localDescription!)
}

describe('RTCPeerConnection.closeAsync', () => {
  test('close() remains void and closeAsync resolves', async () => {
    const pc = new RTCPeerConnection()
    expect(pc.close()).toBeUndefined()
    await expect(pc.closeAsync()).resolves.toBeUndefined()
  })

  test('closeAsync is idempotent', async () => {
    const pc = new RTCPeerConnection()
    await pc.closeAsync()
    await expect(pc.closeAsync()).resolves.toBeUndefined()
    await expect(pc.closeAsync()).resolves.toBeUndefined()
  })

  test('concurrent close and closeAsync share one native close', async () => {
    const pc = new RTCPeerConnection()
    const native = (pc as unknown as { native: { close: () => Promise<void> } }).native
    let closeCalls = 0
    const originalClose = native.close.bind(native)
    native.close = async () => {
      closeCalls += 1
      await originalClose()
    }

    const results = await Promise.all([
      pc.closeAsync(),
      pc.closeAsync(),
      Promise.resolve(pc.close()).then(() => pc.closeAsync()),
    ])
    expect(results).toHaveLength(3)
    expect(closeCalls).toBe(1)
  })

  test('native close rejection is reported once and propagates from closeAsync', async () => {
    const pc = new RTCPeerConnection()
    const native = (pc as unknown as { native: { close: () => Promise<void> } }).native
    const failure = new Error('native close boom')
    native.close = async () => {
      throw failure
    }

    const errors: unknown[] = []
    pc.on('error', (err) => {
      errors.push(err)
    })

    await expect(pc.closeAsync()).rejects.toThrow('native close boom')
    // Second caller gets the same rejected promise (no second native close).
    await expect(pc.closeAsync()).rejects.toThrow('native close boom')
    expect(errors.length).toBeGreaterThanOrEqual(1)
  })

  test('close() after failed closeAsync does not throw synchronously', async () => {
    const pc = new RTCPeerConnection()
    const native = (pc as unknown as { native: { close: () => Promise<void> } }).native
    native.close = async () => {
      throw new Error('native close boom')
    }
    await expect(pc.closeAsync()).rejects.toThrow('native close boom')
    expect(() => pc.close()).not.toThrow()
  })

  test('synchronous reentrancy during close shares one native close', async () => {
    const pc = new RTCPeerConnection()
    const native = (pc as unknown as { native: { close: () => Promise<void> } }).native
    let closeCalls = 0
    const originalClose = native.close.bind(native)
    native.close = async () => {
      closeCalls += 1
      // Re-enter from a sync error path before the first closeAsync assigns via await.
      pc.close()
      await originalClose()
    }

    await pc.closeAsync()
    expect(closeCalls).toBe(1)
  })

  test('closeAsync settles even when reportWebRtcError / error listeners throw', async () => {
    const pc = new RTCPeerConnection()
    const native = (pc as unknown as { native: { close: () => Promise<void> } }).native
    const failure = new Error('native close boom')
    native.close = async () => {
      throw failure
    }
    pc.on('error', () => {
      throw new Error('listener boom')
    })
    await expect(pc.closeAsync()).rejects.toThrow('native close boom')
    await expect(pc.closeAsync()).rejects.toThrow('native close boom')
  })

  test('closeAsync marks every data channel closed without a close event', async () => {
    const a = new RTCPeerConnection(defaultIceConfig)
    const b = new RTCPeerConnection(defaultIceConfig)
    try {
      const remote = new Promise<RTCDataChannel>((resolve) => {
        b.ondatachannel = (event) => resolve(event.channel)
      })
      const local = a.createDataChannel('chat')
      let closeEvents = 0
      local.onclose = () => {
        closeEvents += 1
      }
      await connectLoopback(a, b)
      await waitForOpen(local)
      const received = await remote
      await waitForOpen(received)

      await a.closeAsync()
      expect(local.readyState).toBe('closed')
      await delay(200)
      expect(local.readyState).toBe('closed')
      expect(closeEvents).toBe(0)

      await b.closeAsync()
      expect(received.readyState).toBe('closed')
    } finally {
      await Promise.all([a.closeAsync(), b.closeAsync()])
    }
  })

  test('a channel created right before close stays closed after its native create resolves', async () => {
    const a = new RTCPeerConnection(defaultIceConfig)
    const channel = a.createDataChannel('x')
    a.close()
    await a.closeAsync()
    await channel.nativeReady.catch(() => undefined)
    expect(channel.readyState).toBe('closed')
  })
})
