/**
 * Answer mode (`SessionPod.acceptOffer` → `VoiceAgentSessionHost.acceptOffer`) against a real
 * nwr peer connection that offers, the way a telephony gateway does:
 *
 * - the answer is audio only (no `m=application`), non-trickle (candidates in the SDP);
 * - the agent does not start on `connected` while the outbound gate is closed, and no RTP
 *   reaches the remote; after `setOutboundEnabled(true)` the agent starts and RTP arrives;
 * - `hangup` closes the peer with reason `hangup`.
 */
import { afterAll, beforeAll, describe, expect, it, vi } from 'vitest'

import {
  LocalAudioTrack,
  RTCPeerConnection,
  RTCSessionDescription,
  opusStereoPreference,
} from '@node-webrtc-rust/sdk'
import { SignalingServer } from '@node-webrtc-rust/signaling'

import { readInboundAudioStats } from '../src/inbound-audio-stats.js'
import { PCM_FRAME_DURATION_MS, PCM_FULL_FRAME_BYTES } from '../src/pcm.js'
import { SessionPod } from '../src/session-pod.js'
import { AcceptOfferError } from '../src/voice-agent-session-host.js'
import type { PeerDisconnectReason } from '../src/voice-session-handler.js'
import { VoiceSessionBudget, resetProcessVoiceSessionBudget } from '../src/voice-session-budget.js'
import { defaultIceConfig } from './mix-three-client-helpers.js'

const SILENCE = Buffer.alloc(PCM_FULL_FRAME_BYTES)

const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms))

async function waitFor(pred: () => boolean | Promise<boolean>, timeoutMs: number, what: string) {
  const deadline = Date.now() + timeoutMs
  while (Date.now() < deadline) {
    if (await pred()) return
    await sleep(50)
  }
  throw new Error(`timed out after ${timeoutMs}ms waiting for ${what}`)
}

/** Paced silence from the caller (one writer, anchored at start; frame n due at anchor + n×20 ms). */
function startCallerAudio(
  track: LocalAudioTrack,
  frameFor: () => Buffer = () => SILENCE,
): () => void {
  let stopped = false
  const anchor = Date.now()
  let n = 0
  void (async () => {
    while (!stopped) {
      await track.writeSample(frameFor(), PCM_FRAME_DURATION_MS).catch(() => undefined)
      n += 1
      const due = anchor + n * PCM_FRAME_DURATION_MS
      await sleep(Math.max(0, due - Date.now()))
    }
  })()
  return () => {
    stopped = true
  }
}

/** RMS of the left channel of 48 kHz stereo s16le PCM. */
function frameRms(pcm: Buffer): number {
  let sum = 0
  let n = 0
  for (let i = 0; i + 1 < pcm.length; i += 4) {
    const v = pcm.readInt16LE(i)
    sum += v * v
    n += 1
  }
  return n ? Math.sqrt(sum / n) : 0
}

/** 20 ms of a 1 kHz sine (amplitude 10000), 48 kHz stereo: 20 whole periods, phase-continuous. */
function toneFrame(): Buffer {
  const buf = Buffer.alloc(PCM_FULL_FRAME_BYTES)
  for (let i = 0; i < 960; i++) {
    const v = Math.round(10_000 * Math.sin((2 * Math.PI * 1000 * i) / 48_000))
    buf.writeInt16LE(v, i * 4)
    buf.writeInt16LE(v, i * 4 + 2)
  }
  return buf
}

/** A caller peer with one audio track and a fully gathered offer. */
async function makeCaller(label: string) {
  const pc = new RTCPeerConnection(defaultIceConfig)
  const mic = new LocalAudioTrack(`${label}-mic`, label)
  await pc.addTrack(mic)
  await pc.setLocalDescription(await pc.createOffer())
  await pc.gatheringComplete()
  return { pc, mic, offerSdp: pc.localDescription!.sdp }
}

async function packetsFromServer(pc: RTCPeerConnection): Promise<number> {
  const stats = await readInboundAudioStats(pc, { timeoutMs: 1_000 })
  return stats?.packetsReceived ?? 0
}

describe.skipIf(typeof RTCPeerConnection !== 'function')('session host answer mode', () => {
  let server: SignalingServer
  let pod: SessionPod
  const budget = new VoiceSessionBudget(4)
  const connected: string[] = []
  const transportReady: string[] = []
  const disconnected: Array<{ peerId: string; reason: PeerDisconnectReason }> = []
  const logs: string[] = []
  /** Peers whose handler calls `ctx.speak` at transport-ready (before the gate opens). */
  const speakAtTransportReady = new Set<string>()
  /** Per peer: RMS of every inbound frame the agent read (STT input), via `wrapAudioTracks`. */
  const sttInputRms = new Map<string, number[]>()
  const speakResults: Array<Promise<void>> = []

  beforeAll(async () => {
    resetProcessVoiceSessionBudget()
    server = new SignalingServer({ port: 0 })
    await server.listen(0, '127.0.0.1')
    pod = new SessionPod(server, {
      signalingUrl: `ws://127.0.0.1:${server.port}`,
      iceServers: defaultIceConfig.iceServers,
      sessionMode: 'voice',
      teardownIdleSessions: false,
      voiceConfig: { stt: { provider: 'mock' }, tts: { provider: 'mock' } },
      sessionBudget: budget,
      log: (line) => {
        logs.push(line)
      },
      wrapAudioTracks: ({ peerId, inbound, outbound }) => {
        const seen = sttInputRms.get(peerId)
        if (!seen || !inbound) return { outbound }
        const read = inbound.readSample.bind(inbound)
        const spied = Object.create(inbound) as typeof inbound
        spied.readSample = async () => {
          const pcm = await read()
          seen.push(frameRms(pcm))
          return pcm
        }
        return { inbound: spied, outbound }
      },
      voiceHandler: {
        onPeerTransportReady: (ctx) => {
          transportReady.push(ctx.peerId)
          if (speakAtTransportReady.has(ctx.peerId)) speakResults.push(ctx.speak('hello there'))
        },
        onPeerSignalingLost: (ctx, reason) => {
          disconnected.push({ peerId: ctx.peerId, reason })
        },
        onPeerConnected: (ctx) => {
          connected.push(ctx.peerId)
        },
        onPeerDisconnected: (ctx, reason) => {
          disconnected.push({ peerId: ctx.peerId, reason })
        },
      },
    })
  })

  afterAll(async () => {
    await pod.close().catch(() => undefined)
    resetProcessVoiceSessionBudget()
  })

  it('answers audio-only, holds RTP and the agent until the gate opens, then hangs up', async () => {
    const sessionId = 'session-answer-mode'
    const peerId = 'wa-call-1'
    await pod.ensureSession(sessionId)

    const caller = new RTCPeerConnection(defaultIceConfig)
    const mic = new LocalAudioTrack('caller-mic', 'caller')
    await caller.addTrack(mic)
    let stopMic: (() => void) | undefined
    try {
      const offer = await caller.createOffer()
      await caller.setLocalDescription(offer)
      await caller.gatheringComplete()
      const offerSdp = caller.localDescription!.sdp

      const answerSdp = await pod.acceptOffer(sessionId, peerId, offerSdp)
      expect(answerSdp).toMatch(/^m=audio /m)
      expect(answerSdp).not.toMatch(/^m=application/m)
      expect(answerSdp).toMatch(/^a=candidate:/m)
      expect(answerSdp).toMatch(/^a=ice-ufrag:/m)

      // A second offer for the same peer is refused with a typed error.
      await expect(pod.acceptOffer(sessionId, peerId, offerSdp)).rejects.toMatchObject({
        name: 'AcceptOfferError',
        code: 'peer_exists',
      })

      await caller.setRemoteDescription(
        new RTCSessionDescription({ type: 'answer', sdp: answerSdp }),
      )
      stopMic = startCallerAudio(mic)
      await waitFor(() => caller.connectionState === 'connected', 15_000, 'caller connected')
      await waitFor(() => transportReady.includes(peerId), 5_000, 'transport ready on host')

      // Gate closed: connected, but the agent has not started and nothing is sent to the caller.
      await sleep(1_500)
      expect(connected).not.toContain(peerId)
      expect(await packetsFromServer(caller)).toBe(0)

      expect(pod.setOutboundEnabled(sessionId, peerId, true)).toBe(true)
      await waitFor(() => connected.includes(peerId), 10_000, 'agent started after gate opened')
      await waitFor(async () => (await packetsFromServer(caller)) > 0, 10_000, 'RTP after gate')

      // An open gate cannot be closed again.
      expect(() => pod.setOutboundEnabled(sessionId, peerId, false)).toThrow(/cannot close/)

      await pod.hangup(sessionId, peerId)
      await waitFor(
        () => disconnected.some((d) => d.peerId === peerId),
        5_000,
        'onPeerDisconnected',
      )
      expect(disconnected.find((d) => d.peerId === peerId)?.reason).toBe('hangup')
    } finally {
      stopMic?.()
      await caller.close()
    }
  }, 60_000)

  it('rejects an unknown session slot with AcceptOfferError', async () => {
    await expect(pod.acceptOffer('no-such-session', 'p', 'v=0')).rejects.toBeInstanceOf(
      AcceptOfferError,
    )
  })

  it('a bad offer SDP closes everything and frees the budget slot', async () => {
    const sessionId = 'session-answer-bad-sdp'
    await pod.ensureSession(sessionId)
    const before = budget.snapshot().active
    await expect(pod.acceptOffer(sessionId, 'bad-peer', 'not an sdp')).rejects.toBeTruthy()
    await waitFor(() => budget.snapshot().active === before, 5_000, 'budget lease released')
    // The slot is free again: a valid offer for the same peer id is answered.
    const caller = new RTCPeerConnection(defaultIceConfig)
    try {
      await caller.addTrack(new LocalAudioTrack('caller-mic-2', 'caller'))
      const offer = await caller.createOffer()
      await caller.setLocalDescription(offer)
      await caller.gatheringComplete()
      const answer = await pod.acceptOffer(sessionId, 'bad-peer', caller.localDescription!.sdp)
      expect(answer).toMatch(/^m=audio /m)
      await pod.hangup(sessionId, 'bad-peer')
    } finally {
      await caller.close()
    }
  }, 30_000)

  it('speak before the gate opens is dropped and counted', async () => {
    const sessionId = 'session-answer-speak'
    const peerId = 'wa-call-speak'
    await pod.ensureSession(sessionId)
    speakAtTransportReady.add(peerId)
    const caller = await makeCaller('speak')
    let stopMic: (() => void) | undefined
    try {
      const answer = await pod.acceptOffer(sessionId, peerId, caller.offerSdp)
      await caller.pc.setRemoteDescription(
        new RTCSessionDescription({ type: 'answer', sdp: answer }),
      )
      stopMic = startCallerAudio(caller.mic)
      await waitFor(() => transportReady.includes(peerId), 15_000, 'transport ready')
      await Promise.all(speakResults)
      expect(
        logs.some((l) => l.includes(`[voice ${peerId}] tts dropped before outbound gate`)),
      ).toBe(true)

      pod.setOutboundEnabled(sessionId, peerId, true)
      await waitFor(
        () =>
          logs.some((l) =>
            l.includes(`[voice ${peerId}] outbound gate open droppedTtsBeforeGate=1 `),
          ),
        5_000,
        'gate-open log with droppedTtsBeforeGate=1',
      )
      // Hang up only after the agent started: a close while VoiceAgent.start is still running
      // quarantines the lease (existing teardown behaviour, same in offer mode).
      await waitFor(() => connected.includes(peerId), 10_000, 'agent started')
      await pod.hangup(sessionId, peerId)
    } finally {
      stopMic?.()
      await caller.pc.close()
    }
  }, 30_000)

  it('caller audio sent before the gate opens never reaches the STT input', async () => {
    const sessionId = 'session-answer-inbound'
    const peerId = 'wa-call-inbound'
    await pod.ensureSession(sessionId)
    const rms: number[] = []
    sttInputRms.set(peerId, rms)
    const caller = await makeCaller('inbound')
    const tone = toneFrame()
    let loud = true
    let stopMic: (() => void) | undefined
    try {
      const answer = await pod.acceptOffer(sessionId, peerId, caller.offerSdp)
      await caller.pc.setRemoteDescription(
        new RTCSessionDescription({ type: 'answer', sdp: answer }),
      )
      // Loud caller audio while the gate is closed: without the pre-gate drain it would sit in
      // the inbound buffer and reach STT as a burst when the agent attaches.
      stopMic = startCallerAudio(caller.mic, () => (loud ? tone : SILENCE))
      await waitFor(() => transportReady.includes(peerId), 15_000, 'transport ready')
      await sleep(1_500)
      loud = false
      await sleep(300)

      pod.setOutboundEnabled(sessionId, peerId, true)
      await waitFor(() => connected.includes(peerId), 10_000, 'agent started')
      await waitFor(() => rms.length >= 25, 10_000, 'STT input frames after the gate')
      const gateLog = logs.find((l) => l.includes(`[voice ${peerId}] outbound gate open`))
      const dropped = Number(/droppedInboundBeforeGate=(\d+)/.exec(gateLog ?? '')?.[1] ?? '0')
      expect(dropped).toBeGreaterThan(0)
      expect(rms.filter((v) => v > 1_000)).toEqual([])
      await pod.hangup(sessionId, peerId)
    } finally {
      stopMic?.()
      await caller.pc.close()
    }
  }, 40_000)

  it('hangup racing acceptOffer ends with reason hangup and frees the slot', async () => {
    const sessionId = 'session-answer-race'
    const peerId = 'wa-call-race'
    await pod.ensureSession(sessionId)
    const before = budget.snapshot().active
    const first = await makeCaller('race-1')
    const second = await makeCaller('race-2')
    try {
      const pending = pod.acceptOffer(sessionId, peerId, first.offerSdp)
      await pod.hangup(sessionId, peerId)
      const settled = await pending.then(
        (sdp) => ({ sdp }),
        (error: unknown) => ({ error }),
      )
      if ('error' in settled) expect(settled.error).toBeInstanceOf(AcceptOfferError)
      await waitFor(() => disconnected.some((d) => d.peerId === peerId), 5_000, 'close reason')
      expect(disconnected.filter((d) => d.peerId === peerId).map((d) => d.reason)).toEqual([
        'hangup',
      ])

      await waitFor(() => budget.snapshot().active === before, 5_000, 'budget lease released')
      const again = await pod.acceptOffer(sessionId, peerId, second.offerSdp)
      expect(again).toMatch(/^m=audio /m)
      await pod.hangup(sessionId, peerId)
    } finally {
      await first.pc.close()
      await second.pc.close()
    }
  }, 30_000)

  it('gather timeout throws AcceptOfferError gather_timeout and frees the slot', async () => {
    const sessionId = 'session-answer-gather'
    const peerId = 'wa-call-gather'
    await pod.ensureSession(sessionId)
    const before = budget.snapshot().active
    const first = await makeCaller('gather-1')
    const second = await makeCaller('gather-2')
    const stuck = vi
      .spyOn(RTCPeerConnection.prototype, 'gatheringComplete')
      .mockImplementationOnce(() => new Promise<void>(() => {}))
    try {
      const startedAt = Date.now()
      await expect(
        pod.acceptOffer(sessionId, peerId, first.offerSdp, { gatherTimeoutMs: 200 }),
      ).rejects.toMatchObject({ name: 'AcceptOfferError', code: 'gather_timeout' })
      expect(Date.now() - startedAt).toBeLessThan(1_000)
      stuck.mockRestore()
      await waitFor(() => budget.snapshot().active === before, 5_000, 'budget lease released')

      const answer = await pod.acceptOffer(sessionId, peerId, second.offerSdp)
      expect(answer).toMatch(/^m=audio /m)
      await pod.hangup(sessionId, peerId)
    } finally {
      stuck.mockRestore()
      await first.pc.close()
      await second.pc.close()
    }
  }, 30_000)

  it("the answer records the offer's stereo preference on the client mixer (offer-mode parity)", async () => {
    const sessionId = 'session-answer-stereo'
    const peerId = 'wa-call-stereo'
    await pod.ensureSession(sessionId)
    const host = (pod as unknown as { slots: Map<string, { host: object }> }).slots.get(sessionId)!
      .host as { clientMixer?: unknown }
    const setListenerReceivesStereo = vi.fn()
    const realMixer = host.clientMixer
    // Records calls; every other mixer method is a no-op until the real mixer is put back.
    host.clientMixer = new Proxy(
      { setListenerReceivesStereo },
      {
        get: (target, prop) =>
          prop in target ? target[prop as keyof typeof target] : () => undefined,
      },
    )
    const caller = await makeCaller('stereo')
    try {
      await pod.acceptOffer(sessionId, peerId, caller.offerSdp)
      expect(setListenerReceivesStereo).toHaveBeenCalledTimes(1)
      expect(setListenerReceivesStereo.mock.calls[0]![0]).toBe(peerId)
      expect(setListenerReceivesStereo.mock.calls[0]![1]).toBe(
        opusStereoPreference(caller.offerSdp),
      )
      host.clientMixer = realMixer
      await pod.hangup(sessionId, peerId)
    } finally {
      host.clientMixer = realMixer
      await caller.pc.close()
    }
  }, 30_000)
})
