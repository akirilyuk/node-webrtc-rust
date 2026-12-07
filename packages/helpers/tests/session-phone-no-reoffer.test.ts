/**
 * A phone (SIP) leg cannot accept a re-offer (the gateway ends the call on one), so the host
 * never re-offers a `phone` peer after a transport loss. The transport-disconnect grace bounds
 * recovery instead; browser peers are re-offered as before.
 */
import { afterEach, describe, expect, it, vi } from 'vitest'

import type { ParticipantKind } from '@node-webrtc-rust/signaling'

import { VoiceAgentSessionHost } from '../src/voice-agent-session-host.js'
import type { VoiceSessionHandler } from '../src/voice-session-handler.js'

const REOFFER_AFTER_MS = 3_000
const GRACE_MS = 10_000

type FakeSession = {
  pc: { connectionState: string; iceConnectionState: string; close: ReturnType<typeof vi.fn> }
  controlChannel: { readyState: string; send: ReturnType<typeof vi.fn> }
  budgetLease: string
  peerTransportReadyNotified: boolean
  peerConnectedNotified: boolean
  peerSignalingJoined: boolean
  pendingIce: never[]
  participantKind?: ParticipantKind
  transportDisconnectTimer?: ReturnType<typeof setTimeout>
}

type HostAccess = VoiceAgentSessionHost & {
  sessions: Map<string, FakeSession>
  connectClientInner: (peerId: string, opts?: { reoffer?: boolean }) => Promise<void>
  scheduleTransportDisconnect: (peerId: string, session: FakeSession) => void
  noteTransportRestored: (
    peerId: string,
    session: FakeSession,
    via: 'ice-restart' | 'rejoin',
  ) => void
}

function fakeSession(kind: ParticipantKind | undefined): FakeSession {
  return {
    pc: { connectionState: 'connected', iceConnectionState: 'disconnected', close: vi.fn() },
    controlChannel: { readyState: 'open', send: vi.fn() },
    budgetLease: 'lease-test',
    peerTransportReadyNotified: true,
    peerConnectedNotified: true,
    peerSignalingJoined: true,
    pendingIce: [],
    ...(kind ? { participantKind: kind } : {}),
  }
}

function setup(kind: ParticipantKind | undefined) {
  const logs: string[] = []
  const voiceHandler = {
    onPeerTransportReady: vi.fn(),
    onPeerConnected: vi.fn(),
    onPeerDisconnected: vi.fn(),
    onPeerSignalingLost: vi.fn(),
  } satisfies VoiceSessionHandler
  const signaling = { room: 'r', on: vi.fn(), sendOffer: vi.fn(), sendIceCandidate: vi.fn() }
  const host = new VoiceAgentSessionHost(signaling as never, [], {
    voiceConfig: { stt: { provider: 'mock' }, tts: { provider: 'mock' } } as never,
    sessionMode: 'data-only',
    voiceHandler,
    transportDisconnectGraceMs: GRACE_MS,
    transportReofferAfterMs: REOFFER_AFTER_MS,
    log: (m) => logs.push(m),
    sessionBudget: {
      tryAcquire: () => 'lease-test',
      release: () => undefined,
      snapshot: () => ({ active: 0, max: 0, available: 0, rejectedTotal: 0 }),
    },
  }) as unknown as HostAccess
  const connect = vi.spyOn(host, 'connectClientInner').mockResolvedValue(undefined)
  const session = fakeSession(kind)
  host.sessions.set('client-1', session)
  return { host, session, signaling, connect, voiceHandler, logs }
}

describe('transport-loss re-offer skips phone peers', () => {
  afterEach(() => {
    vi.useRealTimers()
    vi.restoreAllMocks()
  })

  it('phone peer with ICE disconnected past transportReofferAfterMs: no re-offer', async () => {
    vi.useFakeTimers()
    const { host, session, signaling, connect, logs } = setup('phone')
    host.scheduleTransportDisconnect('client-1', session)

    await vi.advanceTimersByTimeAsync(REOFFER_AFTER_MS + 1)

    expect(connect).not.toHaveBeenCalled()
    expect(signaling.sendOffer).not.toHaveBeenCalled()
    expect(session.pc.close).not.toHaveBeenCalled()
    expect(host.sessions.get('client-1')).toBe(session)
    expect(logs).toContain(
      `[data client-1] transport down — not re-offering a phone peer (waiting up to ${GRACE_MS}ms for ICE to recover)`,
    )
  })

  it('phone peer whose ICE recovers before the grace is kept, no handlers', async () => {
    vi.useFakeTimers()
    const { host, session, connect, voiceHandler } = setup('phone')
    host.scheduleTransportDisconnect('client-1', session)

    await vi.advanceTimersByTimeAsync(5_000)
    session.pc.iceConnectionState = 'connected'
    host.noteTransportRestored('client-1', session, 'ice-restart')
    await vi.advanceTimersByTimeAsync(60_000)

    expect(host.sessions.get('client-1')).toBe(session)
    expect(session.pc.close).not.toHaveBeenCalled()
    expect(connect).not.toHaveBeenCalled()
    for (const spy of Object.values(voiceHandler)) expect(spy).not.toHaveBeenCalled()
  })

  it('phone peer whose ICE stays down is torn down once when the grace expires', async () => {
    vi.useFakeTimers()
    const { host, session, connect, voiceHandler } = setup('phone')
    host.scheduleTransportDisconnect('client-1', session)

    await vi.advanceTimersByTimeAsync(GRACE_MS - 1)
    expect(session.pc.close).not.toHaveBeenCalled()
    await vi.advanceTimersByTimeAsync(1)
    await vi.advanceTimersByTimeAsync(0)

    expect(session.pc.close).toHaveBeenCalledTimes(1)
    expect(host.sessions.has('client-1')).toBe(false)
    expect(voiceHandler.onPeerDisconnected).toHaveBeenCalledTimes(1)
    expect(voiceHandler.onPeerDisconnected.mock.calls[0]?.[1]).toBe('transport')
    await vi.advanceTimersByTimeAsync(60_000)
    expect(voiceHandler.onPeerDisconnected).toHaveBeenCalledTimes(1)
    expect(connect).not.toHaveBeenCalled()
  })

  it.each<[string, ParticipantKind | undefined]>([
    ['browser', 'browser'],
    ['no kind (older server)', undefined],
  ])('%s peer is re-offered as before', async (_label, kind) => {
    vi.useFakeTimers()
    const { host, session, connect } = setup(kind)
    host.scheduleTransportDisconnect('client-1', session)

    await vi.advanceTimersByTimeAsync(REOFFER_AFTER_MS + 1)

    expect(session.pc.close).toHaveBeenCalledTimes(1)
    expect(connect).toHaveBeenCalledTimes(1)
    expect(connect.mock.calls[0]?.[1]).toEqual({ reoffer: true })
  })
})
