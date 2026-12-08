/**
 * Answer mode: the server answers a remote SDP offer (a telephony gateway's call) instead of
 * offering over signaling.
 *
 * Run: `npm run start:answer-mode --workspace=@node-webrtc-rust/example-voice-agent-echo-pod`
 *
 * APIs shown:
 * - `SessionPod.acceptOffer(sessionId, peerId, offerSdp, { dtlsRole })` → non-trickle answer SDP.
 *   No signaling and no data channels: the answer is audio only, ICE candidates are in the SDP.
 * - `SessionPod.setOutboundEnabled(sessionId, peerId, true)`: answer mode starts with the
 *   outbound gate closed. Gateways (for example WhatsApp Calling) want media only after their
 *   `accept` call returned, so the agent, and its greeting, start only when the gate opens.
 * - `SessionPod.hangup(sessionId, peerId)`: the remote hung up (reason `hangup`).
 * - `RTCConfiguration.dtlsRole` (`auto` | `client` | `server`): forces the answer's `a=setup`
 *   when a gateway expects the other DTLS role.
 *
 * Here a local nwr peer plays the gateway, and STT/TTS are mocks, so no models or keys are
 * needed. The script exits 0 when RTP arrived only after the gate opened.
 */
import { SessionPod, readInboundAudioStats } from '@node-webrtc-rust/helpers'
import { LocalAudioTrack, RTCPeerConnection, RTCSessionDescription } from '@node-webrtc-rust/sdk'
import { SignalingServer } from '@node-webrtc-rust/signaling'

const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms))

async function packetsFromServer(pc: RTCPeerConnection): Promise<number> {
  return (await readInboundAudioStats(pc, { timeoutMs: 1_000 }))?.packetsReceived ?? 0
}

async function main(): Promise<void> {
  // SessionPod needs a signaling server for offer-mode peers; answer mode does not use it.
  const server = new SignalingServer({ port: 0 })
  await server.listen(0, '127.0.0.1')
  const pod = new SessionPod(server, {
    signalingUrl: `ws://127.0.0.1:${server.port}`,
    iceServers: [],
    sessionMode: 'voice',
    teardownIdleSessions: false,
    voiceConfig: { stt: { provider: 'mock' }, tts: { provider: 'mock' } },
  })
  const sessionId = 'answer-mode-demo'
  const peerId = 'gateway-call-1'
  await pod.ensureSession(sessionId)

  // The "gateway": offers audio and sends paced silence (frame n due at anchor + n × 20 ms).
  const gateway = new RTCPeerConnection({ iceServers: [] })
  const mic = new LocalAudioTrack('gateway-audio', 'gateway')
  await gateway.addTrack(mic)
  await gateway.setLocalDescription(await gateway.createOffer())
  await gateway.gatheringComplete()

  // 1. Answer the offer. `dtlsRole: 'auto'` keeps the stack default.
  const answer = await pod.acceptOffer(sessionId, peerId, gateway.localDescription!.sdp, {
    dtlsRole: 'auto',
  })
  console.log(`answer: ${answer.length} bytes, data channel: ${/^m=application/m.test(answer)}`)
  await gateway.setRemoteDescription(new RTCSessionDescription({ type: 'answer', sdp: answer }))

  let stop = false
  const frame = Buffer.alloc(3_840)
  const anchor = Date.now()
  void (async () => {
    for (let n = 1; !stop; n++) {
      await mic.writeSample(frame, 20).catch(() => undefined)
      await sleep(Math.max(0, anchor + n * 20 - Date.now()))
    }
  })()

  const deadline = Date.now() + 15_000
  while (gateway.connectionState !== 'connected' && Date.now() < deadline) await sleep(50)
  if (gateway.connectionState !== 'connected') throw new Error('gateway never connected')

  // 2. Connected, gate closed: nothing is sent to the gateway yet.
  await sleep(1_000)
  const before = await packetsFromServer(gateway)
  console.log(`packets before the gate opened: ${before}`)

  // 3. The gateway's "accept" returned: open the gate. The agent starts now.
  pod.setOutboundEnabled(sessionId, peerId, true)
  let after = 0
  for (let i = 0; i < 100 && after === 0; i++) {
    await sleep(100)
    after = await packetsFromServer(gateway)
  }
  console.log(`packets after the gate opened: ${after}`)

  // 4. The gateway hung up.
  await pod.hangup(sessionId, peerId)
  stop = true
  await gateway.close()
  await pod.close()

  if (before !== 0 || after === 0) {
    throw new Error(`gate check failed (before=${before}, after=${after})`)
  }
  console.log('answer mode OK')
}

main().then(
  () => process.exit(0),
  (error: unknown) => {
    console.error(error)
    process.exit(1)
  },
)
