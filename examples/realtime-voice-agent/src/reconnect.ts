/**
 * A caller loses the connection, joins again, and the speech-to-speech model still knows the
 * conversation.
 *
 * Run (from the repo root; no browser, no API key, no network)
 *   npm run start:reconnect --workspace=@node-webrtc-rust/example-realtime-voice-agent
 *   On macOS, prefix it with WEBRTC_INCLUDE_LOOPBACK_CANDIDATES=1 when the firewall blocks
 *   connections between two peers on the same machine.
 *
 * Server and caller both run in this process. The agent uses the offline `mock` provider: it
 * answers every second of caller audio with a short tone and counts its turns. The turn number
 * after the reconnect shows that the provider session is still the same one.
 *
 * APIs demonstrated
 * - `SessionPod` with `realtimeConfig`: one speech-to-speech agent per caller.
 * - `rejoinGraceMs`: how long the running agent waits for its caller after the connection is gone.
 * - `realtimeHandler.onRealtimeResumed`: the same agent continues on the new connection.
 * - `protectPeerIds` and `peerKey`: the proof that the second join is the same caller. Without
 *   either one the caller gets a new session, because peer ids are known to the whole room.
 *
 * WebRTC timing
 * - The new connection joins BEFORE the old one is closed. Closing a peer connection also closes
 *   its control channel, and the server takes that as a hangup: it ends the session at once. After
 *   a real network loss nothing arrives at the server, so no hangup is seen either.
 */

import { LocalAudioTrack, RTCPeerConnection } from '@node-webrtc-rust/sdk'
import type { RealtimeEvent } from '@node-webrtc-rust/sdk/voice'
import { SignalingClient, SignalingServer, autoNegotiate } from '@node-webrtc-rust/signaling'
import { SessionPod, createKickFrame, PCM_KICK_DURATION_MS } from '@node-webrtc-rust/helpers'

const SESSION_ID = 'reconnect-demo'
const PEER_ID = 'client-caller'
/** Kept by the caller for the whole call. A real client makes a random one per call. */
const PEER_KEY = 'example-key-0123456789'
const FRAME_MS = 20
const STEP_TIMEOUT_MS = 20_000

const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms))

async function waitFor(what: string, done: () => boolean): Promise<void> {
  const deadline = Date.now() + STEP_TIMEOUT_MS
  while (!done()) {
    if (Date.now() > deadline) throw new Error(`timed out waiting for ${what}`)
    await sleep(FRAME_MS)
  }
}

/** One 20 ms frame of a 500 Hz tone (48 kHz, stereo, 16 bit). It stands in for a voice. */
function toneFrame(): Buffer {
  const samples = 960
  const frame = Buffer.alloc(samples * 4)
  for (let i = 0; i < samples; i++) {
    const value = Math.round(12_000 * Math.sin((2 * Math.PI * 500 * i) / 48_000))
    frame.writeInt16LE(value, i * 4)
    frame.writeInt16LE(value, i * 4 + 2)
  }
  return frame
}

/** Joins the session on a new peer connection, always with the same peer id and key. */
async function connectCaller(url: string) {
  const pc = new RTCPeerConnection({ iceServers: [] })
  const mic = new LocalAudioTrack('mic', 'caller')
  await pc.addTrack(mic)
  const signaling = new SignalingClient({
    url,
    room: SESSION_ID,
    peerId: PEER_ID,
    peerKey: PEER_KEY,
  })
  // The server offers, so this side is the polite one.
  const stopNegotiating = autoNegotiate({ pc, signaling, polite: true })
  await signaling.connect()
  await waitFor('the connection', () => pc.connectionState === 'connected')
  // The first RTP packet makes the server's `ontrack` fire, and only then the agent starts.
  await mic.writeSample(createKickFrame(), PCM_KICK_DURATION_MS)

  return {
    /** Sends audio in real time: each frame is due 20 ms after the one before. */
    speak: async (ms: number) => {
      const frame = toneFrame()
      const start = performance.now()
      for (let n = 0; n < ms / FRAME_MS; n++) {
        await mic.writeSample(frame, FRAME_MS)
        await sleep(Math.max(0, start + (n + 1) * FRAME_MS - performance.now()))
      }
    },
    close: () => {
      stopNegotiating()
      signaling.disconnect()
      pc.close()
    },
  }
}

async function main(): Promise<void> {
  const server = new SignalingServer({ port: 0, protectPeerIds: true })
  await server.listen(0, '127.0.0.1')
  const url = `ws://127.0.0.1:${server.port}`

  const events: RealtimeEvent[] = []
  let resumed = 0
  const count = (type: RealtimeEvent['type']) => events.filter((e) => e.type === type).length

  const pod = new SessionPod(server, {
    signalingUrl: url,
    iceServers: [],
    realtimeConfig: { provider: 'mock' },
    rejoinGraceMs: 10_000,
    realtimeHandler: {
      onRealtimeEvent: (_peerId, event) => {
        events.push(event)
        if (event.type === 'session_started') console.log('[agent] provider session started')
        if (event.type === 'user_transcript_final') console.log(`[user]  ${event.text}`)
        if (event.type === 'agent_transcript_final') console.log(`[agent] ${event.text}`)
      },
      onRealtimeResumed: () => {
        resumed += 1
        console.log('[agent] same session continues on the new connection')
      },
    },
    log: () => undefined,
  })
  await pod.ensureSession(SESSION_ID)

  const callers: Array<{ close: () => void }> = []
  try {
    console.log('--- first connection')
    const first = await connectCaller(url)
    callers.push(first)
    await waitFor('the agent', () => count('session_started') === 1)
    await first.speak(1_200)
    await waitFor('the first reply', () => count('agent_transcript_final') === 1)

    console.log('--- the caller reconnects')
    const second = await connectCaller(url)
    callers.push(second)
    await waitFor('the resumed session', () => resumed === 1)

    const agent = pod.getRealtimeAgent(SESSION_ID, PEER_ID)
    const known = agent?.getConversation() ?? []
    console.log(`[agent] still knows ${known.length} items of the conversation`)

    await second.speak(1_200)
    await waitFor('the second reply', () => count('agent_transcript_final') === 2)

    if (known.length === 0 || count('session_started') !== 1) {
      throw new Error('the conversation was lost')
    }
    console.log('OK: one provider session, two connections')
  } finally {
    for (const caller of callers) caller.close()
    // Closes the sessions and the signaling server; a waiting agent is stopped too.
    await pod.close()
  }
}

main()
  .then(() => process.exit(0))
  .catch((error: unknown) => {
    console.error(error)
    process.exit(1)
  })
