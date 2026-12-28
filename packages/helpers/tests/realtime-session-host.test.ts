/**
 * Realtime (speech-to-speech) mode of VoiceAgentSessionHost. The SDK's RealtimeVoiceAgent is
 * replaced by a fake (same pattern as voice-config-for-peer.test.ts, which spies on VoiceAgent),
 * so no vendor, network or API key is needed.
 */
import { EventEmitter } from 'node:events'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

interface FakeAgent {
  config: unknown
  attach: ReturnType<typeof vi.fn>
  start: ReturnType<typeof vi.fn>
  stop: ReturnType<typeof vi.fn>
  submitToolResult: ReturnType<typeof vi.fn>
  push: (event: unknown) => void
}

const created: FakeAgent[] = []
const ctorFailure: { error?: Error } = {}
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
      if (ctorFailure.error) throw ctorFailure.error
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

import { RemoteAudioTrack } from '@node-webrtc-rust/sdk'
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
  isVoiceClientActive: (peerId: string) => boolean
  listActiveVoicePeerIds: () => string[]
  resolveParticipantId: (id: string) => string
  close: () => Promise<void>
  clientMixer?: { startMixPump: (...args: unknown[]) => void }
  sessions: Map<
    string,
    {
      agentStarted: boolean
      agent?: unknown
      realtimeAgent?: unknown
      pc: unknown
      agentOut?: { writeSample: (...args: unknown[]) => Promise<void> }
      agentTtsOut?: unknown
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

/** Mix graph double for the mixer cases: no `getNativeGraph`, so the host keeps a JS inbound. */
function mockMixGraph(): never {
  const silence = Buffer.alloc(3840)
  const fn = () => vi.fn()
  return {
    addInput: fn(),
    removeInput: fn(),
    pushFrame: fn(),
    renderOutput: vi.fn(() => Buffer.from(silence)),
    panTtsFrame: vi.fn((pcm: Buffer) => Buffer.from(pcm)),
    setPose: fn(),
    setPositionalEnabled: fn(),
    setDefaultMixPlacement: fn(),
    setTtsMixPlacement: fn(),
    setTtsPose: vi.fn(async () => undefined),
    clearTtsPose: vi.fn(async () => undefined),
    setGroupMembers: fn(),
    moveToGroup: fn(),
    removeFromGroup: fn(),
    setGlobalMute: fn(),
    isGloballyMuted: vi.fn(() => false),
    setListenerMute: fn(),
    isListenerMuted: vi.fn(() => false),
    pose: vi.fn(() => null),
    ttsPose: vi.fn(() => null),
  } as never
}

/** A track the host treats as native (`instanceof RemoteAudioTrack`, unwrapped `readSample`). */
function nativeLikeTrack(): RemoteAudioTrack {
  return Object.create(RemoteAudioTrack.prototype) as RemoteAudioTrack
}

async function startWith(host: Access, peerId: string, inbound: unknown): Promise<FakeAgent> {
  await build(host, peerId)
  await host.startAgentSession(peerId, Promise.resolve(inbound))
  return created[created.length - 1]!
}

describe('VoiceAgentSessionHost realtime start and teardown', () => {
  beforeEach(() => {
    created.length = 0
    delete process.env.NWR_NATIVE_INBOUND
  })

  it('writes the kick frame strictly before attach and start (one writer per track)', async () => {
    const host = makeHost()
    // No mixer (the bindings without a native mix graph): the agent writes the PC track itself.
    vi.spyOn(host as never, 'ensureClientMixer').mockReturnValue(undefined as never)
    await build(host, 'client-a')
    const session = host.sessions.get('client-a')!
    const write = vi.spyOn(session.agentOut!, 'writeSample').mockResolvedValue(undefined)
    await host.startAgentSession('client-a', Promise.resolve({ kind: 'audio' }))
    const agent = created[0]!
    expect(write).toHaveBeenCalled()
    expect(write.mock.invocationCallOrder[0]!).toBeLessThan(
      agent.attach.mock.invocationCallOrder[0]!,
    )
    expect(agent.attach.mock.invocationCallOrder[0]!).toBeLessThan(
      agent.start.mock.invocationCallOrder[0]!,
    )
    await host.disconnectPeer('client-a')
  })

  it('with a mixer: attaches the TTS sidecar and the host never writes the PC track', async () => {
    const host = makeHost({ clientMixGraph: mockMixGraph(), sessionMode: 'voice+data' })
    await build(host, 'client-a')
    const session = host.sessions.get('client-a')!
    const write = vi.spyOn(session.agentOut!, 'writeSample').mockResolvedValue(undefined)
    vi.spyOn(host.clientMixer!, 'startMixPump').mockImplementation(() => undefined)
    await host.startAgentSession('client-a', Promise.resolve({ readSample: vi.fn() }))
    const agent = created[0]!
    expect(session.agentTtsOut).toBeDefined()
    expect(agent.attach).toHaveBeenCalledWith({ outboundTrack: session.agentTtsOut })
    expect(write).not.toHaveBeenCalled()
    // A JS-only mixer graph: the pipeline keeps a JS inbound loop, and so does realtime.
    expect(agent.start).toHaveBeenCalledWith(expect.objectContaining({ inboundMode: 'js' }))
    await host.disconnectPeer('client-a')
  })

  it('picks the native inbound exactly when the pipeline does, else the JS loop', async () => {
    const host = makeHost()
    const native = await startWith(host, 'client-a', nativeLikeTrack())
    expect(native.start).toHaveBeenCalledWith(
      expect.objectContaining({ inboundMode: 'native', participantId: 'client-a' }),
    )
    await host.disconnectPeer('client-a')

    // A wrapper around readSample (a recorder) needs every frame in JS.
    const wrapped = nativeLikeTrack()
    wrapped.readSample = async () => Buffer.alloc(0)
    const wrappedAgent = await startWith(host, 'client-b', wrapped)
    expect(wrappedAgent.start).toHaveBeenCalledWith(expect.objectContaining({ inboundMode: 'js' }))
    await host.disconnectPeer('client-b')

    process.env.NWR_NATIVE_INBOUND = '0'
    const off = await startWith(host, 'client-c', nativeLikeTrack())
    expect(off.start).toHaveBeenCalledWith(expect.objectContaining({ inboundMode: 'js' }))
    await host.disconnectPeer('client-c')
  })

  it('a leave while start is running stops the agent once, after start settles', async () => {
    const host = makeHost()
    await build(host, 'client-a')
    const agent = created[0]!
    let finishStart!: () => void
    agent.start.mockImplementation(
      () =>
        new Promise<void>((resolve) => {
          finishStart = resolve
        }),
    )
    const starting = host.startAgentSession('client-a', Promise.resolve({ kind: 'audio' }))
    await vi.waitFor(() => expect(agent.start).toHaveBeenCalledTimes(1))
    const closing = host.disconnectPeer('client-a')
    await new Promise((resolve) => setTimeout(resolve, 100))
    expect(agent.stop).not.toHaveBeenCalled()
    finishStart()
    const outcome = await closing
    await starting
    expect(agent.stop).toHaveBeenCalledTimes(1)
    expect(outcome).toMatchObject({ status: 'closed', agent: 'ok' })
  })

  it('a leave during the kick frame never starts the agent and releases cleanly', async () => {
    const host = makeHost()
    vi.spyOn(host as never, 'ensureClientMixer').mockReturnValue(undefined as never)
    await build(host, 'client-a')
    const agent = created[0]!
    const session = host.sessions.get('client-a')!
    let finishKick!: () => void
    const write = vi
      .spyOn(session.agentOut!, 'writeSample')
      .mockResolvedValue(undefined)
      .mockImplementationOnce(
        () =>
          new Promise<void>((resolve) => {
            finishKick = resolve
          }),
      )
    const starting = host.startAgentSession('client-a', Promise.resolve({ kind: 'audio' }))
    await vi.waitFor(() => expect(write).toHaveBeenCalled())
    const outcome = await host.disconnectPeer('client-a')
    finishKick()
    await starting
    expect(agent.start).not.toHaveBeenCalled()
    expect(agent.stop).not.toHaveBeenCalled()
    expect(outcome).toMatchObject({ status: 'closed', agent: 'ok' })
  })

  it('closing the host stops every realtime peer', async () => {
    const host = makeHost()
    for (const id of ['client-a', 'client-b', 'client-c']) await startWith(host, id, { kind: 'a' })
    expect(created).toHaveLength(3)
    await host.close()
    for (const agent of created) expect(agent.stop).toHaveBeenCalledTimes(1)
  })

  it('counts a started realtime peer as an active voice client', async () => {
    const host = makeHost({ resolveParticipantId: undefined })
    await build(host, 'client-a')
    expect(host.isVoiceClientActive('client-a')).toBe(false)
    await host.startAgentSession('client-a', Promise.resolve({ kind: 'audio' }))
    expect(host.isVoiceClientActive('client-a')).toBe(true)
    expect(host.listActiveVoicePeerIds()).toEqual(['client-a'])
    expect(host.resolveParticipantId('sess-1')).toBe('client-a')
    await host.disconnectPeer('client-a')
    expect(host.isVoiceClientActive('client-a')).toBe(false)
  })
})

type StartAccess = Access & {
  maybeStartAgentWhenTransportReady: (peerId: string, session: unknown) => void
}

describe('VoiceAgentSessionHost realtime start failure hook', () => {
  type Ctx = Parameters<
    NonNullable<
      NonNullable<VoiceAgentSessionHostOptions['realtimeHandler']>['onRealtimeStartFailed']
    >
  >[0]
  const calls: Array<{ ctx: Ctx; message: string }> = []
  let errors: ReturnType<typeof vi.spyOn>

  beforeEach(() => {
    created.length = 0
    calls.length = 0
    errors = vi.spyOn(console, 'error').mockImplementation(() => undefined)
  })

  afterEach(() => {
    errors.mockRestore()
  })

  const errorText = () => errors.mock.calls.map((c) => c.map(String).join(' ')).join('\n')

  function hostWithHook(
    options: Partial<VoiceAgentSessionHostOptions> = {},
    hook?: (ctx: Ctx, failure: { message: string }) => unknown,
  ): StartAccess {
    return makeHost({
      realtimeHandler: {
        onRealtimeStartFailed: (ctx, failure) => {
          calls.push({ ctx, message: failure.message })
          return hook?.(ctx, failure) as void
        },
      },
      ...options,
    }) as StartAccess
  }

  /** Drives the real caller (`maybeStartAgentWhenTransportReady`, which holds the catch). */
  async function startViaCaller(
    host: StartAccess,
    peerId: string,
    startImpl: () => Promise<void>,
    inbound: () => Promise<unknown> = () => Promise.resolve({ kind: 'audio' }),
  ): Promise<{ sent: unknown[]; restore: () => void }> {
    await build(host, peerId)
    created[created.length - 1]!.start.mockImplementation(startImpl)
    const session = host.sessions.get(peerId) as unknown as {
      pc: unknown
      controlChannel: unknown
      inboundPromise?: Promise<unknown>
    }
    const realPc = session.pc
    const realChannel = session.controlChannel
    const sent: unknown[] = []
    session.pc = { connectionState: 'connected', close: vi.fn() }
    session.controlChannel = { readyState: 'open', send: (d: string) => sent.push(JSON.parse(d)) }
    session.inboundPromise = inbound()
    host.maybeStartAgentWhenTransportReady(peerId, session)
    return {
      sent,
      restore: () => {
        session.pc = realPc
        session.controlChannel = realChannel
      },
    }
  }

  it('calls the hook once with the peer context and logs session and peer id', async () => {
    const host = hostWithHook()
    const run = await startViaCaller(host, 'client-a', async () => {
      throw new Error('vendor refused')
    })
    await vi.waitFor(() => expect(calls).toHaveLength(1))
    expect(calls[0]!.ctx.roomId).toBe('sess-1')
    expect(calls[0]!.ctx.peerId).toBe('client-a')
    expect(calls[0]!.message).toBe('vendor refused')
    const line = errorText()
    expect(line).toContain('Failed to start VoiceAgent')
    expect(line).toContain('sess-1')
    expect(line).toContain('client-a')
    run.restore()
    await host.disconnectPeer('client-a')
    expect(calls).toHaveLength(1)
  })

  it('ctx reaches the client on the open control channel', async () => {
    const host = hostWithHook({}, (ctx) => ctx.sendToClient({ a: 1 }))
    const run = await startViaCaller(host, 'client-a', async () => {
      throw new Error('boom')
    })
    await vi.waitFor(() => expect(run.sent).toEqual([{ a: 1 }]))
    run.restore()
    await host.disconnectPeer('client-a')
  })

  it('removes the api key from the log and the message', async () => {
    const host = hostWithHook({
      realtimeConfig: { ...rtConfig, apiKey: 'sk-test-123456' },
    })
    const run = await startViaCaller(host, 'client-a', async () => {
      throw new Error('bad key sk-test-123456')
    })
    await vi.waitFor(() => expect(calls).toHaveLength(1))
    expect(calls[0]!.message).not.toContain('sk-test-123456')
    expect(errorText()).not.toContain('sk-test-123456')
    run.restore()
    await host.disconnectPeer('client-a')
  })

  it('does not call the hook when the peer was replaced while the start ran', async () => {
    const host = hostWithHook()
    const held: { session?: unknown } = {}
    const run = await startViaCaller(host, 'client-a', async () => {
      host.sessions.set('client-a', { ...(held.session as object) } as never)
      throw new Error('boom')
    })
    held.session = host.sessions.get('client-a')
    await vi.waitFor(() => expect(errorText()).toContain('Failed to start VoiceAgent'))
    await new Promise((r) => setTimeout(r, 20))
    expect(calls).toHaveLength(0)
    run.restore()
  })

  it('does not call the hook when the peer left while the start ran', async () => {
    const host = hostWithHook()
    const run = await startViaCaller(host, 'client-a', async () => {
      host.sessions.delete('client-a')
      throw new Error('boom')
    })
    await vi.waitFor(() => expect(errorText()).toContain('Failed to start VoiceAgent'))
    await new Promise((r) => setTimeout(r, 20))
    expect(calls).toHaveLength(0)
    run.restore()
  })

  it('catches a hook that throws or rejects', async () => {
    const unhandled = vi.fn()
    process.on('unhandledRejection', unhandled)
    try {
      for (const hook of [
        () => {
          throw new Error('sync')
        },
        () => Promise.reject(new Error('async')),
      ]) {
        calls.length = 0
        const host = hostWithHook({}, hook)
        const run = await startViaCaller(host, 'client-a', async () => {
          throw new Error('boom')
        })
        await vi.waitFor(() => expect(calls).toHaveLength(1))
        await vi.waitFor(() => expect(errorText()).toContain('onRealtimeStartFailed failed'))
        run.restore()
        await host.disconnectPeer('client-a')
        errors.mockClear()
      }
      await new Promise((r) => setTimeout(r, 20))
      expect(unhandled).not.toHaveBeenCalled()
    } finally {
      process.off('unhandledRejection', unhandled)
    }
  })

  it('does not call the hook when no mic track arrives', async () => {
    const host = hostWithHook()
    const run = await startViaCaller(
      host,
      'client-a',
      async () => undefined,
      () => Promise.reject(new Error('timed out waiting for mic track')),
    )
    await vi.waitFor(() => expect(errorText()).toContain('Failed to start VoiceAgent'))
    await new Promise((r) => setTimeout(r, 20))
    expect(calls).toHaveLength(0)
    expect(created[created.length - 1]!.start).not.toHaveBeenCalled()
    expect(host.sessions.has('client-a')).toBe(true)
    run.restore()
    await host.disconnectPeer('client-a')
  })

  it('connect failure logs session and peer id without the key', async () => {
    const host = hostWithHook({ realtimeConfig: { ...rtConfig, apiKey: 'abcdef123456' } })
    ctorFailure.error = new Error('bad key abcdef123456')
    try {
      await (host as unknown as { connectOrClose: (p: string) => Promise<void> }).connectOrClose(
        'client-a',
      )
    } finally {
      ctorFailure.error = undefined
    }
    const line = errorText()
    expect(line).toContain('Failed to connect client')
    expect(line).toContain('sess-1')
    expect(line).toContain('client-a')
    expect(line).toContain('<redacted>')
    expect(line).not.toContain('abcdef123456')
    expect(calls).toHaveLength(0)
  })

  it('does not call the hook after a successful start', async () => {
    const host = hostWithHook()
    const run = await startViaCaller(host, 'client-a', async () => undefined)
    await vi.waitFor(() => expect(host.sessions.get('client-a')!.agentStarted).toBe(true))
    expect(calls).toHaveLength(0)
    run.restore()
    await host.disconnectPeer('client-a')
  })
})
