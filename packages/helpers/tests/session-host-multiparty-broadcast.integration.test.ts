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
  assertNoToneFramesStereo,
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
/**
 * Bound on the client-side residue after the speaker's reply is cut (frames already on the wire +
 * the Opus decoder tail): frames until 3 tone-free frames in a row. Measured 2026-12-08 over 20
 * runs (N3 leave, N4 barge on A and B, 60 samples): 3-13 frames, max 13; bound = 2x with margin.
 * The server-side oracle (B's pump writes no reply frame after the cut) is asserted separately.
 */
const RESIDUE_SETTLE_MAX_FRAMES = 30

/**
 * Reads until 3 tone-free frames in a row (the residue ended), bounded by
 * {@link RESIDUE_SETTLE_MAX_FRAMES}; fails when the tone has not ended inside that bound.
 */
async function settleResidue(reader: LiveInboundReader, label: string): Promise<number> {
  let quietRun = 0
  for (let i = 0; i < RESIDUE_SETTLE_MAX_FRAMES; i++) {
    const f = await collect(reader, 1, `${label} residue`)
    quietRun = toneAbsent(f) ? quietRun + 1 : 0
    if (quietRun >= 3) {
      console.log(`[residue] ${label} settled after ${i + 1} frames`)
      return i + 1
    }
  }
  throw new Error(`${label}: TTS tone did not end within ${RESIDUE_SETTLE_MAX_FRAMES} frames`)
}

function toneAbsent(frame: { left: Int16Array; right: Int16Array }): boolean {
  try {
    assertToneAbsentStereo(frame.left, frame.right, MOCK_TTS_HZ, 'frame')
    return true
  } catch {
    return false
  }
}

type HostAccess = VoiceAgentSessionHost & {
  sessions: Map<
    string,
    { agent?: { sendTextToTTS(text: string): Promise<void> }; pc?: RTCPeerConnection }
  >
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

/** Client-side inbound audio packets. A failed read throws: it never stands in for 0. */
async function packetsReceived(pc: RTCPeerConnection): Promise<number> {
  const stats = await readInboundAudioStats(pc, { timeoutMs: 2_000 })
  if (!stats) throw new Error('client inbound audio stats unavailable')
  return stats.packetsReceived
}

/** Server-side outbound audio packets to one client (the pump's writes on the wire). */
async function serverPacketsSent(host: HostAccess, peerId: string): Promise<number> {
  const pc = host.sessions.get(peerId)?.pc
  if (!pc) throw new Error(`no server peer connection for ${peerId}`)
  let sent = 0
  let found = false
  for (const stat of (await pc.getStats()).values()) {
    if (stat.type !== 'outbound-rtp' || stat.kind !== 'audio') continue
    if (typeof stat.packetsSent !== 'number') continue
    sent += stat.packetsSent
    found = true
  }
  if (!found) throw new Error(`server outbound audio stats unavailable for ${peerId}`)
  return sent
}

/** The server's outbound pump writes one 20 ms frame per tick. */
const PUMP_TICK_MS = 20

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

      // 1) A's mic tone: B hears it, A does not. Packet counts over the same window, anchored to
      // the server's own writes: server counters are read first at the start and last at the end,
      // so the server window contains the client window.
      const t0 = Date.now()
      const [srvA0, srvB0] = await Promise.all([
        serverPacketsSent(host, PEER_A),
        serverPacketsSent(host, PEER_B),
      ])
      const [pktA0, pktB0] = await Promise.all([packetsReceived(a.pc), packetsReceived(b.pc)])
      const [, heardA, heardB] = await Promise.all([
        pumpMicTone(a.mic, MIC_FRAMES),
        collect(rxA, MIC_FRAMES, 'A during own mic'),
        collect(rxB, MIC_FRAMES, 'B during A mic'),
      ])
      const [pktA1, pktB1] = await Promise.all([packetsReceived(a.pc), packetsReceived(b.pc)])
      const tClient1 = Date.now()
      const [srvA1, srvB1] = await Promise.all([
        serverPacketsSent(host, PEER_A),
        serverPacketsSent(host, PEER_B),
      ])
      const serverWindowMs = Date.now() - t0
      const seconds = (tClient1 - t0) / 1_000
      assertTonePresentStereo(heardB.left, heardB.right, MIC_TONE_HZ, "B hears A's mic")
      assertToneAbsentStereo(heardA.left, heardA.right, MIC_TONE_HZ, 'A does not hear itself')
      // No burst: the pump writes one frame per 20 ms tick, so over the server window it sends at
      // most one frame per tick (the pump runs from connect, so the window, not MIC_FRAMES, is the
      // bound when a stats read stretches it) plus 2 for a tick on each edge.
      // No duplication: a client never receives more than the server sent. Written as the client
      // delta <= server delta + the in-flight backlog at t0 (server sent - client received), which
      // is the same as pktX1 <= srvX1.
      // The old 40-60 pkt/s upper bound measured client receipts against wall time, so packets the
      // server wrote before t0 and the client processed inside the window (a starved receive path
      // on a loaded CI host) counted as a burst: 97 packets in 1.509 s on PR #659 CI. The lower
      // bound still means something (the pump or the path under-delivers) and stays.
      const serverMax = Math.max(MIC_FRAMES, Math.ceil(serverWindowMs / PUMP_TICK_MS)) + 2
      for (const [label, pkt0, pkt1, srv0, srv1] of [
        ['A', pktA0, pktA1, srvA0, srvA1],
        ['B', pktB0, pktB1, srvB0, srvB1],
      ] as const) {
        const counters =
          `${label}: client ${pkt0}->${pkt1} (+${pkt1 - pkt0}), server ${srv0}->${srv1} (+${srv1 - srv0}), ` +
          `backlog at t0 ${srv0 - pkt0}, client window ${seconds}s, server window ${serverWindowMs}ms, ` +
          `server max ${serverMax}`
        console.log(`[rate] ${counters}`)
        expect(srv1 - srv0, `server burst. ${counters}`).toBeLessThanOrEqual(serverMax)
        expect(pkt1 - pkt0, `client got more than sent. ${counters}`).toBeLessThanOrEqual(
          srv1 - srv0 + (srv0 - pkt0),
        )
        expect(
          (pkt1 - pkt0) / seconds,
          `client under-delivery. ${counters}`,
        ).toBeGreaterThanOrEqual(40)
      }

      // 2) Non-speaker TTS (B's agent) reaches nobody and is counted as dropped.
      const mixer = host.getClientMixer()!
      await host.sessions.get(PEER_B)!.agent!.sendTextToTTS('hello')
      await waitUntil('B TTS dropped', () => mixer.ttsBroadcastStats().droppedFrames > 10)
      const [silentA, silentB] = await Promise.all([
        collect(rxA, 40, 'A during B TTS'),
        collect(rxB, 40, 'B during B TTS'),
      ])
      // Per frame, absolute (see assertNoToneFramesStereo): these windows are mostly digital
      // silence, where the window-wide relative check flagged a decoder-tail frame (power 830).
      assertNoToneFramesStereo(
        silentA.left,
        silentA.right,
        MOCK_TTS_HZ,
        TTS_ENERGY_POWER_MIN,
        'A hears no B TTS',
      )
      assertNoToneFramesStereo(
        silentB.left,
        silentB.right,
        MOCK_TTS_HZ,
        TTS_ENERGY_POWER_MIN,
        'B hears no own TTS',
      )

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

    it('N3: speaker A leaves mid-reply → B stops hearing it, one source-lost event; hand-over to B, B reply heard once', async () => {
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
      const lost: Array<{ peerId: string; discardedFrames: number; at: number }> = []
      host = new VoiceAgentSessionHost(hostSignaling, defaultIceConfig.iceServers, {
        voiceConfig: { stt: { provider: 'mock' }, tts: { provider: 'mock' } },
        sessionMode: 'voice',
        sessionBudget: new VoiceSessionBudget(4),
        ttsBroadcast: true,
        defaultMixGroupId: SESSION_ID,
        onTtsSourceLost: (fields) => lost.push({ ...fields, at: Date.now() }),
      }) as HostAccess

      const a = await connectClient(wsUrl, PEER_A)
      clients.push(a)
      await waitUntil('A active', () => host!.isVoiceClientActive(PEER_A))
      const b = await connectClient(wsUrl, PEER_B)
      clients.push(b)
      await waitUntil('B active', () => host!.isVoiceClientActive(PEER_B))
      host.setTtsSource(PEER_A)
      const rxB = createLiveInboundReader(b.agentAudio)
      readers.push(rxB)

      // Baseline: one short reply from the speaker, as B hears it.
      const baselineCount = countTtsFrames(rxB, 'B baseline')
      await host.sessions.get(PEER_A)!.agent!.sendTextToTTS('hello')
      const baseline = await baselineCount
      expect(baseline).toBeGreaterThan(10)

      // A long reply starts; A leaves while B is hearing it.
      const heard = collectTts(rxB, 10, 'B hears A long reply')
      void host.sessions
        .get(PEER_A)!
        .agent!.sendTextToTTS('hello '.repeat(40).trim())
        .catch(() => undefined)
      await heard
      // Server side: tone power of every frame B's pump writes to B's PC track.
      const bState = (
        host.getClientMixer() as unknown as {
          peers: Map<string, { pcOutbound?: LocalAudioTrack }>
        }
      ).peers.get(PEER_B)!
      const serverWrites: Array<{ t: number; p: number }> = []
      bState.pcOutbound!.setWriteSampleTee((data) => {
        const l: number[] = []
        const r: number[] = []
        appendStereoChannels(l, r, Buffer.from(data as Uint8Array))
        serverWrites.push({ t: Date.now(), p: goertzelPower(Int16Array.from(l), MOCK_TTS_HZ) })
      })
      clients.splice(clients.indexOf(a), 1)
      closeClient(a)
      await waitUntil('source lost', () => lost.length >= 1, 15_000)
      expect(lost.map((f) => f.peerId)).toEqual([PEER_A])
      const lostAt = lost[0]!.at
      // Product oracle: from the loss on, B's pump writes silence (at most the frame in flight).
      await waitUntil(
        '50 server frames after loss',
        () => serverWrites.filter((w) => w.t >= lostAt).length >= 50,
        5_000,
      )
      bState.pcOutbound!.setWriteSampleTee(null)
      const toneWrites = serverWrites.filter((w) => w.t >= lostAt && w.p > TTS_ENERGY_POWER_MIN)
      expect(toneWrites.length).toBeLessThanOrEqual(1)
      // Client side: the frames already on the wire and the Opus decoder's tail leave a low
      // residue (measured: <= RESIDUE_SETTLE_MAX_FRAMES); it must end, then stay absent.
      await settleResidue(rxB, 'B after loss')
      const after = await collect(rxB, 50, 'B after loss')
      // Per frame, absolute: see assertNoToneFramesStereo (a decoder-tail frame is not the reply).
      const maxAfterLoss = assertNoToneFramesStereo(
        after.left,
        after.right,
        MOCK_TTS_HZ,
        TTS_ENERGY_POWER_MIN,
        'B no longer hears A reply',
      )
      console.log(`[residue] B after loss: max frame power ${maxAfterLoss}`)
      expect(host.getClientMixer()!.ttsBroadcastStats().source).toBeNull()
      expect(lost).toHaveLength(1)

      // Hand-over: B's next reply is heard once (same length as the baseline reply).
      host.setTtsSource(PEER_B)
      const handedCount = countTtsFrames(rxB, 'B after hand-over')
      await host.sessions.get(PEER_B)!.agent!.sendTextToTTS('hello')
      const handed = await handedCount
      expect(Math.abs(handed - baseline)).toBeLessThanOrEqual(Math.max(3, baseline * 0.2))
      expect(lost).toHaveLength(1)
    }, 120_000)

    it('N4: B barges in during A-speaker TTS → TTS stops for A and B, one barge_in', async () => {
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
      const barges: number[] = []
      host = new VoiceAgentSessionHost(hostSignaling, defaultIceConfig.iceServers, {
        voiceConfig: {
          stt: { provider: 'mock' },
          tts: { provider: 'mock' },
          vad: {
            bargeIn: {
              enabled: true,
              useVad: true,
              flushTts: true,
              requireSttPartial: false,
              agentPlaybackGuardMs: 0,
            },
          },
        } as never,
        sessionMode: 'voice',
        sessionBudget: new VoiceSessionBudget(4),
        ttsBroadcast: true,
        defaultMixGroupId: SESSION_ID,
        voiceHandler: {
          onSpeechEvent: (_ctx: unknown, event: { type: string }) => {
            if (event.type === 'barge_in') barges.push(Date.now())
          },
        } as never,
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

      const heardA = collectTts(rxA, 10, 'A hears long reply')
      const heardB = collectTts(rxB, 10, 'B hears long reply')
      void host.sessions
        .get(PEER_A)!
        .agent!.sendTextToTTS('hello '.repeat(40).trim())
        .catch(() => undefined)
      await Promise.all([heardA, heardB])

      // Server side: tone power of every frame B's pump writes to B's PC track. (A's track also
      // carries B's mic, whose leakage reaches the TTS bin, so only B's writes are an oracle.)
      const bState = (
        host.getClientMixer() as unknown as {
          peers: Map<string, { pcOutbound?: LocalAudioTrack }>
        }
      ).peers.get(PEER_B)!
      const serverWrites: Array<{ t: number; p: number }> = []
      bState.pcOutbound!.setWriteSampleTee((data) => {
        const l: number[] = []
        const r: number[] = []
        appendStereoChannels(l, r, Buffer.from(data as Uint8Array))
        serverWrites.push({ t: Date.now(), p: goertzelPower(Int16Array.from(l), MOCK_TTS_HZ) })
      })
      // B talks: its agent (shared-reply flag set) barges in.
      const talking = pumpMicTone(b.mic, 25)
      await waitUntil('barge_in', () => barges.length >= 1, 5_000)
      await Promise.all([
        settleResidue(rxA, 'A after barge'),
        settleResidue(rxB, 'B after barge'),
        talking,
      ])
      const [afterA, afterB] = await Promise.all([
        collect(rxA, 50, 'A after barge'),
        collect(rxB, 50, 'B after barge'),
      ])
      // Product oracle: from the barge on, B's pump writes no reply (at most the frame in flight).
      const bargeAt = barges[0]!
      await waitUntil(
        '50 server frames after barge',
        () => serverWrites.filter((w) => w.t >= bargeAt).length >= 50,
        5_000,
      )
      bState.pcOutbound!.setWriteSampleTee(null)
      const toneWrites = serverWrites.filter((w) => w.t >= bargeAt && w.p > TTS_ENERGY_POWER_MIN)
      expect(toneWrites.length).toBeLessThanOrEqual(1)
      // Client side, per frame and absolute: the old window-wide relative check failed on CI on a
      // single decoder-tail frame (power 876, floor 34) while the server wrote only zeros.
      const maxA = assertNoToneFramesStereo(
        afterA.left,
        afterA.right,
        MOCK_TTS_HZ,
        TTS_ENERGY_POWER_MIN,
        'A: reply stopped',
      )
      const maxB = assertNoToneFramesStereo(
        afterB.left,
        afterB.right,
        MOCK_TTS_HZ,
        TTS_ENERGY_POWER_MIN,
        'B: reply stopped',
      )
      console.log(`[residue] after barge: max frame power A ${maxA}, B ${maxB}`)
      // One interrupt event (B's); the speaker's flush adds none.
      expect(barges).toHaveLength(1)
    }, 120_000)
  },
)
