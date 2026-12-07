/**
 * Same-peerId re-join: the host keeps a peer only on an opt-in signaling resume (`resume: true`
 * from a `phone` participant) while its transport is up, and replaces it as before in every
 * other case (a browser re-joins with a new PC and waits for a fresh offer). Real-PC coverage
 * lives in `session-host-signaling-rejoin.integration.test.ts`.
 */
import { afterEach, describe, expect, it, vi } from 'vitest'

import type { PeerJoinedInfo } from '@node-webrtc-rust/signaling'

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
  closingLocally?: boolean
  transportDisconnectTimer?: ReturnType<typeof setTimeout>
  transportDownSince?: number
}

type HostAccess = VoiceAgentSessionHost & {
  sessions: Map<string, FakeSession>
  connectClientInner: (peerId: string) => Promise<void>
  closeClientInner: (peerId: string) => Promise<unknown>
}

const PHONE_RESUME: PeerJoinedInfo = { participantKind: 'phone', resume: true }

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
    transportReofferAfterMs: 0,
    log: (m) => logs.push(m),
    sessionBudget: {
      tryAcquire: () => 'lease-test',
      release: () => undefined,
      snapshot: () => ({ active: 0, max: 0, available: 0, rejectedTotal: 0 }),
    },
  }) as unknown as HostAccess
  const peerJoined = (peerId: string, info?: PeerJoinedInfo) =>
    (handlers.get('peer-joined') as (peerId: string, info?: PeerJoinedInfo) => void)(peerId, info)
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

const KEPT = 're-attached, keeping peer connection'

describe('same-peerId re-join keeps the peer only on an opt-in phone resume', () => {
  afterEach(() => {
    vi.useRealTimers()
    vi.restoreAllMocks()
  })

  it('resume + phone + connected: peer-left then peer-joined back to back keeps the peer (no offer, no handlers)', async () => {
    const logs: string[] = []
    const voiceHandler = handlerSpies()
    const { host, peerJoined, peerLeft, signaling } = createHost(logs, voiceHandler)
    const connect = vi.spyOn(host, 'connectClientInner').mockResolvedValue(undefined)
    const close = vi.spyOn(host, 'closeClientInner')
    const session = fakeSession('connected')
    host.sessions.set('client-1', session)

    peerLeft('client-1')
    peerJoined('client-1', PHONE_RESUME)
    await vi.waitFor(() => expect(logs.some((l) => l.includes(KEPT))).toBe(true))

    expect(host.sessions.get('client-1')).toBe(session)
    expect(session.signalingLeft).toBe(false)
    expect(session.pc.close).not.toHaveBeenCalled()
    expect(close).not.toHaveBeenCalled()
    expect(connect).not.toHaveBeenCalled()
    expect(signaling.sendOffer).not.toHaveBeenCalled()
    for (const spy of Object.values(voiceHandler)) expect(spy).not.toHaveBeenCalled()
    expect(logs).toContain(
      '[data client-1] peer resumed signaling with transport up (ice=connected) — re-attached, keeping peer connection (signaling had left)',
    )
  })

  it('resume + phone without a prior peer-left (stale socket replaced) also keeps the peer', async () => {
    const logs: string[] = []
    const { host, peerJoined } = createHost(logs)
    const connect = vi.spyOn(host, 'connectClientInner').mockResolvedValue(undefined)
    const session = fakeSession('connected', 'completed')
    host.sessions.set('client-1', session)

    peerJoined('client-1', PHONE_RESUME)
    await vi.waitFor(() =>
      expect(logs.some((l) => l.includes('signaling was still joined'))).toBe(true),
    )
    expect(host.sessions.get('client-1')).toBe(session)
    expect(connect).not.toHaveBeenCalled()
  })

  it('resume + phone + ICE disconnected keeps the peer and leaves the transport-loss timer armed', async () => {
    const logs: string[] = []
    const { host, peerJoined, peerLeft } = createHost(logs)
    const connect = vi.spyOn(host, 'connectClientInner').mockResolvedValue(undefined)
    const session = fakeSession('connected', 'disconnected')
    const timer = setTimeout(() => undefined, 60_000)
    session.transportDisconnectTimer = timer
    host.sessions.set('client-1', session)

    peerLeft('client-1')
    peerJoined('client-1', PHONE_RESUME)
    await vi.waitFor(() => expect(logs.some((l) => l.includes(KEPT))).toBe(true))
    expect(host.sessions.get('client-1')).toBe(session)
    expect(session.transportDisconnectTimer).toBe(timer)
    expect(connect).not.toHaveBeenCalled()
    clearTimeout(timer)
  })

  it.each<[string, PeerJoinedInfo | undefined, string, string]>([
    ['no resume (browser re-joins with a new PC)', undefined, 'connected', 'connected'],
    ['no resume, phone kind', { participantKind: 'phone' }, 'connected', 'connected'],
    [
      'resume from a browser kind',
      { participantKind: 'browser', resume: true },
      'connected',
      'connected',
    ],
    ['resume without a kind (older server)', { resume: true }, 'connected', 'connected'],
    ['resume + phone, PC failed', PHONE_RESUME, 'failed', 'failed'],
    ['resume + phone, PC disconnected', PHONE_RESUME, 'disconnected', 'disconnected'],
    ['resume + phone, PC closed', PHONE_RESUME, 'closed', 'closed'],
    ['resume + phone, PC still connecting', PHONE_RESUME, 'connecting', 'checking'],
  ])('replaces the peer (today’s behaviour): %s', async (_label, info, conn, ice) => {
    const logs: string[] = []
    const voiceHandler = handlerSpies()
    const { host, peerJoined, peerLeft } = createHost(logs, voiceHandler)
    const connect = vi.spyOn(host, 'connectClientInner').mockResolvedValue(undefined)
    const stale = fakeSession(conn, ice)
    host.sessions.set('client-1', stale)

    peerLeft('client-1')
    peerJoined('client-1', info)
    await vi.waitFor(() => expect(connect).toHaveBeenCalledTimes(1))

    expect(stale.pc.close).toHaveBeenCalledTimes(1)
    expect(host.sessions.get('client-1')).not.toBe(stale)
    expect(voiceHandler.onPeerDisconnected).toHaveBeenCalledTimes(1)
    expect(logs.some((l) => l.includes(KEPT))).toBe(false)
    expect(logs).toContain('[voice client-1] peer re-joined — replacing stale session')
  })

  it('replaces a connected peer that hung up (resume + phone)', async () => {
    const logs: string[] = []
    const { host, peerJoined } = createHost(logs)
    const connect = vi.spyOn(host, 'connectClientInner').mockResolvedValue(undefined)
    const stale = fakeSession('connected')
    stale.clientHangup = true
    host.sessions.set('client-1', stale)

    peerJoined('client-1', PHONE_RESUME)
    await vi.waitFor(() => expect(connect).toHaveBeenCalledTimes(1))
    expect(stale.pc.close).toHaveBeenCalledTimes(1)
  })

  it('replaces a connected peer that is closing locally (resume + phone)', async () => {
    const logs: string[] = []
    const { host, peerJoined } = createHost(logs)
    const connect = vi.spyOn(host, 'connectClientInner').mockResolvedValue(undefined)
    const stale = fakeSession('connected')
    stale.closingLocally = true
    host.sessions.set('client-1', stale)

    peerJoined('client-1', PHONE_RESUME)
    await vi.waitFor(() => expect(connect).toHaveBeenCalledTimes(1))
    expect(stale.pc.close).toHaveBeenCalledTimes(1)
    expect(logs.some((l) => l.includes(KEPT))).toBe(false)
  })

  it('a different peerId is connected as a new peer and leaves the kept peer alone', async () => {
    const logs: string[] = []
    const { host, peerJoined, peerLeft } = createHost(logs)
    const connect = vi.spyOn(host, 'connectClientInner').mockResolvedValue(undefined)
    const kept = fakeSession('connected')
    host.sessions.set('client-1', kept)

    peerLeft('client-1')
    peerJoined('client-2', PHONE_RESUME)
    await vi.waitFor(() => expect(connect).toHaveBeenCalledTimes(1))
    expect(connect.mock.calls[0]?.[0]).toBe('client-2')
    expect(host.sessions.get('client-1')).toBe(kept)
    expect(kept.signalingLeft).toBe(true)
    expect(kept.pc.close).not.toHaveBeenCalled()
  })
})
