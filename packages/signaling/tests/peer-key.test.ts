import { afterEach, describe, expect, test } from 'vitest'
import WebSocket from 'ws'

import { SignalingServer } from '../src'

const K1 = 'key-one-0123456789abcdef'
const K2 = 'key-two-0123456789abcdef'
const K3 = 'key-three-0123456789abcd'

type Msg = Record<string, unknown>
type Conn = { ws: WebSocket; got: Msg[]; closed: Promise<number>; isClosed: () => boolean }

const tick = (ms = 150) => new Promise((r) => setTimeout(r, ms))

function open(url: string): Promise<Conn> {
  return new Promise((resolve, reject) => {
    const ws = new WebSocket(url)
    const got: Msg[] = []
    let isClosed = false
    const closed = new Promise<number>((res) =>
      ws.on('close', (code) => {
        isClosed = true
        res(code)
      }),
    )
    ws.on('message', (raw) => got.push(JSON.parse(raw.toString()) as Msg))
    ws.once('open', () => resolve({ ws, got, closed, isClosed: () => isClosed }))
    ws.once('error', reject)
  })
}

const join = (c: Conn, peerId: string, peerKey?: string, room = 'r') =>
  c.ws.send(JSON.stringify({ type: 'join', room, peerId, ...(peerKey ? { peerKey } : {}) }))

describe('SignalingServer protectPeerIds', () => {
  let server: SignalingServer | undefined
  const conns: Conn[] = []
  let joins: Msg[] = []

  afterEach(async () => {
    for (const c of conns.splice(0)) c.ws.terminate()
    await server?.close().catch(() => undefined)
    server = undefined
  })

  async function start(protect = true, rateLimit = true): Promise<string> {
    joins = []
    server = new SignalingServer({
      pingIntervalMs: 0,
      ...(protect ? { protectPeerIds: true } : {}),
      ...(rateLimit ? {} : { rateLimit: false as const }),
    })
    server.on('join', (e: Msg) => joins.push(e))
    await server.listen(0, '127.0.0.1')
    return `ws://127.0.0.1:${server.port}`
  }

  async function conn(url: string): Promise<Conn> {
    const c = await open(url)
    conns.push(c)
    return c
  }

  test('a different key is refused with 1008 and the existing peer stays', async () => {
    const url = await start()
    const a = await conn(url)
    const watcher = await conn(url)
    join(a, 'client-a', K1)
    join(watcher, 'w')
    await tick()
    const b = await conn(url)
    join(b, 'client-a', K2)
    expect(await b.closed).toBe(1008)
    await tick()
    expect(a.isClosed()).toBe(false)
    expect(watcher.got.some((m) => m.type === 'peer-left')).toBe(false)
    expect(joins.filter((j) => j.peerId === 'client-a')).toHaveLength(1)
  })

  test('a join without a key for a bound id is refused', async () => {
    const url = await start()
    const a = await conn(url)
    join(a, 'client-a', K1)
    await tick()
    const b = await conn(url)
    join(b, 'client-a')
    expect(await b.closed).toBe(1008)
    expect(a.isClosed()).toBe(false)
    expect(joins).toHaveLength(1)
  })

  test('an invalid key counts as absent', async () => {
    const url = await start()
    const a = await conn(url)
    join(a, 'client-a', K1)
    await tick()
    const b = await conn(url)
    join(b, 'client-a', 'short')
    expect(await b.closed).toBe(1008)
    expect(a.isClosed()).toBe(false)
  })

  test('a key with a bad character counts as absent', async () => {
    const url = await start()
    const a = await conn(url)
    join(a, 'client-a', K1)
    await tick()
    const b = await conn(url)
    join(b, 'client-a', 'a'.repeat(20) + '!')
    expect(await b.closed).toBe(1008)
    expect(a.isClosed()).toBe(false)
  })

  test('a non-string key counts as absent', async () => {
    const url = await start()
    const a = await conn(url)
    join(a, 'client-a', K1)
    await tick()
    const b = await conn(url)
    b.ws.send(
      JSON.stringify({ type: 'join', room: 'r', peerId: 'client-a', peerKey: 1234567890123456 }),
    )
    expect(await b.closed).toBe(1008)
    expect(a.isClosed()).toBe(false)
  })

  test('the same key replaces the stale socket', async () => {
    const url = await start()
    const a1 = await conn(url)
    join(a1, 'client-a', K1)
    await tick()
    const a2 = await conn(url)
    join(a2, 'client-a', K1)
    await a1.closed
    await tick()
    expect(a2.isClosed()).toBe(false)
    expect(joins).toHaveLength(2)
  })

  test('keyless joins keep replacing each other', async () => {
    const url = await start()
    const a1 = await conn(url)
    join(a1, 'client-a')
    await tick()
    const a2 = await conn(url)
    join(a2, 'client-a')
    await a1.closed
    expect(a2.isClosed()).toBe(false)
  })

  test('a keyed join after a keyless one replaces it and records the key', async () => {
    const url = await start()
    const a1 = await conn(url)
    join(a1, 'client-a')
    await tick()
    const a2 = await conn(url)
    join(a2, 'client-a', K1)
    await a1.closed
    await tick()
    const a3 = await conn(url)
    join(a3, 'client-a')
    expect(await a3.closed).toBe(1008)
    expect(a2.isClosed()).toBe(false)
  })

  test('keys are dropped when the room empties', async () => {
    const url = await start()
    const a = await conn(url)
    join(a, 'client-a', K1)
    await tick()
    a.ws.close()
    await a.closed
    await tick()
    const b = await conn(url)
    join(b, 'client-a', K2)
    await tick()
    expect(b.isClosed()).toBe(false)
    expect(joins).toHaveLength(2)
  })

  test('the 1025th keyed peer id in a room is refused', async () => {
    const url = await start(true, false)
    const c = await conn(url)
    for (let i = 0; i < 1024; i++) join(c, `p${i}`, `${K1}${i}`)
    await new Promise<void>((resolve, reject) => {
      const timer = setTimeout(
        () => reject(new Error(`only ${joins.length} of 1024 joins were processed`)),
        30_000,
      )
      const check = (): void => {
        if (joins.length < 1024) return
        clearTimeout(timer)
        server?.off('join', check)
        resolve()
      }
      server?.on('join', check)
      check()
    })
    expect(joins).toHaveLength(1024)
    const d = await conn(url)
    join(d, 'p-extra', K3)
    expect(await d.closed).toBe(1008)
    expect(joins).toHaveLength(1024)
  }, 45_000)

  test('with the option off a different key takes over as before', async () => {
    const url = await start(false)
    const a = await conn(url)
    join(a, 'client-a', K1)
    await tick()
    const b = await conn(url)
    join(b, 'client-a', K2)
    await a.closed
    expect(b.isClosed()).toBe(false)
  })

  test('peer-joined frames never carry the key', async () => {
    const url = await start()
    const a = await conn(url)
    const b = await conn(url)
    join(a, 'client-a', K1)
    join(b, 'client-b', K2)
    await tick()
    const frames = [...a.got, ...b.got].filter((m) => m.type === 'peer-joined')
    expect(frames.length).toBeGreaterThan(0)
    expect(JSON.stringify(frames)).not.toContain('peerKey')
    expect(JSON.stringify(frames)).not.toContain(K1)
  })
})
