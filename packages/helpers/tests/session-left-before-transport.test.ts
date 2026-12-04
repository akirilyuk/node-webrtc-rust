/**
 * A client that leaves signaling before its transport is established (no answer sent, or ICE
 * still checking) is closed when the transport disconnect grace expires. Before the fix the grace
 * timer closed only `disconnected` / `failed` / `closed` transports, so a peer stuck in `new` or
 * `connecting` stayed in the host forever: nothing else fires once the client is gone.
 */
import { afterEach, describe, expect, it, vi } from 'vitest'

import {
  DEFAULT_PEER_TRANSPORT_DISCONNECT_GRACE_MS,
  VoiceAgentSessionHost,
} from '../src/voice-agent-session-host.js'
import { DEFAULT_NEVER_CONNECTED_REJOIN_GRACE_MS, SessionPod } from '../src/session-pod.js'
import type { VoiceSessionHandler } from '../src/voice-session-handler.js'

type FakePc = {
  connectionState: string
  iceConnectionState: string
  close: ReturnType<typeof vi.fn>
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
  transportDisconnectTimer?: ReturnType<typeof setTimeout>
  signalingLeft?: boolean
}

type HostAccess = VoiceAgentSessionHost & {
  sessions: Map<string, FakeSession>
  scheduleTransportDisconnect: (peerId: string, session: FakeSession) => void
  connectClientInner: (peerId: string, opts?: { reoffer?: boolean }) => Promise<void>
}

/** A session that sent its offer; `conn` / `ice` are the peer connection states. */
function createSession(conn: string, ice = conn): FakeSession {
  const established = conn === 'connected'
  return {
    pc: { connectionState: conn, iceConnectionState: ice, close: vi.fn() },
    controlChannel: { readyState: established ? 'open' : 'connecting', send: vi.fn() },
    budgetLease: 'lease-test',
    agentStarted: false,
    agentStartInProgress: false,
    peerTransportReadyNotified: established,
    peerConnectedNotified: false,
    peerSignalingJoined: true,
    remoteDescriptionSet: conn !== 'new',
    offerSent: true,
    pendingAnswer: null,
    pendingIce: [],
  }
}

function createHost(
  opts: {
    logs?: string[]
    handlers?: Map<string, (...args: never[]) => void>
    voiceHandler?: VoiceSessionHandler
    transportReofferAfterMs?: number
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
    transportReofferAfterMs: opts.transportReofferAfterMs,
    log: opts.logs ? (m) => opts.logs!.push(m) : () => undefined,
    sessionBudget: {
      tryAcquire: () => 'lease-test',
      release: () => undefined,
      snapshot: () => ({ active: 0, max: 0, available: 0, rejectedTotal: 0 }),
    },
  })
  return host as unknown as HostAccess
}

function peerLeft(handlers: Map<string, (...args: never[]) => void>, peerId: string): void {
  ;(handlers.get('peer-left') as (id: string) => void)(peerId)
}

function peerJoined(handlers: Map<string, (...args: never[]) => void>, peerId: string): void {
  ;(handlers.get('peer-joined') as (id: string) => void)(peerId)
}

const GRACE = DEFAULT_PEER_TRANSPORT_DISCONNECT_GRACE_MS

describe('client left signaling before its transport was established', () => {
  afterEach(() => {
    vi.useRealTimers()
    vi.restoreAllMocks()
  })

  it('transport new (offer sent, no answer): closed when the grace expires, not before', async () => {
    vi.useFakeTimers()
    const logs: string[] = []
    const handlers = new Map<string, (...args: never[]) => void>()
    const host = createHost({ logs, handlers })
    const session = createSession('new')
    host.sessions.set('client-1', session)

    peerLeft(handlers, 'client-1')
    expect(session.signalingLeft).toBe(true)

    await vi.advanceTimersByTimeAsync(GRACE - 1)
    expect(host.sessions.get('client-1')).toBe(session)
    expect(session.pc.close).not.toHaveBeenCalled()
    expect(logs).toContain(
      '[data client-1] transport down — not re-offering (client left signaling)',
    )

    await vi.advanceTimersByTimeAsync(1)
    expect(host.sessions.has('client-1')).toBe(false)
    expect(session.pc.close).toHaveBeenCalledTimes(1)
    expect(host.activeClientCount).toBe(0)
    expect(logs).toContain(
      `[data client-1] transport never established (connection=new ice=new) ${GRACE}ms after the client left signaling — closing peer`,
    )
    expect(vi.getTimerCount()).toBe(0)
  })

  it('transport new: the pod sees zero connections and tears the session down', async () => {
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
    const handlers = new Map<string, (...args: never[]) => void>()
    const host = createHost({ handlers, voiceHandler: pod.wrapVoiceHandler('session-1') })
    pod.slots.set('session-1', { sessionId: 'session-1', host })
    host.sessions.set('client-1', createSession('new'))

    peerLeft(handlers, 'client-1')
    await vi.advanceTimersByTimeAsync(GRACE - 1)
    expect(teardown).not.toHaveBeenCalled()

    await vi.advanceTimersByTimeAsync(1)
    expect(host.activeClientCount).toBe(0)

    // A never-connected peer closes via onPeerSignalingLost, so the pod waits its never-connected
    // rejoin grace. The idle poll (`setTimeout(poll, 0)`, 1 ms in Node) arms it right after the
    // close, so the reap lands at GRACE + 1 + DEFAULT_NEVER_CONNECTED_REJOIN_GRACE_MS.
    await vi.advanceTimersByTimeAsync(DEFAULT_NEVER_CONNECTED_REJOIN_GRACE_MS)
    expect(teardown).not.toHaveBeenCalled()

    await vi.advanceTimersByTimeAsync(1)
    expect(teardown).toHaveBeenCalledTimes(1)
    expect(teardown.mock.calls[0]?.[0]).toBe('session-1')
  })

  it('transport connecting (answer applied, ICE checking): closed when the grace expires', async () => {
    vi.useFakeTimers()
    const handlers = new Map<string, (...args: never[]) => void>()
    const host = createHost({ handlers })
    const session = createSession('connecting', 'checking')
    host.sessions.set('client-1', session)

    peerLeft(handlers, 'client-1')
    await vi.advanceTimersByTimeAsync(GRACE - 1)
    expect(host.sessions.get('client-1')).toBe(session)

    await vi.advanceTimersByTimeAsync(1)
    expect(host.sessions.has('client-1')).toBe(false)
    expect(session.pc.close).toHaveBeenCalledTimes(1)
  })

  it('rejoin within the grace (same peer id): the old timer does not close the new session', async () => {
    vi.useFakeTimers()
    const handlers = new Map<string, (...args: never[]) => void>()
    const host = createHost({ handlers })
    const replacement = createSession('new')
    const connect = vi
      .spyOn(host, 'connectClientInner')
      .mockImplementation(async (peerId: string) => {
        host.sessions.set(peerId, replacement)
      })
    const stale = createSession('new')
    host.sessions.set('client-1', stale)

    peerLeft(handlers, 'client-1')
    await vi.advanceTimersByTimeAsync(2_000)
    peerJoined(handlers, 'client-1')
    await vi.advanceTimersByTimeAsync(0)

    expect(stale.pc.close).toHaveBeenCalledTimes(1)
    expect(stale.transportDisconnectTimer).toBeUndefined()
    expect(connect).toHaveBeenCalledTimes(1)
    expect(host.sessions.get('client-1')).toBe(replacement)

    await vi.advanceTimersByTimeAsync(60_000)
    expect(host.sessions.get('client-1')).toBe(replacement)
    expect(replacement.pc.close).not.toHaveBeenCalled()
    expect(connect).toHaveBeenCalledTimes(1)
  })

  it.each([
    ['new', 'new'],
    ['connecting', 'checking'],
  ])(
    'client still on signaling with transport %s/%s when the grace fires: not closed (unchanged)',
    async (conn, ice) => {
      vi.useFakeTimers()
      const host = createHost({ transportReofferAfterMs: 0 })
      const session = createSession(conn, ice)
      host.sessions.set('client-1', session)

      host.scheduleTransportDisconnect('client-1', session)
      await vi.advanceTimersByTimeAsync(60_000)

      expect(host.sessions.get('client-1')).toBe(session)
      expect(session.pc.close).not.toHaveBeenCalled()
    },
  )

  it.each([
    ['connected', 'connected'],
    ['connected', 'completed'],
  ])(
    'client left signaling, transport %s/%s when the grace fires: not closed',
    async (conn, ice) => {
      vi.useFakeTimers()
      const handlers = new Map<string, (...args: never[]) => void>()
      const host = createHost({ handlers })
      const session = createSession('disconnected')
      host.sessions.set('client-1', session)

      peerLeft(handlers, 'client-1')
      await vi.advanceTimersByTimeAsync(5_000)
      // Restored without a state-change event reaching the host, so the grace timer still fires.
      session.pc.connectionState = conn
      session.pc.iceConnectionState = ice
      await vi.advanceTimersByTimeAsync(60_000)

      expect(host.sessions.get('client-1')).toBe(session)
      expect(session.pc.close).not.toHaveBeenCalled()
    },
  )

  it.each(['disconnected', 'failed', 'closed'])(
    'client left signaling, transport %s: closed after the grace (unchanged)',
    async (state) => {
      vi.useFakeTimers()
      const logs: string[] = []
      const handlers = new Map<string, (...args: never[]) => void>()
      const host = createHost({ logs, handlers })
      const session = createSession(state)
      host.sessions.set('client-1', session)

      peerLeft(handlers, 'client-1')
      await vi.advanceTimersByTimeAsync(GRACE - 1)
      expect(host.sessions.get('client-1')).toBe(session)

      await vi.advanceTimersByTimeAsync(1)
      expect(host.sessions.has('client-1')).toBe(false)
      expect(session.pc.close).toHaveBeenCalledTimes(1)
      expect(logs).toContain(`[data client-1] transport still down after ${GRACE}ms — closing peer`)
    },
  )
})
