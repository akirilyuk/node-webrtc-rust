/**
 * A teardown that arrives while `VoiceAgent.start` is still running waits for start to settle
 * (bounded by `AGENT_START_SETTLE_TIMEOUT_MS`), then stops normally. Before the fix `stop` ran at
 * once, failed with "voice agent not running", and the host quarantined the lease and demanded a
 * pod recycle. Only a stop that fails, or a start that hangs past its bound, still quarantines.
 *
 * The agent fake keeps the real contract: `stop` rejects unless `start` has completed.
 */
import { EventEmitter } from 'node:events'
import { afterEach, describe, expect, it, vi } from 'vitest'

import {
  AGENT_START_SETTLE_TIMEOUT_MS,
  PEER_NATIVE_CLOSE_TIMEOUT_MS,
  VoiceAgentSessionHost,
} from '../src/voice-agent-session-host.js'
import type { PeerDisconnectReason } from '../src/voice-session-handler.js'

class FakeSignaling extends EventEmitter {
  room = 'test-room'
  sendIceCandidate = vi.fn()
  sendOffer = vi.fn()
}

type Access = VoiceAgentSessionHost & {
  sessions: Map<string, unknown>
  quarantinedLeases: Set<string>
}

function createFakeAgent(startImpl: () => Promise<void>) {
  const state = { running: false, stopCalls: 0 }
  const agent = {
    attach: vi.fn(async () => undefined),
    start: vi.fn(async () => {
      await startImpl()
      state.running = true
    }),
    stop: vi.fn(async () => {
      state.stopCalls += 1
      if (!state.running) throw new Error('voice agent not running')
      state.running = false
    }),
    sendTextToTTS: vi.fn(async () => undefined),
    on: vi.fn(() => () => undefined),
    speechEvents: async function* () {
      /* empty */
    },
  }
  return { agent, state }
}

function setup(startImpl: () => Promise<void>, opts: { startCalled?: boolean } = {}) {
  const release = vi.fn()
  const reasons: PeerDisconnectReason[] = []
  const host = new VoiceAgentSessionHost(new FakeSignaling() as never, [], {
    voiceConfig: { stt: { provider: 'mock' }, tts: { provider: 'mock' } } as never,
    voiceHandler: {
      onPeerDisconnected: (_ctx, reason) => {
        reasons.push(reason)
      },
    },
    sessionBudget: {
      tryAcquire: () => 'lease-1',
      release,
      snapshot: () => ({ active: 1, max: 1, available: 0, rejectedTotal: 0 }),
    } as never,
  }) as unknown as Access
  const { agent, state } = createFakeAgent(startImpl)
  // Mirrors startAgentSession: the settle promise exists once `agent.start` has been called.
  const startCall = opts.startCalled === false ? undefined : agent.start()
  host.sessions.set('client-1', {
    clientHangup: true,
    pc: { connectionState: 'connected', close: vi.fn(), closeAsync: vi.fn(async () => undefined) },
    controlChannel: { readyState: 'open', send: vi.fn() },
    agent,
    budgetLease: 'lease-1',
    agentStarted: false,
    agentStartInProgress: true,
    agentStartSettled: startCall?.then(
      () => 'ok' as const,
      () => 'failed' as const,
    ),
    peerTransportReadyNotified: true,
    peerConnectedNotified: false,
    peerSignalingJoined: true,
    remoteDescriptionSet: true,
    offerSent: true,
    pendingAnswer: null,
    pendingIce: [],
  })
  return { host, release, reasons, agent, state }
}

describe('teardown while VoiceAgent.start is in flight', () => {
  afterEach(() => {
    vi.useRealTimers()
  })

  it('waits for start, stops normally, releases the lease without quarantine', async () => {
    let finishStart!: () => void
    const { host, release, reasons, agent, state } = setup(
      () =>
        new Promise<void>((resolve) => {
          finishStart = resolve
        }),
    )

    const closing = host.disconnectPeer('client-1')
    // The end reason is registered at the decision, while start is still pending.
    await vi.waitFor(() => expect(reasons).toEqual(['hangup']))
    await new Promise((resolve) => setTimeout(resolve, 100))
    expect(agent.stop).not.toHaveBeenCalled()
    expect(release).not.toHaveBeenCalled()

    finishStart()
    const outcome = await closing
    expect(outcome).toMatchObject({ status: 'closed', pc: 'ok', agent: 'ok' })
    expect(state.running).toBe(false)
    expect(agent.stop).toHaveBeenCalledTimes(1)
    expect(release).toHaveBeenCalledWith('lease-1')
    expect(host.quarantinedCount).toBe(0)
    expect(host.isRecycleRequired).toBe(false)
  })

  it('counts a start that failed as a clean release (nothing to stop)', async () => {
    let failStart!: (error: Error) => void
    const { host, release, agent } = setup(
      () =>
        new Promise<void>((_, reject) => {
          failStart = reject
        }),
    )

    const closing = host.disconnectPeer('client-1')
    await new Promise((resolve) => setTimeout(resolve, 50))
    failStart(new Error('stt model failed to load'))
    const outcome = await closing
    expect(outcome).toMatchObject({ status: 'closed', pc: 'ok', agent: 'ok' })
    expect(agent.stop).not.toHaveBeenCalled()
    expect(release).toHaveBeenCalledWith('lease-1')
    expect(host.quarantinedCount).toBe(0)
  })

  it('a start still queued behind the mic track (never called) is a clean release', async () => {
    const { host, release, agent } = setup(async () => undefined, { startCalled: false })
    const outcome = await host.disconnectPeer('client-1')
    expect(outcome).toMatchObject({ status: 'closed', pc: 'ok', agent: 'ok' })
    expect(agent.stop).not.toHaveBeenCalled()
    expect(release).toHaveBeenCalledWith('lease-1')
    expect(host.quarantinedCount).toBe(0)
  })

  it('a start that hangs past its bound still quarantines, and a late start clears it', async () => {
    vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] })
    let finishStart!: () => void
    const { host, release, agent, state } = setup(
      () =>
        new Promise<void>((resolve) => {
          finishStart = resolve
        }),
    )

    const closing = host.disconnectPeer('client-1')
    await vi.advanceTimersByTimeAsync(AGENT_START_SETTLE_TIMEOUT_MS - 1)
    expect(host.quarantinedCount).toBe(0)
    await vi.advanceTimersByTimeAsync(2)
    const outcome = await closing
    expect(outcome).toMatchObject({ status: 'timed_out', agent: 'timed_out' })
    expect(host.quarantinedCount).toBe(1)
    expect(host.isRecycleRequired).toBe(true)
    expect(release).not.toHaveBeenCalled()
    expect(agent.stop).not.toHaveBeenCalled()

    // The start finally settles: the late observer stops the agent and frees the lease.
    finishStart()
    await vi.waitFor(() => expect(host.quarantinedCount).toBe(0))
    expect(state.running).toBe(false)
    expect(release).toHaveBeenCalledWith('lease-1')
  })

  it('a stop that itself fails after start still quarantines', async () => {
    let finishStart!: () => void
    const { host, release, agent } = setup(
      () =>
        new Promise<void>((resolve) => {
          finishStart = resolve
        }),
    )
    agent.stop.mockRejectedValueOnce(new Error('tts shutdown unhealthy'))
    const closing = host.disconnectPeer('client-1')
    await new Promise((resolve) => setTimeout(resolve, 50))
    finishStart()
    const outcome = await closing
    expect(outcome).toMatchObject({ status: 'failed', agent: 'failed' })
    expect(host.quarantinedCount).toBe(1)
    expect(release).not.toHaveBeenCalled()
  })

  it('keeps the start bound from being lowered silently', () => {
    expect(AGENT_START_SETTLE_TIMEOUT_MS).toBeGreaterThanOrEqual(PEER_NATIVE_CLOSE_TIMEOUT_MS)
    expect(AGENT_START_SETTLE_TIMEOUT_MS).toBeGreaterThanOrEqual(30_000)
  })
})
