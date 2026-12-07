/**
 * Multi-party voice session over real peer connections: two clients in one
 * `VoiceAgentSessionHost` (`voice` mode, `ttsBroadcast` + `defaultMixGroupId`, speaker = A).
 * Asserted at each client's inbound audio: both hear the agent TTS once (no doubled level),
 * B hears A's mic tone and A does not hear itself, a non-speaker's TTS reaches nobody, and
 * each client receives ~50 packets/s.
 *
 * Verify (Mac hosts need loopback candidates):
 *   cd node-webrtc-rust
 *   WEBRTC_INCLUDE_LOOPBACK_CANDIDATES=1 npm run test:integration --workspace=@node-webrtc-rust/helpers -- \
 *     tests/session-host-multiparty-broadcast.integration.test.ts
 */
import { afterEach, describe, expect, it } from 'vitest'

import { LocalAudioTrack, RemoteAudioTrack, RTCPeerConnection } from '@node-webrtc-rust/sdk'
import { autoNegotiate, SignalingClient, SignalingServer } from '@node-webrtc-rust/signaling'

import { readInboundAudioStats } from '../src/inbound-audio-stats.js'
import {
  VOICE_AGENT_SERVER_PEER_ID,
  VoiceAgentSessionHost,
} from '../src/voice-agent-session-host.js'
import { VoiceSessionBudget, resetProcessVoiceSessionBudget } from '../src/voice-session-budget.js'
import { createLiveInboundReader, type LiveInboundReader } from './mix-energy-helpers.js'
import {
  appendStereoChannels,
  assertToneAbsentStereo,
  assertTonePresentStereo,
  defaultIceConfig,
  delay,
  goertzelPower,
  sineStereoFrame,
  waitForConnection,
} from './mix-three-client-helpers.js'

const SESSION_ID = 'session-multiparty-broadcast'
const PEER_A = 'client-mp-a'
const PEER_B = 'client-mp-b'
/** Mock TTS tone (vendor-mock: 440 + 10 × voice name length, voice "mock"). */
const MOCK_TTS_HZ = 440 + 'mock'.length * 10
const MIC_TONE_HZ = 700
const MIC_FRAMES = 75
const TTS_ENERGY_POWER_MIN = 1e6

type HostAccess = VoiceAgentSessionHost & {
  sessions: Map<string, { agent?: { sendTextToTTS(text: string): Promise<void> } }>
}

interface Client {
  pc: RTCPeerConnection
  mic: LocalAudioTrack
  agentAudio: RemoteAudioTrack
  signaling: SignalingClient
  teardownNegotiate: () => void
}

function nativeAvailable(): boolean {
  return typeof RTCPeerConnection === 'function'
}

async function waitUntil(label: string, predicate: () => boolean, timeoutMs = 30_000) {
  const deadline = Date.now() + timeoutMs
  while (Date.now() < deadline) {
    if (predicate()) return
    await delay(20)
  }
  throw new Error(`timed out waiting for ${label}`)
}

async function connectClient(wsUrl: string, peerId: string): Promise<Client> {
  const pc = new RTCPeerConnection(defaultIceConfig)
  const mic = new LocalAudioTrack(`${peerId}-mic`, `stream-${peerId}`)
  await pc.addTrack(mic)
  const agentAudioPromise = new Promise<RemoteAudioTrack>((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error(`no agent track for ${peerId}`)), 30_000)
    pc.ontrack = (event) => {
      if (event.track instanceof RemoteAudioTrack) {
        clearTimeout(timer)
        resolve(event.track)
      }
    }
  })
  const signaling = new SignalingClient({ url: wsUrl, room: SESSION_ID, peerId })
  const teardownNegotiate = autoNegotiate({ pc, signaling, polite: true })
  await signaling.connect()
  await waitForConnection(pc)
  await mic.writeSample(Buffer.alloc(960), 5)
  const agentAudio = await agentAudioPromise
  return { pc, mic, agentAudio, signaling, teardownNegotiate }
}

function closeClient(client: Client): void {
  client.teardownNegotiate()
  client.pc.close()
  client.signaling.disconnect()
}

/** Reads `frames` inbound frames (bounded per read). */
async function collect(
  reader: LiveInboundReader,
  frames: number,
  label: string,
): Promise<{ left: Int16Array; right: Int16Array }> {
  const left: number[] = []
  const right: number[] = []
  for (let i = 0; i < frames; i++) {
    const pcm = await Promise.race([
      reader.readSample(),
      delay(10_000).then(() => {
        throw new Error(`${label}: read timeout`)
      }),
    ])
    if (pcm) appendStereoChannels(left, right, Buffer.from(pcm))
  }
  return { left: Int16Array.from(left), right: Int16Array.from(right) }
}

/** Reads until a frame carries the mock TTS tone, then `frames` more (bounded). */
async function collectTts(
  reader: LiveInboundReader,
  frames: number,
  label: string,
): Promise<{ left: Int16Array; right: Int16Array }> {
  const deadline = Date.now() + 15_000
  while (Date.now() < deadline) {
    const frame = await collect(reader, 1, label)
    if (goertzelPower(frame.left, MOCK_TTS_HZ) > TTS_ENERGY_POWER_MIN) {
      return collect(reader, frames, label)
    }
  }
  throw new Error(`${label}: no ${MOCK_TTS_HZ} Hz TTS within 15 s`)
}

/**
 * After the first TTS-tone frame, counts tone frames until 25 tone-free frames in a row
 * (bounded). A doubled playout shows as about twice the count of the other listener.
 */
async function countTtsFrames(reader: LiveInboundReader, label: string): Promise<number> {
  const deadline = Date.now() + 20_000
  let started = false
  let count = 0
  let quiet = 0
  while (Date.now() < deadline) {
    const frame = await collect(reader, 1, label)
    const tone = goertzelPower(frame.left, MOCK_TTS_HZ) > TTS_ENERGY_POWER_MIN
    if (tone) {
      started = true
      count += 1
      quiet = 0
    } else if (started && ++quiet >= 25) {
      return count
    }
  }
  throw new Error(`${label}: TTS did not start and end within 20 s (count=${count})`)
}

/** Paced at 20 ms per frame from an anchor (one writer, no burst). */
async function pumpMicTone(mic: LocalAudioTrack, frames: number): Promise<void> {
  const anchor = Date.now()
  for (let n = 0; n < frames; n++) {
    await mic.writeSample(sineStereoFrame(MIC_TONE_HZ, 12_000, n * 960), 20)
    const wait = anchor + (n + 1) * 20 - Date.now()
    if (wait > 0) await delay(wait)
  }
}

async function packetsReceived(pc: RTCPeerConnection): Promise<number> {
  return (await readInboundAudioStats(pc, { timeoutMs: 2_000 }))?.packetsReceived ?? 0
}

describe.skipIf(!nativeAvailable())(
  'VoiceAgentSessionHost multi-party broadcast (real PCs)',
  () => {
    let server: SignalingServer | undefined
    let host: HostAccess | undefined
    let hostSignaling: SignalingClient | undefined
    const clients: Client[] = []
    const readers: LiveInboundReader[] = []

    afterEach(async () => {
      for (const r of readers.splice(0)) r.stop()
      for (const c of clients.splice(0)) closeClient(c)
      await host?.close().catch(() => undefined)
      host = undefined
      hostSignaling?.disconnect()
      hostSignaling = undefined
      await server?.close().catch(() => undefined)
      server = undefined
      resetProcessVoiceSessionBudget()
    })

    it('both clients hear the speaker TTS once; B hears A, A does not hear itself; ~50 pkt/s', async () => {
      resetProcessVoiceSessionBudget()
      server = new SignalingServer({ port: 0 })
      await server.listen(0, '127.0.0.1')
      const wsUrl = `ws://127.0.0.1:${server.port}`
      hostSignaling = new SignalingClient({
        url: wsUrl,
        room: SESSION_ID,
        peerId: VOICE_AGENT_SERVER_PEER_ID,
      })
      await hostSignaling.connect()
      host = new VoiceAgentSessionHost(hostSignaling, defaultIceConfig.iceServers, {
        voiceConfig: { stt: { provider: 'mock' }, tts: { provider: 'mock' } },
        sessionMode: 'voice',
        sessionBudget: new VoiceSessionBudget(4),
        ttsBroadcast: true,
        defaultMixGroupId: SESSION_ID,
      }) as HostAccess

      const a = await connectClient(wsUrl, PEER_A)
      clients.push(a)
      await waitUntil('A active', () => host!.isVoiceClientActive(PEER_A))
      const b = await connectClient(wsUrl, PEER_B)
      clients.push(b)
      await waitUntil('B active', () => host!.isVoiceClientActive(PEER_B))
      host.setTtsSource(PEER_A)

      const rxA = createLiveInboundReader(a.agentAudio)
      const rxB = createLiveInboundReader(b.agentAudio)
      readers.push(rxA, rxB)

      // 1) A's mic tone: B hears it, A does not. Packet rate measured over the same window.
      const t0 = Date.now()
      const [pktA0, pktB0] = await Promise.all([packetsReceived(a.pc), packetsReceived(b.pc)])
      const [, heardA, heardB] = await Promise.all([
        pumpMicTone(a.mic, MIC_FRAMES),
        collect(rxA, MIC_FRAMES, 'A during own mic'),
        collect(rxB, MIC_FRAMES, 'B during A mic'),
      ])
      const [pktA1, pktB1] = await Promise.all([packetsReceived(a.pc), packetsReceived(b.pc)])
      const seconds = (Date.now() - t0) / 1_000
      assertTonePresentStereo(heardB.left, heardB.right, MIC_TONE_HZ, "B hears A's mic")
      assertToneAbsentStereo(heardA.left, heardA.right, MIC_TONE_HZ, 'A does not hear itself')
      for (const rate of [(pktA1 - pktA0) / seconds, (pktB1 - pktB0) / seconds]) {
        expect(rate).toBeGreaterThanOrEqual(40)
        expect(rate).toBeLessThanOrEqual(60)
      }

      // 2) Non-speaker TTS (B's agent) reaches nobody and is counted as dropped.
      const mixer = host.getClientMixer()!
      await host.sessions.get(PEER_B)!.agent!.sendTextToTTS('hello')
      await waitUntil('B TTS dropped', () => mixer.ttsBroadcastStats().droppedFrames > 10)
      const [silentA, silentB] = await Promise.all([
        collect(rxA, 40, 'A during B TTS'),
        collect(rxB, 40, 'B during B TTS'),
      ])
      assertToneAbsentStereo(silentA.left, silentA.right, MOCK_TTS_HZ, 'A hears no B TTS')
      assertToneAbsentStereo(silentB.left, silentB.right, MOCK_TTS_HZ, 'B hears no own TTS')

      // 3) Speaker TTS: both clients hear it at the same level (a double mix would be ~4x power).
      const ttsA = collectTts(rxA, 20, 'A speaker TTS')
      const ttsB = collectTts(rxB, 20, 'B speaker TTS')
      await host.sessions.get(PEER_A)!.agent!.sendTextToTTS('hello')
      const [ttsHeardA, ttsHeardB] = await Promise.all([ttsA, ttsB])
      assertTonePresentStereo(ttsHeardA.left, ttsHeardA.right, MOCK_TTS_HZ, 'A hears agent TTS')
      assertTonePresentStereo(ttsHeardB.left, ttsHeardB.right, MOCK_TTS_HZ, 'B hears agent TTS')
      const ratio =
        goertzelPower(ttsHeardA.left, MOCK_TTS_HZ) / goertzelPower(ttsHeardB.left, MOCK_TTS_HZ)
      expect(ratio).toBeGreaterThan(0.4)
      expect(ratio).toBeLessThan(2.5)

      // 4) Played once: a second reply is heard for the same number of frames by both clients.
      const countA = countTtsFrames(rxA, 'A frame count')
      const countB = countTtsFrames(rxB, 'B frame count')
      await host.sessions.get(PEER_A)!.agent!.sendTextToTTS('hello')
      const [framesA, framesB] = await Promise.all([countA, countB])
      expect(framesA).toBeGreaterThan(10)
      expect(Math.abs(framesA - framesB)).toBeLessThanOrEqual(Math.max(3, framesB * 0.2))
    }, 120_000)
  },
)
