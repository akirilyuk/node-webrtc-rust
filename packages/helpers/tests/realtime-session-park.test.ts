/**
 * Realtime mode across a lost connection: who owns the running agent, and that every end path stops
 * it exactly once. The SDK agent is a fake; peer connections are the real class without a remote.
 */
import { EventEmitter } from 'node:events'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

// Hoisted: `vi.mock` runs before the module body.
const { FakeAgent, created } = vi.hoisted(() => {
  const created: FakeAgent[] = []
  class FakeAgent {
    running = false
    detached = false
    private closedListeners = new Set<() => void>()
    attach = vi.fn()
    start = vi.fn(async () => {
      this.running = true
    })
    stop = vi.fn(async () => {
      this.running = false
    })
    detachMedia = vi.fn(() => {
      this.detached = true
    })
    resume = vi.fn(async (_options: Record<string, unknown>) => {
      this.detached = false
    })
    events = vi.fn(() => ({ next: () => new Promise(() => undefined) }))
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

import type { PeerJoinedInfo } from '@node-webrtc-rust/signaling'
import {
  DEFAULT_ANSWER_TIMEOUT_MS,
  DEFAULT_TRANSPORT_REOFFER_AFTER_MS,
  REOFFER_LATE_ANSWER_MS,
  VoiceAgentSessionHost,
  type VoiceAgentSessionHostOptions,
} from '../src/voice-agent-session-host.js'

const PEER = 'client-a'
const PARK_MS = 5_000

interface Session {
  pc: { connectionState: string; iceConnectionState: string }
  agentStarted: boolean
  realtimeAgent?: unknown
  answerMode?: boolean
  clientHangup?: boolean
  transportDownSince?: number
  adoptedParkDeadline?: number
}

type Access = VoiceAgentSessionHost & {
  sessions: Map<string, Session>
  parkedRealtime: Map<string, unknown>
  startAgentSession: (peerId: string, inbound: Promise<unknown>) => Promise<void>
  voidCloseClient: (peerId: string, session: Session, opts?: { park?: boolean }) => void
  expireConnectPhase: (peerId: string, s: Session, phase: string, ms: number) => void
  maybeReofferAfterTransportLoss: (peerId: string, session: Session) => void
  enqueuePeerOp: (peerId: string, op: () => Promise<unknown>) => Promise<unknown>
}

class FakeSignaling extends EventEmitter {
  room = 'sess-1'
  sendIceCandidate = vi.fn()
  sendOffer = vi.fn()
}

describe('VoiceAgentSessionHost: speech-to-speech across a reconnect', () => {
  let signaling: FakeSignaling
  const hosts: Access[] = []

  beforeEach(() => {
    created.length = 0
    signaling = new FakeSignaling()
  })
  afterEach(async () => {
    vi.useRealTimers()
    for (const host of hosts.splice(0)) await host.close()
    vi.restoreAllMocks()
  })

  function makeHost(options: Partial<VoiceAgentSessionHostOptions> = {}) {
    const host = new VoiceAgentSessionHost(signaling as never, [], {
      realtimeConfig: { provider: 'mock' },
      realtimeParkMs: PARK_MS,
      log: () => undefined,
      ...options,
    }) as unknown as Access
    hosts.push(host)
    return host
  }

  const settle = (host: Access, peerId = PEER) => host.enqueuePeerOp(peerId, async () => undefined)

  /** Signaling join up to the sent offer; the server matched the peer key unless `info` says so. */
  async function join(
    host: Access,
    peerId = PEER,
    info: PeerJoinedInfo | undefined = { peerKeyVerified: true },
  ): Promise<Session> {
    signaling.emit('peer-joined', peerId, info)
    await settle(host, peerId)
    return host.sessions.get(peerId)!
  }
  const media = (host: Access, peerId = PEER) =>
    host.startAgentSession(peerId, Promise.resolve({ kind: 'audio' }))

  async function joinAndStart(host: Access, peerId = PEER): Promise<FakeAgent> {
    await join(host, peerId)
    await media(host, peerId)
    return created.at(-1)!
  }
  async function loseConnection(host: Access, peerId = PEER): Promise<void> {
    host.voidCloseClient(peerId, host.sessions.get(peerId)!, { park: true })
    await settle(host, peerId)
  }

  it('rejoin while the old peer is up: same agent, detached first, resumed once, one event loop', async () => {
    const onRealtimeResumed = vi.fn()
    const configs = vi.fn(() => undefined)
    const host = makeHost({
      realtimeConfigForPeer: configs,
      realtimeHandler: { onRealtimeEvent: vi.fn(), onRealtimeResumed },
    })
    const agent = await joinAndStart(host)
    const oldPc = host.sessions.get(PEER)!.pc as unknown as {
      closeAsync: () => Promise<unknown>
    }
    const close = vi.spyOn(oldPc, 'closeAsync')

    const session = await join(host)
    expect(session.realtimeAgent).toBe(agent)
    expect(host.parkedRealtime.size).toBe(0)
    expect(agent.detachMedia.mock.invocationCallOrder[0]).toBeLessThan(
      close.mock.invocationCallOrder[0]!,
    )
    await media(host)

    expect(created).toHaveLength(1)
    expect(configs).toHaveBeenCalledTimes(1)
    expect(agent.start).toHaveBeenCalledTimes(1)
    expect(agent.attach).toHaveBeenCalledTimes(1)
    expect(agent.events).toHaveBeenCalledTimes(1)
    expect(agent.resume).toHaveBeenCalledTimes(1)
    expect(onRealtimeResumed.mock.calls).toEqual([[PEER, agent]])
    expect(host.isVoiceClientActive(PEER)).toBe(true)
    expect(agent.stop).not.toHaveBeenCalled()

    await host.disconnectPeer(PEER)
    expect(agent.stop).toHaveBeenCalledTimes(1)
  })

  it.each([
    ['still registered', false],
    ['parked', true],
  ])(
    'a join without a verified key gets a new session, the old one stops once (%s)',
    async (_name, parked) => {
      const host = makeHost()
      const first = await joinAndStart(host)
      if (parked) await loseConnection(host)
      const session = await join(host, PEER, { participantKind: 'browser' })
      expect(created).toHaveLength(2)
      expect(session.realtimeAgent).toBe(created[1])
      expect(first.resume).not.toHaveBeenCalled()
      expect(first.stop).toHaveBeenCalledTimes(1)
      expect(host.parkedRealtime.size).toBe(0)
    },
  )

  it('a re-offer after transport loss keeps the session without a join', async () => {
    const host = makeHost()
    const agent = await joinAndStart(host)
    host.maybeReofferAfterTransportLoss(PEER, host.sessions.get(PEER)!)
    await settle(host)
    expect(host.sessions.get(PEER)!.realtimeAgent).toBe(agent)
    await media(host)
    expect(agent.resume).toHaveBeenCalledTimes(1)
    expect(created).toHaveLength(1)
  })

  it('an unanswered re-offer does not shorten the drop window', async () => {
    const host = makeHost({ realtimeParkMs: 100, transportDisconnectGraceMs: 1_000 })
    const agent = await joinAndStart(host)
    const lost = host.sessions.get(PEER)!
    lost.transportDownSince = Date.now()
    host.maybeReofferAfterTransportLoss(PEER, lost)
    await settle(host)
    // Longer than the park time, inside grace + park time.
    await new Promise((resolve) => setTimeout(resolve, 300))
    const session = await join(host)
    expect(agent.stop).not.toHaveBeenCalled()
    expect(session.realtimeAgent).toBe(agent)
  })

  describe('a re-offer that nobody answers', () => {
    /** Transport grace + park time of these hosts, counted from the loss. */
    const WINDOW_MS = 10_000 + PARK_MS
    const LIMIT_MS = WINDOW_MS + REOFFER_LATE_ANSWER_MS

    /** Running agent, transport lost now, replacement offered. The clock is fake from the loss on. */
    async function reoffer(options: Partial<VoiceAgentSessionHostOptions> = {}) {
      const lostReasons: unknown[] = []
      const logs: string[] = []
      const host = makeHost({
        transportDisconnectGraceMs: 10_000,
        voiceHandler: { onPeerSignalingLost: (_ctx, reason) => void lostReasons.push(reason) },
        log: (line) => logs.push(line),
        ...options,
      })
      const ended = vi.fn()
      host.onRealtimeParkEnded = ended
      const agent = await joinAndStart(host)
      vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout', 'Date'] })
      const lost = host.sessions.get(PEER)!
      lost.transportDownSince = Date.now()
      host.maybeReofferAfterTransportLoss(PEER, lost)
      await settle(host)
      const session = host.sessions.get(PEER)!
      expect(session).not.toBe(lost)
      expect(session.realtimeAgent).toBe(agent)
      expect(session.adoptedParkDeadline).toBe(Date.now() + WINDOW_MS)
      const pc = session.pc as unknown as {
        setRemoteDescription: (sdp: unknown) => Promise<void>
        closeAsync: () => Promise<unknown>
      }
      vi.spyOn(pc, 'setRemoteDescription').mockResolvedValue(undefined)
      const close = vi.spyOn(pc, 'closeAsync')
      // The first entry is the lost peer.
      lostReasons.length = 0
      return { host, agent, session, pc, close, ended, lostReasons, logs }
    }
    const answer = () =>
      signaling.emit('answer', { peerId: PEER, sdp: { type: 'answer', sdp: '' } })
    const limitLines = (logs: string[]) => logs.filter((l) => l.includes('re-offer not answered'))

    it('stops the agent once, at the end of the late-answer time', async () => {
      const { host, agent, session, close, ended, lostReasons, logs } = await reoffer({
        answerTimeoutMs: 60_000,
      })
      await vi.advanceTimersByTimeAsync(LIMIT_MS - 1)
      await settle(host)
      expect(host.sessions.get(PEER)).toBe(session)
      expect(agent.stop).not.toHaveBeenCalled()

      await vi.advanceTimersByTimeAsync(1)
      await settle(host)
      expect(host.sessions.has(PEER)).toBe(false)
      expect(host.parkedRealtime.size).toBe(0)
      expect(agent.stop).toHaveBeenCalledTimes(1)
      expect(close).toHaveBeenCalledTimes(1)
      expect(lostReasons).toEqual(['answer-timeout'])
      expect(limitLines(logs)).toHaveLength(1)
      await vi.advanceTimersByTimeAsync(60_000)
      expect(ended.mock.calls).toEqual([[true]])
      expect(agent.stop).toHaveBeenCalledTimes(1)
    })

    it('default options: ends 23 s after the loss, before the answer timeout', async () => {
      const { host, agent, logs } = await reoffer({
        realtimeParkMs: undefined,
        transportDisconnectGraceMs: undefined,
        answerTimeoutMs: undefined,
      })
      await vi.advanceTimersByTimeAsync(23_000 - 1)
      await settle(host)
      expect(agent.stop).not.toHaveBeenCalled()
      await vi.advanceTimersByTimeAsync(1)
      await settle(host)
      expect(agent.stop).toHaveBeenCalledTimes(1)
      expect(limitLines(logs)).toHaveLength(1)
      // The offer goes out this long after the loss; the clock here starts with the offer.
      expect(23_000).toBeLessThan(DEFAULT_TRANSPORT_REOFFER_AFTER_MS + DEFAULT_ANSWER_TIMEOUT_MS)
    })

    it('answered after the window but inside the late-answer time: resumed, same agent', async () => {
      const { host, agent, session, ended } = await reoffer()
      await vi.advanceTimersByTimeAsync(LIMIT_MS - 1)
      answer()
      await vi.advanceTimersByTimeAsync(1_000)
      await settle(host)
      expect(host.sessions.get(PEER)).toBe(session)
      await media(host)
      expect(agent.resume).toHaveBeenCalledTimes(1)
      expect(agent.stop).not.toHaveBeenCalled()
      expect(ended).not.toHaveBeenCalled()
      expect(created).toHaveLength(1)
    })

    it('an answer that is still being applied at the limit keeps the peer', async () => {
      const { host, agent, session, pc } = await reoffer()
      let applied!: () => void
      vi.mocked(pc.setRemoteDescription).mockReturnValue(
        new Promise<void>((resolve) => {
          applied = resolve
        }),
      )
      await vi.advanceTimersByTimeAsync(LIMIT_MS - 1)
      answer()
      await vi.advanceTimersByTimeAsync(2)
      await settle(host)
      expect(host.sessions.get(PEER)).toBe(session)
      applied()
      await media(host)
      expect(agent.resume).toHaveBeenCalledTimes(1)
      expect(agent.stop).not.toHaveBeenCalled()
    })

    it('an answer that arrives while the close is queued wins', async () => {
      const { host, agent, session, close, ended, logs } = await reoffer()
      let release!: () => void
      const blocker = host.enqueuePeerOp(
        PEER,
        () =>
          new Promise<void>((resolve) => {
            release = resolve
          }),
      )
      const enqueue = vi.spyOn(host, 'enqueuePeerOp')
      await vi.advanceTimersByTimeAsync(LIMIT_MS)
      expect(enqueue).toHaveBeenCalledTimes(1)
      answer()
      release()
      await blocker
      await settle(host)
      expect(host.sessions.get(PEER)).toBe(session)
      expect(close).not.toHaveBeenCalled()
      expect(limitLines(logs)).toHaveLength(0)
      await media(host)
      expect(agent.resume).toHaveBeenCalledTimes(1)
      expect(agent.stop).not.toHaveBeenCalled()
      await vi.advanceTimersByTimeAsync(100)
      expect(ended).not.toHaveBeenCalled()
    })

    it.each<[string, (host: Access) => Promise<unknown>]>([
      ['disconnectPeer', (host) => host.disconnectPeer(PEER)],
      ['hangup', (host) => host.hangup(PEER)],
      ['host close', (host) => host.close()],
    ])('%s while the limit runs: one close, no timer left', async (_name, end) => {
      const { host, agent, close, ended, logs } = await reoffer()
      await vi.advanceTimersByTimeAsync(1_000)
      await end(host)
      expect(vi.getTimerCount()).toBe(0)
      await vi.advanceTimersByTimeAsync(LIMIT_MS)
      await settle(host)
      expect(close).toHaveBeenCalledTimes(1)
      expect(agent.stop).toHaveBeenCalledTimes(1)
      expect(limitLines(logs)).toHaveLength(0)
      expect(ended).not.toHaveBeenCalled()
      expect(vi.getTimerCount()).toBe(0)
    })

    it('a shorter answer timeout wins and parks the agent for the rest of the window', async () => {
      const { host, agent, close, logs } = await reoffer({ answerTimeoutMs: 2_000 })
      await vi.advanceTimersByTimeAsync(2_000)
      await settle(host)
      expect(host.parkedRealtime.size).toBe(1)
      expect(agent.stop).not.toHaveBeenCalled()
      await vi.advanceTimersByTimeAsync(LIMIT_MS)
      expect(close).toHaveBeenCalledTimes(1)
      expect(agent.stop).toHaveBeenCalledTimes(1)
      expect(limitLines(logs)).toHaveLength(0)
    })

    it('a second replacement keeps the first limit and closes once', async () => {
      const { host, agent, session, close, ended, logs } = await reoffer()
      await vi.advanceTimersByTimeAsync(5_000)
      host.maybeReofferAfterTransportLoss(PEER, session)
      await settle(host)
      const second = host.sessions.get(PEER)!
      expect(second).not.toBe(session)
      expect(second.realtimeAgent).toBe(agent)
      await vi.advanceTimersByTimeAsync(LIMIT_MS - 5_000 - 1)
      expect(host.sessions.get(PEER)).toBe(second)
      await vi.advanceTimersByTimeAsync(1)
      await settle(host)
      expect(host.sessions.has(PEER)).toBe(false)
      expect(close).toHaveBeenCalledTimes(1)
      expect(agent.stop).toHaveBeenCalledTimes(1)
      expect(limitLines(logs)).toHaveLength(1)
      await vi.advanceTimersByTimeAsync(60_000)
      expect(ended).toHaveBeenCalledTimes(1)
    })

    it('the caller joins again: only the answer timeout bounds its answer', async () => {
      const { host, agent, session } = await reoffer()
      await vi.advanceTimersByTimeAsync(WINDOW_MS - 100)
      const joined = await join(host)
      expect(joined).not.toBe(session)
      expect(joined.realtimeAgent).toBe(agent)
      vi.spyOn(
        joined.pc as unknown as { setRemoteDescription: () => Promise<void> },
        'setRemoteDescription',
      ).mockResolvedValue(undefined)
      await vi.advanceTimersByTimeAsync(20_000)
      await settle(host)
      expect(host.sessions.get(PEER)).toBe(joined)
      answer()
      await media(host)
      expect(agent.resume).toHaveBeenCalledTimes(1)
      expect(agent.stop).not.toHaveBeenCalled()
      expect(created).toHaveLength(1)
    })
  })

  it('signaling lost during the re-offer parks the agent again', async () => {
    const host = makeHost()
    const agent = await joinAndStart(host)
    const lost = host.sessions.get(PEER)!
    const pc = lost.pc as unknown as { closeAsync: () => Promise<unknown> }
    const closeAsync = pc.closeAsync.bind(pc)
    vi.spyOn(pc, 'closeAsync').mockImplementation(async () => {
      await new Promise((resolve) => setTimeout(resolve, 100))
      return closeAsync()
    })
    host.maybeReofferAfterTransportLoss(PEER, lost)
    await vi.waitFor(() => expect(host.parkedRealtime.size).toBe(1), { interval: 5 })
    signaling.emit('peer-left', PEER)
    await settle(host)
    expect(host.sessions.has(PEER)).toBe(false)
    expect(agent.stop).not.toHaveBeenCalled()
    expect(host.parkedRealtime.size).toBe(1)
  })

  it('signaling lost after a client hangup stops the agent', async () => {
    const host = makeHost()
    const agent = await joinAndStart(host)
    host.sessions.get(PEER)!.clientHangup = true
    signaling.emit('peer-left', PEER)
    await settle(host)
    expect(agent.stop).toHaveBeenCalledTimes(1)
    expect(host.parkedRealtime.size).toBe(0)
  })

  it('rejoin inside the park time continues; a parked agent is no active client', async () => {
    const host = makeHost()
    const agent = await joinAndStart(host)
    await loseConnection(host)
    expect(host.parkedRealtime.size).toBe(1)
    expect(host.activeClientCount).toBe(0)
    expect(host.isVoiceClientActive(PEER)).toBe(false)
    expect(host.getRealtimeAgent(PEER)).toBe(agent)
    await join(host)
    await media(host)
    expect(agent.resume).toHaveBeenCalledTimes(1)
    expect(created).toHaveLength(1)
  })

  it('park expiry stops the agent once; a later join gets a new one', async () => {
    const host = makeHost({ realtimeParkMs: 40 })
    const agent = await joinAndStart(host)
    await loseConnection(host)
    await vi.waitFor(() => expect(agent.stop).toHaveBeenCalledTimes(1))
    expect(host.parkedRealtime.size).toBe(0)
    await join(host)
    expect(created).toHaveLength(2)
    expect(agent.resume).not.toHaveBeenCalled()
  })

  it.each([
    ['disconnectPeer', (host: Access) => host.disconnectPeer(PEER)],
    ['hangup', (host: Access) => host.hangup(PEER)],
    ['host close', (host: Access) => host.close()],
  ])('%s stops the agent once, live or parked', async (_name, end) => {
    const live = makeHost()
    const first = await joinAndStart(live)
    await end(live)
    expect(first.stop).toHaveBeenCalledTimes(1)
    expect(first.detachMedia).not.toHaveBeenCalled()

    signaling = new FakeSignaling()
    const host = makeHost()
    const parked = await joinAndStart(host)
    await loseConnection(host)
    expect(parked.stop).not.toHaveBeenCalled()
    await end(host)
    expect(parked.stop).toHaveBeenCalledTimes(1)
    expect(host.parkedRealtime.size).toBe(0)
  })

  it('never parks a client hangup, answer mode, an agent that did not start, or parkMs 0', async () => {
    for (const change of [{ clientHangup: true }, { answerMode: true }, { agentStarted: false }]) {
      signaling = new FakeSignaling()
      const host = makeHost()
      const agent = await joinAndStart(host)
      Object.assign(host.sessions.get(PEER)!, change)
      await loseConnection(host)
      expect(host.parkedRealtime.size).toBe(0)
      expect(agent.stop).toHaveBeenCalledTimes(1)
    }
    signaling = new FakeSignaling()
    const host = makeHost({ realtimeParkMs: 0 })
    const agent = await joinAndStart(host)
    await loseConnection(host)
    expect(agent.stop).toHaveBeenCalledTimes(1)
  })

  it('vendor closed while parked: dropped, and the rejoin gets a new session', async () => {
    const host = makeHost()
    const agent = await joinAndStart(host)
    await loseConnection(host)
    agent.vendorCloses()
    expect(host.parkedRealtime.size).toBe(0)
    await join(host)
    expect(created).toHaveLength(2)
    expect(agent.stop).toHaveBeenCalledTimes(1)
  })

  it('a failed reconnect parks again, but only for the rest of the original park time', async () => {
    const host = makeHost({ realtimeParkMs: 400 })
    const agent = await joinAndStart(host)
    await loseConnection(host)
    const parkedAt = Date.now()
    await new Promise((resolve) => setTimeout(resolve, 200))
    const session = await join(host)
    host.expireConnectPhase(PEER, session, 'connect-timeout', 1)
    await settle(host)
    expect(host.parkedRealtime.size).toBe(1)
    expect(agent.stop).not.toHaveBeenCalled()
    await vi.waitFor(() => expect(agent.stop).toHaveBeenCalledTimes(1), { timeout: 2_000 })
    // A fresh park time would end at 600 ms or later.
    expect(Date.now() - parkedAt).toBeLessThan(590)
  })

  it('a failed resume stops the old agent once and keeps the peer', async () => {
    const error = vi.spyOn(console, 'error').mockImplementation(() => undefined)
    const onRealtimeResumed = vi.fn()
    const host = makeHost({ realtimeHandler: { onRealtimeResumed } })
    const agent = await joinAndStart(host)
    const session = await join(host)
    agent.resume.mockRejectedValueOnce(new Error('no inbound'))
    await media(host)
    expect(agent.stop).toHaveBeenCalledTimes(1)
    expect(host.sessions.get(PEER)).toBe(session)
    expect(onRealtimeResumed).not.toHaveBeenCalled()
    expect(error.mock.calls.flat().join(' ')).toContain('session=sess-1')
    await host.disconnectPeer(PEER)
    expect(agent.stop).toHaveBeenCalledTimes(1)
  })

  it('a failed resume reports once to onRealtimeStartFailed, with the API key redacted', async () => {
    const error = vi.spyOn(console, 'error').mockImplementation(() => undefined)
    const onRealtimeStartFailed = vi.fn()
    const apiKey = 'vendor-key-0123456789'
    const host = makeHost({
      realtimeConfig: { provider: 'mock', apiKey },
      realtimeHandler: { onRealtimeStartFailed },
    })
    const agent = await joinAndStart(host)
    // Two moves: the key has to follow the agent through the park each time.
    await loseConnection(host)
    await join(host)
    await loseConnection(host)
    await join(host)
    agent.resume.mockRejectedValueOnce(new Error(`vendor refused ${apiKey} here`))
    await media(host)
    expect(onRealtimeStartFailed).toHaveBeenCalledTimes(1)
    const [ctx, failure] = onRealtimeStartFailed.mock.calls[0]!
    expect(ctx).toMatchObject({ peerId: PEER, roomId: 'sess-1' })
    expect(failure).toEqual({ message: 'vendor refused <redacted> here' })
    expect(error.mock.calls.flat().map(String).join(' ')).not.toContain(apiKey)
    expect(agent.stop).toHaveBeenCalledTimes(1)
  })

  it('a handler that disconnects the peer on a failed resume does not stop the agent twice', async () => {
    vi.spyOn(console, 'error').mockImplementation(() => undefined)
    let closed: Promise<unknown> | undefined
    const host: Access = makeHost({
      realtimeHandler: {
        onRealtimeStartFailed: (ctx) => {
          closed = host.disconnectPeer(ctx.peerId)
        },
      },
    })
    const agent = await joinAndStart(host)
    await join(host)
    agent.resume.mockRejectedValueOnce(new Error('no inbound'))
    await media(host)
    await closed
    expect(host.sessions.has(PEER)).toBe(false)
    expect(agent.stop).toHaveBeenCalledTimes(1)
  })

  it('a resume that fails after its session was replaced is not reported', async () => {
    const onRealtimeStartFailed = vi.fn()
    const host = makeHost({ realtimeHandler: { onRealtimeStartFailed } })
    const agent = await joinAndStart(host)
    await join(host)
    let fail!: (error: Error) => void
    agent.resume.mockImplementationOnce(
      () => new Promise<void>((_resolve, reject) => (fail = reject)),
    )
    const starting = media(host)
    await vi.waitFor(() => expect(agent.resume).toHaveBeenCalled())
    const replacement = await join(host)
    fail(new Error('detached again'))
    await starting
    expect(onRealtimeStartFailed).not.toHaveBeenCalled()
    expect(replacement.realtimeAgent).toBe(agent)
    expect(agent.stop).not.toHaveBeenCalled()
  })

  it.each([
    ['an explicit disconnect stops it', false, 1],
    ['a second connection loss parks it again', true, 0],
  ])('close while the resume runs: %s', async (_name, park, stops) => {
    const host = makeHost()
    const agent = await joinAndStart(host)
    const session = await join(host)
    let fail!: (error: Error) => void
    agent.resume.mockImplementationOnce(
      () => new Promise<void>((_resolve, reject) => (fail = reject)),
    )
    const starting = media(host)
    await vi.waitFor(() => expect(agent.resume).toHaveBeenCalled())
    if (park) await loseConnection(host)
    else await host.disconnectPeer(PEER)
    fail(new Error('detached again'))
    await starting
    expect(agent.stop).toHaveBeenCalledTimes(stops)
    expect(host.parkedRealtime.size).toBe(park ? 1 : 0)
    expect(session.realtimeAgent).toBeUndefined()
  })

  it('two peers keep their own agent', async () => {
    const host = makeHost()
    const a = await joinAndStart(host, 'client-a')
    const b = await joinAndStart(host, 'client-b')
    await loseConnection(host, 'client-a')
    await loseConnection(host, 'client-b')
    const sessionB = await join(host, 'client-b')
    const sessionA = await join(host, 'client-a')
    expect(sessionA.realtimeAgent).toBe(a)
    expect(sessionB.realtimeAgent).toBe(b)
    await host.disconnectPeer('client-a')
    expect(a.stop).toHaveBeenCalledTimes(1)
    expect(b.stop).not.toHaveBeenCalled()
  })

  it('resumes on the wrapped tracks with the JS reader', async () => {
    const inbound = { kind: 'audio', readSample: async () => Buffer.alloc(0) }
    const host = makeHost({
      wrapAudioTracks: ({ outbound }) => ({ inbound: inbound as never, outbound }),
    })
    const agent = await joinAndStart(host)
    await join(host)
    await media(host)
    expect(agent.resume.mock.calls[0]![0]).toMatchObject({ inboundMode: 'js' })
    expect(typeof agent.resume.mock.calls[0]![0].inboundTrack).toBe('object')
  })

  it('isPeerTransportUp: registered, connected and not in the disconnect grace', async () => {
    const host = makeHost()
    expect(host.isPeerTransportUp(PEER)).toBe(false)
    const session = await join(host)
    expect(host.isPeerTransportUp(PEER)).toBe(false)
    const pc = session.pc
    session.pc = { connectionState: 'connected', iceConnectionState: 'connected' }
    expect(host.isPeerTransportUp(PEER)).toBe(true)
    session.transportDownSince = Date.now()
    expect(host.isPeerTransportUp(PEER)).toBe(false)
    session.pc = pc
  })

  describe('isPeerSignalingJoined', () => {
    it('joined and connected: signaling joined and transport up', async () => {
      const host = makeHost()
      const session = await join(host)
      session.pc = { connectionState: 'connected', iceConnectionState: 'connected' }
      expect(host.isPeerTransportUp(PEER)).toBe(true)
      expect(host.isPeerSignalingJoined(PEER)).toBe(true)
    })

    it('peer-left with the transport up: transport still up, signaling no longer joined', async () => {
      const host = makeHost()
      const session = await join(host)
      session.pc = { connectionState: 'connected', iceConnectionState: 'connected' }
      signaling.emit('peer-left', PEER)
      await settle(host)
      expect(host.sessions.has(PEER)).toBe(true)
      expect(host.isPeerTransportUp(PEER)).toBe(true)
      expect(host.isPeerSignalingJoined(PEER)).toBe(false)
    })

    it('a phone resuming after a leave is joined again', async () => {
      const host = makeHost()
      const session = await join(host, PEER, { peerKeyVerified: true, participantKind: 'phone' })
      session.pc = { connectionState: 'connected', iceConnectionState: 'connected' }
      signaling.emit('peer-left', PEER)
      await settle(host)
      expect(host.isPeerSignalingJoined(PEER)).toBe(false)
      signaling.emit('peer-joined', PEER, {
        peerKeyVerified: true,
        participantKind: 'phone',
        resume: true,
      })
      await settle(host)
      expect(host.sessions.get(PEER)).toBe(session)
      expect(host.isPeerSignalingJoined(PEER)).toBe(true)
    })

    it('an unknown peer is not joined', () => {
      const host = makeHost()
      expect(host.isPeerSignalingJoined('nobody')).toBe(false)
    })
  })
})
