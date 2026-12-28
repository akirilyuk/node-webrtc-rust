import { afterEach, describe, expect, test } from 'vitest'
import WebSocket from 'ws'

import { SignalingClient, SignalingServer, type PeerJoinedInfo } from '../src'
import { parseSignalingMessage } from '../src/parse-message'

const KEY = 'key-of-client-a-0123456789'
const OTHER_KEY = 'key-of-somebody-else-0123456789'

/** `peerKeyVerified` on the wire and in the client event, against the real server. */
describe('peer-joined peerKeyVerified', () => {
  let server: SignalingServer | undefined
  let url: string
  const sockets: WebSocket[] = []
  const clients: SignalingClient[] = []

  afterEach(async () => {
    for (const c of clients.splice(0)) c.disconnect()
    for (const s of sockets.splice(0)) s.terminate()
    await server?.close()
    server = undefined
  })

  async function start(protectPeerIds = true): Promise<void> {
    server = new SignalingServer({ pingIntervalMs: 0, protectPeerIds })
    await server.listen(0, '127.0.0.1')
    url = `ws://127.0.0.1:${server.port}`
  }

  /** Joins with a raw frame; resolves once the server accepted it or closed the socket. */
  async function join(extra: Record<string, unknown> = {}, peerId = 'client-a') {
    const ws = new WebSocket(url)
    sockets.push(ws)
    const received: Array<Record<string, unknown>> = []
    ws.on('message', (raw) => received.push(JSON.parse(raw.toString()) as Record<string, unknown>))
    const closed = new Promise<number>((resolve) => ws.once('close', resolve))
    await new Promise<void>((resolve) => ws.once('open', () => resolve()))
    const joined = new Promise<undefined>((resolve) =>
      server!.once('join', () => resolve(undefined)),
    )
    ws.send(JSON.stringify({ type: 'join', room: 'r', peerId, ...extra }))
    return { ws, received, closed, closeCode: await Promise.race([joined, closed]) }
  }

  /** The member that watches the room, like the voice agent does. */
  async function watch() {
    const agent = new SignalingClient({ url, room: 'r', peerId: 'agent' })
    clients.push(agent)
    const infos: PeerJoinedInfo[] = []
    const raw: string[] = []
    agent.on('peer-joined', (_peerId: string, info: PeerJoinedInfo) => infos.push(info))
    const joined = new Promise<void>((resolve) => server!.once('join', () => resolve()))
    await agent.connect()
    ;(agent as unknown as { ws: WebSocket }).ws.on('message', (m) => raw.push(m.toString()))
    await joined
    /** Waits until `n` joins were announced. */
    const announced = async (n: number): Promise<PeerJoinedInfo[]> => {
      const deadline = Date.now() + 5_000
      while (infos.length < n && Date.now() < deadline) await new Promise((r) => setTimeout(r, 5))
      expect(infos).toHaveLength(n)
      return infos
    }
    return { agent, announced, raw }
  }

  test('a join that repeats the recorded key is verified, the first one is not', async () => {
    await start()
    const { announced, raw } = await watch()
    const first = await join({ peerKey: KEY })
    first.ws.close()
    await first.closed
    await join({ peerKey: KEY })
    const infos = await announced(2)
    expect(infos[0]).not.toHaveProperty('peerKeyVerified')
    expect(infos[1]!.peerKeyVerified).toBe(true)
    // The key itself never leaves the server.
    expect(raw.join()).not.toContain(KEY)
  })

  test('no key, also twice, is never verified', async () => {
    await start()
    const { announced } = await watch()
    await join()
    await join()
    for (const info of await announced(2)) expect(info).not.toHaveProperty('peerKeyVerified')
  })

  test('another key is refused and not announced', async () => {
    await start()
    const { announced } = await watch()
    await join({ peerKey: KEY })
    expect((await join({ peerKey: OTHER_KEY })).closeCode).toBe(1008)
    expect((await join({ peerKeyVerified: true })).closeCode).toBe(1008)
    await announced(1)
    // The refused keys changed nothing: the first client still is the verified one.
    await join({ peerKey: KEY })
    expect((await announced(2))[1]!.peerKeyVerified).toBe(true)
  })

  test('without protectPeerIds a repeated key is not verified', async () => {
    await start(false)
    const { announced } = await watch()
    await join({ peerKey: KEY })
    await join({ peerKey: KEY })
    for (const info of await announced(2)) expect(info).not.toHaveProperty('peerKeyVerified')
  })

  test('the record ends with the room: a later join is not verified', async () => {
    await start()
    const before = await watch()
    const first = await join({ peerKey: KEY })
    before.agent.disconnect()
    first.ws.close()
    await first.closed
    const rooms = (server as unknown as { rooms: Map<string, unknown> }).rooms
    const deadline = Date.now() + 5_000
    while (rooms.size > 0 && Date.now() < deadline) await new Promise((r) => setTimeout(r, 5))
    expect(rooms.size).toBe(0)
    const { announced } = await watch()
    await join({ peerKey: KEY })
    expect((await announced(1))[0]).not.toHaveProperty('peerKeyVerified')
  })

  test('a peerKeyVerified field in the join frame is not forwarded', async () => {
    for (const protect of [true, false]) {
      await start(protect)
      const { announced, raw } = await watch()
      await join({ peerKey: KEY, peerKeyVerified: true })
      await announced(1)
      expect(raw.join()).not.toContain('peerKeyVerified')
      if (protect) await server!.close()
    }
  })

  test('the list of present peers never carries it', async () => {
    await start()
    await join({}, 'client-b')
    await join({ peerKey: KEY })
    await join({ peerKey: KEY })
    const late = await join({}, 'client-c')
    const deadline = Date.now() + 5_000
    while (late.received.length < 2 && Date.now() < deadline) {
      await new Promise((r) => setTimeout(r, 5))
    }
    expect(late.received.map((m) => m.peerId).sort()).toEqual(['client-a', 'client-b'])
    for (const message of late.received) expect(message).not.toHaveProperty('peerKeyVerified')
  })

  test('the parser keeps only `true`, and only on peer-joined', () => {
    const parse = (message: object) => parseSignalingMessage(JSON.stringify(message))
    const joined = { type: 'peer-joined', peerId: 'p' }
    expect(parse({ ...joined, peerKeyVerified: true })).toHaveProperty('peerKeyVerified', true)
    expect(parse({ ...joined, peerKeyVerified: 'yes' })).not.toHaveProperty('peerKeyVerified')
    expect(
      parse({ type: 'join', room: 'r', peerId: 'p', peerKeyVerified: true }),
    ).not.toHaveProperty('peerKeyVerified')
  })
})
