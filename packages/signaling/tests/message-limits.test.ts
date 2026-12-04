import { createServer } from 'http'
import { connect } from 'net'

import { WebSocket } from 'ws'
import { afterEach, beforeEach, describe, expect, test } from 'vitest'

import { SignalingClient, SignalingServer } from '../src'
import { MessageRateLimiter } from '../src/message-rate-limiter'

describe('MessageRateLimiter', () => {
  function setup(burst = 5, perSecond = 2) {
    let t = 0
    return {
      limiter: new MessageRateLimiter(burst, perSecond, () => t),
      advance: (ms: number) => {
        t += ms
      },
    }
  }

  test('allows the burst and rejects burst+1', () => {
    const { limiter } = setup()
    for (let i = 0; i < 5; i++) expect(limiter.take()).toBe(true)
    expect(limiter.take()).toBe(false)
  })

  test('refills over time', () => {
    const { limiter, advance } = setup()
    for (let i = 0; i < 5; i++) limiter.take()
    expect(limiter.take()).toBe(false)
    advance(1000)
    expect(limiter.take()).toBe(true)
    expect(limiter.take()).toBe(true)
    expect(limiter.take()).toBe(false)
  })

  test('never exceeds the burst', () => {
    const { limiter, advance } = setup()
    advance(3_600_000)
    for (let i = 0; i < 5; i++) expect(limiter.take()).toBe(true)
    expect(limiter.take()).toBe(false)
  })
})

function openRaw(url: string): Promise<WebSocket> {
  return new Promise((resolve, reject) => {
    const ws = new WebSocket(url)
    ws.once('open', () => resolve(ws))
    ws.once('error', reject)
  })
}

function closeCode(ws: WebSocket): Promise<number> {
  return new Promise((resolve) => ws.once('close', (code) => resolve(code)))
}

const offerSdp = 'v=0\r\na=ice-ufrag:AbCd\r\na=ice-pwd:abcdefghijklmnopqrstuvwx\r\n'

describe('SignalingServer message limits', () => {
  const crashes: unknown[] = []
  const onUncaught = (error: unknown): void => {
    crashes.push(error)
  }
  let server: SignalingServer | null = null

  beforeEach(() => {
    crashes.length = 0
    process.on('uncaughtException', onUncaught)
  })

  afterEach(async () => {
    process.off('uncaughtException', onUncaught)
    await server?.close()
    server = null
    expect(crashes).toEqual([])
  })

  async function bystanders(url: string, room: string) {
    const a = new SignalingClient({ url, room, peerId: 'a' })
    const b = new SignalingClient({ url, room, peerId: 'b' })
    const aSawB = new Promise<string>((resolve) => a.once('peer-joined', resolve))
    await a.connect()
    await b.connect()
    await expect(aSawB).resolves.toBe('b')
    return { a, b }
  }

  test.each(['own', 'attached'] as const)(
    'an oversize message closes only the sender with 1009 (%s http server)',
    async (mode) => {
      server =
        mode === 'own'
          ? new SignalingServer({ port: 0, maxPayloadBytes: 1024 })
          : new SignalingServer({ server: createServer(), path: '/ws', maxPayloadBytes: 1024 })
      await server.listen(0, '127.0.0.1')
      const url = `ws://127.0.0.1:${server.port}${mode === 'own' ? '' : '/ws'}`
      const { a, b } = await bystanders(url, 'r')
      let disconnected = false
      a.once('disconnected', () => {
        disconnected = true
      })

      const w = await openRaw(url)
      const closed = closeCode(w)
      w.send('x'.repeat(2048))
      await expect(closed).resolves.toBe(1009)
      expect(disconnected).toBe(false)

      const d = new SignalingClient({ url, room: 'r', peerId: 'd' })
      const sawD = new Promise<string>((resolve) => a.once('peer-joined', resolve))
      await d.connect()
      await expect(sawD).resolves.toBe('d')
      a.disconnect()
      b.disconnect()
      d.disconnect()
    },
  )

  test('a protocol error (invalid UTF-8 text frame) closes only that connection', async () => {
    server = new SignalingServer({ port: 0 })
    await server.listen(0, '127.0.0.1')
    const url = `ws://127.0.0.1:${server.port}`
    const { a, b } = await bystanders(url, 'r')

    const sock = connect(server.port, '127.0.0.1')
    await new Promise<void>((resolve, reject) => {
      sock.once('connect', () => resolve())
      sock.once('error', reject)
    })
    sock.write(
      'GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n' +
        'Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n',
    )
    await new Promise<void>((resolve) => {
      let buf = ''
      sock.on('data', function onData(chunk) {
        buf += chunk.toString('latin1')
        if (buf.includes('\r\n\r\n')) {
          sock.off('data', onData)
          resolve()
        }
      })
    })
    const ended = new Promise<void>((resolve) => sock.once('close', () => resolve()))
    // Masked text frame, FIN, payload 0xff 0xfe (invalid UTF-8), mask key 0.
    sock.write(Buffer.from([0x81, 0x82, 0, 0, 0, 0, 0xff, 0xfe]))
    await ended

    const d = new SignalingClient({ url, room: 'r', peerId: 'd' })
    const sawD = new Promise<string>((resolve) => a.once('peer-joined', resolve))
    await d.connect()
    await expect(sawD).resolves.toBe('d')
    a.disconnect()
    b.disconnect()
    d.disconnect()
  })

  test('a socket over its message rate is closed with 1008, bystanders unaffected', async () => {
    server = new SignalingServer({ port: 0, rateLimit: { burst: 5, perSecond: 1 } })
    await server.listen(0, '127.0.0.1')
    const url = `ws://127.0.0.1:${server.port}`
    // Bystanders send one join each, well under the burst.
    const { a, b } = await bystanders(url, 'r')
    let disconnected = false
    a.once('disconnected', () => {
      disconnected = true
    })

    const w = await openRaw(url)
    const closed = closeCode(w)
    for (let i = 0; i < 5 + 10; i++) w.send('{}')
    await expect(closed).resolves.toBe(1008)
    expect(disconnected).toBe(false)

    const d = new SignalingClient({ url, room: 'r', peerId: 'd' })
    const sawD = new Promise<string>((resolve) => a.once('peer-joined', resolve))
    await d.connect()
    await expect(sawD).resolves.toBe('d')
    a.disconnect()
    b.disconnect()
    d.disconnect()
  })

  test('with defaults, a join + offer/answer + 50 ICE candidates in a tight loop is not limited', async () => {
    server = new SignalingServer({ port: 0 })
    await server.listen(0, '127.0.0.1')
    const url = `ws://127.0.0.1:${server.port}`
    const { a, b } = await bystanders(url, 'r')
    let disconnected = false
    a.once('disconnected', () => {
      disconnected = true
    })

    const sdp = { type: 'offer' as const, sdp: offerSdp }
    const gotOffer = new Promise((resolve) => b.once('offer', resolve))
    a.sendOffer('b', sdp)
    await gotOffer
    const gotAnswer = new Promise((resolve) => a.once('answer', resolve))
    b.sendAnswer('a', { type: 'answer', sdp: offerSdp })
    await gotAnswer

    let received = 0
    const allCandidates = new Promise<void>((resolve) => {
      b.on('ice-candidate', () => {
        if (++received === 50) resolve()
      })
    })
    for (let i = 0; i < 50; i++) {
      a.sendIceCandidate('b', { candidate: `candidate:${i} 1 udp 1 127.0.0.1 9 typ host` })
    }
    await allCandidates
    expect(disconnected).toBe(false)
    a.disconnect()
    b.disconnect()
  })
})
