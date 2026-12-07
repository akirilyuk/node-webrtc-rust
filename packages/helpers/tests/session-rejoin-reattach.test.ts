/**
 * Same-peerId re-join: the host keeps a peer whose transport is fully up (re-attaches signaling)
 * and replaces it as before in every other state. Real-PC coverage of the kept path lives in
 * `session-host-signaling-rejoin.integration.test.ts`.
 */
import { afterEach, describe, expect, it, vi } from 'vitest'

import { VoiceAgentSessionHost } from '../src/voice-agent-session-host.js'
import type { VoiceSessionHandler } from '../src/voice-session-handler.js'

type FakeSession = {
  pc: { connectionState: string; iceConnectionState: string; close: ReturnType<typeof vi.fn> }
  controlChannel: { readyState: string; send: ReturnType<typeof vi.fn> }
  budgetLease: string
  peerTransportReadyNotified: boolean
  peerConnectedNotified: boolean
  peerSignalingJoined: boolean
  pendingIce: never[]
  signalingLeft?: boolean
  clientHangup?: boolean
  transportDisconnectTimer?: ReturnType<typeof setTimeout>
  transportDownSince?: number
}

type HostAccess = VoiceAgentSessionHost & {
  sessions: Map<string, FakeSession>
  connectClientInner: (peerId: string) => Promise<void>
  closeClientInner: (peerId: string) => Promise<unknown>
  scheduleTransportDisconnect: (peerId: string, session: FakeSession) => void
}

function fakeSession(connectionState: string, iceConnectionState = connectionState): FakeSession {
  return {
    pc: { connectionState, iceConnectionState, close: vi.fn() },
    controlChannel: { readyState: 'open', send: vi.fn() },
    budgetLease: 'lease-test',
    peerTransportReadyNotified: true,
    peerConnectedNotified: true,
    peerSignalingJoined: true,
    pendingIce: [],
  }
}

function createHost(logs: string[], voiceHandler?: VoiceSessionHandler) {
  const handlers = new Map<string, (...args: never[]) => void>()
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
    voiceHandler,
    log: (m) => logs.push(m),
    sessionBudget: {
      tryAcquire: () => 'lease-test',
      release: () => undefined,
      snapshot: () => ({ active: 0, max: 0, available: 0, rejectedTotal: 0 }),
    },
  }) as unknown as HostAccess
  const peerJoined = (peerId: string) =>
    (handlers.get('peer-joined') as (peerId: string) => void)(peerId)
  const peerLeft = (peerId: string) =>
    (handlers.get('peer-left') as (peerId: string) => void)(peerId)
  return { host, peerJoined, peerLeft, signaling }
}

function handlerSpies(): VoiceSessionHandler & Record<string, ReturnType<typeof vi.fn>> {
  return {
    onPeerTransportReady: vi.fn(),
    onPeerConnected: vi.fn(),
    onPeerDisconnected: vi.fn(),
    onPeerSignalingLost: vi.fn(),
  }
}

describe('same-peerId re-join re-attaches signaling only while the transport is up', () => {
  afterEach(() => {
    vi.useRealTimers()
    vi.restoreAllMocks()
  })

  it('peer-left then peer-joined back to back keeps the connected peer (no offer, no handlers)', async () => {
    const logs: string[] = []
    const voiceHandler = handlerSpies()
    const { host, peerJoined, peerLeft, signaling } = createHost(logs, voiceHandler)
    const connect = vi.spyOn(host, 'connectClientInner').mockResolvedValue(undefined)
    const close = vi.spyOn(host, 'closeClientInner')
    const session = fakeSession('connected')
    host.sessions.set('client-1', session)

    peerLeft('client-1')
    peerJoined('client-1')
    await vi.waitFor(() => expect(logs.some((l) => l.includes('re-attached signaling'))).toBe(true))

    expect(host.sessions.get('client-1')).toBe(session)
    expect(session.signalingLeft).toBe(false)
    expect(session.pc.close).not.toHaveBeenCalled()
    expect(close).not.toHaveBeenCalled()
    expect(connect).not.toHaveBeenCalled()
    expect(signaling.sendOffer).not.toHaveBeenCalled()
    for (const spy of Object.values(voiceHandler)) expect(spy).not.toHaveBeenCalled()
    expect(logs).toContain(
      '[data client-1] peer re-joined with transport connected — re-attached signaling, keeping peer connection (signaling had left)',
    )
  })

  it('a re-join without a prior peer-left (stale socket replaced) also keeps the peer', async () => {
    const logs: string[] = []
    const { host, peerJoined } = createHost(logs)
    const connect = vi.spyOn(host, 'connectClientInner').mockResolvedValue(undefined)
    const session = fakeSession('connected', 'completed')
    host.sessions.set('client-1', session)

    peerJoined('client-1')
    await vi.waitFor(() =>
      expect(logs.some((l) => l.includes('signaling was still joined'))).toBe(true),
    )
    expect(host.sessions.get('client-1')).toBe(session)
    expect(connect).not.toHaveBeenCalled()
  })

  it.each([
    ['failed', 'failed'],
    ['disconnected', 'disconnected'],
    ['closed', 'closed'],
    ['connecting', 'checking'],
    ['connected', 'disconnected'],
  ])(
    'replaces the peer (today’s behaviour) when connection=%s ice=%s at re-join',
    async (conn, ice) => {
      const logs: string[] = []
      const voiceHandler = handlerSpies()
      const { host, peerJoined, peerLeft } = createHost(logs, voiceHandler)
      const connect = vi.spyOn(host, 'connectClientInner').mockResolvedValue(undefined)
      const stale = fakeSession(conn, ice)
      host.sessions.set('client-1', stale)

      peerLeft('client-1')
      peerJoined('client-1')
      await vi.waitFor(() => expect(connect).toHaveBeenCalledTimes(1))

      expect(stale.pc.close).toHaveBeenCalledTimes(1)
      expect(host.sessions.get('client-1')).not.toBe(stale)
      expect(voiceHandler.onPeerDisconnected).toHaveBeenCalledTimes(1)
      expect(logs.some((l) => l.includes('re-attached signaling'))).toBe(false)
      expect(logs).toContain('[voice client-1] peer re-joined — replacing stale session')
    },
  )

  it('replaces a connected peer that hung up', async () => {
    const logs: string[] = []
    const { host, peerJoined } = createHost(logs)
    const connect = vi.spyOn(host, 'connectClientInner').mockResolvedValue(undefined)
    const stale = fakeSession('connected')
    stale.clientHangup = true
    host.sessions.set('client-1', stale)

    peerJoined('client-1')
    await vi.waitFor(() => expect(connect).toHaveBeenCalledTimes(1))
    expect(stale.pc.close).toHaveBeenCalledTimes(1)
  })

  it('a different peerId is connected as a new peer and leaves the kept peer alone', async () => {
    const logs: string[] = []
    const { host, peerJoined, peerLeft } = createHost(logs)
    const connect = vi.spyOn(host, 'connectClientInner').mockResolvedValue(undefined)
    const kept = fakeSession('connected')
    host.sessions.set('client-1', kept)

    peerLeft('client-1')
    peerJoined('client-2')
    await vi.waitFor(() => expect(connect).toHaveBeenCalledTimes(1))
    expect(connect.mock.calls[0]?.[0]).toBe('client-2')
    expect(host.sessions.get('client-1')).toBe(kept)
    expect(kept.signalingLeft).toBe(true)
    expect(kept.pc.close).not.toHaveBeenCalled()
  })
})
