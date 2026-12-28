/**
 * Realtime (speech-to-speech) mode on the real native stack: a real VoiceAgentSessionHost, real
 * peer connections and tracks, and the offline scripted `mock` provider (no key, no network).
 * Named `.integration.test.ts` like the other native helpers tests (`npm run test:integration`).
 */
import { EventEmitter } from 'node:events'
import { LocalAudioTrack, RTCPeerConnection, RemoteAudioTrack } from '@node-webrtc-rust/sdk'
import type { RealtimeEvent } from '@node-webrtc-rust/sdk/voice'
import { autoNegotiate, SignalingClient, SignalingServer } from '@node-webrtc-rust/signaling'
import { afterEach, describe, expect, it, vi } from 'vitest'

import { PCM_FRAME_DURATION_MS } from '../src/pcm.js'
import {
  VoiceAgentSessionHost,
  type VoiceAgentSessionHostOptions,
} from '../src/voice-agent-session-host.js'
import { createLoudStereoFrame } from './mix-energy-helpers.js'
import { defaultIceConfig } from './mix-three-client-helpers.js'

/** The mock turns 1000 ms of caller audio into one reply; send a bit more than that. */
const SEND_FRAMES = 80

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms))
}

async function waitConnected(pc: RTCPeerConnection): Promise<void> {
  if (pc.connectionState === 'connected') return
  await new Promise<void>((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error('connection timeout')), 20_000)
    pc.onconnectionstatechange = () => {
      if (pc.connectionState === 'connected') {
        clearTimeout(timer)
        resolve()
      }
    }
  })
}

/** Two native peers on loopback: `sender` writes PCM, `inbound` is the receiving remote track. */
async function createLoopback(): Promise<{
  sender: LocalAudioTrack
  inbound: RemoteAudioTrack
  cleanup: () => Promise<void>
}> {
  const server = new SignalingServer({ port: 0 })
  await server.listen(0, '127.0.0.1')
  const senderPc = new RTCPeerConnection(defaultIceConfig)
  const receiverPc = new RTCPeerConnection(defaultIceConfig)
  const sender = new LocalAudioTrack('rt-host-out', 'rt-host')
  await senderPc.addTrack(sender)
  const url = `ws://127.0.0.1:${server.port}`
  const sigA = new SignalingClient({ url, room: 'rt-host', peerId: 'sender' })
  const sigB = new SignalingClient({ url, room: 'rt-host', peerId: 'receiver' })
  autoNegotiate({ pc: senderPc, signaling: sigA, polite: false })
  autoNegotiate({ pc: receiverPc, signaling: sigB, polite: true })
  const inboundPromise = new Promise<RemoteAudioTrack>((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error('timed out waiting for ontrack')), 20_000)
    receiverPc.ontrack = (event) => {
      if (event.track.kind === 'audio') {
        clearTimeout(timer)
        resolve(event.track as RemoteAudioTrack)
      }
    }
  })
  await sigA.connect()
  await sigB.connect()
  await waitConnected(senderPc)
  await waitConnected(receiverPc)
  await sender.writeSample(Buffer.alloc(960), 5)
  const inbound = await inboundPromise
  return {
    sender,
    inbound,
    cleanup: async () => {
      senderPc.close()
      receiverPc.close()
      sigA.disconnect()
      sigB.disconnect()
      await server.close()
    },
  }
}

async function sendTone(sender: LocalAudioTrack, frames: number): Promise<void> {
  const frame = createLoudStereoFrame()
  const anchor = performance.now()
  for (let n = 0; n < frames; n++) {
    await sender.writeSample(frame, PCM_FRAME_DURATION_MS)
    const wait = anchor + (n + 1) * PCM_FRAME_DURATION_MS - performance.now()
    if (wait > 0) await sleep(wait)
  }
}

class FakeSignaling extends EventEmitter {
  room = 'sess-1'
  sendIceCandidate = vi.fn()
  sendOffer = vi.fn()
}

type Access = VoiceAgentSessionHost & {
  connectClientBuildSession: (
    peerId: string,
    budgetLease: string,
    hooks: {
      onPeerCreated: (pc: unknown) => void
      onAgentCreated: (agent: unknown) => void
      onRegistered: (built: { pc: unknown; agent?: unknown }) => void
    },
  ) => Promise<void>
  startAgentSession: (peerId: string, inbound: Promise<unknown>) => Promise<void>
  maybeStartAgentWhenTransportReady: (peerId: string, session: unknown) => void
  sessions: Map<
    string,
    {
      agentStarted: boolean
      pc: unknown
      controlChannel: unknown
      inboundPromise?: Promise<unknown>
    }
  >
}

describe('VoiceAgentSessionHost realtime mode (native, mock provider)', () => {
  const cleanups: Array<() => Promise<void>> = []

  afterEach(async () => {
    delete process.env.NWR_NATIVE_INBOUND
    for (const fn of cleanups.splice(0)) await fn().catch(() => undefined)
  })

  function makeHost(options: Partial<VoiceAgentSessionHostOptions>): {
    host: Access
    events: RealtimeEvent[]
  } {
    const events: RealtimeEvent[] = []
    const host = new VoiceAgentSessionHost(new FakeSignaling() as never, [], {
      realtimeConfig: {
        provider: 'mock',
        tools: [
          { name: 'lookup', description: 'Look something up', parameters: { type: 'object' } },
        ],
      },
      realtimeHandler: { onRealtimeEvent: (_peerId, event) => events.push(event) },
      log: () => undefined,
      ...options,
    }) as unknown as Access
    return { host, events }
  }

  async function startPeer(host: Access, peerId: string) {
    const loop = await createLoopback()
    cleanups.push(loop.cleanup)
    await host.connectClientBuildSession(peerId, 'lease', {
      onPeerCreated: () => undefined,
      onAgentCreated: () => undefined,
      onRegistered: () => undefined,
    })
    await host.startAgentSession(peerId, Promise.resolve(loop.inbound))
    return loop
  }

  const types = (events: RealtimeEvent[]) => events.map((e) => e.type)

  it('forwards events, round-trips a tool result into agent audio, and stops on leave', async () => {
    const { host, events } = makeHost({})
    const { sender } = await startPeer(host, 'client-a')
    const agent = host.getRealtimeAgent('client-a')!
    expect(agent).toBeDefined()

    await sendTone(sender, SEND_FRAMES)
    await vi.waitFor(() => expect(types(events)).toContain('tool_call'), { timeout: 10_000 })
    expect(types(events)[0]).toBe('session_started')
    expect(types(events)).not.toContain('agent_speaking_start')
    const call = events.find((e) => e.type === 'tool_call')
    if (call?.type !== 'tool_call') throw new Error('no tool_call')
    expect(call.name).toBe('lookup')

    await agent.submitToolResult(call.callId, { ok: true })
    await vi.waitFor(() => expect(types(events)).toContain('response_end'), { timeout: 10_000 })
    expect(types(events)).toContain('agent_speaking_start')
    await vi.waitFor(() => expect(types(events)).toContain('agent_speaking_end'), { timeout: 5000 })
    expect(events.some((e) => e.type === 'agent_transcript_final' && e.text === 'mock reply')).toBe(
      true,
    )

    const outcome = await host.disconnectPeer('client-a')
    expect(outcome).toMatchObject({ status: 'closed', agent: 'ok' })
    expect(host.getRealtimeAgent('client-a')).toBeUndefined()
  }, 60_000)

  it('a wrapAudioTracks readSample wrapper sees the frames and the agent still gets them', async () => {
    let wrapped = 0
    const { host, events } = makeHost({
      realtimeConfig: { provider: 'mock' },
      wrapAudioTracks: ({ inbound, outbound }) => {
        const original = inbound!.readSample.bind(inbound)
        inbound!.readSample = async () => {
          wrapped += 1
          return original()
        }
        return { inbound, outbound }
      },
    })
    const { sender } = await startPeer(host, 'client-a')
    await sendTone(sender, SEND_FRAMES)
    await vi.waitFor(() => expect(types(events)).toContain('response_end'), { timeout: 10_000 })
    expect(wrapped).toBeGreaterThan(SEND_FRAMES / 2)
    expect(types(events)).toContain('user_transcript_final')
    expect(await host.disconnectPeer('client-a')).toMatchObject({ agent: 'ok' })
  }, 60_000)

  it('NWR_NATIVE_INBOUND=0 keeps a JS read loop that feeds the agent', async () => {
    process.env.NWR_NATIVE_INBOUND = '0'
    const readSample = vi.spyOn(RemoteAudioTrack.prototype, 'readSample')
    const { host, events } = makeHost({ realtimeConfig: { provider: 'mock' } })
    const { sender } = await startPeer(host, 'client-a')
    await sendTone(sender, SEND_FRAMES)
    await vi.waitFor(() => expect(types(events)).toContain('response_end'), { timeout: 10_000 })
    expect(readSample).toHaveBeenCalled()
    expect(await host.disconnectPeer('client-a')).toMatchObject({ agent: 'ok' })
    readSample.mockRestore()
  }, 60_000)
  it('a provider that fails to start reports it through onRealtimeStartFailed', async () => {
    const failures: Array<{ roomId: string; peerId: string; message: string }> = []
    const key = 'sk-integration-secret-1'
    const { host } = makeHost({
      // Nothing listens on port 1: the real native provider open fails.
      realtimeConfig: { provider: 'openai', apiKey: key, endpoint: 'ws://127.0.0.1:1/' },
      realtimeHandler: {
        onRealtimeStartFailed: (ctx, failure) =>
          failures.push({ roomId: ctx.roomId, peerId: ctx.peerId, message: failure.message }),
      },
    })
    const err = vi.spyOn(console, 'error').mockImplementation(() => undefined)
    try {
      const loop = await createLoopback()
      cleanups.push(loop.cleanup)
      await host.connectClientBuildSession('client-a', 'lease', {
        onPeerCreated: () => undefined,
        onAgentCreated: () => undefined,
        onRegistered: () => undefined,
      })
      const session = host.sessions.get('client-a')!
      const realPc = session.pc
      const realChannel = session.controlChannel
      session.pc = { connectionState: 'connected', close: vi.fn() }
      session.controlChannel = { readyState: 'open', send: vi.fn() }
      session.inboundPromise = Promise.resolve(loop.inbound)
      host.maybeStartAgentWhenTransportReady('client-a', session)
      await vi.waitFor(() => expect(failures).toHaveLength(1), { timeout: 20_000 })
      expect(failures[0]).toMatchObject({ roomId: 'sess-1', peerId: 'client-a' })
      expect(failures[0]!.message).not.toContain(key)
      expect(session.agentStarted).toBe(false)
      session.pc = realPc
      session.controlChannel = realChannel
      await host.disconnectPeer('client-a')
    } finally {
      err.mockRestore()
    }
  }, 60_000)
})
