import { afterEach, describe, expect, test } from 'vitest'

import { SignalingClient, SignalingServer } from '../src'

const tick = (ms = 200) => new Promise((r) => setTimeout(r, ms))

describe('SignalingClient peer key', () => {
  let server: SignalingServer | undefined
  const clients: SignalingClient[] = []
  let joins: Array<{ peerId: string }> = []

  afterEach(async () => {
    for (const c of clients.splice(0)) c.disconnect()
    await server?.close().catch(() => undefined)
    server = undefined
  })

  async function start(): Promise<string> {
    joins = []
    server = new SignalingServer({ pingIntervalMs: 0, protectPeerIds: true })
    server.on('join', (e: { peerId: string }) => joins.push(e))
    await server.listen(0, '127.0.0.1')
    return `ws://127.0.0.1:${server.port}`
  }

  function make(url: string, extra: { peerKey?: string } = {}): SignalingClient {
    const c = new SignalingClient({ url, room: 'r', peerId: 'client-a', ...extra })
    c.on('error', () => undefined)
    clients.push(c)
    return c
  }

  test('two instances with default keys: the second is refused', async () => {
    const url = await start()
    const first = make(url)
    await first.connect()
    await tick()
    const second = make(url)
    const closed = new Promise<void>((r) => second.once('disconnected', () => r()))
    await second.connect()
    await closed
    expect(joins).toHaveLength(1)
  })

  test('the same instance rejoins after disconnect and connect', async () => {
    const url = await start()
    const other = new SignalingClient({ url, room: 'r', peerId: 'client-b' })
    other.on('error', () => undefined)
    clients.push(other)
    await other.connect()
    const c = make(url)
    await c.connect()
    await tick()
    c.disconnect()
    await tick()
    let dropped = false
    c.once('disconnected', () => {
      dropped = true
    })
    await c.connect()
    await tick()
    expect(dropped).toBe(false)
    expect(joins.filter((j) => j.peerId === 'client-a')).toHaveLength(2)
  })

  test('a peerKey outside the allowed form throws', () => {
    const base = { url: 'ws://127.0.0.1:1', room: 'r' }
    expect(() => new SignalingClient({ ...base, peerKey: 'short' })).toThrow(TypeError)
    expect(() => new SignalingClient({ ...base, peerKey: 'x'.repeat(15) + '!' })).toThrow(TypeError)
    expect(() => new SignalingClient({ ...base, peerKey: 'ab12'.repeat(16) })).not.toThrow()
  })

  test('a shared peerKey option lets a second instance replace the first', async () => {
    const url = await start()
    const key = 'shared-key-0123456789abc'
    const first = make(url, { peerKey: key })
    await first.connect()
    await tick()
    const firstGone = new Promise<void>((r) => first.once('disconnected', () => r()))
    const second = make(url, { peerKey: key })
    await second.connect()
    await firstGone
    await tick()
    expect(joins).toHaveLength(2)
  })

  test('connect error metadata does not contain the key', async () => {
    const key = 'secret-key-0123456789abc'
    const c = new SignalingClient({
      url: 'ws://127.0.0.1:1',
      room: 'r',
      peerId: 'client-a',
      peerKey: key,
    })
    clients.push(c)
    let seen = ''
    c.on('error', (e: unknown) => {
      seen = JSON.stringify(e, Object.getOwnPropertyNames(e as object))
    })
    await c.connect().catch((e) => {
      seen ||= JSON.stringify(e, Object.getOwnPropertyNames(e as object))
    })
    expect(seen.length).toBeGreaterThan(0)
    expect(seen).not.toContain(key)
  })
})
