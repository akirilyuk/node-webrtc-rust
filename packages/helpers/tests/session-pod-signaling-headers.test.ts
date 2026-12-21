import { afterEach, describe, expect, it } from 'vitest'

import { SignalingServer } from '@node-webrtc-rust/signaling'

import { SessionPod } from '../src/session-pod.js'

describe('SessionPod signalingHeaders', () => {
  let server: SignalingServer | undefined

  afterEach(async () => {
    await server?.close().catch(() => undefined)
    server = undefined
  })

  it('sends the headers on the session join upgrade', async () => {
    const seen: Array<string | string[] | undefined> = []
    server = new SignalingServer({
      pingIntervalMs: 0,
      verifyUpgrade: (req) => {
        seen.push(req.headers['x-test-credential'])
        return req.headers['x-test-credential'] === 'abc'
      },
    })
    await server.listen(0, '127.0.0.1')

    const pod = new SessionPod(server, {
      signalingUrl: `ws://127.0.0.1:${server.port}/ws`,
      signalingHeaders: { 'x-test-credential': 'abc' },
      iceServers: [],
      voiceConfig: {} as never,
      sessionMode: 'data-only',
      maxPreparedSessions: 4,
    })

    await pod.ensureSession('session-a')
    expect(seen).toEqual(['abc'])
    await pod.close().catch(() => undefined)
  })
})
