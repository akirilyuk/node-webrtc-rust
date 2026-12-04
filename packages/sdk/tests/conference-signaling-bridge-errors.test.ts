/**
 * The conference signaling bridge relays every room member's offer / candidate to the native
 * room. A refusal used to be reported with `server.emit('error')`, which throws when nobody
 * listens: the throw left the rejection handler and became an unhandled rejection, which stops
 * the process by default.
 */
import { EventEmitter } from 'node:events'

import { SignalingClient, SignalingServer } from '@node-webrtc-rust/signaling'
import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest'

import type { ConferenceRoom } from '../src/conference/ConferenceRoom'
import { ConferenceServer } from '../src/conference/ConferenceServer'
import { attachSignalingBridge, detachSignalingBridge } from '../src/conference/signaling-bridge'

const unhandled: unknown[] = []
const onUnhandled = (reason: unknown): void => {
  unhandled.push(reason)
}

const OFFER_SDP = [
  'v=0',
  'o=- 0 0 IN IP4 127.0.0.1',
  's=-',
  't=0 0',
  'a=ice-ufrag:AbCd',
  'a=ice-pwd:abcdefghijklmnopqrstuvwx',
  'm=application 9 UDP/DTLS/SCTP webrtc-datachannel',
  'c=IN IP4 0.0.0.0',
].join('\r\n')

async function waitFor(predicate: () => boolean, ms = 3000): Promise<void> {
  const start = Date.now()
  while (!predicate()) {
    if (Date.now() - start > ms) throw new Error('waitFor timed out')
    await new Promise((resolve) => setTimeout(resolve, 10))
  }
  // Let any rejection from the same turn reach the unhandledRejection hook.
  for (let i = 0; i < 5; i++) await new Promise((resolve) => setImmediate(resolve))
}

async function relayFailure(
  withListener: boolean,
  listener?: (event: unknown) => void,
): Promise<{
  roomCalls: number
  errors: unknown[]
}> {
  const signaling = new SignalingServer({ port: 0 })
  await signaling.listen(0, '127.0.0.1')
  const url = `ws://127.0.0.1:${signaling.port}`
  const server = new EventEmitter()
  const errors: unknown[] = []
  if (listener) server.on('error', listener)
  else if (withListener) server.on('error', (event: unknown) => errors.push(event))
  const handleSignalingMessage = vi.fn((json: string) => {
    const type = (JSON.parse(json) as { type: string }).type
    return type === 'join' ? Promise.resolve('[]') : Promise.reject(new Error('bad sdp'))
  })
  const room = { roomId: 'room-1', handleSignalingMessage } as unknown as ConferenceRoom
  await attachSignalingBridge(server as unknown as ConferenceServer, room, { url })

  const peer = new SignalingClient({ url, room: 'room-1', peerId: 'peer-1' })
  try {
    await peer.connect()
    peer.sendOffer('conference-server', { type: 'offer', sdp: OFFER_SDP })
    peer.sendIceCandidate('conference-server', {
      candidate: 'candidate:secret-text',
      sdpMid: '0',
      sdpMLineIndex: 0,
    })
    await waitFor(() => handleSignalingMessage.mock.calls.length >= 3)
    return { roomCalls: handleSignalingMessage.mock.calls.length, errors }
  } finally {
    peer.disconnect()
    await detachSignalingBridge(server as unknown as ConferenceServer, 'room-1')
    await signaling.close()
  }
}

describe('conference signaling bridge: relay failures', () => {
  beforeEach(() => {
    unhandled.length = 0
    process.on('unhandledRejection', onUnhandled)
    vi.spyOn(console, 'error').mockImplementation(() => undefined)
  })

  afterEach(() => {
    process.off('unhandledRejection', onUnhandled)
    vi.restoreAllMocks()
  })

  test('with no error listener: one metadata-only console.error per failure, nothing unhandled', async () => {
    const { roomCalls } = await relayFailure(false)

    expect(roomCalls).toBe(3)
    expect(unhandled).toEqual([])
    const lines = vi.mocked(console.error).mock.calls.map((c) => String(c[0]))
    expect(lines).toEqual([
      '[sdk] conference signaling relay failed: Error: bad sdp roomId=room-1',
      '[sdk] conference signaling relay failed: Error: bad sdp roomId=room-1',
    ])
    expect(lines.join('\n')).not.toContain('secret-text')
    expect(lines.join('\n')).not.toContain('ice-ufrag')
  })

  test('with an error listener: the listener receives each failure and nothing is logged', async () => {
    const { errors } = await relayFailure(true)

    expect(unhandled).toEqual([])
    expect(errors).toEqual([
      { roomId: 'room-1', message: 'bad sdp' },
      { roomId: 'room-1', message: 'bad sdp' },
    ])
    expect(console.error).not.toHaveBeenCalled()
  })

  test('a throwing error listener is logged, not unhandled', async () => {
    const { roomCalls } = await relayFailure(true, () => {
      throw new Error('listener bug')
    })

    // join succeeds; the offer and the candidate each fail once → two reports.
    expect(roomCalls).toBe(3)
    expect(unhandled).toEqual([])
    const lines = vi.mocked(console.error).mock.calls.map((c) => String(c[0]))
    expect(lines).toEqual([
      '[sdk] conference error listener failed: Error: listener bug roomId=room-1',
      '[sdk] conference error listener failed: Error: listener bug roomId=room-1',
    ])
  })

  test('emitError with no error listener logs one metadata-only line and does not throw', () => {
    const s = new EventEmitter()
    expect(() =>
      ConferenceServer.prototype.emitError.call(
        s as unknown as ConferenceServer,
        {
          roomId: 'room-1',
          message: 'x'.repeat(300),
          code: 'E1',
        } as never,
      ),
    ).not.toThrow()

    const lines = vi.mocked(console.error).mock.calls.map((c) => String(c[0]))
    expect(lines).toEqual([
      `[sdk] conference room error roomId=room-1 code=E1: ${'x'.repeat(200)}…`,
    ])
  })
})
