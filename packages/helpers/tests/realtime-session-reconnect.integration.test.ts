/**
 * Speech-to-speech across a reconnect on the real stack: SignalingServer, SessionPod, client peer
 * connections and the offline `mock` provider. The connection is lost in the middle of a reply.
 *
 * Verify (Mac hosts need loopback candidates):
 *   WEBRTC_INCLUDE_LOOPBACK_CANDIDATES=1 npm run test:integration --workspace=@node-webrtc-rust/helpers -- \
 *     tests/realtime-session-reconnect.integration.test.ts
 */
import {
  LocalAudioTrack,
  RemoteAudioTrack,
  RTCPeerConnection,
  RTCSessionDescription,
} from '@node-webrtc-rust/sdk'
import type { RealtimeEvent, RealtimeVoiceAgent } from '@node-webrtc-rust/sdk/voice'
import { autoNegotiate, SignalingClient, SignalingServer } from '@node-webrtc-rust/signaling'
import { afterEach, describe, expect, it, vi } from 'vitest'

import { PCM_FULL_FRAME_BYTES } from '../src/pcm.js'
import { SessionPod, type SessionPodOptions } from '../src/session-pod.js'
import { REOFFER_LATE_ANSWER_MS } from '../src/voice-agent-session-host.js'
import { VoiceSessionBudget } from '../src/voice-session-budget.js'
import { createLoudStereoFrame } from './mix-energy-helpers.js'
import {
  defaultIceConfig,
  delay,
  extractChannel,
  waitForConnection,
} from './mix-three-client-helpers.js'

const SESSION_ID = 'session-s2s-reconnect'
const PEER = 'client-caller'
const KEY = 'key-of-the-caller-0123456789'
const FRAME_MS = 20
/** The mock answers every 1000 ms of caller audio with 480 ms of tone. */
const TURNS = 4
const REPLY_MS = TURNS * 480

interface Client {
  pc: RTCPeerConnection
  mic: LocalAudioTrack
  signaling: SignalingClient
  /** Milliseconds of agent tone received so far. */
  heardMs: () => number
  close: () => void
}

function isTone(pcm: Buffer): boolean {
  const samples = extractChannel(pcm, 0)
  let sum = 0
  for (const s of samples) sum += s * s
  return Math.sqrt(sum / Math.max(1, samples.length)) > 1000
}

async function connectClient(url: string, peerKey: string, peerId = PEER): Promise<Client> {
  const pc = new RTCPeerConnection(defaultIceConfig)
  const mic = new LocalAudioTrack(`${peerId}-mic`, `stream-${peerId}`)
  await pc.addTrack(mic)
  let heard = 0
  let open = true
  pc.ontrack = (event) => {
    if (!(event.track instanceof RemoteAudioTrack)) return
    const track = event.track
    void (async () => {
      while (open) {
        try {
          const pcm = await track.readSample()
          if (isTone(pcm)) heard += (pcm.length / PCM_FULL_FRAME_BYTES) * FRAME_MS
        } catch {
          await delay(FRAME_MS)
        }
      }
    })()
  }
  const signaling = new SignalingClient({ url, room: SESSION_ID, peerId, peerKey })
  const stopNegotiate = autoNegotiate({ pc, signaling, polite: true })
  await signaling.connect()
  await waitForConnection(pc)
  // Opens the mic track at the host.
  await mic.writeSample(Buffer.alloc(960), 5)
  return {
    pc,
    mic,
    signaling,
    heardMs: () => heard,
    close: () => {
      open = false
      stopNegotiate()
      pc.close()
      signaling.disconnect()
    },
  }
}

async function speak(client: Client, frames: number): Promise<void> {
  const frame = createLoudStereoFrame()
  const anchor = performance.now()
  for (let n = 0; n < frames; n += 1) {
    await client.mic.writeSample(frame, FRAME_MS)
    const wait = anchor + (n + 1) * FRAME_MS - performance.now()
    if (wait > 0) await delay(wait)
  }
}

describe('SessionPod: speech-to-speech across a reconnect (native, mock provider)', () => {
  const cleanups: Array<() => unknown> = []

  afterEach(async () => {
    for (const fn of cleanups.splice(0).reverse()) await fn()
  })

  async function startPod(options: {
    sessionMode: 'voice' | 'voice+data'
    protectPeerIds: boolean
    pod?: Partial<SessionPodOptions>
  }) {
    const server = new SignalingServer({ port: 0, protectPeerIds: options.protectPeerIds })
    await server.listen(0, '127.0.0.1')
    const url = `ws://127.0.0.1:${server.port}`
    const events: RealtimeEvent[] = []
    const agents: RealtimeVoiceAgent[] = []
    const resumed: RealtimeVoiceAgent[] = []
    const pod = new SessionPod(server, {
      signalingUrl: url,
      iceServers: defaultIceConfig.iceServers,
      sessionMode: options.sessionMode,
      realtimeConfig: { provider: 'mock' },
      realtimeHandler: {
        onRealtimeEvent: (_peerId, event, agent) => {
          events.push(event)
          if (event.type === 'session_started') agents.push(agent)
        },
        onRealtimeResumed: (_peerId, agent) => resumed.push(agent),
      },
      // Far above any connect time here, so the test never races the window.
      rejoinGraceMs: 30_000,
      sessionBudget: new VoiceSessionBudget(4),
      log: () => undefined,
      ...options.pod,
    })
    cleanups.push(() => pod.close())
    await pod.ensureSession(SESSION_ID)
    const connect = async (key = KEY, peerId = PEER): Promise<Client> => {
      const client = await connectClient(url, key, peerId)
      cleanups.push(() => client.close())
      return client
    }
    return { pod, url, events, agents, resumed, connect }
  }

  const userTurns = (events: RealtimeEvent[]) =>
    events.flatMap((e) => (e.type === 'user_transcript_final' ? [e.text] : []))

  /** Queues a reply of {@link REPLY_MS} and waits until the caller heard the first part of it. */
  async function startLongReply(agent: RealtimeVoiceAgent, client: Client): Promise<void> {
    const second = Buffer.alloc(PCM_FULL_FRAME_BYTES * 50)
    for (let n = 0; n < TURNS; n += 1) await agent.getNativeAgent().pushInboundPcm(second, 1000)
    await vi.waitFor(() => expect(client.heardMs()).toBeGreaterThanOrEqual(200), {
      timeout: 10_000,
      interval: 5,
    })
  }

  it.each([
    ['voice', 'the client rejoins while the old connection is up'],
    ['voice+data', 'the host gave the connection up first (shared mix graph)'],
  ] as const)(
    'keeps the conversation and plays the rest of the reply: %s, %s',
    async (sessionMode) => {
      const { pod, events, agents, resumed, connect } = await startPod({
        sessionMode,
        protectPeerIds: true,
      })
      const before = await connect()
      await vi.waitFor(() => expect(agents).toHaveLength(1), { timeout: 10_000 })
      const agent = agents[0]!
      await startLongReply(agent, before)

      if (sessionMode === 'voice+data') {
        const { host } = (
          pod as unknown as {
            slots: Map<
              string,
              {
                host: {
                  sessions: Map<string, unknown>
                  voidCloseClient: (id: string, s: unknown, o: { park: boolean }) => void
                }
              }
            >
          }
        ).slots.get(SESSION_ID)!
        // What the expired transport grace does.
        host.voidCloseClient(PEER, host.sessions.get(PEER), { park: true })
        await vi.waitFor(() => expect(pod.activeConnectionCount).toBe(0), { timeout: 15_000 })
      }

      const after = await connect()
      await vi.waitFor(() => expect(resumed).toEqual([agent]), { timeout: 15_000 })
      expect(pod.getRealtimeAgent(SESSION_ID, PEER)).toBe(agent)
      expect(agent.getConversation().length).toBeGreaterThanOrEqual(TURNS)

      await vi.waitFor(
        () => expect(before.heardMs() + after.heardMs()).toBeGreaterThanOrEqual(REPLY_MS - 200),
        { timeout: 10_000 },
      )
      await vi.waitFor(() => expect(events.map((e) => e.type)).toContain('agent_speaking_end'), {
        timeout: 10_000,
      })
      // Nothing is played twice, and the larger part came over the new connection.
      expect(before.heardMs() + after.heardMs()).toBeLessThanOrEqual(REPLY_MS + 100)
      expect(after.heardMs()).toBeGreaterThan(before.heardMs())

      // The same vendor session goes on: the mock counts its turns.
      await speak(after, 60)
      await vi.waitFor(() => expect(userTurns(events)).toContain(`mock user turn ${TURNS + 1}`), {
        timeout: 10_000,
      })
      expect(events.filter((e) => e.type === 'session_started')).toHaveLength(1)
      expect(agent.getConversation().length).toBeGreaterThan(TURNS)

      await pod.disconnectPeer(SESSION_ID, PEER)
      expect(agent.isRunning()).toBe(false)
    },
    90_000,
  )

  it('a join with another key is refused; the caller still gets its conversation', async () => {
    const { pod, url, agents, resumed, connect } = await startPod({
      sessionMode: 'voice',
      protectPeerIds: true,
    })
    const caller = await connect()
    await vi.waitFor(() => expect(agents).toHaveLength(1), { timeout: 10_000 })
    caller.signaling.disconnect()

    const intruder = new SignalingClient({
      url,
      room: SESSION_ID,
      peerId: PEER,
      peerKey: 'key-of-somebody-else-0123456789',
    })
    cleanups.push(() => intruder.disconnect())
    const onOffer = vi.fn()
    intruder.on('offer', onOffer)
    const closeCode = new Promise<number>((resolve) => intruder.once('disconnected', resolve))
    await intruder.connect()
    expect(await closeCode).toBe(1008)
    expect(onOffer).not.toHaveBeenCalled()
    expect(resumed).toHaveLength(0)

    await connect()
    await vi.waitFor(() => expect(resumed).toEqual([agents[0]]), { timeout: 15_000 })
    expect(pod.getRealtimeAgent(SESSION_ID, PEER)).toBe(agents[0])
  }, 60_000)

  it('without protectPeerIds another client gets its own session, never the conversation', async () => {
    const { pod, agents, resumed, connect } = await startPod({
      sessionMode: 'voice',
      protectPeerIds: false,
    })
    await connect()
    await vi.waitFor(() => expect(agents).toHaveLength(1), { timeout: 10_000 })
    await agents[0]!.getNativeAgent().pushInboundPcm(Buffer.alloc(PCM_FULL_FRAME_BYTES * 50), 1000)
    await vi.waitFor(() => expect(agents[0]!.getConversation().length).toBeGreaterThan(0))

    await connect('key-of-somebody-else-0123456789')
    await vi.waitFor(() => expect(agents).toHaveLength(2), { timeout: 15_000 })
    expect(agents[1]).not.toBe(agents[0])
    expect(pod.getRealtimeAgent(SESSION_ID, PEER)!.getConversation()).toEqual([])
    expect(agents[0]!.isRunning()).toBe(false)
    expect(resumed).toHaveLength(0)
  }, 60_000)

  interface LiveSession {
    pc: object
    realtimeAgent?: unknown
    transportDownSince?: number
  }
  interface HostAccess {
    sessions: Map<string, LiveSession>
    maybeReofferAfterTransportLoss: (peerId: string, session: LiveSession) => void
  }

  it('the caller joins and answers long after the park time: the conversation goes on', async () => {
    const parkMs = 500
    const { pod, url, agents, resumed, connect } = await startPod({
      sessionMode: 'voice',
      protectPeerIds: true,
      pod: { rejoinGraceMs: parkMs, transportDisconnectGraceMs: 500 },
    })
    await connect()
    await vi.waitFor(() => expect(agents).toHaveLength(1), { timeout: 10_000 })

    // Like a client that answers only after slow ICE gathering.
    const pc = new RTCPeerConnection(defaultIceConfig)
    const mic = new LocalAudioTrack(`${PEER}-mic`, `stream-${PEER}`)
    await pc.addTrack(mic)
    const signaling = new SignalingClient({ url, room: SESSION_ID, peerId: PEER, peerKey: KEY })
    cleanups.push(() => {
      pc.close()
      signaling.disconnect()
    })
    const offered = new Promise<{ peerId: string; sdp: RTCSessionDescriptionInit }>((resolve) =>
      signaling.once('offer', resolve),
    )
    await signaling.connect()
    const offer = await offered
    await pc.setRemoteDescription(new RTCSessionDescription(offer.sdp))
    await pc.setLocalDescription(await pc.createAnswer())
    await pc.gatheringComplete()
    await delay(parkMs * 4)
    expect(resumed).toHaveLength(0)
    signaling.sendAnswer(offer.peerId, pc.localDescription!.toJSON())
    await waitForConnection(pc)
    await mic.writeSample(Buffer.alloc(960), 5)

    await vi.waitFor(() => expect(resumed).toEqual([agents[0]]), { timeout: 15_000 })
    expect(pod.getRealtimeAgent(SESSION_ID, PEER)).toBe(agents[0])
    expect(agents).toHaveLength(1)
  }, 60_000)

  /** A page that was turned away dials again after the old page's connection is gone. */
  it('extendIdleGrace: a join within it gets in, and the slot closes after the next grace', async () => {
    const rejoinMs = 500
    const extendedMs = 6_000
    const destroyed: number[] = []
    const disconnected: string[] = []
    let extend = true
    const { pod, agents, resumed, connect } = await startPod({
      sessionMode: 'voice',
      protectPeerIds: true,
      pod: {
        rejoinGraceMs: rejoinMs,
        voiceHandler: {
          onPeerDisconnected: (ctx) => {
            disconnected.push(ctx.peerId)
            if (extend) expect(pod.extendIdleGrace(SESSION_ID, extendedMs)).toBe(true)
          },
        },
        onSessionChange: (event) => {
          if (event.action === 'destroyed') destroyed.push(Date.now())
        },
      },
    })
    /** What the expired transport grace does; resolves when the peer is really gone. */
    const lose = async (peerId: string): Promise<number> => {
      const { host } = (
        pod as unknown as {
          slots: Map<
            string,
            {
              host: {
                sessions: Map<string, unknown>
                voidCloseClient: (id: string, s: unknown, o: { park: boolean }) => void
              }
            }
          >
        }
      ).slots.get(SESSION_ID)!
      host.voidCloseClient(peerId, host.sessions.get(peerId), { park: true })
      await vi.waitFor(() => expect(pod.activeConnectionCount).toBe(0), {
        timeout: 15_000,
        interval: 5,
      })
      return Date.now()
    }

    await connect()
    await vi.waitFor(() => expect(agents).toHaveLength(1), { timeout: 10_000 })
    const emptyAt = await lose(PEER)
    expect(disconnected).toEqual([PEER])
    // The conversation still ends at its own time, long before the slot.
    await vi.waitFor(() => expect(agents[0]!.isRunning()).toBe(false), { timeout: 5_000 })
    await delay(emptyAt + rejoinMs * 3 - Date.now())
    expect(destroyed).toHaveLength(0)

    const page = 'client-reloaded-page'
    await connect('key-of-the-reloaded-page-0123456789', page)
    await vi.waitFor(() => expect(agents).toHaveLength(2), { timeout: 15_000 })
    expect(pod.getRealtimeAgent(SESSION_ID, page)).toBe(agents[1])
    expect(resumed).toHaveLength(0)
    expect(destroyed).toHaveLength(0)

    // The extension belonged to the first loss.
    extend = false
    const emptyAgainAt = await lose(page)
    await vi.waitFor(() => expect(destroyed).toHaveLength(1), { timeout: 15_000, interval: 10 })
    expect(destroyed[0]! - emptyAgainAt).toBeLessThan(extendedMs - 1_000)
  }, 60_000)

  it('extendIdleGrace: nobody joins, the slot closes after it', async () => {
    const extendedMs = 2_500
    const destroyed: number[] = []
    const { pod, agents, connect } = await startPod({
      sessionMode: 'voice',
      protectPeerIds: true,
      pod: {
        rejoinGraceMs: 300,
        transportDisconnectGraceMs: 300,
        transportReofferAfterMs: 0,
        voiceHandler: {
          onPeerDisconnected: () => void pod.extendIdleGrace(SESSION_ID, extendedMs),
        },
        onSessionChange: (event) => {
          if (event.action === 'destroyed') destroyed.push(Date.now())
        },
      },
    })
    await connect()
    await vi.waitFor(() => expect(agents).toHaveLength(1), { timeout: 10_000 })
    const { host } = (
      pod as unknown as {
        slots: Map<
          string,
          { host: HostAccess & { voidCloseClient: (id: string, s: unknown, o: object) => void } }
        >
      }
    ).slots.get(SESSION_ID)!
    const closeStartedAt = Date.now()
    host.voidCloseClient(PEER, host.sessions.get(PEER), { park: true })
    await vi.waitFor(() => expect(destroyed).toHaveLength(1), { timeout: 15_000, interval: 10 })
    // The time counts from the empty slot, which is later than this.
    expect(destroyed[0]! - closeStartedAt).toBeGreaterThanOrEqual(extendedMs)
    expect(agents[0]!.isRunning()).toBe(false)
    expect(pod.activeSessionCount).toBe(0)
  }, 60_000)

  it('nobody answers the re-offer: the agent stops after the late-answer time, then the slot closes', async () => {
    const graceMs = 300
    const parkMs = 200
    const destroyed: number[] = []
    const { pod, agents, resumed, connect } = await startPod({
      sessionMode: 'voice',
      protectPeerIds: true,
      pod: {
        rejoinGraceMs: parkMs,
        transportDisconnectGraceMs: graceMs,
        neverConnectedRejoinGraceMs: 60_000,
        onSessionChange: (event) => {
          if (event.action === 'destroyed') destroyed.push(Date.now())
        },
      },
    })
    const caller = await connect()
    await vi.waitFor(() => expect(agents).toHaveLength(1), { timeout: 10_000 })
    const agent = agents[0]!
    // Still on signaling, but it answers nothing any more.
    caller.signaling.removeAllListeners('offer')
    const { host } = (pod as unknown as { slots: Map<string, { host: HostAccess }> }).slots.get(
      SESSION_ID,
    )!
    const lost = host.sessions.get(PEER)!
    // The loopback connection is healthy; the host only has to see it as down.
    Object.defineProperty(lost.pc, 'connectionState', { get: () => 'disconnected' })
    const lostAt = Date.now()
    lost.transportDownSince = lostAt
    host.maybeReofferAfterTransportLoss(PEER, lost)
    await vi.waitFor(
      () => {
        expect(host.sessions.get(PEER)?.realtimeAgent).toBe(agent)
        expect(host.sessions.get(PEER)).not.toBe(lost)
      },
      { timeout: 5_000, interval: 5 },
    )

    const limitMs = graceMs + parkMs + REOFFER_LATE_ANSWER_MS
    await delay(lostAt + limitMs - 500 - Date.now())
    expect(agent.isRunning()).toBe(true)
    await vi.waitFor(() => expect(destroyed).toHaveLength(1), { timeout: 15_000, interval: 10 })
    expect(destroyed[0]! - lostAt).toBeGreaterThanOrEqual(limitMs)
    expect(agent.isRunning()).toBe(false)
    expect(resumed).toHaveLength(0)
    expect(pod.activeSessionCount).toBe(0)
  }, 60_000)
})
