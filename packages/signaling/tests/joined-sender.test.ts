import { afterEach, describe, expect, test } from 'vitest'
import WebSocket from 'ws'

import { SignalingServer } from '../src'

function open(url: string): Promise<WebSocket> {
  return new Promise((resolve, reject) => {
    const ws = new WebSocket(url)
    ws.once('open', () => resolve(ws))
    ws.once('error', reject)
  })
}

const tick = (ms = 150) => new Promise((r) => setTimeout(r, ms))

function collect(ws: WebSocket): Array<Record<string, unknown>> {
  const got: Array<Record<string, unknown>> = []
  ws.on('message', (raw) => got.push(JSON.parse(raw.toString())))
  return got
}

const join = (ws: WebSocket, room: string, peerId: string) =>
  ws.send(JSON.stringify({ type: 'join', room, peerId }))

const offer = (ws: WebSocket, room: string, peerId: string, targetPeerId: string) =>
  ws.send(
    JSON.stringify({ type: 'offer', room, peerId, targetPeerId, sdp: { type: 'offer', sdp: 'x' } }),
  )

const offersOf = (got: Array<Record<string, unknown>>) => got.filter((m) => m.type === 'offer')

describe.each([true, false])('requireJoinedSender=%s', (strict) => {
  let server: SignalingServer | undefined
  const sockets: WebSocket[] = []

  afterEach(async () => {
    for (const s of sockets.splice(0)) s.terminate()
    await server?.close().catch(() => undefined)
    server = undefined
  })

  async function start(): Promise<string> {
    server = new SignalingServer({
      pingIntervalMs: 0,
      ...(strict ? { requireJoinedSender: true } : {}),
    })
    await server.listen(0, '127.0.0.1')
    return `ws://127.0.0.1:${server.port}`
  }

  async function peer(
    url: string,
    room: string,
    id: string,
  ): Promise<{ ws: WebSocket; got: Array<Record<string, unknown>> }> {
    const ws = await open(url)
    sockets.push(ws)
    const got = collect(ws)
    join(ws, room, id)
    await tick(50)
    return { ws, got }
  }

  test('a socket that never joined sends an offer', async () => {
    const url = await start()
    const target = await peer(url, 'r', 't')
    const stranger = await open(url)
    sockets.push(stranger)
    offer(stranger, 'r', 'spoof', 't')
    await tick()
    if (strict) {
      expect(offersOf(target.got)).toHaveLength(0)
    } else {
      expect(offersOf(target.got)).toHaveLength(1)
      expect(offersOf(target.got)[0]?.peerId).toBe('spoof')
    }
  })

  test('the sender peer id is the joined one', async () => {
    const url = await start()
    const target = await peer(url, 'r', 't')
    const a = await peer(url, 'r', 'a')
    offer(a.ws, 'r', 'b', 't')
    await tick()
    expect(offersOf(target.got)).toHaveLength(1)
    expect(offersOf(target.got)[0]?.peerId).toBe(strict ? 'a' : 'b')
  })

  test.runIf(strict)('a socket joined in another room is dropped', async () => {
    const url = await start()
    const target = await peer(url, 'r2', 't')
    const a = await peer(url, 'r1', 'a')
    offer(a.ws, 'r2', 'a', 't')
    await tick()
    expect(offersOf(target.got)).toHaveLength(0)
  })

  // The old socket sends inside the takeover's join event, before its client has read the close
  // frame, so the message reaches the server from a socket that no longer owns the peer id.
  test('a socket whose peer id was taken over: strict drops, default forwards', async () => {
    const url = await start()
    const target = await peer(url, 'r', 't')
    const old = await peer(url, 'r', 'a')
    server!.once('join', () => offer(old.ws, 'r', 'a', 't'))
    await peer(url, 'r', 'a')
    await tick()
    expect(offersOf(target.got)).toHaveLength(strict ? 0 : 1)
  })
})
