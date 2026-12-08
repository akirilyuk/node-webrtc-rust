/**
 * Per-peer voice config over real peer connections: two clients of one `SessionPod` session get
 * different STT/TTS languages from `voiceConfigForPeer`. The agent a peer gets is built with that
 * peer's config, and `start()` (which opens the boot STT stream) runs with it.
 *
 * Verify (Mac hosts need loopback candidates):
 *   cd node-webrtc-rust
 *   WEBRTC_INCLUDE_LOOPBACK_CANDIDATES=1 npm run test:integration --workspace=@node-webrtc-rust/helpers -- \
 *     tests/voice-config-for-peer.integration.test.ts
 */
import { afterAll, beforeAll, describe, expect, it, vi } from 'vitest'

const started: Array<{ config: unknown }> = []

vi.mock('@node-webrtc-rust/sdk/voice', async (importOriginal) => {
  const actual = await importOriginal<typeof SdkVoice>()
  class SpyVoiceAgent extends actual.VoiceAgent {
    private readonly spiedConfig: unknown
    constructor(config?: ConstructorParameters<typeof actual.VoiceAgent>[0]) {
      super(config)
      this.spiedConfig = config
    }
    override async start(ctx?: Parameters<InstanceType<typeof actual.VoiceAgent>['start']>[0]) {
      // The config the native pipeline (mock STT) is opened with.
      started.push({ config: this.spiedConfig })
      return super.start(ctx)
    }
  }
  return { ...actual, VoiceAgent: SpyVoiceAgent }
})

import { RTCPeerConnection, LocalAudioTrack } from '@node-webrtc-rust/sdk'
import type * as SdkVoice from '@node-webrtc-rust/sdk/voice'
import type { VoiceAgentConfig } from '@node-webrtc-rust/sdk/voice'
import { autoNegotiate, SignalingClient, SignalingServer } from '@node-webrtc-rust/signaling'

import { SessionPod } from '../src/session-pod.js'
import { VoiceSessionBudget, resetProcessVoiceSessionBudget } from '../src/voice-session-budget.js'
import { defaultIceConfig, delay, waitForConnection } from './mix-three-client-helpers.js'

const SESSION_ID = 'session-voice-config-for-peer'

function cfg(lang: string): VoiceAgentConfig {
  return { stt: { provider: 'mock', language: lang }, tts: { provider: 'mock', voice: lang } }
}

describe.skipIf(typeof RTCPeerConnection !== 'function')('voiceConfigForPeer (real peers)', () => {
  let server: SignalingServer
  let pod: SessionPod
  const clients: Array<() => void> = []

  beforeAll(async () => {
    resetProcessVoiceSessionBudget()
    server = new SignalingServer({ port: 0 })
    await server.listen(0, '127.0.0.1')
    pod = new SessionPod(server, {
      signalingUrl: `ws://127.0.0.1:${server.port}`,
      iceServers: defaultIceConfig.iceServers,
      teardownIdleSessions: false,
      voiceConfig: cfg('en'),
      voiceConfigForPeer: ({ peerId }) =>
        peerId === 'client-vc-a' ? cfg('de') : peerId === 'client-vc-b' ? cfg('fr') : undefined,
      sessionBudget: new VoiceSessionBudget(4),
      maxPreparedSessions: 2,
    })
    await pod.ensureSession(SESSION_ID)
  })

  afterAll(async () => {
    for (const close of clients) close()
    await pod.close().catch(() => undefined)
    resetProcessVoiceSessionBudget()
  })

  async function join(peerId: string): Promise<void> {
    const pc = new RTCPeerConnection(defaultIceConfig)
    const mic = new LocalAudioTrack(`${peerId}-mic`, `stream-${peerId}`)
    await pc.addTrack(mic)
    const signaling = new SignalingClient({
      url: `ws://127.0.0.1:${server.port}`,
      room: SESSION_ID,
      peerId,
    })
    const stop = autoNegotiate({ pc, signaling, polite: true })
    clients.push(() => {
      stop()
      pc.close()
      signaling.disconnect()
    })
    await signaling.connect()
    await waitForConnection(pc)
    await mic.writeSample(Buffer.alloc(960), 5)
  }

  it('opens each peer pipeline with that peer config', async () => {
    started.length = 0
    await join('client-vc-a')
    await join('client-vc-b')
    const deadline = Date.now() + 30_000
    while (started.length < 2 && Date.now() < deadline) await delay(50)
    expect(started).toHaveLength(2)
    expect(started.map((s) => s.config)).toEqual(expect.arrayContaining([cfg('de'), cfg('fr')]))
  }, 60_000)
})
