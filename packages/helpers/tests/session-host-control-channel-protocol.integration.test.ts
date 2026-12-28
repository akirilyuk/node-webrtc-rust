/**
 * The control data channel the host creates carries `controlChannelProtocol` as its sub-protocol,
 * and the client's received channel reports it (real native peers over loopback, no mocks).
 * Without the option the client sees an empty protocol.
 *
 * Verify (Mac hosts need loopback candidates):
 *   cd node-webrtc-rust
 *   WEBRTC_INCLUDE_LOOPBACK_CANDIDATES=1 npm run test:integration --workspace=@node-webrtc-rust/helpers -- \
 *     tests/session-host-control-channel-protocol.integration.test.ts
 */
import { afterEach, describe, expect, it } from 'vitest'

import { RTCPeerConnection, type RTCDataChannel } from '@node-webrtc-rust/sdk'
import { VOICE_CONTROL_CHANNEL_LABEL } from '@node-webrtc-rust/sdk/voice'
import { autoNegotiate, SignalingClient, SignalingServer } from '@node-webrtc-rust/signaling'

import {
  VOICE_AGENT_SERVER_PEER_ID,
  VoiceAgentSessionHost,
} from '../src/voice-agent-session-host.js'
import { VoiceSessionBudget, resetProcessVoiceSessionBudget } from '../src/voice-session-budget.js'
import { defaultIceConfig } from './mix-three-client-helpers.js'

const SESSION_ID = 'session-control-protocol'

/** Starts a data-only host with `controlChannelProtocol`, connects a client, returns its channel's protocol. */
async function clientSeesProtocol(controlChannelProtocol: string | undefined): Promise<string> {
  resetProcessVoiceSessionBudget()
  const server = new SignalingServer({ port: 0 })
  await server.listen(0, '127.0.0.1')
  const url = `ws://127.0.0.1:${server.port}`
  const hostSignaling = new SignalingClient({
    url,
    room: SESSION_ID,
    peerId: VOICE_AGENT_SERVER_PEER_ID,
  })
  await hostSignaling.connect()
  const host = new VoiceAgentSessionHost(hostSignaling, defaultIceConfig.iceServers, {
    voiceConfig: { stt: { provider: 'mock' }, tts: { provider: 'mock' } },
    sessionMode: 'data-only',
    sessionBudget: new VoiceSessionBudget(2),
    ...(controlChannelProtocol === undefined ? {} : { controlChannelProtocol }),
  })
  const pc = new RTCPeerConnection(defaultIceConfig)
  const signaling = new SignalingClient({ url, room: SESSION_ID, peerId: 'client-protocol' })
  const teardown = autoNegotiate({ pc, signaling, polite: true })
  try {
    const channel = new Promise<RTCDataChannel>((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error('no control channel within 20 s')), 20_000)
      pc.ondatachannel = (event) => {
        if (event.channel.label !== VOICE_CONTROL_CHANNEL_LABEL) return
        clearTimeout(timer)
        resolve(event.channel)
      }
    })
    await signaling.connect()
    return (await channel).protocol
  } finally {
    teardown()
    pc.close()
    signaling.disconnect()
    await host.close().catch(() => undefined)
    hostSignaling.disconnect()
    await server.close().catch(() => undefined)
    resetProcessVoiceSessionBudget()
  }
}

describe.skipIf(typeof RTCPeerConnection !== 'function')(
  'VoiceAgentSessionHost controlChannelProtocol',
  () => {
    afterEach(() => resetProcessVoiceSessionBudget())

    it('the client sees the configured protocol on the control channel', async () => {
      expect(await clientSeesProtocol('client-ready')).toBe('client-ready')
    }, 40_000)

    it('the client sees an empty protocol when the option is not set', async () => {
      expect(await clientSeesProtocol(undefined)).toBe('')
    }, 40_000)
  },
)
