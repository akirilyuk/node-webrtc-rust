/**
 * A client that stays on signaling but never answers the host's offer, or answers and never gets
 * its transport connected, is closed by the host: `answerTimeoutMs` bounds offer → answer and
 * `connectTimeoutMs` bounds answer → connectionState `connected`. Before these bounds such a peer
 * held its session and its budget slot for as long as its signaling socket stayed open: the
 * transport timers start only once ICE moves, and the pod's never-connected grace only once the
 * peer count is zero.
 *
 * Fakes sit at the peer-connection and signaling boundary only (the real offer needs the native
 * binding, so the answer timer is armed the way the offer path arms it, right after `sendOffer`).
 */
import { afterEach, describe, expect, it, vi } from 'vitest'

import { SignalingServer } from '@node-webrtc-rust/signaling'

import {
  CONNECT_STALL_TIMEOUT_MS,
  DEFAULT_ANSWER_TIMEOUT_MS,
  DEFAULT_CONNECT_TIMEOUT_MS,
  DEFAULT_PEER_TRANSPORT_DISCONNECT_GRACE_MS,
  VoiceAgentSessionHost,
} from '../src/voice-agent-session-host.js'
import { DEFAULT_NEVER_CONNECTED_REJOIN_GRACE_MS, SessionPod } from '../src/session-pod.js'
import type { PeerDisconnectReason, VoiceSessionHandler } from '../src/voice-session-handler.js'

type FakePc = {
  connectionState: string
  iceConnectionState: string
  close: ReturnType<typeof vi.fn>
  setRemoteDescription: ReturnType<typeof vi.fn>
  addIceCandidate: ReturnType<typeof vi.fn>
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
  pendingIce: never[]
  reoffer?: boolean
  clientHangup?: boolean
  signalingLeft?: boolean
}

type HostAccess = VoiceAgentSessionHost & {
  sessions: Map<string, FakeSession>
  connectClientInner: (peerId: string, opts?: { reoffer?: boolean }) => Promise<void>
  /** Called by the offer path right after `sendOffer`; absent before the fix. */
  armAnswerTimer?: (peerId: string, session: FakeSession) => void
  armConnectStallTimer: (peerId: string, session: FakeSession) => void
}

type Handlers = Map<string, (...args: never[]) => void>

const ANSWER = DEFAULT_ANSWER_TIMEOUT_MS
const CONNECT = DEFAULT_CONNECT_TIMEOUT_MS
const GRACE = DEFAULT_PEER_TRANSPORT_DISCONNECT_GRACE_MS

/** A session whose offer was just sent: transport `new`, no answer yet. */
function createSession(): FakeSession {
  const pc: FakePc = {
    connectionState: 'new',
    iceConnectionState: 'new',
    close: vi.fn(),
    setRemoteDescription: vi.fn(async () => {
      pc.connectionState = 'connecting'
      pc.iceConnectionState = 'checking'
    }),
    addIceCandidate: vi.fn(async () => undefined),
  }
  return {
    pc,
    controlChannel: { readyState: 'connecting', send: vi.fn() },
    budgetLease: 'lease-test',
    agentStarted: false,
    agentStartInProgress: false,
    peerTransportReadyNotified: false,
    peerConnectedNotified: false,
    peerSignalingJoined: true,
    remoteDescriptionSet: false,
    offerSent: true,
    pendingAnswer: null,
    pendingIce: [],
  }
}

function createHost(
  opts: {
    logs?: string[]
    handlers?: Handlers
    voiceHandler?: VoiceSessionHandler
    answerTimeoutMs?: number
    connectTimeoutMs?: number
    connectStallTimeoutMs?: number
  } = {},
): HostAccess {
  const handlers = opts.handlers ?? new Map()
  const signaling = {
    room: 'test-room',
    on: vi.fn((event: string, cb: (...args: never[]) => void) => {
      handlers.set(event, cb)
    }),
    sendOffer: vi.fn(),
    sendIceCandidate: vi.fn(),
  }
  const host = new VoiceAgentSessionHost(signaling as never, [], {
    voiceConfig: { stt: { provider: 'mock' }, tts: { provider: 'mock' } } as never,
    sessionMode: 'data-only',
    voiceHandler: opts.voiceHandler,
    answerTimeoutMs: opts.answerTimeoutMs,
    connectTimeoutMs: opts.connectTimeoutMs,
    connectStallTimeoutMs: opts.connectStallTimeoutMs,
    log: opts.logs ? (m) => opts.logs!.push(m) : () => undefined,
    sessionBudget: {
      tryAcquire: () => 'lease-test',
      release: () => undefined,
      snapshot: () => ({ active: 0, max: 0, available: 0, rejectedTotal: 0 }),
    },
  })
  return host as unknown as HostAccess
}

/** Adds a session the way the offer path leaves it: registered, offer sent, answer timer armed. */
function offerSent(host: HostAccess, peerId = 'client-1', session = createSession()): FakeSession {
  host.sessions.set(peerId, session)
  host.armAnswerTimer?.(peerId, session)
  return session
}

function answer(handlers: Handlers, peerId = 'client-1'): void {
  ;(handlers.get('answer') as (msg: unknown) => void)({
    peerId,
    sdp: { type: 'answer', sdp: 'v=0\r\n' },
  })
}

function peerLeft(handlers: Handlers, peerId = 'client-1'): void {
  ;(handlers.get('peer-left') as (id: string) => void)(peerId)
}

function peerJoined(handlers: Handlers, peerId = 'client-1'): void {
  ;(handlers.get('peer-joined') as (id: string) => void)(peerId)
}

function lostReasons(): {
  handler: VoiceSessionHandler
  reasons: (PeerDisconnectReason | undefined)[]
} {
  const reasons: (PeerDisconnectReason | undefined)[] = []
  return {
    reasons,
    handler: {
      onPeerSignalingLost: (_ctx, reason) => {
        reasons.push(reason)
      },
    },
  }
}

describe('client stays on signaling without answering or connecting', () => {
  afterEach(() => {
    vi.useRealTimers()
    vi.restoreAllMocks()
  })

  it('never answers: present at answerTimeoutMs - 1, closed at answerTimeoutMs with answer-timeout', async () => {
    vi.useFakeTimers()
    const logs: string[] = []
    const { handler, reasons } = lostReasons()
    const host = createHost({ logs, voiceHandler: handler })
    const session = offerSent(host)

    await vi.advanceTimersByTimeAsync(ANSWER - 1)
    expect(host.sessions.get('client-1')).toBe(session)
    expect(session.pc.close).not.toHaveBeenCalled()

    await vi.advanceTimersByTimeAsync(1)
    expect(host.sessions.has('client-1')).toBe(false)
    expect(session.pc.close).toHaveBeenCalledTimes(1)
    expect(host.activeClientCount).toBe(0)
    expect(reasons).toEqual(['answer-timeout'])
    expect(logs).toContain(
      `[data client-1] answer-timeout: no answer ${ANSWER}ms after the offer (connection=new ice=new signaling=joined) — closing peer`,
    )
    expect(vi.getTimerCount()).toBe(0)
  })

  it('never answers: the pod sees zero connections and tears the session down', async () => {
    vi.useFakeTimers()
    const pod = new SessionPod({} as never, {
      signalingUrl: 'ws://127.0.0.1/ws',
      iceServers: [],
      voiceConfig: {} as never,
      teardownIdleSessions: true,
    }) as unknown as {
      wrapVoiceHandler: (id: string, h?: VoiceSessionHandler) => VoiceSessionHandler | undefined
      slots: Map<string, unknown>
      teardownSession: (id: string, reason?: string) => Promise<void>
    }
    const teardown = vi.spyOn(pod, 'teardownSession').mockResolvedValue(undefined)
    const { handler, reasons } = lostReasons()
    const host = createHost({ voiceHandler: pod.wrapVoiceHandler('session-1', handler) })
    pod.slots.set('session-1', { sessionId: 'session-1', host })
    offerSent(host)

    await vi.advanceTimersByTimeAsync(ANSWER - 1)
    expect(host.activeClientCount).toBe(1)

    await vi.advanceTimersByTimeAsync(1)
    expect(host.activeClientCount).toBe(0)
    expect(reasons).toEqual(['answer-timeout'])

    // Same reap path as a never-connected peer: idle poll (1 ms) + the never-connected grace.
    await vi.advanceTimersByTimeAsync(DEFAULT_NEVER_CONNECTED_REJOIN_GRACE_MS)
    expect(teardown).not.toHaveBeenCalled()
    await vi.advanceTimersByTimeAsync(1)
    expect(teardown).toHaveBeenCalledTimes(1)
    expect(teardown.mock.calls[0]?.[0]).toBe('session-1')
  })

  it('answers, ICE stays checking: closed connectTimeoutMs after the answer with connect-timeout', async () => {
    vi.useFakeTimers()
    const logs: string[] = []
    const handlers: Handlers = new Map()
    const { handler, reasons } = lostReasons()
    const host = createHost({ logs, handlers, voiceHandler: handler })
    const session = offerSent(host)

    await vi.advanceTimersByTimeAsync(1_000)
    answer(handlers)
    await vi.advanceTimersByTimeAsync(0)
    expect(session.pc.setRemoteDescription).toHaveBeenCalledTimes(1)

    await vi.advanceTimersByTimeAsync(CONNECT - 1)
    expect(host.sessions.get('client-1')).toBe(session)
    expect(session.pc.close).not.toHaveBeenCalled()

    await vi.advanceTimersByTimeAsync(1)
    expect(host.sessions.has('client-1')).toBe(false)
    expect(session.pc.close).toHaveBeenCalledTimes(1)
    expect(reasons).toEqual(['connect-timeout'])
    expect(logs).toContain(
      `[data client-1] connect-timeout: not connected ${CONNECT}ms after the answer (connection=connecting ice=checking signaling=joined) — closing peer`,
    )
    expect(vi.getTimerCount()).toBe(0)
  })

  it('answers and connects at connectTimeoutMs - 1: not closed, no timers left', async () => {
    vi.useFakeTimers()
    const handlers: Handlers = new Map()
    const host = createHost({ handlers, connectStallTimeoutMs: 0 })
    const session = offerSent(host)

    answer(handlers)
    await vi.advanceTimersByTimeAsync(CONNECT - 1)
    session.pc.connectionState = 'connected'
    session.pc.iceConnectionState = 'connected'
    await vi.advanceTimersByTimeAsync(120_000)

    expect(host.sessions.get('client-1')).toBe(session)
    expect(session.pc.close).not.toHaveBeenCalled()
    expect(vi.getTimerCount()).toBe(0)
  })

  it('answer at answerTimeoutMs - 1: the answer timer does not fire; the connect timer runs from the answer', async () => {
    vi.useFakeTimers()
    const handlers: Handlers = new Map()
    const { handler, reasons } = lostReasons()
    const host = createHost({ handlers, voiceHandler: handler })
    const session = offerSent(host)

    await vi.advanceTimersByTimeAsync(ANSWER - 1)
    answer(handlers)
    await vi.advanceTimersByTimeAsync(0)

    await vi.advanceTimersByTimeAsync(CONNECT - 1)
    expect(host.sessions.get('client-1')).toBe(session)
    expect(session.pc.close).not.toHaveBeenCalled()

    await vi.advanceTimersByTimeAsync(1)
    expect(host.sessions.has('client-1')).toBe(false)
    expect(reasons).toEqual(['connect-timeout'])
  })

  it('rejoin replaces the session: the replacement gets fresh timers, the old ones do nothing', async () => {
    vi.useFakeTimers()
    const handlers: Handlers = new Map()
    const { handler, reasons } = lostReasons()
    const host = createHost({ handlers, voiceHandler: handler })
    const replacement = createSession()
    const connect = vi
      .spyOn(host, 'connectClientInner')
      .mockImplementation(async (peerId: string) => {
        offerSent(host, peerId, replacement)
      })
    const stale = offerSent(host)

    await vi.advanceTimersByTimeAsync(ANSWER - 5_000)
    peerJoined(handlers)
    await vi.advanceTimersByTimeAsync(0)
    expect(connect).toHaveBeenCalledTimes(1)
    expect(stale.pc.close).toHaveBeenCalledTimes(1)
    expect(host.sessions.get('client-1')).toBe(replacement)

    // The stale offer's deadline passes: nothing happens to the replacement.
    await vi.advanceTimersByTimeAsync(5_000)
    expect(host.sessions.get('client-1')).toBe(replacement)
    expect(replacement.pc.close).not.toHaveBeenCalled()

    // The replacement's own deadline counts from its own offer.
    await vi.advanceTimersByTimeAsync(ANSWER - 5_000 - 1)
    expect(host.sessions.get('client-1')).toBe(replacement)
    await vi.advanceTimersByTimeAsync(1)
    expect(host.sessions.has('client-1')).toBe(false)
    expect(replacement.pc.close).toHaveBeenCalledTimes(1)
    expect(reasons.at(-1)).toBe('answer-timeout')
    expect(vi.getTimerCount()).toBe(0)
  })

  it('a replacement offered after transport loss gets connectTimeoutMs + the transport grace', async () => {
    vi.useFakeTimers()
    const handlers: Handlers = new Map()
    const host = createHost({ handlers, connectStallTimeoutMs: 0 })
    const session = createSession()
    session.reoffer = true
    offerSent(host, 'client-1', session)

    answer(handlers)
    await vi.advanceTimersByTimeAsync(CONNECT + GRACE - 1)
    expect(host.sessions.get('client-1')).toBe(session)
    await vi.advanceTimersByTimeAsync(1)
    expect(host.sessions.has('client-1')).toBe(false)
  })

  it.each([
    ['answerTimeoutMs', { answerTimeoutMs: 0 }, false],
    ['connectTimeoutMs', { connectTimeoutMs: 0 }, true],
  ] as const)('%s 0 disables that bound (behaviour as before)', async (_name, opts, answered) => {
    vi.useFakeTimers()
    const handlers: Handlers = new Map()
    const host = createHost({ handlers, ...opts })
    const session = offerSent(host)
    if (answered) answer(handlers)

    await vi.advanceTimersByTimeAsync(10 * 60_000)
    expect(host.sessions.get('client-1')).toBe(session)
    expect(session.pc.close).not.toHaveBeenCalled()
    expect(vi.getTimerCount()).toBe(0)
  })

  it('connect stall fires first: exactly one close, the connect timer is cleared', async () => {
    vi.useFakeTimers()
    const handlers: Handlers = new Map()
    const { handler, reasons } = lostReasons()
    const host = createHost({ handlers, voiceHandler: handler })
    const session = offerSent(host)

    answer(handlers)
    await vi.advanceTimersByTimeAsync(1_000)
    session.pc.iceConnectionState = 'connected'
    host.armConnectStallTimer('client-1', session)

    await vi.advanceTimersByTimeAsync(CONNECT_STALL_TIMEOUT_MS)
    expect(host.sessions.has('client-1')).toBe(false)
    expect(session.pc.close).toHaveBeenCalledTimes(1)
    expect(reasons).toEqual(['other'])
    expect(vi.getTimerCount()).toBe(0)

    await vi.advanceTimersByTimeAsync(CONNECT)
    expect(session.pc.close).toHaveBeenCalledTimes(1)
  })

  it('connect timeout fires before the stall: exactly one close with connect-timeout', async () => {
    vi.useFakeTimers()
    const handlers: Handlers = new Map()
    const { handler, reasons } = lostReasons()
    const host = createHost({ handlers, voiceHandler: handler, connectTimeoutMs: 5_000 })
    const session = offerSent(host)

    answer(handlers)
    await vi.advanceTimersByTimeAsync(1_000)
    session.pc.iceConnectionState = 'connected'
    host.armConnectStallTimer('client-1', session)

    await vi.advanceTimersByTimeAsync(4_000)
    expect(host.sessions.has('client-1')).toBe(false)
    expect(session.pc.close).toHaveBeenCalledTimes(1)
    expect(reasons).toEqual(['connect-timeout'])
    expect(vi.getTimerCount()).toBe(0)

    await vi.advanceTimersByTimeAsync(CONNECT_STALL_TIMEOUT_MS)
    expect(session.pc.close).toHaveBeenCalledTimes(1)
  })

  it('client left signaling at new: the transport grace closes first, once (nwr#639 unchanged)', async () => {
    vi.useFakeTimers()
    const handlers: Handlers = new Map()
    const { handler, reasons } = lostReasons()
    const host = createHost({ handlers, voiceHandler: handler })
    const session = offerSent(host)

    peerLeft(handlers)
    await vi.advanceTimersByTimeAsync(GRACE)
    expect(host.sessions.has('client-1')).toBe(false)
    expect(session.pc.close).toHaveBeenCalledTimes(1)
    expect(reasons).toEqual(['transport'])
    expect(vi.getTimerCount()).toBe(0)

    await vi.advanceTimersByTimeAsync(ANSWER)
    expect(session.pc.close).toHaveBeenCalledTimes(1)
  })

  it('client left signaling at new, answer bound shorter than the grace: one close, answer-timeout', async () => {
    vi.useFakeTimers()
    const handlers: Handlers = new Map()
    const { handler, reasons } = lostReasons()
    const host = createHost({ handlers, voiceHandler: handler, answerTimeoutMs: 4_000 })
    const session = offerSent(host)

    peerLeft(handlers)
    await vi.advanceTimersByTimeAsync(4_000)
    expect(host.sessions.has('client-1')).toBe(false)
    expect(session.pc.close).toHaveBeenCalledTimes(1)
    expect(reasons).toEqual(['answer-timeout'])
    expect(vi.getTimerCount()).toBe(0)

    await vi.advanceTimersByTimeAsync(GRACE)
    expect(session.pc.close).toHaveBeenCalledTimes(1)
  })

  it('host close clears the timers', async () => {
    vi.useFakeTimers()
    const host = createHost()
    const session = offerSent(host)

    await host.close()
    expect(session.pc.close).toHaveBeenCalledTimes(1)
    expect(vi.getTimerCount()).toBe(0)
  })

  it('peer hangup clears the timers', async () => {
    vi.useFakeTimers()
    const handlers: Handlers = new Map()
    const { handler, reasons } = lostReasons()
    const host = createHost({ handlers, voiceHandler: handler })
    const session = offerSent(host)
    answer(handlers)
    await vi.advanceTimersByTimeAsync(0)

    session.clientHangup = true
    peerLeft(handlers)
    await vi.advanceTimersByTimeAsync(0)
    expect(host.sessions.has('client-1')).toBe(false)
    expect(session.pc.close).toHaveBeenCalledTimes(1)
    expect(reasons).toEqual(['hangup'])
    expect(vi.getTimerCount()).toBe(0)
  })
})

describe('SessionPod passes the connect-phase bounds to every host', () => {
  it.each([
    [{ answerTimeoutMs: 4321, connectTimeoutMs: 8765 }, 4321, 8765],
    [{}, DEFAULT_ANSWER_TIMEOUT_MS, DEFAULT_CONNECT_TIMEOUT_MS],
  ])('options %j reach the slot host', async (opts, answerMs, connectMs) => {
    const server = new SignalingServer({ pingIntervalMs: 0 })
    await server.listen(0, '127.0.0.1')
    const pod = new SessionPod(server, {
      signalingUrl: `ws://127.0.0.1:${server.port}/ws`,
      iceServers: [],
      voiceConfig: {} as never,
      sessionMode: 'data-only',
      ...opts,
    })
    try {
      await pod.ensureSession('session-a')
      const host = (
        pod as unknown as {
          slots: Map<string, { host: { answerTimeoutMs: number; connectTimeoutMs: number } }>
        }
      ).slots.get('session-a')?.host
      expect(host?.answerTimeoutMs).toBe(answerMs)
      expect(host?.connectTimeoutMs).toBe(connectMs)
    } finally {
      await pod.close().catch(() => undefined)
      await server.close().catch(() => undefined)
    }
  })
})
