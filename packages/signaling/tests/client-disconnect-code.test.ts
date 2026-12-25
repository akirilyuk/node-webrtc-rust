import { afterEach, describe, expect, test } from 'vitest'
import { WebSocketServer } from 'ws'

import { SignalingClient } from '../src'

describe('SignalingClient disconnected event', () => {
  let wss: WebSocketServer | undefined
  afterEach(async () => {
    await new Promise<void>((r) => (wss ? wss.close(() => r()) : r()))
    wss = undefined
  })

  test('carries the close code and reason', async () => {
    wss = new WebSocketServer({ port: 0, host: '127.0.0.1' })
    wss.on('connection', (ws) => ws.close(1008, 'policy test'))
    await new Promise((r) => wss?.once('listening', r))
    const port = (wss.address() as { port: number }).port
    const client = new SignalingClient({ url: `ws://127.0.0.1:${port}`, room: 'r', peerId: 'a' })
    client.on('error', () => undefined)
    const args = new Promise<unknown[]>((r) => client.once('disconnected', (...a) => r(a)))
    await client.connect()
    expect(await args).toEqual([1008, 'policy test'])
  })

  test('listeners without arguments still fire', async () => {
    wss = new WebSocketServer({ port: 0, host: '127.0.0.1' })
    wss.on('connection', (ws) => ws.close(1000))
    await new Promise((r) => wss?.once('listening', r))
    const port = (wss.address() as { port: number }).port
    const client = new SignalingClient({ url: `ws://127.0.0.1:${port}`, room: 'r', peerId: 'a' })
    client.on('error', () => undefined)
    const fired = new Promise<void>((r) => client.once('disconnected', () => r()))
    await client.connect()
    await fired
  })
})
