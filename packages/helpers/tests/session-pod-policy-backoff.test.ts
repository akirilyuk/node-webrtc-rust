import { afterEach, describe, expect, it } from 'vitest'
import { WebSocketServer } from 'ws'

import { SessionPod } from '../src/session-pod.js'

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms))

describe('SessionPod agent reconnect after a policy close', () => {
  let wss: WebSocketServer | undefined
  let pod: SessionPod | undefined

  afterEach(async () => {
    await pod?.close().catch(() => undefined)
    pod = undefined
    await new Promise<void>((r) => (wss ? wss.close(() => r()) : r()))
    wss = undefined
  })

  it('backs off between joins and stops after teardown', async () => {
    wss = new WebSocketServer({ port: 0, host: '127.0.0.1' })
    let joins = 0
    let policy = false
    wss.on('connection', (ws) => {
      ws.on('message', () => {
        if (!policy) return
        joins++
        ws.close(1008, 'policy')
      })
    })
    await new Promise((r) => wss?.once('listening', r))
    const port = (wss.address() as { port: number }).port

    pod = new SessionPod({} as never, {
      signalingUrl: `ws://127.0.0.1:${port}/ws`,
      iceServers: [],
      voiceConfig: {} as never,
      sessionMode: 'data-only',
      maxPreparedSessions: 4,
      teardownIdleSessions: false,
      log: () => undefined,
    })
    policy = true
    await pod.ensureSession('s1')
    await sleep(8_000)
    // 1 s, 2 s, 4 s delays: the first join plus at most three retries in 8 s.
    expect(joins).toBeGreaterThanOrEqual(2)
    expect(joins).toBeLessThanOrEqual(4)

    await pod.teardownSession('s1')
    const after = joins
    await sleep(3_000)
    expect(joins).toBe(after)
  }, 20_000)
})
