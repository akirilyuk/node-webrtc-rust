import { createServer, type IncomingMessage, type Server as HttpServer } from 'http'

import { afterEach, describe, expect, test, vi } from 'vitest'
import WebSocket from 'ws'

import { SignalingServer } from '../src'
import type { JoinEvent } from '../src'

type Outcome = { opened: true } | { opened: false; status: number }

function tryOpen(
  url: string,
  headers?: Record<string, string>,
): Promise<Outcome & { ws?: WebSocket }> {
  return new Promise((resolve) => {
    const ws = new WebSocket(url, { headers })
    ws.once('open', () => resolve({ opened: true, ws }))
    ws.once('unexpected-response', (_req, res) => {
      resolve({ opened: false, status: res.statusCode ?? 0 })
      res.resume()
    })
    ws.once('error', () => undefined)
  })
}

type Mode = 'own' | 'attached'

describe.each<Mode>(['own', 'attached'])('verifyUpgrade (%s server)', (mode) => {
  let server: SignalingServer | undefined
  let http: HttpServer | undefined

  afterEach(async () => {
    await server?.close().catch(() => undefined)
    server = undefined
    http = undefined
  })

  async function start(verify?: (req: IncomingMessage) => boolean): Promise<string> {
    if (mode === 'attached') {
      http = createServer()
      server = new SignalingServer({
        server: http,
        path: '/ws',
        pingIntervalMs: 0,
        ...(verify ? { verifyUpgrade: verify } : {}),
      })
    } else {
      server = new SignalingServer({
        pingIntervalMs: 0,
        ...(verify ? { verifyUpgrade: verify } : {}),
      })
    }
    await server.listen(0, '127.0.0.1')
    return `ws://127.0.0.1:${server.port}/ws`
  }

  test('false answers 403 and no join follows', async () => {
    const url = await start(() => false)
    const onJoin = vi.fn()
    server!.on('join', onJoin)
    const out = await tryOpen(url)
    expect(out).toEqual({ opened: false, status: 403 })
    expect(onJoin).not.toHaveBeenCalled()
  })

  test('a throwing verifier answers 403', async () => {
    const url = await start(() => {
      throw new Error('boom')
    })
    expect(await tryOpen(url)).toEqual({ opened: false, status: 403 })
  })

  test('a non-boolean return answers 403', async () => {
    const url = await start((() => 'yes') as unknown as (req: IncomingMessage) => boolean)
    expect(await tryOpen(url)).toEqual({ opened: false, status: 403 })
  })

  test('true lets the join work and the verifier sees request headers', async () => {
    const seen: Array<string | string[] | undefined> = []
    const url = await start((req) => {
      seen.push(req.headers['x-test'])
      return true
    })
    const joined = new Promise<JoinEvent>((resolve) => server!.once('join', resolve))
    const out = await tryOpen(url, { 'x-test': 'v' })
    expect(out.opened).toBe(true)
    out.ws!.send(JSON.stringify({ type: 'join', room: 'r', peerId: 'p' }))
    expect((await joined).peerId).toBe('p')
    expect(seen).toEqual(['v'])
    out.ws!.close()
  })

  test('without verifyUpgrade the join works as before', async () => {
    const url = await start()
    const joined = new Promise<JoinEvent>((resolve) => server!.once('join', resolve))
    const out = await tryOpen(url)
    expect(out.opened).toBe(true)
    out.ws!.send(JSON.stringify({ type: 'join', room: 'r', peerId: 'p' }))
    expect((await joined).room).toBe('r')
    out.ws!.close()
  })

  test.runIf(mode === 'attached')('another path does not call the verifier', async () => {
    const verify = vi.fn(() => true)
    const url = await start(verify)
    const out = await tryOpen(url.replace('/ws', '/other'))
    expect(out.opened).toBe(false)
    expect(verify).not.toHaveBeenCalled()
  })
})
