import { describe, expect, it, vi } from 'vitest'

import { ClientAudioMixer as ClientAudioMixerImpl } from '../src/client-audio-mixer.js'

import type {
  ClientAudioMixer,
  ClientMixGraph,
  ClientMixerWarn,
} from '../src/client-audio-mixer.js'
import { PCM_FULL_FRAME_BYTES } from '../src/pcm.js'
import {
  MIX_GROUPS_REQUIRE_VOICE,
  MIX_REQUIRES_VOICE_PLUS_DATA,
  TTS_BROADCAST_REQUIRES_OPTION,
  TTS_POSE_REQUIRES_VOICE,
  VoiceAgentSessionHost,
} from '../src/voice-agent-session-host.js'

function createMockMixGraph(): ClientMixGraph {
  const silence = Buffer.alloc(PCM_FULL_FRAME_BYTES)
  const globalMute = new Map<string, boolean>()
  const listenerMute = new Map<string, boolean>()
  return {
    addInput: vi.fn(),
    removeInput: vi.fn(),
    pushFrame: vi.fn(),
    renderOutput: vi.fn(() => Buffer.from(silence)),
    panTtsFrame: vi.fn((pcm: Buffer, _listenerId: string) => Buffer.from(pcm)),
    setPose: vi.fn(),
    setPositionalEnabled: vi.fn(),
    setDefaultMixPlacement: vi.fn(),
    setTtsMixPlacement: vi.fn(),
    setTtsPose: vi.fn(async () => undefined),
    clearTtsPose: vi.fn(async () => undefined),
    setGroupMembers: vi.fn(),
    moveToGroup: vi.fn(),
    removeFromGroup: vi.fn(),
    setGlobalMute: vi.fn((target: string, muted: boolean) => {
      globalMute.set(target, muted)
    }),
    isGloballyMuted: vi.fn((target: string) => globalMute.get(target) ?? false),
    setListenerMute: vi.fn((listener: string, target: string, muted: boolean) => {
      listenerMute.set(`${listener}:${target}`, muted)
    }),
    isListenerMuted: vi.fn(
      (listener: string, target: string) => listenerMute.get(`${listener}:${target}`) ?? false,
    ),
    pose: vi.fn(() => null),
    ttsPose: vi.fn(() => null),
  }
}

type FakeAgent = {
  attach: ReturnType<typeof vi.fn>
  start: ReturnType<typeof vi.fn>
  stop: ReturnType<typeof vi.fn>
  sendTextToTTS: ReturnType<typeof vi.fn>
  setSttEnabled: ReturnType<typeof vi.fn>
  on: ReturnType<typeof vi.fn>
  speechEvents: () => AsyncGenerator<never, void, unknown>
}

type HostTestAccess = VoiceAgentSessionHost & {
  clientMixer?: ClientAudioMixer
  sessions: Map<
    string,
    {
      agent?: FakeAgent
      agentStarted: boolean
    }
  >
}

function createHost(
  sessionMode: 'voice' | 'voice+data' | 'data-only',
  clientMixGraph?: ClientMixGraph,
  clientMixerWarn?: ClientMixerWarn,
  extra?: {
    ttsBroadcast?: boolean
    defaultMixGroupId?: string
    onTtsSourceLost?: (fields: { peerId: string; discardedFrames: number }) => void
  },
): HostTestAccess {
  const host = new VoiceAgentSessionHost(createStubSignaling() as never, [], {
    voiceConfig: { stt: { provider: 'mock' }, tts: { provider: 'mock' } } as never,
    sessionMode,
    clientMixGraph,
    clientMixerWarn,
    ...extra,
    sessionBudget: {
      tryAcquire: () => 'lease-test',
      release: () => undefined,
      snapshot: () => ({ active: 0, max: 0, available: 0, rejectedTotal: 0 }),
    },
  })
  return host as unknown as HostTestAccess
}

function createStubSignaling(room = 'test-room') {
  return { room, on: vi.fn() }
}

function fakeAgent(): FakeAgent {
  return {
    attach: vi.fn(async () => undefined),
    start: vi.fn(async () => undefined),
    stop: vi.fn(async () => undefined),
    sendTextToTTS: vi.fn(async () => undefined),
    setSttEnabled: vi.fn(async () => undefined),
    on: vi.fn(() => () => undefined),
    speechEvents: async function* () {
      /* empty */
    },
  }
}

describe('VoiceAgentSessionHost mix APIs', () => {
  it('allows mix groups on voice-only session mode; other mix APIs still need voice+data', () => {
    const graph = createMockMixGraph()
    const host = createHost('voice', graph)
    host.createMixGroup({ id: 'g1', clientIds: ['a', 'b'] })
    host.addClientToMix('g1', 'c')
    host.removeClientFromMix('g1', 'c')
    expect(graph.setGroupMembers).toHaveBeenCalledWith('g1', ['a', 'b'])
    expect(graph.moveToGroup).toHaveBeenCalledWith('c', 'g1')
    expect(graph.removeFromGroup).toHaveBeenCalledWith('c')
    expect(() => host.getClientMixStatus('a')).toThrow(MIX_REQUIRES_VOICE_PLUS_DATA)
  })

  it('defaultMixGroupId joins every registered voice peer to the group', () => {
    const graph = createMockMixGraph()
    const host = createHost('voice', graph, undefined, { defaultMixGroupId: 'session' })
    const access = host as unknown as {
      registerMixPeer(mixer: ClientAudioMixer, peerId: string): void
    }
    const mixer = host.getClientMixer()!
    access.registerMixPeer(mixer, 'A')
    access.registerMixPeer(mixer, 'B')
    expect(graph.moveToGroup).toHaveBeenCalledWith('A', 'session')
    expect(graph.moveToGroup).toHaveBeenCalledWith('B', 'session')
    expect(mixer.getMixSnapshot('A').groupId).toBe('session')
  })

  it('without defaultMixGroupId a registered peer joins no group', () => {
    const graph = createMockMixGraph()
    const host = createHost('voice', graph)
    const access = host as unknown as {
      registerMixPeer(mixer: ClientAudioMixer, peerId: string): void
    }
    access.registerMixPeer(host.getClientMixer()!, 'A')
    expect(graph.moveToGroup).not.toHaveBeenCalled()
  })

  it('setTtsSource requires the ttsBroadcast option', () => {
    const host = createHost('voice', createMockMixGraph())
    expect(() => host.setTtsSource('A')).toThrow(TTS_BROADCAST_REQUIRES_OPTION)
  })

  it('setTtsSource with ttsBroadcast selects the speaker on the client mixer', () => {
    const host = createHost('voice', createMockMixGraph(), undefined, { ttsBroadcast: true })
    host.setTtsSource('A')
    expect(host.getClientMixer()!.ttsBroadcastStats()).toEqual({
      enabled: true,
      source: 'A',
      audience: 'all',
      droppedFrames: 0,
      handoverDiscardedFrames: 0,
    })
    host.setTtsSource(null)
    expect(host.getClientMixer()!.ttsBroadcastStats().source).toBeNull()
  })

  it("N6: 'self' audience sets no shared-reply flag and a listener's barge neither flushes nor is dropped; 'all' keeps both", async () => {
    const host = createHost('voice', createMockMixGraph(), undefined, { ttsBroadcast: true })
    const agent = (): Record<string, unknown> => ({
      setSharedReplyActive: vi.fn(async () => undefined),
      flushTts: vi.fn(async () => undefined),
    })
    const sessions = new Map<string, Record<string, unknown>>()
    for (const id of ['A', 'B']) sessions.set(id, { agent: agent(), bargeFlushesTts: true })
    ;(host as unknown as { sessions: unknown }).sessions = sessions
    const h = host as unknown as {
      onBroadcastSpeechEvent(peer: string, session: unknown, event: { type: string }): boolean
      resolveParticipantId: (id: string) => string
      setTtsSource(id: string | null, o?: { audience?: 'all' | 'self' }): number
    }
    h.resolveParticipantId = (id) => id
    const calls = (id: string, fn: string): number =>
      (sessions.get(id)!.agent as Record<string, ReturnType<typeof vi.fn>>)[fn]!.mock.calls.length
    /** Flag-on calls only: setTtsSource resets the flags to false on a source change. */
    const flagOn = async (id: string): Promise<number> => {
      await sessions.get(id)!.sharedReplyChain
      const fn = (sessions.get(id)!.agent as Record<string, ReturnType<typeof vi.fn>>)
        .setSharedReplyActive!
      return fn.mock.calls.filter((c) => c[0] === true).length
    }

    // 'self' on A: A starts speaking → B gets no flag; B's barge → no flush, forwarded as speech.
    h.setTtsSource('A', { audience: 'self' })
    expect(h.onBroadcastSpeechEvent('A', sessions.get('A'), { type: 'agent_speaking_start' })).toBe(
      true,
    )
    expect(h.onBroadcastSpeechEvent('B', sessions.get('B'), { type: 'barge_in' })).toBe(true)
    expect(await flagOn('B')).toBe(0)
    expect(calls('A', 'flushTts')).toBe(0)
    expect(sessions.get('A')!.sharedBargeTaken).toBe(false)

    // 'all' on A: B gets the flag, and B's barge flushes A once (second barge dropped).
    h.setTtsSource('A', { audience: 'all' })
    h.onBroadcastSpeechEvent('A', sessions.get('A'), { type: 'agent_speaking_start' })
    expect(await flagOn('B')).toBeGreaterThanOrEqual(1)
    expect(h.onBroadcastSpeechEvent('B', sessions.get('B'), { type: 'barge_in' })).toBe(true)
    expect(calls('A', 'flushTts')).toBe(1)
    expect(h.onBroadcastSpeechEvent('B', sessions.get('B'), { type: 'barge_in' })).toBe(false)
    expect(calls('A', 'flushTts')).toBe(1)
  })

  it('N6: an invalid audience throws before any state changes; null resets to all', () => {
    const host = createHost('voice', createMockMixGraph(), undefined, { ttsBroadcast: true })
    host.setTtsSource('A', { audience: 'self' })
    expect(() => host.setTtsSource('B', { audience: 'target' as never })).toThrow(
      /invalid audience/,
    )
    expect(host.getClientMixer()!.ttsBroadcastStats()).toMatchObject({
      source: 'A',
      audience: 'self',
    })
    expect(() => host.setTtsSource(null, { audience: 'bogus' as never })).toThrow(
      /invalid audience/,
    )
    expect(host.getClientMixer()!.ttsBroadcastStats()).toMatchObject({
      source: 'A',
      audience: 'self',
    })
    host.setTtsSource(null)
    expect(host.getClientMixer()!.ttsBroadcastStats()).toMatchObject({
      source: null,
      audience: 'all',
    })
  })

  it('N3: the speaker leaving reports onTtsSourceLost once; a non-speaker leaving does not', () => {
    const lost: Array<{ peerId: string; discardedFrames: number }> = []
    const host = createHost('voice', createMockMixGraph(), undefined, {
      ttsBroadcast: true,
      onTtsSourceLost: (fields) => lost.push(fields),
    })
    const mixer = host.getClientMixer()!
    for (const id of ['A', 'B', 'C']) mixer.registerPeer(id)
    host.setTtsSource('A')
    const unregister = (id: string): void =>
      (host as unknown as { unregisterMixPeer: (m: unknown, p: string) => void }).unregisterMixPeer(
        mixer,
        id,
      )
    unregister('B')
    expect(lost).toEqual([])
    unregister('A')
    expect(lost).toEqual([{ peerId: 'A', discardedFrames: 0 }])
    expect(mixer.ttsBroadcastStats().source).toBeNull()
    // Hand-over: the embedder picks the remaining peer; its leave is reported too.
    host.setTtsSource('C')
    unregister('C')
    expect(lost.map((f) => f.peerId)).toEqual(['A', 'C'])
  })

  describe('N4 shared barge-in (ttsBroadcast)', () => {
    const bargeIn = { type: 'barge_in' } as never
    /** Speech events pushed by the test, consumed by the host's forward loop. */
    function pushStream(): { push: (e: unknown) => void; iterate: () => AsyncGenerator<unknown> } {
      const queue: unknown[] = []
      let wake: (() => void) | undefined
      return {
        push: (e) => {
          queue.push(e)
          wake?.()
        },
        iterate: async function* () {
          for (;;) {
            while (queue.length > 0) yield queue.shift()
            await new Promise<void>((r) => (wake = r))
          }
        },
      }
    }
    const tick = (): Promise<void> => new Promise((r) => setTimeout(r, 5))

    function setup() {
      const onSpeechEvent = vi.fn()
      const host = new VoiceAgentSessionHost(createStubSignaling() as never, [], {
        voiceConfig: { stt: { provider: 'mock' }, tts: { provider: 'mock' } } as never,
        sessionMode: 'voice',
        clientMixGraph: createMockMixGraph(),
        ttsBroadcast: true,
        voiceHandler: { onSpeechEvent } as never,
        sessionBudget: {
          tryAcquire: () => 'lease-test',
          release: () => undefined,
          snapshot: () => ({ active: 0, max: 0, available: 0, rejectedTotal: 0 }),
        },
      })
      const access = host as unknown as {
        sessions: Map<string, unknown>
        wireSpeechEvents: (peerId: string, session: unknown) => () => void
      }
      const mixer = host.getClientMixer()!
      const peers = ['A', 'B', 'C'].map((id) => {
        mixer.registerPeer(id)
        const stream = pushStream()
        const agent = {
          speechEvents: stream.iterate,
          setSharedReplyActive: vi.fn(async () => undefined),
          // A flush with `bargeIn.useVad: false` emits barge_in (native behaviour).
          flushTts: vi.fn(async () => {
            stream.push(bargeIn)
          }),
        }
        const send = vi.fn()
        const session = {
          agent,
          controlChannel: { readyState: 'open', send },
          syncChannel: undefined,
          pc: undefined,
          bargeFlushesTts: true,
        }
        access.sessions.set(id, session)
        const unwire = access.wireSpeechEvents(id, session)
        return { id, stream, agent, send, unwire }
      })
      host.setTtsSource('A')
      const [a, b, c] = peers as [(typeof peers)[0], (typeof peers)[0], (typeof peers)[0]]
      const bargeSends = (p: typeof a): number =>
        p.send.mock.calls.filter(([m]) => String(m).includes('"barge_in"')).length
      return { host, mixer, a, b, c, onSpeechEvent, bargeSends }
    }

    it('listener flags follow the speaker playback; a listener barge flushes the speaker once, one interrupt event', async () => {
      const { mixer, a, b, onSpeechEvent, bargeSends } = setup()
      const discard = vi.spyOn(mixer, 'discardQueuedTts')
      a.stream.push({ type: 'agent_speaking_start' })
      await tick()
      expect(b.agent.setSharedReplyActive).toHaveBeenLastCalledWith(true)
      expect(a.agent.setSharedReplyActive).not.toHaveBeenCalledWith(true)

      b.stream.push(bargeIn)
      await tick()
      expect(discard).toHaveBeenCalledWith('A')
      expect(a.agent.flushTts).toHaveBeenCalledTimes(1)
      a.stream.push({ type: 'agent_speaking_end' })
      await tick()
      expect(b.agent.setSharedReplyActive).toHaveBeenLastCalledWith(false)
      // One interrupt: B's. The speaker's flush-caused barge_in is not forwarded anywhere.
      expect(bargeSends(b)).toBe(1)
      expect(bargeSends(a)).toBe(0)
      const barges = onSpeechEvent.mock.calls.filter(
        ([, e]) => (e as { type: string }).type === 'barge_in',
      )
      expect(barges).toHaveLength(1)
      a.unwire()
      b.unwire()
    })

    it('two listeners barge on one shared reply → one flush, one interrupt', async () => {
      const { a, b, c, onSpeechEvent, bargeSends } = setup()
      a.stream.push({ type: 'agent_speaking_start' })
      await tick()
      b.stream.push(bargeIn)
      await tick()
      c.stream.push(bargeIn)
      await tick()
      expect(a.agent.flushTts).toHaveBeenCalledTimes(1)
      const bargeCount = (): number =>
        onSpeechEvent.mock.calls.filter(([, e]) => (e as { type: string }).type === 'barge_in')
          .length
      expect(bargeCount()).toBe(1)
      expect(bargeSends(b) + bargeSends(c)).toBe(1)
      // The next reply can be interrupted again.
      a.stream.push({ type: 'agent_speaking_start' })
      await tick()
      c.stream.push(bargeIn)
      await tick()
      expect(a.agent.flushTts).toHaveBeenCalledTimes(2)
      expect(bargeCount()).toBe(2)
      for (const p of [a, b, c]) p.unwire()
    })

    it('shared-reply flags apply in issue order', async () => {
      const { a, b, c } = setup()
      // Let setup()'s chained `false` (setTtsSource) reach the agent first.
      await tick()
      let release!: () => void
      const first = new Promise<undefined>((r) => (release = () => r(undefined)))
      b.agent.setSharedReplyActive.mockImplementationOnce(() => first)
      a.stream.push({ type: 'agent_speaking_start' })
      await tick()
      a.stream.push({ type: 'agent_speaking_end' })
      await tick()
      // setup()'s setTtsSource('A') issued one `false`; of start/end only `true` has reached the
      // agent: `false` waits behind it, so it can never land first.
      const callsAfterSetup = b.agent.setSharedReplyActive.mock.calls.length
      expect(callsAfterSetup).toBe(2)
      expect(b.agent.setSharedReplyActive.mock.calls.at(-1)).toEqual([true])
      release()
      await tick()
      expect(b.agent.setSharedReplyActive.mock.calls.length).toBe(callsAfterSetup + 1)
      expect(b.agent.setSharedReplyActive.mock.calls.at(-1)).toEqual([false])
      for (const p of [a, b, c]) p.unwire()
    })

    it("the speaker's own user barge is still forwarded once; flags clear on hand-over", async () => {
      const { host, a, b, bargeSends } = setup()
      a.stream.push({ type: 'agent_speaking_start' })
      await tick()
      a.stream.push(bargeIn)
      await tick()
      expect(bargeSends(a)).toBe(1)
      expect(a.agent.flushTts).not.toHaveBeenCalled()
      host.setTtsSource('B')
      await tick()
      expect(b.agent.setSharedReplyActive).toHaveBeenLastCalledWith(false)
      expect(a.agent.setSharedReplyActive).toHaveBeenLastCalledWith(false)
      a.unwire()
      b.unwire()
    })
  })

  it('N3: without ttsBroadcast no source-lost event fires', () => {
    const lost: unknown[] = []
    const host = createHost('voice', createMockMixGraph(), undefined, {
      onTtsSourceLost: (fields) => lost.push(fields),
    })
    const mixer = host.getClientMixer()!
    mixer.registerPeer('A')
    ;(host as unknown as { unregisterMixPeer: (m: unknown, p: string) => void }).unregisterMixPeer(
      mixer,
      'A',
    )
    expect(lost).toEqual([])
  })

  it('host passes clientMixerWarn to its client mixer', async () => {
    vi.useFakeTimers({ toFake: ['setTimeout', 'setInterval', 'Date', 'performance'] })
    try {
      const graph = createMockMixGraph()
      const stats = {
        pushed: 0,
        played: 0,
        compressed: 0,
        concealed: 0,
        overflowCompressed: 0,
        decodeErrors: 0,
        listenerCatchupCompressed: 0,
        listenerSkipped: 0,
        listenerRepeated: 0,
        depth: 2,
        target: 3,
      }
      graph.mixStats = () => stats
      const warn = vi.fn()
      const host = createHost('voice+data', graph, warn)
      const mixer = host.getClientMixer()!
      mixer.registerPeer('speaker')
      mixer.registerPeer('listener')
      const out = { writeSample: vi.fn(async () => undefined) }
      mixer.startMixPump('listener', out)
      stats.compressed = 2
      vi.advanceTimersByTime(1000)
      await mixer.pumpMixFrame('listener', out)
      mixer.stopMixPump('listener')
      expect(warn).toHaveBeenCalledWith(
        '[mix] queue pressure peerId=speaker compressed=+2 concealed=+0 overflowCompressed=+0 decodeErrors=+0 depth=2 target=3 listenerCatchupCompressed=+0 listenerSkipped=+0 listenerRepeated=+0',
        {
          peerId: 'speaker',
          compressed: 2,
          concealed: 0,
          overflowCompressed: 0,
          decodeErrors: 0,
          listenerCatchupCompressed: 0,
          listenerSkipped: 0,
          listenerRepeated: 0,
          depth: 2,
          target: 3,
        },
      )
    } finally {
      vi.useRealTimers()
    }
  })

  it('lazy ensureClientMixer reuses injected clientMixGraph', () => {
    const graph = createMockMixGraph()
    const host = createHost('voice+data', graph)
    host.clientMixer = undefined

    host.createMixGroup({ id: 'g1', clientIds: ['a'] })

    expect(graph.setGroupMembers).toHaveBeenCalledWith('g1', ['a'])
    expect(host.getClientMixer()?.getMixGraph()).toBe(graph)
  })

  it('lazy ensureClientMixer wrapInboundTrack tees into injected graph', async () => {
    const graph = createMockMixGraph()
    const host = createHost('voice+data', graph)
    host.clientMixer = undefined
    host.createMixGroup({ id: 'g1', clientIds: ['client-a'] })

    const mixer = host.getClientMixer()
    expect(mixer?.getMixGraph()).toBe(graph)

    const pcm = Buffer.alloc(PCM_FULL_FRAME_BYTES, 1)
    const track = { readSample: vi.fn(async () => pcm) }
    mixer!.registerPeer('client-a')
    mixer!.wrapInboundTrack('client-a', track as never)
    await track.readSample()

    expect(graph.pushFrame).toHaveBeenCalledWith(
      'client-a',
      expect.objectContaining({ length: PCM_FULL_FRAME_BYTES }),
    )
  })

  it('forwards TTS pose controls on voice-only when clientMixGraph is injected', async () => {
    const graph = createMockMixGraph()
    const host = createHost('voice', graph)
    const pose = {
      position: { x: 1, y: 0, z: 0 },
      orientation: { x: 0, y: 0, z: 0, w: 1 },
    }

    host.setClientPose('A', pose)
    host.setPositionalMixing(true)
    host.setTtsMixPlacement('right')
    await host.setTtsPose('A', pose)
    await host.clearTtsPose('A')

    expect(graph.setPose).toHaveBeenCalledWith('A', pose)
    expect(graph.setPositionalEnabled).toHaveBeenCalledWith(true)
    expect(graph.setTtsMixPlacement).toHaveBeenCalledWith('right')
    expect(graph.setTtsPose).toHaveBeenCalledWith('A', pose)
    expect(graph.clearTtsPose).toHaveBeenCalledWith('A')
  })

  it('throws on data-only session mode for mix groups', () => {
    const host = createHost('data-only')
    expect(() => host.createMixGroup({ id: 'g1', clientIds: ['a'] })).toThrow(
      MIX_GROUPS_REQUIRE_VOICE,
    )
  })

  it('throws on data-only session mode for TTS pose', () => {
    const host = createHost('data-only')
    expect(() => host.setPositionalMixing(true)).toThrow(TTS_POSE_REQUIRES_VOICE)
  })

  it('creates isolated groups and supports mid-call exclusive move', () => {
    const graph = createMockMixGraph()
    const host = createHost('voice+data', graph)

    host.createMixGroup({ id: 'team1', clientIds: ['A', 'B', 'C'] })
    host.createMixGroup({ id: 'team2', clientIds: ['D', 'F'] })

    expect(graph.setGroupMembers).toHaveBeenCalledWith('team1', ['A', 'B', 'C'])
    expect(graph.setGroupMembers).toHaveBeenCalledWith('team2', ['D', 'F'])

    host.addClientToMix('team2', 'A')
    expect(graph.moveToGroup).toHaveBeenCalledWith('A', 'team2')
  })

  it('removeClientFromMix leaves client ungrouped', () => {
    const graph = createMockMixGraph()
    const host = createHost('voice+data', graph)
    host.removeClientFromMix('team1', 'A')
    expect(graph.removeFromGroup).toHaveBeenCalledWith('A')
  })

  it('forwards pose and placement controls to the graph', () => {
    const graph = createMockMixGraph()
    const host = createHost('voice+data', graph)
    const pose = {
      position: { x: 1, y: 0, z: 0 },
      orientation: { x: 0, y: 0, z: 0, w: 1 },
    }

    host.setClientPose('A', pose)
    host.setPositionalMixing(true)
    host.setDefaultMixPlacement('left')
    host.setTtsMixPlacement('right')

    expect(graph.setPose).toHaveBeenCalledWith('A', pose)
    expect(graph.setPositionalEnabled).toHaveBeenCalledWith(true)
    expect(graph.setDefaultMixPlacement).toHaveBeenCalledWith('left')
    expect(graph.setTtsMixPlacement).toHaveBeenCalledWith('right')
  })

  it('setSttEnabled toggles one client or all agents', async () => {
    const host = createHost('voice+data', createMockMixGraph())
    const agentA = fakeAgent()
    const agentB = fakeAgent()
    host.sessions.set('client-a', { agent: agentA, agentStarted: true })
    host.sessions.set('client-b', { agent: agentB, agentStarted: true })

    await host.setSttEnabled({ enabled: false, clientId: 'client-a' })
    expect(agentA.setSttEnabled).toHaveBeenCalledWith(false)
    expect(agentB.setSttEnabled).not.toHaveBeenCalled()

    await host.setSttEnabled({ enabled: true })
    expect(agentA.setSttEnabled).toHaveBeenCalledWith(true)
    expect(agentB.setSttEnabled).toHaveBeenCalledWith(true)
  })

  it('global mute disables STT for the target client only', async () => {
    const graph = createMockMixGraph()
    const host = createHost('voice+data', graph)
    const agentA = fakeAgent()
    const agentB = fakeAgent()
    host.sessions.set('client-a', { agent: agentA, agentStarted: true })
    host.sessions.set('client-b', { agent: agentB, agentStarted: true })

    await host.setGlobalMute('client-a', true)
    expect(graph.setGlobalMute).toHaveBeenCalledWith('client-a', true)
    expect(agentA.setSttEnabled).toHaveBeenCalledWith(false)
    expect(agentB.setSttEnabled).not.toHaveBeenCalled()
  })

  it('global mute with sttEnabled true keeps STT on', async () => {
    const graph = createMockMixGraph()
    const host = createHost('voice+data', graph)
    const agentA = fakeAgent()
    host.sessions.set('client-a', { agent: agentA, agentStarted: true })

    await host.setGlobalMute('client-a', true, { sttEnabled: true })
    expect(agentA.setSttEnabled).toHaveBeenCalledWith(true)
    expect(host.getClientMixStatus('client-a').sttEnabled).toBe(true)
  })

  it('setSttEnabled while globally muted records explicit override', async () => {
    const graph = createMockMixGraph()
    const host = createHost('voice+data', graph)
    const agentA = fakeAgent()
    host.sessions.set('client-a', { agent: agentA, agentStarted: true })

    await host.setGlobalMute('client-a', true)
    agentA.setSttEnabled.mockClear()
    await host.setSttEnabled({ enabled: true, clientId: 'client-a' })
    expect(agentA.setSttEnabled).toHaveBeenCalledWith(true)
    expect(host.getClientMixStatus('client-a')).toMatchObject({
      globallyMuted: true,
      sttEnabled: true,
    })
  })

  it('listener mute does not call setSttEnabled', async () => {
    const graph = createMockMixGraph()
    const host = createHost('voice+data', graph)
    const agentA = fakeAgent()
    const agentB = fakeAgent()
    host.sessions.set('client-a', { agent: agentA, agentStarted: true })
    host.sessions.set('client-b', { agent: agentB, agentStarted: true })
    host.createMixGroup({ id: 'g1', clientIds: ['client-a', 'client-b'] })

    await host.setListenerMute('client-b', 'client-a', true)
    expect(graph.setListenerMute).toHaveBeenCalledWith('client-b', 'client-a', true)
    expect(agentA.setSttEnabled).not.toHaveBeenCalled()
    expect(agentB.setSttEnabled).not.toHaveBeenCalled()
  })

  it('listener mute throws when clients are not in the same group', async () => {
    const graph = createMockMixGraph()
    const host = createHost('voice+data', graph)
    host.createMixGroup({ id: 'g1', clientIds: ['client-a'] })
    await expect(host.setListenerMute('client-b', 'client-a', true)).rejects.toThrow(
      /same mix group/,
    )
  })

  it('createMixGroup resolves orchestrator session ids to peer ids', () => {
    const graph = createMockMixGraph()
    const orchestratorSessionId = 'orch-session-listener'
    const host = new VoiceAgentSessionHost(
      createStubSignaling(orchestratorSessionId) as never,
      [],
      {
        voiceConfig: { stt: { provider: 'mock' }, tts: { provider: 'mock' } } as never,
        sessionMode: 'voice+data',
        clientMixGraph: graph,
        sessionBudget: {
          tryAcquire: () => 'lease-test',
          release: () => undefined,
          snapshot: () => ({ active: 0, max: 0, available: 0, rejectedTotal: 0 }),
        },
        resolveParticipantId: (id) => (id === orchestratorSessionId ? 'client-b' : id),
      },
    )
    host.createMixGroup({
      id: 'all',
      clientIds: ['client-a', orchestratorSessionId, 'client-c'],
    })
    expect(graph.setGroupMembers).toHaveBeenCalledWith('all', ['client-a', 'client-b', 'client-c'])
  })

  it('status reports pose, tts pose, and mutes', async () => {
    const graph = createMockMixGraph()
    const host = createHost('voice+data', graph)
    const pose = {
      position: { x: 2, y: 0, z: 0 },
      orientation: { x: 0, y: 0, z: 0, w: 1 },
    }
    const ttsPose = {
      position: { x: -2, y: 0, z: 0 },
      orientation: { x: 0, y: 0, z: 0, w: 1 },
    }
    graph.pose = vi.fn(() => pose)
    graph.ttsPose = vi.fn(() => ttsPose)
    host.createMixGroup({ id: 'g1', clientIds: ['client-a', 'client-b'] })
    host.setClientPose('client-a', pose)
    await host.setTtsPose('client-a', ttsPose)
    await host.setListenerMute('client-b', 'client-a', true)

    const status = host.getClientMixStatus('client-a')
    expect(status.pose).toEqual(pose)
    expect(status.ttsPose).toEqual(ttsPose)
    expect(status.mutedBy).toEqual(['client-b'])
    expect(status.groupId).toBe('g1')
  })
})

describe('VoiceAgentSessionHost barge-in clears the client mix TTS queue', () => {
  const bargeIn = { type: 'barge_in' } as never

  async function runBargeIn(
    withHandler: boolean,
    bargeFlushesTts = true,
  ): Promise<{
    spy: ReturnType<typeof vi.spyOn>
    send: ReturnType<typeof vi.fn>
    onSpeechEvent: ReturnType<typeof vi.fn>
  }> {
    const onSpeechEvent = vi.fn()
    const host = new VoiceAgentSessionHost(createStubSignaling() as never, [], {
      voiceConfig: { stt: { provider: 'mock' }, tts: { provider: 'mock' } } as never,
      sessionMode: 'voice+data',
      clientMixGraph: createMockMixGraph(),
      voiceHandler: withHandler ? ({ onSpeechEvent } as never) : undefined,
      sessionBudget: {
        tryAcquire: () => 'lease-test',
        release: () => undefined,
        snapshot: () => ({ active: 0, max: 0, available: 0, rejectedTotal: 0 }),
      },
    })
    const mixer = host.getClientMixer()!
    mixer.registerPeer('peer-1')
    const spy = vi.spyOn(ClientAudioMixerImpl.prototype, 'discardQueuedTts')
    const send = vi.fn()
    const agent = {
      speechEvents: async function* () {
        yield bargeIn
      },
    }
    const session = {
      agent,
      controlChannel: { readyState: 'open', send },
      syncChannel: undefined,
      pc: undefined,
      bargeFlushesTts,
    }
    const unwire = (
      host as unknown as {
        wireSpeechEvents: (peerId: string, session: unknown) => () => void
      }
    ).wireSpeechEvents('peer-1', session)
    await new Promise((resolve) => setTimeout(resolve, 10))
    unwire()
    return { spy, send, onSpeechEvent }
  }

  it('barge_in speech event clears the client mix TTS queue (no voiceHandler)', async () => {
    const { spy, send } = await runBargeIn(false)
    expect(spy).toHaveBeenCalledWith('peer-1')
    expect(send).toHaveBeenCalledWith(expect.stringContaining('"barge_in"'))
    spy.mockRestore()
  })

  it('barge_in speech event clears the client mix TTS queue (with voiceHandler)', async () => {
    const { spy, send, onSpeechEvent } = await runBargeIn(true)
    expect(spy).toHaveBeenCalledWith('peer-1')
    expect(send).toHaveBeenCalledWith(expect.stringContaining('"barge_in"'))
    expect(onSpeechEvent).toHaveBeenCalledTimes(1)
    spy.mockRestore()
  })

  it('barge_in with bargeIn.flushTts false keeps the queued TTS', async () => {
    const { spy, send } = await runBargeIn(false, false)
    expect(spy).not.toHaveBeenCalled()
    expect(send).toHaveBeenCalledWith(expect.stringContaining('"barge_in"'))
    spy.mockRestore()
  })

  it('manual flushTts discards the client mix TTS queue', async () => {
    const host = createHost('voice+data', createMockMixGraph())
    host.getClientMixer()!.registerPeer('peer-1')
    const spy = vi.spyOn(ClientAudioMixerImpl.prototype, 'discardQueuedTts')
    const nativeFlush = vi.fn(async () => undefined)
    const agent = { flushTts: nativeFlush }
    ;(
      host as unknown as { wrapAgentFlushTts: (peerId: string, agent: unknown) => void }
    ).wrapAgentFlushTts('peer-1', agent)
    await agent.flushTts()
    expect(nativeFlush).toHaveBeenCalledTimes(1)
    expect(spy).toHaveBeenCalledWith('peer-1')
    spy.mockRestore()
  })
})
