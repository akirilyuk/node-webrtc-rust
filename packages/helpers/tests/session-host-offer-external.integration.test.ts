/**
 * External offer (`SessionPod.createOfferForExternal` → `applyExternalAnswer`) against a real nwr
 * peer connection that answers, the way a telephony provider does:
 *
 * - the offer is audio only (no `m=application`), `a=setup:actpass`, candidates in the SDP;
 * - the SDK peer's answer reaches `connected`;
 * - transport-ready and the agent wait for the outbound gate; no RTP before it;
 * - a missing answer, a hangup before the answer and misuse of the API end in typed outcomes.
 */
import { afterAll, beforeAll, describe, expect, it } from 'vitest'

import { LocalAudioTrack, RTCPeerConnection, RTCSessionDescription } from '@node-webrtc-rust/sdk'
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

async function packetsFromServer(pc: RTCPeerConnection): Promise<number> {
  const stats = await readInboundAudioStats(pc, { timeoutMs: 1_000 })
  return stats?.packetsReceived ?? 0
}

async function makeAnswerer(label: string, offerSdp: string) {
  const pc = new RTCPeerConnection(defaultIceConfig)
  const mic = new LocalAudioTrack(`${label}-mic`, label)
  await pc.addTrack(mic)
  await pc.setRemoteDescription(new RTCSessionDescription({ type: 'offer', sdp: offerSdp }))
  await pc.setLocalDescription(await pc.createAnswer())
  await pc.gatheringComplete()
  return { pc, mic, answerSdp: pc.localDescription!.sdp }
}

describe.skipIf(typeof RTCPeerConnection !== 'function')('session host external offer', () => {
  let server: SignalingServer
  let pod: SessionPod
  const budget = new VoiceSessionBudget(4)
  const connected: string[] = []
  const transportReady: string[] = []
  const lost: Array<{ peerId: string; reason: PeerDisconnectReason }> = []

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
      log: () => undefined,
      voiceHandler: {
        onPeerTransportReady: (ctx) => {
          transportReady.push(ctx.peerId)
        },
        onPeerSignalingLost: (ctx, reason) => {
          lost.push({ peerId: ctx.peerId, reason })
        },
        onPeerConnected: (ctx) => {
          connected.push(ctx.peerId)
        },
        onPeerDisconnected: (ctx, reason) => {
          lost.push({ peerId: ctx.peerId, reason })
        },
      },
    })
  })

  afterAll(async () => {
    await pod.close().catch(() => undefined)
    resetProcessVoiceSessionBudget()
  })

  it('offers audio only, connects an SDK answerer, and holds transport-ready and RTP until the gate opens', async () => {
    const sessionId = 'session-ext-offer'
    const peerId = 'ext-call-1'
    await pod.ensureSession(sessionId)
    let answerer: Awaited<ReturnType<typeof makeAnswerer>> | undefined
    let stopMic: (() => void) | undefined
    try {
      const offerSdp = await pod.createOfferForExternal(sessionId, peerId)
      expect(offerSdp).toMatch(/^m=audio /m)
      expect(offerSdp).not.toMatch(/^m=application/m)
      expect(offerSdp).toMatch(/^a=setup:actpass/m)
      expect(offerSdp).toMatch(/^a=candidate:/m)

      answerer = await makeAnswerer('ext-1', offerSdp)
      await pod.applyExternalAnswer(sessionId, peerId, answerer.answerSdp)
      stopMic = startCallerAudio(answerer.mic)
      await waitFor(
        () => answerer!.pc.connectionState === 'connected',
        15_000,
        'answerer connected',
      )

      // Connected and gated: no notification, no agent, no RTP toward the remote.
      await sleep(1_500)
      expect(transportReady).not.toContain(peerId)
      expect(connected).not.toContain(peerId)
      expect(await packetsFromServer(answerer.pc)).toBe(0)

      expect(pod.setOutboundEnabled(sessionId, peerId, true)).toBe(true)
      await waitFor(() => connected.includes(peerId), 10_000, 'agent started after gate opened')
      expect(transportReady.filter((id) => id === peerId)).toHaveLength(1)
      await waitFor(
        async () => (await packetsFromServer(answerer!.pc)) > 0,
        10_000,
        'RTP after gate',
      )

      await pod.hangup(sessionId, peerId)
    } finally {
      stopMic?.()
      await answerer?.pc.close()
    }
  }, 60_000)

  it('an answer that never comes fires signaling lost once and frees the slot', async () => {
    const sessionId = 'session-ext-timeout'
    const peerId = 'ext-call-timeout'
    await pod.ensureSession(sessionId)
    const before = budget.snapshot().active
    await pod.createOfferForExternal(sessionId, peerId, { answerTimeoutMs: 200 })
    await waitFor(() => lost.some((d) => d.peerId === peerId), 5_000, 'signaling lost')
    await sleep(500)
    expect(lost.filter((d) => d.peerId === peerId)).toHaveLength(1)
    await waitFor(() => budget.snapshot().active === before, 5_000, 'budget lease released')
    // A late answer finds no session.
    await expect(pod.applyExternalAnswer(sessionId, peerId, 'v=0')).rejects.toMatchObject({
      code: 'no_session',
    })
  }, 30_000)

  it('hangup before the answer ends with reason hangup and frees the slot', async () => {
    const sessionId = 'session-ext-hangup'
    const peerId = 'ext-call-hangup'
    await pod.ensureSession(sessionId)
    const before = budget.snapshot().active
    await pod.createOfferForExternal(sessionId, peerId)
    await pod.hangup(sessionId, peerId)
    await waitFor(() => lost.some((d) => d.peerId === peerId), 5_000, 'close reason')
    expect(lost.filter((d) => d.peerId === peerId).map((d) => d.reason)).toEqual(['hangup'])
    await waitFor(() => budget.snapshot().active === before, 5_000, 'budget lease released')
  }, 30_000)

  it('applying the answer twice throws already_applied; an unknown peer throws no_session', async () => {
    const sessionId = 'session-ext-misuse'
    const peerId = 'ext-call-twice'
    await pod.ensureSession(sessionId)
    const offerSdp = await pod.createOfferForExternal(sessionId, peerId)
    const answerer = await makeAnswerer('ext-twice', offerSdp)
    try {
      await pod.applyExternalAnswer(sessionId, peerId, answerer.answerSdp)
      await expect(
        pod.applyExternalAnswer(sessionId, peerId, answerer.answerSdp),
      ).rejects.toMatchObject({ name: 'AcceptOfferError', code: 'already_applied' })
      await expect(
        pod.applyExternalAnswer(sessionId, 'ext-call-unknown', answerer.answerSdp),
      ).rejects.toMatchObject({ name: 'AcceptOfferError', code: 'no_session' })
      await pod.hangup(sessionId, peerId)
    } finally {
      await answerer.pc.close()
    }
  }, 30_000)

  it('an answer for a peer created by acceptOffer throws not_offering', async () => {
    const sessionId = 'session-ext-notoffer'
    await pod.ensureSession(sessionId)
    const offerer = new RTCPeerConnection(defaultIceConfig)
    await offerer.addTrack(new LocalAudioTrack('notoffer-mic', 'notoffer'))
    try {
      await offerer.setLocalDescription(await offerer.createOffer())
      await offerer.gatheringComplete()
      const offererSdp = offerer.localDescription!.sdp
      await pod.acceptOffer(sessionId, 'inbound-1', offererSdp)
      await expect(
        pod.applyExternalAnswer(sessionId, 'inbound-1', offererSdp),
      ).rejects.toMatchObject({ name: 'AcceptOfferError', code: 'not_offering' })
      await pod.hangup(sessionId, 'inbound-1')
    } finally {
      await offerer.close()
    }
  }, 30_000)

  it('an unparsable answer closes the peer, rethrows and frees the slot', async () => {
    const sessionId = 'session-ext-badsdp'
    const peerId = 'ext-bad-sdp'
    await pod.ensureSession(sessionId)
    const before = budget.snapshot().active
    await pod.createOfferForExternal(sessionId, peerId)
    const error = await pod.applyExternalAnswer(sessionId, peerId, 'v=0\r\n').then(
      () => undefined,
      (e: unknown) => e,
    )
    expect(error).toBeDefined()
    expect(error).not.toBeInstanceOf(AcceptOfferError)
    await waitFor(() => lost.some((d) => d.peerId === peerId), 5_000, 'signaling lost')
    await sleep(300)
    expect(lost.filter((d) => d.peerId === peerId)).toHaveLength(1)
    await waitFor(() => budget.snapshot().active === before, 5_000, 'budget lease released')
    await expect(pod.applyExternalAnswer(sessionId, peerId, 'v=0')).rejects.toMatchObject({
      code: 'no_session',
    })
  }, 30_000)
})
