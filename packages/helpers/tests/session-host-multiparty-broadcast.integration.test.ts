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
const PEER_C = 'client-mp-c'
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

/** Writes to one client's outbound track: native pump writes (tee) and JS `writeSample` calls. */
type TrackWrites = { native: number; js: number; jsBeforeStart: number }

/**
 * Counts every frame written to each client's outbound track, from the first write: wraps the
 * mixer's `startMixPump` so the native write tee and a JS `writeSample` wrapper are on the track
 * before the pump starts. The native pump notifies the tee after each write
 * (bindings mixer/mix_pump.rs), but `LocalAudioTrack::write_sample` does not (bindings media.rs:
 * "Tee is not notified here"), so the host's one kick frame at agent start is counted by the JS
 * wrapper. getStats().packetsSent is not used: it lagged under CPU load.
 */
function teePumpWrites(host: HostAccess): Map<string, TrackWrites> {
  const writes = new Map<string, TrackWrites>()
  type PumpMixer = { startMixPump(peerId: string, out: LocalAudioTrack): void }
  const patch = (mixer: PumpMixer): void => {
    const start = mixer.startMixPump.bind(mixer)
    mixer.startMixPump = (peerId, out) => {
      const w: TrackWrites = { native: 0, js: 0, jsBeforeStart: 0 }
      writes.set(peerId, w)
      let started = false
      out.setWriteSampleTee(() => {
        w.native++
      })
      const writeSample = out.writeSample.bind(out)
      out.writeSample = (data, durationMs) => {
        w.js++
        if (!started) w.jsBeforeStart++
        return writeSample(data, durationMs)
      }
      start(peerId, out)
      started = true
    }
  }
  // The host creates its mixer lazily, on the first voice session: wrap that first.
  const h = host as unknown as { ensureClientMixer(): PumpMixer | undefined }
  const ensure = h.ensureClientMixer.bind(h)
  let patched: PumpMixer | undefined
  h.ensureClientMixer = () => {
    const mixer = ensure()
    if (mixer && mixer !== patched) {
      patched = mixer
      patch(mixer)
    }
    return mixer
  }
  return writes
}

/** Bound for the write tee to catch up with the pump's own write counter. */
const TEE_DRAIN_BOUND_MS = 2_000

/**
 * Waits until the write tee has delivered every frame the native pump has written so far. The
 * pump enqueues the tee call and then increments `frames_written` (bindings mixer/mix_pump.rs
 * L260-L261), read here through `MixGraph.nativePumpStats(listener).framesWritten` (sdk
 * mix/AudioMixGraph.ts L270, bindings mixer/mix_graph.rs native_pump_stats). The tee is one
 * threadsafe function per track (bindings media.rs create_tee), so its calls reach JS in write
 * order; once `native >= framesWritten`, every frame written before the read is counted.
 */
async function drainTee(
  host: HostAccess,
  writes: Map<string, TrackWrites>,
  peerId: string,
): Promise<void> {
  const graph = (
    host.getClientMixer() as unknown as {
      graph: { nativePumpStats?(id: string): { framesWritten: number } | null | undefined }
    }
  ).graph
  const target = graph.nativePumpStats?.(peerId)?.framesWritten
  if (target === undefined) throw new Error(`no native pump stats for ${peerId}`)
  const deadline = Date.now() + TEE_DRAIN_BOUND_MS
  while (trackWrites(writes, peerId).native < target) {
    if (Date.now() > deadline) {
      throw new Error(
        `${peerId}: write tee at ${trackWrites(writes, peerId).native} did not reach framesWritten ` +
          `${target} within ${TEE_DRAIN_BOUND_MS} ms`,
      )
    }
    await new Promise<void>((resolve) => setImmediate(resolve))
  }
}

/** Bound for a client to receive every frame once the pumps are paused. */
const CLIENT_CONVERGE_BOUND_MS = 5_000

/** Counters for `peerId` (throws when the track was not wrapped before its pump started). */
function trackWrites(writes: Map<string, TrackWrites>, peerId: string): TrackWrites {
  const w = writes.get(peerId)
  if (!w) throw new Error(`no write counters for ${peerId} (startMixPump not wrapped in time)`)
  return { ...w }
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
      const pumpTee = teePumpWrites(host)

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
      // the writes to each client's track. The tee reaches JS asynchronously, so each write
      // snapshot comes after the client read and after the tee has caught up with the pump's own
      // write counter (drainTee): every frame a client had at its read is counted.
      const t0 = Date.now()
      const tW0 = Date.now()
      const [pktA0, pktB0] = await Promise.all([packetsReceived(a.pc), packetsReceived(b.pc)])
      await Promise.all([drainTee(host, pumpTee, PEER_A), drainTee(host, pumpTee, PEER_B)])
      const [wA0, wB0] = [trackWrites(pumpTee, PEER_A), trackWrites(pumpTee, PEER_B)]
      const [, heardA, heardB] = await Promise.all([
        pumpMicTone(a.mic, MIC_FRAMES),
        collect(rxA, MIC_FRAMES, 'A during own mic'),
        collect(rxB, MIC_FRAMES, 'B during A mic'),
      ])
      const [pktA1, pktB1] = await Promise.all([packetsReceived(a.pc), packetsReceived(b.pc)])
      const tClient1 = Date.now()
      await Promise.all([drainTee(host, pumpTee, PEER_A), drainTee(host, pumpTee, PEER_B)])
      const [wA1, wB1] = [trackWrites(pumpTee, PEER_A), trackWrites(pumpTee, PEER_B)]
      const serverWindowMs = Date.now() - tW0
      const seconds = (tClient1 - t0) / 1_000
      assertTonePresentStereo(heardB.left, heardB.right, MIC_TONE_HZ, "B hears A's mic")
      assertToneAbsentStereo(heardA.left, heardA.right, MIC_TONE_HZ, 'A does not hear itself')
      // Counted against the writes to each client's track (native pump tee + JS writeSample), not
      // getStats, which lagged under load.
      // No burst: at most one native pump frame per 20 ms tick over the window, +1 for the edge.
      // No duplication: client delta <= writes in the window + the residue at t0 (writes so far -
      // client packetsReceived), i.e. a client never has more packets than were written.
      // The old 40-60 pkt/s upper bound measured client receipts against wall time, so packets
      // written before t0 and processed by a starved client inside the window counted as a burst
      // (97 packets in 1.509 s on PR #659 CI). The 40 pkt/s lower bound (under-delivery) stays.
      const writeMax = Math.ceil(serverWindowMs / PUMP_TICK_MS) + 1
      for (const [label, pkt0, pkt1, w0, w1] of [
        ['A', pktA0, pktA1, wA0, wA1],
        ['B', pktB0, pktB1, wB0, wB1],
      ] as const) {
        const all0 = w0.native + w0.js
        const all1 = w1.native + w1.js
        const counters =
          `${label}: client ${pkt0}->${pkt1} (+${pkt1 - pkt0}), native writes ${w0.native}->${w1.native} ` +
          `(+${w1.native - w0.native}), js writes ${w0.js}->${w1.js}, residue at t0 ${all0 - pkt0}, ` +
          `client window ${seconds}s, write window ${serverWindowMs}ms, write max ${writeMax}`
        console.log(`[rate] ${counters}`)
        expect(w1.native - w0.native, `pump burst. ${counters}`).toBeLessThanOrEqual(writeMax)
        expect(pkt1 - pkt0, `client got more than written. ${counters}`).toBeLessThanOrEqual(
          all1 - all0 + (all0 - pkt0),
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

      // 5) Every packet a client got was written once: the extra packet is the host's kick frame
      // (exactly one JS-path write per track, after the pump started), and the native tee did not
      // also count it. Pause both pumps (the ack comes after the last write), let the tee catch up
      // with framesWritten, then the client must reach exactly native + JS writes and never pass
      // it. If the tee had also counted the kick, the client would stay one short.
      const pumpMixer = host.getClientMixer()!
      await Promise.all([pumpMixer.pauseMixPump(PEER_A), pumpMixer.pauseMixPump(PEER_B)])
      await Promise.all([drainTee(host, pumpTee, PEER_A), drainTee(host, pumpTee, PEER_B)])
      for (const [label, peer, pc] of [
        ['A', PEER_A, a.pc],
        ['B', PEER_B, b.pc],
      ] as const) {
        const w = trackWrites(pumpTee, peer)
        expect(w.js, `${label}: JS-path writes`).toBe(1)
        expect(w.jsBeforeStart, `${label}: JS write before startMixPump`).toBe(0)
        const total = w.native + w.js
        const deadline = Date.now() + CLIENT_CONVERGE_BOUND_MS
        let pkt = await packetsReceived(pc)
        while (pkt < total && Date.now() < deadline) {
          await new Promise<void>((resolve) => setTimeout(resolve, 20))
          pkt = await packetsReceived(pc)
        }
        console.log(`[kick] ${label}: client ${pkt}, native ${w.native} + js ${w.js} = ${total}`)
        expect(pkt, `${label}: client packets vs native + JS writes after pause`).toBe(total)
        expect(trackWrites(pumpTee, peer).native, `${label}: write after pause`).toBe(w.native)
      }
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
      // B's server writes, in write order (one tee queue per track); lossIdx = writes seen when
      // the source loss reached JS.
      const serverWrites: number[] = []
      let lossIdx = -1
      host = new VoiceAgentSessionHost(hostSignaling, defaultIceConfig.iceServers, {
        voiceConfig: { stt: { provider: 'mock' }, tts: { provider: 'mock' } },
        sessionMode: 'voice',
        sessionBudget: new VoiceSessionBudget(4),
        ttsBroadcast: true,
        defaultMixGroupId: SESSION_ID,
        onTtsSourceLost: (fields) => {
          lost.push({ ...fields, at: Date.now() })
          if (lossIdx < 0) lossIdx = serverWrites.length
        },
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
      bState.pcOutbound!.setWriteSampleTee((data) => {
        const l: number[] = []
        const r: number[] = []
        appendStereoChannels(l, r, Buffer.from(data as Uint8Array))
        serverWrites.push(goertzelPower(Int16Array.from(l), MOCK_TTS_HZ))
      })
      clients.splice(clients.indexOf(a), 1)
      closeClient(a)
      await waitUntil('source lost', () => lost.length >= 1, 15_000)
      expect(lost.map((f) => f.peerId)).toEqual([PEER_A])
      // Product oracle, by write order (tee calls arrive in write order; their arrival time is not
      // the write time): once B's pump has written its first all-zero frame after the loss, it
      // writes no reply frame again.
      await waitUntil(
        '50 server frames after loss',
        () => lossIdx >= 0 && serverWrites.length - lossIdx >= 50,
        5_000,
      )
      bState.pcOutbound!.setWriteSampleTee(null)
      const firstZero = serverWrites.findIndex((p, i) => i >= lossIdx && p === 0)
      const logFrom = Math.max(0, lossIdx - 3)
      const writesLog = serverWrites
        .slice(logFrom, lossIdx + 50)
        .map((p) => (p > TTS_ENERGY_POWER_MIN ? 'T' : p === 0 ? '0' : '~'))
        .join('')
      expect(firstZero, `no all-zero write after the loss: ${writesLog}`).toBeGreaterThanOrEqual(0)
      const toneAfterZero = serverWrites.slice(firstZero).filter((p) => p > TTS_ENERGY_POWER_MIN)
      expect(toneAfterZero.length, `reply written after the loss: ${writesLog}`).toBe(0)
      console.log(
        `[n3] B writes from index ${logFrom} (loss reached JS at index ${lossIdx}; T tone, 0 zero, ~ other): ${writesLog}`,
      )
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
      // B's server writes, in write order (one tee queue per track); bargeIdx = writes seen when
      // the barge_in event reached JS.
      const serverWrites: number[] = []
      let bargeIdx = -1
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
            if (event.type !== 'barge_in') return
            barges.push(Date.now())
            if (bargeIdx < 0) bargeIdx = serverWrites.length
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
      bState.pcOutbound!.setWriteSampleTee((data) => {
        const l: number[] = []
        const r: number[] = []
        appendStereoChannels(l, r, Buffer.from(data as Uint8Array))
        serverWrites.push(goertzelPower(Int16Array.from(l), MOCK_TTS_HZ))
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
      // Product oracle, by write order (tee calls arrive in write order; their arrival time is not
      // the write time): once B's pump has written its first all-zero frame after the barge, it
      // writes no reply frame again.
      await waitUntil(
        '50 server frames after barge',
        () => bargeIdx >= 0 && serverWrites.length - bargeIdx >= 50,
        5_000,
      )
      bState.pcOutbound!.setWriteSampleTee(null)
      const firstZero = serverWrites.findIndex((p, i) => i >= bargeIdx && p === 0)
      const logFrom = Math.max(0, bargeIdx - 3)
      const writesLog = serverWrites
        .slice(logFrom, bargeIdx + 50)
        .map((p) => (p > TTS_ENERGY_POWER_MIN ? 'T' : p === 0 ? '0' : '~'))
        .join('')
      expect(firstZero, `no all-zero write after the barge: ${writesLog}`).toBeGreaterThanOrEqual(0)
      const toneAfterZero = serverWrites.slice(firstZero).filter((p) => p > TTS_ENERGY_POWER_MIN)
      expect(toneAfterZero.length, `reply written after the flush: ${writesLog}`).toBe(0)
      console.log(
        `[n4] B writes from index ${logFrom} (barge reached JS at index ${bargeIdx}; T tone, 0 zero, ~ other): ${writesLog}`,
      )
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

    it("N6: audience 'self' reaches only the target (0 frames elsewhere); 'all' unchanged; only the target can barge", async () => {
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
      let barges = 0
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
            if (event.type === 'barge_in') barges++
          },
        } as never,
      }) as HostAccess

      const a = await connectClient(wsUrl, PEER_A)
      clients.push(a)
      await waitUntil('A active', () => host!.isVoiceClientActive(PEER_A))
      const b = await connectClient(wsUrl, PEER_B)
      clients.push(b)
      await waitUntil('B active', () => host!.isVoiceClientActive(PEER_B))
      const c = await connectClient(wsUrl, PEER_C)
      clients.push(c)
      await waitUntil('C active', () => host!.isVoiceClientActive(PEER_C))
      const rxA = createLiveInboundReader(a.agentAudio)
      const rxB = createLiveInboundReader(b.agentAudio)
      const rxC = createLiveInboundReader(c.agentAudio)
      readers.push(rxA, rxB, rxC)

      // Server write oracle: reply-tone frames each peer's pump writes to its PC track. The
      // counters are only read in phases where no mic tone is playing.
      const mixer = host.getClientMixer()!
      const peers = (mixer as unknown as { peers: Map<string, { pcOutbound?: LocalAudioTrack }> })
        .peers
      const toneWrites = new Map<string, number>()
      const totalWrites = new Map<string, number>()
      for (const id of [PEER_A, PEER_B, PEER_C]) {
        toneWrites.set(id, 0)
        totalWrites.set(id, 0)
        peers.get(id)!.pcOutbound!.setWriteSampleTee((data) => {
          totalWrites.set(id, totalWrites.get(id)! + 1)
          const l: number[] = []
          const r: number[] = []
          appendStereoChannels(l, r, Buffer.from(data as Uint8Array))
          if (goertzelPower(Int16Array.from(l), MOCK_TTS_HZ) > TTS_ENERGY_POWER_MIN) {
            toneWrites.set(id, toneWrites.get(id)! + 1)
          }
        })
      }
      const tones = (id: string): number => toneWrites.get(id)!
      /** Waits until every write the native pump has made so far reached the tee (see drainTee). */
      const drainTones = async (): Promise<void> => {
        const graph = (
          mixer as unknown as {
            graph: { nativePumpStats?(id: string): { framesWritten: number } | null | undefined }
          }
        ).graph
        for (const id of toneWrites.keys()) {
          const target = graph.nativePumpStats?.(id)?.framesWritten
          if (target === undefined) throw new Error(`no native pump stats for ${id}`)
          const deadline = Date.now() + TEE_DRAIN_BOUND_MS
          while (totalWrites.get(id)! < target) {
            if (Date.now() > deadline) throw new Error(`${id}: tee did not reach ${target}`)
            await new Promise<void>((resolve) => setImmediate(resolve))
          }
        }
      }
      const resetTones = (): void => {
        for (const id of toneWrites.keys()) toneWrites.set(id, 0)
      }

      // 1) 'self' on B: only B hears the reply, A and C get 0 reply frames (server and client).
      host.setTtsSource(PEER_B, { audience: 'self' })
      expect(mixer.ttsBroadcastStats()).toMatchObject({ source: PEER_B, audience: 'self' })
      const selfCountB = countTtsFrames(rxB, 'B self reply')
      const quietA = collect(rxA, 150, 'A during B self reply')
      const quietC = collect(rxC, 150, 'C during B self reply')
      await host.sessions.get(PEER_B)!.agent!.sendTextToTTS('hello')
      const [framesSelfB, heardA, heardC] = await Promise.all([selfCountB, quietA, quietC])
      assertNoToneFramesStereo(heardA.left, heardA.right, MOCK_TTS_HZ, TTS_ENERGY_POWER_MIN, 'A')
      assertNoToneFramesStereo(heardC.left, heardC.right, MOCK_TTS_HZ, TTS_ENERGY_POWER_MIN, 'C')
      expect(framesSelfB).toBeGreaterThan(10)
      await drainTones()
      expect(tones(PEER_A), 'A reply frames written').toBe(0)
      expect(tones(PEER_C), 'C reply frames written').toBe(0)
      expect(tones(PEER_B), 'B reply frames written').toBeGreaterThan(10)
      // The target's own count matches what B heard (played once, no burst).
      expect(Math.abs(tones(PEER_B) - framesSelfB)).toBeLessThanOrEqual(
        Math.max(3, framesSelfB * 0.2),
      )

      // 2) Switch to 'all': everyone hears the next reply once, for as long as B did alone.
      resetTones()
      host.setTtsSource(PEER_B, { audience: 'all' })
      expect(mixer.ttsBroadcastStats()).toMatchObject({ source: PEER_B, audience: 'all' })
      const counts = [rxA, rxB, rxC].map((rx, i) => countTtsFrames(rx, `all reply ${i}`))
      await host.sessions.get(PEER_B)!.agent!.sendTextToTTS('hello')
      const allCounts = await Promise.all(counts)
      await drainTones()
      for (const n of allCounts) {
        expect(Math.abs(n - framesSelfB)).toBeLessThanOrEqual(Math.max(3, framesSelfB * 0.2))
      }
      for (const id of [PEER_A, PEER_B, PEER_C]) {
        expect(Math.abs(tones(id) - framesSelfB), `${id} writes`).toBeLessThanOrEqual(
          Math.max(3, framesSelfB * 0.2),
        )
      }

      // 3) 'self' again, a long reply. A talks: no barge_in, the reply is not flushed.
      host.setTtsSource(PEER_B, { audience: 'self' })
      const discardedBefore = mixer.ttsBroadcastStats().handoverDiscardedFrames
      const targetHears = collectTts(rxB, 10, 'B hears long self reply')
      void host.sessions
        .get(PEER_B)!
        .agent!.sendTextToTTS('hello '.repeat(40).trim())
        .catch(() => undefined)
      await targetHears
      await pumpMicTone(a.mic, 40)
      await delay(200)
      expect(barges, 'A speaking during B self reply').toBe(0)
      expect(mixer.ttsBroadcastStats().handoverDiscardedFrames).toBe(discardedBefore)

      // 4) B talks: its own barge-in flushes its reply, one barge_in.
      await pumpMicTone(b.mic, 25)
      await waitUntil('barge_in from the target', () => barges >= 1, 5_000)
      await settleResidue(rxB, 'B after own barge')
      const afterB = await collect(rxB, 50, 'B after own barge')
      assertNoToneFramesStereo(afterB.left, afterB.right, MOCK_TTS_HZ, TTS_ENERGY_POWER_MIN, 'B')
      expect(barges).toBe(1)
    }, 180_000)
  },
)
