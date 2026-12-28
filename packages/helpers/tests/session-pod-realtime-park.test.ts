/**
 * SessionPod keeps a slot open while its host waits for a dropped speech-to-speech caller. Real
 * pod, host and signaling server; only the SDK agent is a fake.
 */
import { SignalingClient, SignalingServer } from '@node-webrtc-rust/signaling'
import { afterEach, describe, expect, it, vi } from 'vitest'

// Hoisted: `vi.mock` runs before the module body.
const { FakeAgent, created } = vi.hoisted(() => {
  const created: FakeAgent[] = []
  class FakeAgent {
    private running = false
    private closedListeners = new Set<() => void>()
    attach = vi.fn()
    start = vi.fn(async () => {
      this.running = true
    })
    stop = vi.fn(async () => {
      this.running = false
    })
    detachMedia = vi.fn()
    resume = vi.fn(async () => undefined)
    constructor() {
      created.push(this)
    }
    isRunning(): boolean {
      return this.running
    }
    on(_type: string, listener: () => void): void {
      this.closedListeners.add(listener)
    }
    off(_type: string, listener: () => void): void {
      this.closedListeners.delete(listener)
    }
    vendorCloses(): void {
      this.running = false
      for (const listener of [...this.closedListeners]) listener()
    }
  }
  return { FakeAgent, created }
})
type FakeAgent = InstanceType<typeof FakeAgent>

vi.mock('@node-webrtc-rust/sdk/voice', async (importOriginal) => ({
  ...(await importOriginal<object>()),
  RealtimeVoiceAgent: FakeAgent,
}))

import {
  SessionPod,
  type SessionPodChangeEvent,
  type SessionPodOptions,
} from '../src/session-pod.js'
import type { VoiceAgentSessionHost } from '../src/voice-agent-session-host.js'

const SESSION = 'sess-1'
const PEER = 'client-a'
const REJOIN_MS = 200
const TRANSPORT_MS = 1_000
/** Transport grace + rejoin grace, counted from the loss. */
const WINDOW_MS = TRANSPORT_MS + REJOIN_MS

interface Session {
  pc: { closeAsync: () => Promise<unknown> }
  realtimeAgent?: unknown
  peerTransportReadyNotified: boolean
  transportDownSince?: number
}
type HostAccess = VoiceAgentSessionHost & {
  sessions: Map<string, Session>
  parkedRealtime: Map<string, unknown>
  startAgentSession: (peerId: string, inbound: Promise<unknown>) => Promise<void>
  maybeReofferAfterTransportLoss: (peerId: string, session: Session) => void
}
type PodAccess = SessionPod & { slots: Map<string, { host: HostAccess }> }

const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms))

describe('SessionPod: slot of a dropped speech-to-speech caller', () => {
  const cleanups: Array<() => unknown> = []

  afterEach(async () => {
    for (const fn of cleanups.splice(0).reverse()) await fn()
    created.length = 0
    vi.restoreAllMocks()
  })

  async function setup(overrides: Partial<SessionPodOptions> = {}) {
    const server = new SignalingServer({ port: 0, pingIntervalMs: 0, protectPeerIds: true })
    await server.listen(0, '127.0.0.1')
    const url = `ws://127.0.0.1:${server.port}`
    const destroyed: SessionPodChangeEvent[] = []
    const pod = new SessionPod(server, {
      signalingUrl: url,
      iceServers: [],
      realtimeConfig: { provider: 'mock' },
      rejoinGraceMs: REJOIN_MS,
      neverConnectedRejoinGraceMs: REJOIN_MS,
      preparedSessionJoinGraceMs: 60_000,
      transportDisconnectGraceMs: TRANSPORT_MS,
      onSessionChange: (event) => {
        if (event.action === 'destroyed') destroyed.push(event)
      },
      log: () => undefined,
      ...overrides,
    }) as PodAccess
    cleanups.push(() => pod.close())
    await pod.ensureSession(SESSION)
    const { host } = pod.slots.get(SESSION)!

    const join = async (): Promise<SignalingClient> => {
      const client = new SignalingClient({
        url,
        room: SESSION,
        peerId: PEER,
        peerKey: 'key-of-client-a-0123456789',
      })
      cleanups.push(() => client.disconnect())
      const offered = new Promise((resolve) => client.once('offer', resolve))
      await client.connect()
      await offered
      return client
    }
    return { pod, host, destroyed, join }
  }

  /** Started agent, transport lost, and signaling lost while the re-offer closes the old peer. */
  async function dropDuringReoffer(overrides: Partial<SessionPodOptions> = {}) {
    const ctx = await setup(overrides)
    const { host, join } = ctx
    const client = await join()
    await host.startAgentSession(PEER, Promise.resolve({ kind: 'audio' }))
    const agent = created[0]!
    const lost = host.sessions.get(PEER)!
    lost.peerTransportReadyNotified = true
    const closeAsync = lost.pc.closeAsync.bind(lost.pc)
    vi.spyOn(lost.pc, 'closeAsync').mockImplementation(async () => {
      await sleep(100)
      return closeAsync()
    })
    const lostAt = Date.now()
    lost.transportDownSince = lostAt
    host.maybeReofferAfterTransportLoss(PEER, lost)
    await vi.waitFor(() => expect(host.parkedRealtime.size).toBe(1), { interval: 5 })
    client.disconnect()
    await vi.waitFor(() => expect(host.activeClientCount).toBe(0), { interval: 5, timeout: 5_000 })
    expect(host.parkedRealtime.size).toBe(1)
    return { ...ctx, agent, lostAt }
  }

  it('signaling lost during the re-offer: a rejoin late in the window resumes the same agent', async () => {
    const { pod, host, destroyed, join, agent, lostAt } = await dropDuringReoffer()
    // Well past the rejoin grace that started when the last client left.
    await sleep(lostAt + WINDOW_MS - 300 - Date.now())
    expect(destroyed).toHaveLength(0)
    expect(pod.slots.get(SESSION)?.host).toBe(host)
    expect(agent.stop).not.toHaveBeenCalled()

    await join()
    await host.startAgentSession(PEER, Promise.resolve({ kind: 'audio' }))
    expect(created).toHaveLength(1)
    expect(agent.resume).toHaveBeenCalledTimes(1)
    // The rejoin cancelled the teardown.
    await sleep(600)
    expect(destroyed).toHaveLength(0)
    expect(agent.stop).not.toHaveBeenCalled()
  })

  it('no rejoin: the slot closes once, right after the window, and the agent stops once', async () => {
    const { pod, destroyed, agent, lostAt } = await dropDuringReoffer()
    // Repeated arms do not extend the window.
    const arm = pod as unknown as { scheduleIdleTeardown: (id: string) => void }
    for (let n = 0; n < 5; n += 1) {
      arm.scheduleIdleTeardown(SESSION)
      await sleep(50)
    }
    await vi.waitFor(() => expect(destroyed).toHaveLength(1), { timeout: 5_000, interval: 5 })
    const closedAfter = Date.now() - lostAt
    expect(closedAfter).toBeGreaterThanOrEqual(WINDOW_MS)
    // Another rejoin grace on top would end later than this.
    expect(closedAfter).toBeLessThan(WINDOW_MS + REJOIN_MS)
    await sleep(REJOIN_MS + 50)
    expect(destroyed).toHaveLength(1)
    expect(agent.stop).toHaveBeenCalledTimes(1)
    expect(pod.activeSessionCount).toBe(0)
  })

  it('a longer never-connected grace does not keep the slot after the window', async () => {
    const { destroyed, agent, lostAt } = await dropDuringReoffer({
      neverConnectedRejoinGraceMs: 60_000,
    })
    await vi.waitFor(() => expect(destroyed).toHaveLength(1), { timeout: 5_000, interval: 5 })
    const closedAfter = Date.now() - lostAt
    expect(closedAfter).toBeGreaterThanOrEqual(WINDOW_MS)
    expect(closedAfter).toBeLessThan(WINDOW_MS + REJOIN_MS)
    expect(agent.stop).toHaveBeenCalledTimes(1)
  })

  it('the provider ends the kept session within the rejoin grace: the grace still runs', async () => {
    const { host, destroyed, agent } = await dropDuringReoffer()
    const idleAt = Date.now()
    agent.vendorCloses()
    expect(host.parkedRealtime.size).toBe(0)
    await vi.waitFor(() => expect(destroyed).toHaveLength(1), { interval: 5, timeout: 5_000 })
    expect(Date.now() - idleAt).toBeGreaterThanOrEqual(REJOIN_MS - 20)
    expect(agent.stop).toHaveBeenCalledTimes(1)
  })

  it('the provider ends the kept session: the slot does not wait for the rest of the window', async () => {
    const { destroyed, agent, lostAt } = await dropDuringReoffer()
    await sleep(REJOIN_MS + 100)
    expect(destroyed).toHaveLength(0)
    agent.vendorCloses()
    await vi.waitFor(() => expect(destroyed).toHaveLength(1), { interval: 5 })
    expect(Date.now() - lostAt).toBeLessThan(WINDOW_MS)
    expect(agent.stop).toHaveBeenCalledTimes(1)
  })

  it('disconnectPeer while the slot waits closes it with the given reason', async () => {
    const { pod, destroyed, agent, lostAt } = await dropDuringReoffer()
    await sleep(REJOIN_MS + 100)
    expect(destroyed).toHaveLength(0)
    await pod.disconnectPeer(SESSION, PEER, 'kicked')
    await vi.waitFor(() => expect(destroyed).toHaveLength(1), { interval: 5 })
    expect(destroyed[0]!.endReason).toBe('kicked')
    expect(Date.now() - lostAt).toBeLessThan(WINDOW_MS)
    expect(agent.stop).toHaveBeenCalledTimes(1)
  })

  it.each<[string, Partial<SessionPodOptions>]>([
    ['pipeline', { realtimeConfig: undefined, voiceConfig: {} as never }],
    [
      'data-only',
      { realtimeConfig: undefined, voiceConfig: {} as never, sessionMode: 'data-only' },
    ],
    ['speech-to-speech, agent not started', {}],
  ])('%s slot without a kept agent closes after the rejoin grace alone', async (_name, options) => {
    const { host, destroyed, join } = await setup(options)
    const client = await join()
    client.disconnect()
    await vi.waitFor(() => expect(host.activeClientCount).toBe(0), { interval: 5, timeout: 5_000 })
    const idleAt = Date.now()
    await vi.waitFor(() => expect(destroyed).toHaveLength(1), { interval: 5, timeout: 5_000 })
    const closedAfter = Date.now() - idleAt
    expect(closedAfter).toBeGreaterThanOrEqual(REJOIN_MS - 20)
    // The pod looks for the last client every 25 ms.
    expect(closedAfter).toBeLessThan(REJOIN_MS + 150)
    expect(host.parkedRealtime.size).toBe(0)
  })

  it.each([
    ['teardownSession', (pod: SessionPod) => pod.teardownSession(SESSION, 'ended')],
    ['pod close', (pod: SessionPod) => pod.close()],
  ])('%s while the agent is kept closes at once', async (_name, end) => {
    const { pod, destroyed, agent, lostAt } = await dropDuringReoffer()
    await end(pod)
    expect(Date.now() - lostAt).toBeLessThan(WINDOW_MS)
    expect(destroyed).toHaveLength(1)
    expect(agent.stop).toHaveBeenCalledTimes(1)
  })
})
