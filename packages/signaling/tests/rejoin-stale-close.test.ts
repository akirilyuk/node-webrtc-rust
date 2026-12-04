import { describe, expect, test } from 'vitest'
import WebSocket from 'ws'

import { SignalingServer } from '../src'

type Msg = { type: string; [key: string]: unknown }

function openSocket(url: string): Promise<{ ws: WebSocket; messages: Msg[] }> {
  return new Promise((resolve, reject) => {
    const ws = new WebSocket(url)
    const messages: Msg[] = []
    ws.on('message', (raw) => messages.push(JSON.parse(raw.toString()) as Msg))
    ws.once('open', () => resolve({ ws, messages }))
    ws.once('error', reject)
  })
}

function waitFor(predicate: () => boolean, timeoutMs = 2000): Promise<void> {
  return new Promise((resolve, reject) => {
    const started = Date.now()
    const tick = (): void => {
      if (predicate()) return resolve()
      if (Date.now() - started > timeoutMs) return reject(new Error('waitFor timed out'))
      setTimeout(tick, 5)
    }
    tick()
  })
}

describe('SignalingServer rejoin with the same peerId', () => {
  test('the replaced socket closing does not evict the new socket or announce peer-left', async () => {
    const server = new SignalingServer({ port: 0, pingIntervalMs: 0 })
    await server.listen(0, '127.0.0.1')
    const url = `ws://127.0.0.1:${server.port}`

    try {
      const a1 = await openSocket(url)
      const b = await openSocket(url)
      a1.ws.send(JSON.stringify({ type: 'join', room: 'r', peerId: 'a' }))
      b.ws.send(JSON.stringify({ type: 'join', room: 'r', peerId: 'b' }))
      // Whichever join the server handles second notifies both sides.
      await waitFor(
        () =>
          a1.messages.some((m) => m.type === 'peer-joined' && m.peerId === 'b') &&
          b.messages.some((m) => m.type === 'peer-joined' && m.peerId === 'a'),
      )

      // A rejoins on a new socket while the old one is still open (no clean close).
      const a1Closed = new Promise<void>((resolve) => a1.ws.once('close', () => resolve()))
      const a2 = await openSocket(url)
      a2.ws.send(JSON.stringify({ type: 'join', room: 'r', peerId: 'a' }))
      await a1Closed
      await waitFor(() => a2.messages.some((m) => m.type === 'peer-joined' && m.peerId === 'b'))

      // B's offer to A reaches the new socket.
      b.ws.send(
        JSON.stringify({
          type: 'offer',
          room: 'r',
          peerId: 'b',
          targetPeerId: 'a',
          sdp: { type: 'offer', sdp: 'v=0' },
        }),
      )
      await waitFor(() => a2.messages.some((m) => m.type === 'offer'))
      expect(b.messages.some((m) => m.type === 'peer-left' && m.peerId === 'a')).toBe(false)

      // A clean close of the current socket still announces peer-left.
      a2.ws.close()
      await waitFor(() => b.messages.some((m) => m.type === 'peer-left' && m.peerId === 'a'))
      b.ws.close()
    } finally {
      await server.close()
    }
  })
})
