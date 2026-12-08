/**
 * The peer goes away while `VoiceAgent.start` is still running (real peers, real native agent
 * with mock providers, `start` held open by a gate).
 *
 * Before the fix the host called `stop` at once, got "voice agent not running", quarantined the
 * lease and demanded a pod recycle. Now teardown waits for start, stops normally, frees the slot
 * and leaves the pod assignable. The end reason is registered when the peer is lost, not after
 * the wait.
 *
 * - offer mode: the client disconnects during start;
 * - answer mode: the caller hangs up (`pod.hangup`) right after the gate opened.
 */
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

import { LocalAudioTrack, RTCPeerConnection, RTCSessionDescription } from '@node-webrtc-rust/sdk'
import { VoiceAgent } from '@node-webrtc-rust/sdk/voice'
import { autoNegotiate, SignalingClient, SignalingServer } from '@node-webrtc-rust/signaling'

import { PCM_FRAME_DURATION_MS, PCM_FULL_FRAME_BYTES } from '../src/pcm.js'
import { SessionPod } from '../src/session-pod.js'
import { resetProcessVoiceSessionBudget, VoiceSessionBudget } from '../src/voice-session-budget.js'
import type { PeerDisconnectReason } from '../src/voice-session-handler.js'
import { defaultIceConfig, delay, waitForConnection } from './mix-three-client-helpers.js'

const SILENCE = Buffer.alloc(PCM_FULL_FRAME_BYTES)

/** Paced silence (frame n due at anchor + n x 20 ms): the host only starts the agent once audio flows. */
function startMicAudio(track: LocalAudioTrack): () => void {
  let stopped = false
  const anchor = Date.now()
  void (async () => {
    for (let n = 1; !stopped; n++) {
      await track.writeSample(SILENCE, PCM_FRAME_DURATION_MS).catch(() => undefined)
      await delay(Math.max(0, anchor + n * PCM_FRAME_DURATION_MS - Date.now()))
    }
  })()
  return () => {
    stopped = true
  }
}

async function waitFor(pred: () => boolean, timeoutMs: number, what: string) {
  const deadline = Date.now() + timeoutMs
  while (Date.now() < deadline) {
    if (pred()) return
    await delay(25)
  }
  throw new Error(`timed out after ${timeoutMs}ms waiting for ${what}`)
}

describe.skipIf(typeof RTCPeerConnection !== 'function')(
  'peer lost while VoiceAgent.start is in flight (integration)',
  () => {
    let server: SignalingServer
    let pod: SessionPod
    let wsUrl: string
    // One lease: the next session only works when the first one's lease was released.
    const budget = new VoiceSessionBudget(1)
    const reasons: Array<{ peerId: string; reason: PeerDisconnectReason; atMs: number }> = []
    const connected: string[] = []
    let startEntered: string[] = []
    let releaseStart!: () => void
    let gate: Promise<void>
    let gateStartsRemaining: number
    const realStart = VoiceAgent.prototype.start

    beforeEach(async () => {
      resetProcessVoiceSessionBudget()
      reasons.length = 0
      connected.length = 0
      startEntered = []
      gate = new Promise<void>((resolve) => {
        releaseStart = resolve
      })
      gateStartsRemaining = 1
      // The first `start` is held open until `releaseStart()`; later ones run normally.
      vi.spyOn(VoiceAgent.prototype, 'start').mockImplementation(async function (
        this: VoiceAgent,
        ...args: Parameters<VoiceAgent['start']>
      ) {
        if (gateStartsRemaining > 0) {
          gateStartsRemaining -= 1
          startEntered.push('held')
          await gate
        }
        return realStart.apply(this, args)
      })
      server = new SignalingServer({ port: 0 })
      await server.listen(0, '127.0.0.1')
      wsUrl = `ws://127.0.0.1:${server.port}`
      pod = new SessionPod(server, {
        signalingUrl: wsUrl,
        iceServers: defaultIceConfig.iceServers,
        sessionMode: 'voice+data',
        teardownIdleSessions: false,
        voiceConfig: { stt: { provider: 'mock' }, tts: { provider: 'mock' } },
        sessionBudget: budget,
        voiceHandler: {
          onPeerConnected: (ctx) => {
            connected.push(ctx.peerId)
          },
          onPeerDisconnected: (ctx, reason) => {
            reasons.push({ peerId: ctx.peerId, reason, atMs: Date.now() })
          },
          onPeerSignalingLost: (ctx, reason) => {
            reasons.push({ peerId: ctx.peerId, reason, atMs: Date.now() })
          },
        },
      })
    })

    afterEach(async () => {
      releaseStart?.()
      vi.restoreAllMocks()
      await pod?.close().catch(() => undefined)
      await server?.close().catch(() => undefined)
      resetProcessVoiceSessionBudget()
    })

    function expectNoQuarantine() {
      expect(pod.isRecycleRequired).toBe(false)
      expect(pod.quarantinedPeerCount).toBe(0)
    }

    it('offer mode: client disconnects during start, slot freed, no quarantine, next session works', async () => {
      const sessionId = 'session-stop-start-offer'
      await pod.ensureSession(sessionId)
      const pc = new RTCPeerConnection(defaultIceConfig)
      const mic = new LocalAudioTrack('mic-1', 'stream-1')
      await pc.addTrack(mic)
      const stopMic = startMicAudio(mic)
      const signaling = new SignalingClient({ url: wsUrl, room: sessionId, peerId: 'client-1' })
      const stopNegotiate = autoNegotiate({ pc, signaling, polite: true })
      await signaling.connect()
      await waitForConnection(pc)
      try {
        await waitFor(() => startEntered.length === 1, 15_000, 'VoiceAgent.start entered')
        expect(budget.snapshot().active).toBe(1)

        stopMic()
        stopNegotiate()
        pc.close()
        signaling.disconnect()

        // The reason is registered at the decision, while start is still held open.
        await waitFor(() => reasons.some((r) => r.peerId === 'client-1'), 10_000, 'end reason')
        const registeredAt = Date.now()
        await delay(500)
        expect(budget.snapshot().active).toBe(1) // teardown is waiting for start
        expectNoQuarantine()

        releaseStart()
        await waitFor(() => budget.snapshot().active === 0, 10_000, 'lease released')
        expect(reasons.filter((r) => r.peerId === 'client-1')).toHaveLength(1)
        expect(reasons.find((r) => r.peerId === 'client-1')!.atMs).toBeLessThanOrEqual(registeredAt)
        expect(reasons.find((r) => r.peerId === 'client-1')!.reason).toBe('hangup')
        expectNoQuarantine()
        expect(connected).not.toContain('client-1')
      } finally {
        pc.close()
        signaling.disconnect()
      }

      // The next session on the freed slot (budget of 1) connects and starts its agent.
      const sessionId2 = 'session-stop-start-offer-2'
      await pod.ensureSession(sessionId2)
      const pc2 = new RTCPeerConnection(defaultIceConfig)
      const mic2 = new LocalAudioTrack('mic-2', 'stream-2')
      await pc2.addTrack(mic2)
      const stopMic2 = startMicAudio(mic2)
      const signaling2 = new SignalingClient({ url: wsUrl, room: sessionId2, peerId: 'client-2' })
      const stop2 = autoNegotiate({ pc: pc2, signaling: signaling2, polite: true })
      try {
        await signaling2.connect()
        await waitForConnection(pc2)
        await waitFor(() => connected.includes('client-2'), 15_000, 'next session agent started')
        expectNoQuarantine()
      } finally {
        stopMic2()
        stop2()
        pc2.close()
        signaling2.disconnect()
      }
    }, 90_000)

    it('answer mode: hangup during start, same assertions', async () => {
      const sessionId = 'session-stop-start-answer'
      const peerId = 'wa-call-stop-start'
      await pod.ensureSession(sessionId)
      const caller = new RTCPeerConnection(defaultIceConfig)
      const callerMic = new LocalAudioTrack('caller-mic', 'caller')
      await caller.addTrack(callerMic)
      const stopCallerMic = startMicAudio(callerMic)
      try {
        await caller.setLocalDescription(await caller.createOffer())
        await caller.gatheringComplete()
        const answer = await pod.acceptOffer(sessionId, peerId, caller.localDescription!.sdp)
        await caller.setRemoteDescription(
          new RTCSessionDescription({ type: 'answer', sdp: answer }),
        )
        await waitForConnection(caller)
        pod.setOutboundEnabled(sessionId, peerId, true)
        await waitFor(() => startEntered.length === 1, 15_000, 'VoiceAgent.start entered')

        const hangup = pod.hangup(sessionId, peerId)
        await waitFor(() => reasons.some((r) => r.peerId === peerId), 10_000, 'end reason')
        expect(reasons.find((r) => r.peerId === peerId)!.reason).toBe('hangup')
        await delay(500)
        expect(budget.snapshot().active).toBe(1) // teardown is waiting for start
        expectNoQuarantine()

        releaseStart()
        await hangup
        await waitFor(() => budget.snapshot().active === 0, 10_000, 'lease released')
        expect(reasons.filter((r) => r.peerId === peerId).map((r) => r.reason)).toEqual(['hangup'])
        expectNoQuarantine()
        expect(connected).not.toContain(peerId)
      } finally {
        stopCallerMic()
        await caller.close()
      }

      // Next call on the slot works end to end (budget of 1).
      const caller2 = new RTCPeerConnection(defaultIceConfig)
      const callerMic2 = new LocalAudioTrack('caller-mic-2', 'caller')
      await caller2.addTrack(callerMic2)
      const stopCallerMic2 = startMicAudio(callerMic2)
      try {
        await caller2.setLocalDescription(await caller2.createOffer())
        await caller2.gatheringComplete()
        const answer2 = await pod.acceptOffer(
          sessionId,
          'wa-call-after',
          caller2.localDescription!.sdp,
        )
        await caller2.setRemoteDescription(
          new RTCSessionDescription({ type: 'answer', sdp: answer2 }),
        )
        await waitForConnection(caller2)
        pod.setOutboundEnabled(sessionId, 'wa-call-after', true)
        await waitFor(() => connected.includes('wa-call-after'), 15_000, 'next call agent started')
        await pod.hangup(sessionId, 'wa-call-after')
        expectNoQuarantine()
      } finally {
        stopCallerMic2()
        await caller2.close()
      }
    }, 90_000)
  },
)
