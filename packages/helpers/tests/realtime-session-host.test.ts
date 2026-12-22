/**
 * Realtime (speech-to-speech) mode of VoiceAgentSessionHost. The SDK's RealtimeVoiceAgent is
 * replaced by a fake (same pattern as voice-config-for-peer.test.ts, which spies on VoiceAgent),
 * so no vendor, network or API key is needed.
 */
import { EventEmitter } from 'node:events'
import { beforeEach, describe, expect, it, vi } from 'vitest'

interface FakeAgent {
  config: unknown
  attach: ReturnType<typeof vi.fn>
  start: ReturnType<typeof vi.fn>
  stop: ReturnType<typeof vi.fn>
  submitToolResult: ReturnType<typeof vi.fn>
  push: (event: unknown) => void
}

const created: FakeAgent[] = []
const pipelineConstructed: unknown[] = []

vi.mock('@node-webrtc-rust/sdk/voice', async (importOriginal) => {
  const actual = await importOriginal<typeof SdkVoice>()
  class SpyVoiceAgent extends actual.VoiceAgent {
    constructor(config?: ConstructorParameters<typeof actual.VoiceAgent>[0]) {
      super(config)
      pipelineConstructed.push(config)
    }
  }
  class FakeRealtimeVoiceAgent {
    private queue: unknown[] = []
    private waiters: Array<(r: IteratorResult<unknown>) => void> = []
    private closed = false
    attach = vi.fn()
    start = vi.fn(async () => {
      this.push({ type: 'session_started' })
    })
    stop = vi.fn(async () => {
      this.closed = true
      for (const w of this.waiters.splice(0)) w({ value: undefined, done: true })
    })
    submitToolResult = vi.fn(async () => undefined)
    constructor(public config: unknown) {
      created.push(this as unknown as FakeAgent)
    }
    push(event: unknown): void {
      const w = this.waiters.shift()
      if (w) w({ value: event, done: false })
      else this.queue.push(event)
    }
    events(): AsyncIterableIterator<unknown> {
      const it: AsyncIterableIterator<unknown> = {
        next: async () => {
          if (this.queue.length > 0) return { value: this.queue.shift(), done: false }
          if (this.closed) return { value: undefined, done: true }
          return new Promise<IteratorResult<unknown>>((resolve) => this.waiters.push(resolve))
        },
        [Symbol.asyncIterator]: () => it,
      }
      return it
    }
  }
  return { ...actual, VoiceAgent: SpyVoiceAgent, RealtimeVoiceAgent: FakeRealtimeVoiceAgent }
})

import type * as SdkVoice from '@node-webrtc-rust/sdk/voice'
import type { RealtimeVoiceAgentConfig, VoiceAgentConfig } from '@node-webrtc-rust/sdk/voice'
import {
  REALTIME_AND_VOICE_CONFIG_EXCLUSIVE,
  REALTIME_TTS_BROADCAST_UNSUPPORTED,
  VOICE_OR_REALTIME_CONFIG_REQUIRED,
  VoiceAgentSessionHost,
  type VoiceAgentSessionHostOptions,
} from '../src/voice-agent-session-host.js'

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
  maybeNotifyPeerLifecycle: (peerId: string, session: unknown) => void
  sessions: Map<
    string,
    {
      agentStarted: boolean
      agent?: unknown
      realtimeAgent?: unknown
      pc: unknown
      controlChannel?: {
        onopen?: (() => void) | null
        onmessage?: ((event: { data: unknown }) => void) | null
      }
    }
  >
}

const rtConfig = { provider: 'openai', model: 'm', instructions: 'hi' } as RealtimeVoiceAgentConfig

function makeHost(options: Partial<VoiceAgentSessionHostOptions> = {}): Access {
  return new VoiceAgentSessionHost(new FakeSignaling() as never, [], {
    realtimeConfig: rtConfig,
    log: () => undefined,
    ...options,
  }) as unknown as Access
}

async function build(host: Access, peerId: string): Promise<void> {
  await host.connectClientBuildSession(peerId, 'lease', {
    onPeerCreated: () => undefined,
    onAgentCreated: () => undefined,
    onRegistered: () => undefined,
  })
}

async function buildAndStart(host: Access, peerId: string): Promise<FakeAgent> {
  await build(host, peerId)
  await host.startAgentSession(peerId, Promise.resolve({ kind: 'audio' }))
  return created[created.length - 1]!
}

describe('VoiceAgentSessionHost realtime mode', () => {
  beforeEach(() => {
    created.length = 0
    pipelineConstructed.length = 0
  })

  it('creates a RealtimeVoiceAgent (not a VoiceAgent) per peer on join', async () => {
    const host = makeHost()
    await build(host, 'client-a')
    await build(host, 'client-b')
    expect(created).toHaveLength(2)
    expect(created[0]!.config).toEqual(rtConfig)
    expect(pipelineConstructed).toHaveLength(0)
    expect(host.getRealtimeAgent('client-a')).toBe(created[0])
    expect(host.getRealtimeAgent('client-b')).toBe(created[1])
    expect(host.getRealtimeAgent('client-x')).toBeUndefined()
    expect(host.sessions.get('client-a')!.agent).toBeUndefined()
    await host.disconnectPeer('client-a')
    await host.disconnectPeer('client-b')
  })

  it('uses realtimeConfigForPeer (async) per peer and falls back to realtimeConfig on undefined or throw', async () => {
    const perPeer = { provider: 'gemini' } as RealtimeVoiceAgentConfig
    const host = makeHost({
      realtimeConfigForPeer: async ({ peerId }) => {
        if (peerId === 'client-b') return undefined
        if (peerId === 'client-c') throw new Error('secret-detail')
        return perPeer
      },
    })
    await build(host, 'client-a')
    await build(host, 'client-b')
    await build(host, 'client-c')
    expect(created.map((a) => a.config)).toEqual([perPeer, rtConfig, rtConfig])
    for (const id of ['client-a', 'client-b', 'client-c']) await host.disconnectPeer(id)
  })

  it('attaches the outbound track, starts natively and forwards events with the peerId', async () => {
    const seen: Array<{ peerId: string; type: string; agent: unknown }> = []
    const host = makeHost({
      realtimeHandler: {
        onRealtimeEvent: (peerId, event, agent) => seen.push({ peerId, type: event.type, agent }),
      },
    })
    const agent = await buildAndStart(host, 'client-a')
    expect(agent.attach).toHaveBeenCalledTimes(1)
    expect(agent.start).toHaveBeenCalledTimes(1)
    expect(host.sessions.get('client-a')!.agentStarted).toBe(true)
    agent.push({ type: 'agent_transcript_final', text: 'hello' })
    await vi.waitFor(() => expect(seen).toHaveLength(2))
    expect(seen.map((s) => [s.peerId, s.type])).toEqual([
      ['client-a', 'session_started'],
      ['client-a', 'agent_transcript_final'],
    ])
    expect(seen[0]!.agent).toBe(agent)
    await host.disconnectPeer('client-a')
  })

  it('lets the app answer a tool call through getRealtimeAgent', async () => {
    const host = makeHost({
      realtimeHandler: {
        onRealtimeEvent: (peerId, event) => {
          if (event.type === 'tool_call') {
            void host
              .getRealtimeAgent(peerId)!
              .submitToolResult(event.callId, { ok: true, name: event.name })
          }
        },
      },
    })
    const agent = await buildAndStart(host, 'client-a')
    agent.push({ type: 'tool_call', callId: 'c1', name: 'lookup', arguments: '{}' })
    await vi.waitFor(() =>
      expect(agent.submitToolResult).toHaveBeenCalledWith('c1', { ok: true, name: 'lookup' }),
    )
    await host.disconnectPeer('client-a')
  })

  it('keeps forwarding after a handler throws', async () => {
    const types: string[] = []
    const err = vi.spyOn(console, 'error').mockImplementation(() => undefined)
    const host = makeHost({
      realtimeHandler: {
        onRealtimeEvent: (_p, event) => {
          types.push(event.type)
          if (event.type === 'session_started') throw new Error('boom')
        },
      },
    })
    const agent = await buildAndStart(host, 'client-a')
    agent.push({ type: 'agent_speaking_start' })
    await vi.waitFor(() => expect(types).toEqual(['session_started', 'agent_speaking_start']))
    err.mockRestore()
    await host.disconnectPeer('client-a')
  })

  it('stops the peer realtime agent on leave and forgets it', async () => {
    const host = makeHost()
    const agent = await buildAndStart(host, 'client-a')
    const outcome = await host.disconnectPeer('client-a')
    expect(agent.stop).toHaveBeenCalledTimes(1)
    expect(outcome).toMatchObject({ status: 'closed', agent: 'ok' })
    expect(host.getRealtimeAgent('client-a')).toBeUndefined()
  })

  it('rejects voiceConfig together with realtimeConfig or realtimeConfigForPeer', () => {
    const voiceConfig = { stt: { provider: 'mock' }, tts: { provider: 'mock' } } as VoiceAgentConfig
    expect(() => makeHost({ voiceConfig })).toThrow(REALTIME_AND_VOICE_CONFIG_EXCLUSIVE)
    expect(() =>
      makeHost({ voiceConfig, realtimeConfig: undefined, realtimeConfigForPeer: () => rtConfig }),
    ).toThrow(REALTIME_AND_VOICE_CONFIG_EXCLUSIVE)
  })

  it('requires one of the two configs and rejects ttsBroadcast in realtime mode', () => {
    expect(() => makeHost({ realtimeConfig: undefined })).toThrow(VOICE_OR_REALTIME_CONFIG_REQUIRED)
    expect(() => makeHost({ ttsBroadcast: true })).toThrow(REALTIME_TTS_BROADCAST_UNSUPPORTED)
  })

  it('keeps the non-speech voiceHandler callbacks working for realtime peers', async () => {
    const calls: string[] = []
    const ctxAgents: unknown[] = []
    const host = makeHost({
      voiceHandler: {
        onPeerTransportReady: (ctx) => {
          calls.push('transportReady')
          ctxAgents.push(ctx.agent)
        },
        onPeerConnected: () => {
          calls.push('connected')
        },
        onDataChannelMessage: (_ctx, payload) => {
          calls.push(`message:${payload}`)
        },
        onDataChannelBinary: (_ctx, data) => {
          calls.push(`binary:${data.length}`)
        },
        onPeerDisconnected: () => {
          calls.push('disconnected')
        },
        onSpeechEvent: () => {
          calls.push('speechEvent')
        },
        onSpeakRequest: () => {
          calls.push('speakRequest')
        },
      },
    })
    await buildAndStart(host, 'client-a')
    const session = host.sessions.get('client-a')!
    const realPc = session.pc
    const realChannel = session.controlChannel!

    // Control channel opens: app messages (join / hello / identity refresh) reach the handler.
    realChannel.onopen?.()
    realChannel.onmessage?.({ data: '{"type":"session_hello"}' })
    realChannel.onmessage?.({ data: new Uint8Array([1, 2, 3]).buffer })
    // A `speak` control message has no agent to speak: it goes to onDataChannelMessage.
    realChannel.onmessage?.({ data: '{"type":"speak","text":"hi"}' })

    // Transport up and agent started: both readiness phases fire.
    session.pc = { connectionState: 'connected', close: vi.fn() }
    session.controlChannel = { readyState: 'open' } as never
    host.maybeNotifyPeerLifecycle('client-a', session)
    session.pc = realPc
    session.controlChannel = realChannel

    await vi.waitFor(() =>
      expect(calls).toEqual([
        'message:{"type":"session_hello"}',
        'binary:3',
        'message:{"type":"speak","text":"hi"}',
        'transportReady',
        'connected',
      ]),
    )
    expect(ctxAgents).toEqual([undefined])
    await host.disconnectPeer('client-a')
    await vi.waitFor(() => expect(calls).toContain('disconnected'))
    // Pipeline-only callbacks never fire for realtime peers.
    expect(calls).not.toContain('speechEvent')
    expect(calls).not.toContain('speakRequest')
  })

  it('leaves the pipeline path unchanged: VoiceAgent is built, no realtime agent', async () => {
    const voiceConfig = { stt: { provider: 'mock' }, tts: { provider: 'mock' } } as VoiceAgentConfig
    const host = makeHost({ realtimeConfig: undefined, voiceConfig })
    await build(host, 'client-a')
    expect(pipelineConstructed).toEqual([voiceConfig])
    expect(created).toHaveLength(0)
    expect(host.getRealtimeAgent('client-a')).toBeUndefined()
    await host.disconnectPeer('client-a')
  })
})
