import { afterEach, describe, expect, it } from 'vitest'

import { SignalingClient, SignalingServer } from '@node-webrtc-rust/signaling'

import { SessionPod } from '../src/session-pod.js'

describe('SessionPod signaling peer key', () => {
  let server: SignalingServer | undefined
  let pod: SessionPod | undefined
  let browser: SignalingClient | undefined

  afterEach(async () => {
    browser?.disconnect()
    browser = undefined
    await pod?.close().catch(() => undefined)
    pod = undefined
    await server?.close().catch(() => undefined)
    server = undefined
  })

  it('re-prepares a torn-down session while a client stays in the room', async () => {
    server = new SignalingServer({ pingIntervalMs: 0, protectPeerIds: true })
    await server.listen(0, '127.0.0.1')
    const url = `ws://127.0.0.1:${server.port}/ws`

    pod = new SessionPod(server, {
      signalingUrl: url,
      iceServers: [],
      voiceConfig: {} as never,
      sessionMode: 'data-only',
      maxPreparedSessions: 4,
      teardownIdleSessions: false,
    })

    await pod.ensureSession('session-s')

    const seen: string[] = []
    browser = new SignalingClient({
      url,
      room: 'session-s',
      peerId: 'client-1',
      peerKey: 'browser-key-0123456789',
    })
    browser.on('error', () => undefined)
    browser.on('peer-joined', (peerId: string) => seen.push(peerId))
    const browserJoined = new Promise<void>((resolve) => {
      server?.on('join', (e: { peerId: string }) => {
        if (e.peerId === 'client-1') resolve()
      })
    })
    await browser.connect()
    await browserJoined

    const firstAgentLeft = new Promise<void>((resolve) => {
      browser?.on('peer-left', (peerId: string) => {
        if (peerId === 'voice-agent-server') resolve()
      })
    })
    await pod.teardownSession('session-s')
    await firstAgentLeft
    // Drop the sightings of the first agent; only the second join should show up now.
    seen.length = 0
    await pod.ensureSession('session-s')

    const deadline = Date.now() + 5000
    while (!seen.includes('voice-agent-server') && Date.now() < deadline) {
      await new Promise((r) => setTimeout(r, 25))
    }
    expect(seen).toContain('voice-agent-server')
  })
})
