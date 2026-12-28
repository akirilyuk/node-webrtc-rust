/**
 * Speech-to-speech across a reconnect on the real stack: SignalingServer, SessionPod, client peer
 * connections and the offline `mock` provider. The connection is lost in the middle of a reply.
 *
 * Verify (Mac hosts need loopback candidates):
 *   WEBRTC_INCLUDE_LOOPBACK_CANDIDATES=1 npm run test:integration --workspace=@node-webrtc-rust/helpers -- \
 *     tests/realtime-session-reconnect.integration.test.ts
 */
import { LocalAudioTrack, RemoteAudioTrack, RTCPeerConnection } from '@node-webrtc-rust/sdk'
import type { RealtimeEvent, RealtimeVoiceAgent } from '@node-webrtc-rust/sdk/voice'
import { autoNegotiate, SignalingClient, SignalingServer } from '@node-webrtc-rust/signaling'
import { afterEach, describe, expect, it, vi } from 'vitest'

import { PCM_FULL_FRAME_BYTES } from '../src/pcm.js'
import { SessionPod } from '../src/session-pod.js'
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

async function connectClient(url: string, peerKey: string): Promise<Client> {
  const pc = new RTCPeerConnection(defaultIceConfig)
  const mic = new LocalAudioTrack(`${PEER}-mic`, `stream-${PEER}`)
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
  const signaling = new SignalingClient({ url, room: SESSION_ID, peerId: PEER, peerKey })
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
    })
    cleanups.push(() => pod.close())
    await pod.ensureSession(SESSION_ID)
    const connect = async (key = KEY): Promise<Client> => {
      const client = await connectClient(url, key)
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
})
