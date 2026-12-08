/**
 * Answer mode (`SessionPod.acceptOffer` → `VoiceAgentSessionHost.acceptOffer`) against a real
 * nwr peer connection that offers, the way a telephony gateway does:
 *
 * - the answer is audio only (no `m=application`), non-trickle (candidates in the SDP);
 * - the agent does not start on `connected` while the outbound gate is closed, and no RTP
 *   reaches the remote; after `setOutboundEnabled(true)` the agent starts and RTP arrives;
 * - `hangup` closes the peer with reason `hangup`.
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
function startCallerAudio(track: LocalAudioTrack): () => void {
  let stopped = false
  const frame = Buffer.alloc(PCM_FULL_FRAME_BYTES)
  const anchor = Date.now()
  let n = 0
  void (async () => {
    while (!stopped) {
      await track.writeSample(frame, PCM_FRAME_DURATION_MS).catch(() => undefined)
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

describe.skipIf(typeof RTCPeerConnection !== 'function')('session host answer mode', () => {
  let server: SignalingServer
  let pod: SessionPod
  const connected: string[] = []
  const transportReady: string[] = []
  const disconnected: Array<{ peerId: string; reason: PeerDisconnectReason }> = []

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
      sessionBudget: new VoiceSessionBudget(2),
      voiceHandler: {
        onPeerTransportReady: (ctx) => {
          transportReady.push(ctx.peerId)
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
    await expect(pod.acceptOffer(sessionId, 'bad-peer', 'not an sdp')).rejects.toBeTruthy()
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
})
