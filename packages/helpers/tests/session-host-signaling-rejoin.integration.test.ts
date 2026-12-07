/**
 * Signaling-only drop: a client whose signaling socket closes while its peer connection stays
 * `connected` re-joins with the same peerId. The host re-attaches signaling to the existing
 * session: same PC, no new offer, no disconnect/connect handler calls, audio keeps flowing.
 *
 * Verify (Mac hosts need loopback candidates):
 *   cd node-webrtc-rust
 *   WEBRTC_INCLUDE_LOOPBACK_CANDIDATES=1 npm run test:integration --workspace=@node-webrtc-rust/helpers -- \
 *     tests/session-host-signaling-rejoin.integration.test.ts
 */
import { afterEach, describe, expect, it, vi } from 'vitest'

import { LocalAudioTrack, RemoteAudioTrack, RTCPeerConnection } from '@node-webrtc-rust/sdk'
import { autoNegotiate, SignalingClient, SignalingServer } from '@node-webrtc-rust/signaling'

import { readInboundAudioStats } from '../src/inbound-audio-stats.js'
import { SessionPod } from '../src/session-pod.js'
import type { VoiceAgentSessionHost } from '../src/voice-agent-session-host.js'
import { VoiceSessionBudget, resetProcessVoiceSessionBudget } from '../src/voice-session-budget.js'
import type { VoiceSessionHandler } from '../src/voice-session-handler.js'
import type { ClientAudioMixer } from '../src/client-audio-mixer.js'
import {
  createLiveInboundReader,
  createLoudStereoFrame,
  pumpLoudTtsSidecarFrames,
  waitForInboundStereoEnergy,
} from './mix-energy-helpers.js'
import { defaultIceConfig, delay, waitForConnection } from './mix-three-client-helpers.js'

const SESSION_ID = 'session-signaling-rejoin'
/** Frames are 20 ms; 50 frames = 1 s of mic audio after the re-join. */
const MIC_FRAMES_AFTER_REJOIN = 50
const TTS_PROBE_MS = 1_500
const TTS_ENERGY_THRESHOLD = 200
const TTS_ENERGY_WAIT_MS = 10_000

type HostSessionState = {
  pc: RTCPeerConnection
  signalingLeft?: boolean
}
type HostAccess = VoiceAgentSessionHost & {
  sessions: Map<string, HostSessionState>
  getClientMixer(): ClientAudioMixer | undefined
}
type PodAccess = SessionPod & {
  slots: Map<string, { host: HostAccess; signaling: SignalingClient }>
}

interface ConnectedClient {
  pc: RTCPeerConnection
  mic: LocalAudioTrack
  agentAudio: RemoteAudioTrack
  signaling: SignalingClient
  teardownNegotiate: () => void
  offers: { count: number }
}

function nativeAvailable(): boolean {
  return typeof RTCPeerConnection === 'function'
}

function countOffers(signaling: SignalingClient): { count: number } {
  const offers = { count: 0 }
  signaling.on('offer', () => {
    offers.count += 1
  })
  return offers
}

async function connectClient(wsUrl: string, peerId: string): Promise<ConnectedClient> {
  const pc = new RTCPeerConnection(defaultIceConfig)
  const mic = new LocalAudioTrack(`${peerId}-mic`, `stream-${peerId}`)
  await pc.addTrack(mic)
  const agentAudioPromise = new Promise<RemoteAudioTrack>((resolve) => {
    pc.ontrack = (event) => {
      if (event.track instanceof RemoteAudioTrack) resolve(event.track)
    }
  })
  const signaling = new SignalingClient({ url: wsUrl, room: SESSION_ID, peerId })
  const offers = countOffers(signaling)
  const teardownNegotiate = autoNegotiate({ pc, signaling, polite: true })
  await signaling.connect()
  await waitForConnection(pc)
  await mic.writeSample(Buffer.alloc(960), 5)
  const agentAudio = await agentAudioPromise
  return { pc, mic, agentAudio, signaling, teardownNegotiate, offers }
}

/** Closes only the signaling socket; the peer connection stays up. */
function dropSignaling(client: ConnectedClient): void {
  client.teardownNegotiate()
  client.signaling.disconnect()
}

/** Same peerId, new socket, same PC, `resume: true` as a phone (answers any offer so a stray one is counted). */
async function rejoinSignaling(
  wsUrl: string,
  client: ConnectedClient,
  peerId: string,
): Promise<void> {
  // Opt-in resume: a phone leg re-attaching signaling to its still-connected PC.
  const signaling = new SignalingClient({
    url: wsUrl,
    room: SESSION_ID,
    peerId,
    participantKind: 'phone',
    resume: true,
  })
  client.offers = countOffers(signaling)
  client.teardownNegotiate = autoNegotiate({ pc: client.pc, signaling, polite: true })
  client.signaling = signaling
  await signaling.connect()
}

function closeClient(client: ConnectedClient): void {
  client.teardownNegotiate()
  client.pc.close()
  client.signaling.disconnect()
}

async function waitUntil(label: string, predicate: () => boolean, timeoutMs = 15_000) {
  const deadline = Date.now() + timeoutMs
  while (Date.now() < deadline) {
    if (predicate()) return
    await delay(20)
  }
  throw new Error(`timed out waiting for ${label}`)
}

/** Paced at 20 ms per frame from an anchor (one writer, no burst). */
async function pumpMic(mic: LocalAudioTrack, frames: number): Promise<void> {
  const frame = createLoudStereoFrame()
  const anchor = Date.now()
  for (let n = 0; n < frames; n += 1) {
    await mic.writeSample(frame, 20)
    const dueAt = anchor + (n + 1) * 20
    const wait = dueAt - Date.now()
    if (wait > 0) await delay(wait)
  }
}

async function packetsReceived(pc: RTCPeerConnection): Promise<number> {
  const stats = await readInboundAudioStats(pc, { timeoutMs: 2_000 })
  return stats?.packetsReceived ?? 0
}

describe.skipIf(!nativeAvailable())('VoiceAgentSessionHost signaling-only re-join', () => {
  let server: SignalingServer | undefined
  let pod: SessionPod | undefined
  const clients: ConnectedClient[] = []

  afterEach(async () => {
    for (const client of clients.splice(0)) closeClient(client)
    await pod?.close().catch(() => undefined)
    pod = undefined
    await server?.close().catch(() => undefined)
    server = undefined
    resetProcessVoiceSessionBudget()
  })

  async function startPod(
    handler: VoiceSessionHandler,
  ): Promise<{ wsUrl: string; host: HostAccess; hostSignaling: SignalingClient }> {
    resetProcessVoiceSessionBudget()
    server = new SignalingServer({ port: 0 })
    await server.listen(0, '127.0.0.1')
    const wsUrl = `ws://127.0.0.1:${server.port}`
    pod = new SessionPod(server, {
      signalingUrl: wsUrl,
      iceServers: defaultIceConfig.iceServers,
      sessionMode: 'voice+data',
      teardownIdleSessions: false,
      voiceConfig: { stt: { provider: 'mock' }, tts: { provider: 'mock' } },
      sessionBudget: new VoiceSessionBudget(4),
      voiceHandler: handler,
    })
    await pod.ensureSession(SESSION_ID)
    const slot = (pod as PodAccess).slots.get(SESSION_ID)
    if (!slot) throw new Error('session slot missing')
    return { wsUrl, host: slot.host, hostSignaling: slot.signaling }
  }

  it('keeps the same PC, sends no offer and fires no handlers when the transport is up', async () => {
    const events: string[] = []
    const handler: VoiceSessionHandler = {
      onPeerTransportReady: (ctx) => void events.push(`ready:${ctx.peerId}`),
      onPeerConnected: (ctx) => void events.push(`connected:${ctx.peerId}`),
      onPeerDisconnected: (ctx) => void events.push(`disconnected:${ctx.peerId}`),
      onPeerSignalingLost: (ctx) => void events.push(`signaling-lost:${ctx.peerId}`),
    }
    const { wsUrl, host, hostSignaling } = await startPod(handler)
    const peerId = 'client-rejoin-a'
    const client = await connectClient(wsUrl, peerId)
    clients.push(client)
    await waitUntil('peer connected handler', () => events.includes(`connected:${peerId}`))
    const pcBefore = host.sessions.get(peerId)?.pc
    expect(pcBefore).toBeDefined()
    const sendOffer = vi.spyOn(hostSignaling, 'sendOffer')
    const eventsBefore = [...events]

    dropSignaling(client)
    await waitUntil('host sees peer-left', () => host.sessions.get(peerId)?.signalingLeft === true)
    expect(pcBefore!.connectionState).toBe('connected')

    await rejoinSignaling(wsUrl, client, peerId)
    await waitUntil('host re-attaches', () => host.sessions.get(peerId)?.signalingLeft === false)

    expect(host.sessions.get(peerId)?.pc).toBe(pcBefore)
    expect(sendOffer).not.toHaveBeenCalled()

    // Audio both ways on the kept PC. Client → host: paced mic tone, counted in the host PC's
    // inbound RTP stats. Host → client: TTS frames on the mix pump's sidecar (the pump stays the
    // only writer on the outbound track), heard as energy on the client's remote track.
    const serverPc = pcBefore!
    const inboundAtServer = await packetsReceived(serverPc)
    const mixer = host.getClientMixer()
    expect(mixer).toBeDefined()
    const rx = createLiveInboundReader(client.agentAudio)
    try {
      const tts = pumpLoudTtsSidecarFrames(mixer!, peerId, TTS_PROBE_MS)
      await Promise.all([
        pumpMic(client.mic, MIC_FRAMES_AFTER_REJOIN),
        waitForInboundStereoEnergy(rx, {
          threshold: TTS_ENERGY_THRESHOLD,
          timeoutMs: TTS_ENERGY_WAIT_MS,
          label: 'host TTS after re-join',
        }),
      ])
      await tts
    } finally {
      rx.stop()
    }
    // Stats are sampled; poll (bounded) until the host shows the new mic packets.
    let inboundAtServerAfter = 0
    const deadline = Date.now() + 5_000
    while (Date.now() < deadline) {
      inboundAtServerAfter = await packetsReceived(serverPc)
      if (inboundAtServerAfter > inboundAtServer + MIC_FRAMES_AFTER_REJOIN / 2) break
      await delay(100)
    }
    expect(inboundAtServerAfter).toBeGreaterThan(inboundAtServer + MIC_FRAMES_AFTER_REJOIN / 2)

    expect(client.offers.count).toBe(0)
    expect(sendOffer).not.toHaveBeenCalled()
    expect(events).toEqual(eventsBefore)
    expect(host.sessions.get(peerId)?.pc).toBe(pcBefore)
    expect(client.pc.connectionState).toBe('connected')
  }, 90_000)

  it('a different peerId joining while another peer re-joins is unaffected', async () => {
    const events: string[] = []
    const handler: VoiceSessionHandler = {
      onPeerConnected: (ctx) => void events.push(`connected:${ctx.peerId}`),
      onPeerDisconnected: (ctx) => void events.push(`disconnected:${ctx.peerId}`),
      onPeerSignalingLost: (ctx) => void events.push(`signaling-lost:${ctx.peerId}`),
    }
    const { wsUrl, host } = await startPod(handler)
    const a = await connectClient(wsUrl, 'client-rejoin-a')
    clients.push(a)
    await waitUntil('a connected', () => events.includes('connected:client-rejoin-a'))
    const pcA = host.sessions.get('client-rejoin-a')?.pc

    dropSignaling(a)
    await waitUntil('a left', () => host.sessions.get('client-rejoin-a')?.signalingLeft === true)

    const b = await connectClient(wsUrl, 'client-rejoin-b')
    clients.push(b)
    await rejoinSignaling(wsUrl, a, 'client-rejoin-a')
    await waitUntil('b connected', () => events.includes('connected:client-rejoin-b'))
    await waitUntil(
      'a re-attached',
      () => host.sessions.get('client-rejoin-a')?.signalingLeft === false,
    )

    expect(b.offers.count).toBe(1)
    expect(host.sessions.get('client-rejoin-b')?.pc).toBeDefined()
    expect(host.sessions.get('client-rejoin-b')?.pc).not.toBe(pcA)
    expect(host.sessions.get('client-rejoin-a')?.pc).toBe(pcA)
    expect(a.offers.count).toBe(0)
    expect(
      events.filter((e) => e.startsWith('disconnected') || e.startsWith('signaling-lost')),
    ).toEqual([])
  }, 90_000)

  it('a same-peerId rejoin from a client with a new PC gets a fresh offer while the old PC is still open', async () => {
    const events: string[] = []
    const handler: VoiceSessionHandler = {
      onPeerConnected: (ctx) => void events.push(`connected:${ctx.peerId}`),
      onPeerDisconnected: (ctx) => void events.push(`disconnected:${ctx.peerId}`),
    }
    const { wsUrl, host } = await startPod(handler)
    const peerId = 'client-rejoin-browser'
    const old = await connectClient(wsUrl, peerId)
    clients.push(old)
    await waitUntil('first connect', () => events.includes(`connected:${peerId}`))
    const pcBefore = host.sessions.get(peerId)?.pc
    expect(pcBefore).toBeDefined()

    // Browser reconnect: signaling drops, the old PC stays open, and the client re-joins the
    // same peerId WITHOUT resume, with a new RTCPeerConnection, waiting for a fresh offer.
    dropSignaling(old)
    await waitUntil('host sees peer-left', () => host.sessions.get(peerId)?.signalingLeft === true)
    expect(old.pc.connectionState).toBe('connected')

    const fresh = await connectClient(wsUrl, peerId)
    clients.push(fresh)

    expect(fresh.offers.count).toBe(1)
    expect(fresh.pc.connectionState).toBe('connected')
    await waitUntil('host has the replacement PC', () => {
      const pc = host.sessions.get(peerId)?.pc
      return pc !== undefined && pc !== pcBefore
    })
    expect(host.sessions.get(peerId)?.pc).not.toBe(pcBefore)
    await waitUntil('old peer disconnected handler', () =>
      events.includes(`disconnected:${peerId}`),
    )
  }, 90_000)
})
