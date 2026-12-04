/**
 * Peer input (signaling answer / ICE candidates, data-channel messages) reaches async work that the
 * host starts with `void`. A rejection there (the native layer refuses a candidate, an application
 * handler throws) used to become an unhandled rejection, which stops the Node process by default
 * and ends every session it hosts. These tests record `unhandledRejection` while the host handles
 * such input and expect none.
 */
import { createServer } from 'node:net'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

import { startMultiClientVoiceServer } from '../src/multi-client-voice-server.js'
import { VoiceAgentSessionHost } from '../src/voice-agent-session-host.js'
import type { VoiceSessionHandler } from '../src/voice-session-handler.js'

type Handler = (...args: never[]) => void

type FakePc = {
  connectionState: string
  iceConnectionState: string
  close: ReturnType<typeof vi.fn>
  addIceCandidate: ReturnType<typeof vi.fn>
  setRemoteDescription: ReturnType<typeof vi.fn>
}

type FakeSession = {
  pc: FakePc
  controlChannel: { readyState: string; send: ReturnType<typeof vi.fn> }
  budgetLease: string
  agentStarted: boolean
  agentStartInProgress: boolean
  peerTransportReadyNotified: boolean
  peerConnectedNotified: boolean
  peerSignalingJoined: boolean
  remoteDescriptionSet: boolean
  offerSent: boolean
  pendingAnswer: null
  pendingIce: unknown[]
}

type HostAccess = VoiceAgentSessionHost & {
  sessions: Map<string, FakeSession>
  wireSyncChannel: (
    peerId: string,
    session: FakeSession,
    channel: { onmessage: ((event: { data: unknown }) => void) | null },
  ) => () => void
}

const unhandled: unknown[] = []
const onUnhandled = (reason: unknown): void => {
  unhandled.push(reason)
}

async function flush(): Promise<void> {
  for (let i = 0; i < 5; i++) {
    await new Promise<void>((resolve) => setImmediate(resolve))
  }
}

function createSession(pc: Partial<FakePc> = {}): FakeSession {
  return {
    pc: {
      connectionState: 'connecting',
      iceConnectionState: 'checking',
      close: vi.fn(),
      addIceCandidate: vi.fn().mockResolvedValue(undefined),
      setRemoteDescription: vi.fn().mockResolvedValue(undefined),
      ...pc,
    },
    controlChannel: { readyState: 'connecting', send: vi.fn() },
    budgetLease: 'lease-test',
    agentStarted: false,
    agentStartInProgress: false,
    peerTransportReadyNotified: false,
    peerConnectedNotified: false,
    peerSignalingJoined: true,
    remoteDescriptionSet: true,
    offerSent: true,
    pendingAnswer: null,
    pendingIce: [],
  }
}

function createHost(
  handlers: Map<string, Handler>,
  logs: string[],
  voiceHandler?: VoiceSessionHandler,
): HostAccess {
  const signaling = {
    room: 'test-room',
    on: vi.fn((event: string, cb: Handler) => {
      handlers.set(event, cb)
    }),
    sendOffer: vi.fn(),
    sendIceCandidate: vi.fn(),
  }
  const host = new VoiceAgentSessionHost(signaling as never, [], {
    voiceConfig: { stt: { provider: 'mock' }, tts: { provider: 'mock' } } as never,
    sessionMode: 'data-only',
    voiceHandler,
    log: (m) => logs.push(m),
    sessionBudget: {
      tryAcquire: () => 'lease-test',
      release: () => undefined,
      snapshot: () => ({ active: 0, max: 0, available: 0, rejectedTotal: 0 }),
    },
  })
  return host as unknown as HostAccess
}

function emit(handlers: Map<string, Handler>, event: string, payload: unknown): void {
  ;(handlers.get(event) as (p: unknown) => void)(payload)
}

const BAD_CANDIDATE = { candidate: 'candidate:x', sdpMid: '0', sdpMLineIndex: 0 }
const GOOD_CANDIDATE = {
  candidate: 'candidate:1 1 udp 1 127.0.0.1 9 typ host',
  sdpMid: '0',
  sdpMLineIndex: 0,
}

describe('peer input never raises an unhandled rejection', () => {
  beforeEach(() => {
    unhandled.length = 0
    process.on('unhandledRejection', onUnhandled)
    vi.spyOn(console, 'error').mockImplementation(() => undefined)
    vi.spyOn(console, 'warn').mockImplementation(() => undefined)
  })

  afterEach(() => {
    process.off('unhandledRejection', onUnhandled)
    vi.restoreAllMocks()
  })

  it('a rejected ICE candidate after the answer is logged (metadata only), not unhandled', async () => {
    const handlers = new Map<string, Handler>()
    const logs: string[] = []
    const host = createHost(handlers, logs)
    const session = createSession({
      addIceCandidate: vi.fn().mockRejectedValue(new Error('invalid candidate')),
    })
    host.sessions.set('client-1', session)

    const longCandidate = `candidate:${'a'.repeat(190)}`
    emit(handlers, 'ice-candidate', { peerId: 'client-1', candidate: BAD_CANDIDATE })
    emit(handlers, 'ice-candidate', {
      peerId: 'client-1',
      candidate: { candidate: longCandidate, sdpMid: '0', sdpMLineIndex: 0 },
    })
    await flush()

    expect(unhandled).toEqual([])
    expect(session.pc.addIceCandidate).toHaveBeenCalledTimes(2)
    const rejectLogs = logs.filter((l) => l.includes('remote ICE candidate rejected'))
    expect(rejectLogs).toHaveLength(2)
    expect(rejectLogs[0]).toContain('Error: invalid candidate')
    expect(logs.join('\n')).not.toContain('a'.repeat(65))
    // An unparsable candidate alone does not close the peer.
    expect(host.sessions.get('client-1')).toBe(session)
  })

  it('logs the first 3 rejections, closes the peer at the 8th, and summarizes on close', async () => {
    const handlers = new Map<string, Handler>()
    const logs: string[] = []
    const host = createHost(handlers, logs)
    const session = createSession({
      addIceCandidate: vi.fn().mockRejectedValue(new Error('invalid candidate')),
    })
    host.sessions.set('client-1', session)

    for (let i = 0; i < 7; i++) {
      emit(handlers, 'ice-candidate', { peerId: 'client-1', candidate: BAD_CANDIDATE })
    }
    await flush()
    expect(unhandled).toEqual([])
    expect(host.sessions.get('client-1')).toBe(session)
    expect(logs.filter((l) => l.includes('remote ICE candidate rejected'))).toHaveLength(3)

    emit(handlers, 'ice-candidate', { peerId: 'client-1', candidate: BAD_CANDIDATE })
    await flush()
    expect(unhandled).toEqual([])
    expect(host.sessions.has('client-1')).toBe(false)
    expect(session.pc.close).toHaveBeenCalledTimes(1)
    expect(logs.some((l) => l.includes('8 remote ICE candidates rejected — closing peer'))).toBe(
      true,
    )
    expect(
      logs.some((l) => l.includes('8 remote ICE candidates rejected in total (first 3 logged)')),
    ).toBe(true)
  })

  it('a candidate that fails while flushing the queue after the answer does not drop the answer', async () => {
    const handlers = new Map<string, Handler>()
    const logs: string[] = []
    const host = createHost(handlers, logs)
    const session = createSession({
      addIceCandidate: vi
        .fn()
        .mockRejectedValueOnce(new Error('invalid candidate'))
        .mockResolvedValue(undefined),
    })
    session.remoteDescriptionSet = false
    host.sessions.set('client-1', session)

    emit(handlers, 'ice-candidate', { peerId: 'client-1', candidate: BAD_CANDIDATE })
    emit(handlers, 'ice-candidate', { peerId: 'client-1', candidate: GOOD_CANDIDATE })
    emit(handlers, 'answer', { peerId: 'client-1', sdp: { type: 'answer', sdp: 'v=0\r\n' } })
    await flush()

    expect(unhandled).toEqual([])
    expect(session.pc.addIceCandidate).toHaveBeenCalledTimes(2)
    expect(session.pc.addIceCandidate.mock.calls[1]?.[0]).toMatchObject(GOOD_CANDIDATE)
    expect(session.remoteDescriptionSet).toBe(true)
    expect(session.pendingIce).toEqual([])
    expect(host.sessions.get('client-1')).toBe(session)
    expect(logs.some((l) => l.includes('remote ICE candidate rejected'))).toBe(true)
  })

  it('64 candidates queued before the answer are all flushed in order', async () => {
    const handlers = new Map<string, Handler>()
    const logs: string[] = []
    const host = createHost(handlers, logs)
    const session = createSession()
    session.remoteDescriptionSet = false
    host.sessions.set('client-1', session)

    for (let i = 0; i < 64; i++) {
      emit(handlers, 'ice-candidate', {
        peerId: 'client-1',
        candidate: {
          candidate: `candidate:${i} 1 udp 1 127.0.0.1 9 typ host`,
          sdpMid: '0',
          sdpMLineIndex: 0,
        },
      })
    }
    emit(handlers, 'answer', { peerId: 'client-1', sdp: { type: 'answer', sdp: 'v=0\r\n' } })
    await flush()

    expect(unhandled).toEqual([])
    const added = session.pc.addIceCandidate.mock.calls.map(
      (c) => (c[0] as { candidate: string }).candidate,
    )
    expect(added).toEqual(
      Array.from({ length: 64 }, (_, i) => `candidate:${i} 1 udp 1 127.0.0.1 9 typ host`),
    )
    expect(logs.some((l) => l.includes('remote ICE candidate rejected'))).toBe(false)
    expect(host.sessions.get('client-1')).toBe(session)
  })

  it('candidates beyond 64 before the answer are refused; the 8th refusal closes the peer', async () => {
    const handlers = new Map<string, Handler>()
    const logs: string[] = []
    const host = createHost(handlers, logs)
    const session = createSession()
    session.remoteDescriptionSet = false
    host.sessions.set('client-1', session)

    for (let i = 0; i < 71; i++) {
      emit(handlers, 'ice-candidate', { peerId: 'client-1', candidate: GOOD_CANDIDATE })
    }
    await flush()
    expect(session.pendingIce).toHaveLength(64)
    expect(host.sessions.get('client-1')).toBe(session)
    expect(logs.filter((l) => l.includes('pre-answer candidate queue full (64)'))).toHaveLength(3)

    emit(handlers, 'ice-candidate', { peerId: 'client-1', candidate: GOOD_CANDIDATE })
    await flush()
    expect(unhandled).toEqual([])
    expect(host.sessions.has('client-1')).toBe(false)
    expect(session.pc.close).toHaveBeenCalledTimes(1)
    expect(session.pc.addIceCandidate).not.toHaveBeenCalled()
  })

  it('a rejected answer closes the peer without an unhandled rejection', async () => {
    const handlers = new Map<string, Handler>()
    const logs: string[] = []
    const host = createHost(handlers, logs)
    const session = createSession({
      setRemoteDescription: vi.fn().mockRejectedValue(new Error('bad sdp')),
    })
    session.remoteDescriptionSet = false
    host.sessions.set('client-1', session)

    emit(handlers, 'answer', { peerId: 'client-1', sdp: { type: 'answer', sdp: 'garbage' } })
    await flush()

    expect(unhandled).toEqual([])
    expect(host.sessions.has('client-1')).toBe(false)
    expect(session.pc.close).toHaveBeenCalledTimes(1)
  })

  it('an application data-channel handler that rejects or throws is reported once; the peer stays', async () => {
    const handlers = new Map<string, Handler>()
    const logs: string[] = []
    let calls = 0
    const voiceHandler: VoiceSessionHandler = {
      onDataChannelBinary: () => {
        calls += 1
        if (calls === 1) return Promise.reject(new Error('app handler failed'))
        throw new TypeError('app handler threw')
      },
    }
    const host = createHost(handlers, logs, voiceHandler)
    const session = createSession()
    host.sessions.set('client-1', session)
    const channel: { onmessage: ((event: { data: unknown }) => void) | null } = {
      onmessage: null,
    }
    host.wireSyncChannel('client-1', session, channel)

    channel.onmessage!({ data: new Uint8Array([1, 2, 3]) })
    channel.onmessage!({ data: new Uint8Array([4]) })
    await flush()

    expect(unhandled).toEqual([])
    expect(calls).toBe(2)
    const errors = vi.mocked(console.error).mock.calls.map((c) => String(c[0]))
    const reported = errors.filter((m) => m.includes('voiceHandler.onDataChannelBinary failed'))
    expect(reported).toHaveLength(1)
    // The synchronous throw is reported at once; the earlier rejection settles later and is not
    // logged again (one line per peer).
    expect(reported[0]).toContain('TypeError: app handler threw')
    expect(host.sessions.get('client-1')).toBe(session)
  })
})

async function freePort(): Promise<number> {
  return await new Promise((resolve, reject) => {
    const srv = createServer()
    srv.once('error', reject)
    srv.listen(0, '127.0.0.1', () => {
      const address = srv.address()
      const port = typeof address === 'object' && address ? address.port : 0
      srv.close(() => resolve(port))
    })
  })
}

describe('multi-client voice server HTTP handler', () => {
  beforeEach(() => {
    unhandled.length = 0
    process.on('unhandledRejection', onUnhandled)
    vi.spyOn(console, 'error').mockImplementation(() => undefined)
  })

  afterEach(() => {
    process.off('unhandledRejection', onUnhandled)
    vi.restoreAllMocks()
  })

  it('a rejecting serveHttp answers 500 instead of an unhandled rejection', async () => {
    const port = await freePort()
    const server = await startMultiClientVoiceServer({
      port,
      iceServers: [],
      hostOptions: { log: () => undefined },
      voiceConfig: { stt: { provider: 'mock' }, tts: { provider: 'mock' } } as never,
      serveHttp: async () => {
        throw new Error('app http handler failed')
      },
    })
    try {
      const res = await fetch(`http://127.0.0.1:${port}/anything`)
      expect(res.status).toBe(500)
      await flush()
      expect(unhandled).toEqual([])
    } finally {
      await server.close()
    }
  })
})
