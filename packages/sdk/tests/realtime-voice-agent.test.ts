import { describe, expect, test, vi } from 'vitest'
import type { JsConversationItem, JsRealtimeEvent } from '@node-webrtc-rust/bindings'

import { AudioMixGraph } from '../src/mix'
import { LocalAudioTrack } from '../src'
import type { RemoteAudioTrack } from '../src'
import { RealtimeVoiceAgent } from '../src/voice'
import type { RealtimeEvent, RealtimeTool } from '../src/voice'
import { toJsRealtimeConfig, toRealtimeEvent } from '../src/voice/RealtimeVoiceAgent'
import { createVoiceLoopback } from './voice-helpers'

const flush = () => new Promise<void>((resolve) => setTimeout(resolve, 0))

/** Replaces the native calls of `agent` with fakes; `pullEvent` serves `events` in order. */
function fakeNative(agent: RealtimeVoiceAgent, events: JsRealtimeEvent[]) {
  const native = agent.getNativeAgent()
  const queue = [...events]
  const submit = vi.fn().mockResolvedValue(undefined)
  vi.spyOn(native, 'start').mockResolvedValue(undefined)
  vi.spyOn(native, 'stop').mockResolvedValue(undefined)
  vi.spyOn(native, 'startNativeInbound').mockReturnValue(undefined)
  vi.spyOn(native, 'submitToolResult').mockImplementation(submit)
  vi.spyOn(native, 'pullEvent').mockImplementation(async () => {
    await flush()
    return queue.shift() ?? null
  })
  return { native, submit, queue }
}

const inbound = { native: {} } as unknown as RemoteAudioTrack

function toolCall(callId = 'c1', args = '{"tz":"UTC"}'): JsRealtimeEvent {
  return { type: 'tool_call', callId, name: 'get_time', arguments: args }
}

const closed: JsRealtimeEvent = { type: 'closed', reason: 'done' }

function makeAgent(tool?: Partial<RealtimeTool>): RealtimeVoiceAgent {
  return new RealtimeVoiceAgent({
    provider: 'openai',
    model: 'gpt-realtime-2.1',
    apiKey: 'sk-test',
    tools: [
      {
        name: 'get_time',
        description: 'Current time',
        parameters: { type: 'object', properties: { tz: { type: 'string' } } },
        ...tool,
      },
    ],
  })
}

async function runToEnd(agent: RealtimeVoiceAgent, seen?: RealtimeEvent[]): Promise<void> {
  if (seen) agent.on('closed', (e) => seen.push(e))
  await agent.start({ inboundTrack: inbound })
  await vi.waitFor(() => expect(seen?.length ?? 1).toBeGreaterThan(0), { timeout: 2000 })
  await agent.stop()
}

describe('RealtimeVoiceAgent', () => {
  test('config maps to the native config: tools carry parametersJson, handler is never sent', () => {
    const handler = vi.fn()
    const cfg = toJsRealtimeConfig({
      provider: 'fishaudio',
      model: 'realtime-1-mini',
      toolTimeoutMs: 5000,
      rawVendorEvents: true,
      tools: [
        { name: 'a', description: 'd', parameters: { type: 'object', properties: {} }, handler },
      ],
    })
    expect(cfg.vendor).toBe('fishaudio')
    expect(cfg.model).toBe('realtime-1-mini')
    expect(cfg.toolTimeoutMs).toBe(5000)
    expect(cfg.rawVendorEvents).toBe(true)
    expect(cfg.tools).toEqual([
      { name: 'a', description: 'd', parametersJson: '{"type":"object","properties":{}}' },
    ])
    expect(JSON.stringify(cfg)).not.toContain('handler')
  })

  test('an unknown provider throws', () => {
    expect(() => new RealtimeVoiceAgent({ provider: 'nope' as unknown as 'openai' })).toThrow(
      /unknown realtime provider 'nope'/,
    )
  })

  test('events reach listeners in order and the loop ends on closed', async () => {
    const agent = makeAgent()
    const { native } = fakeNative(agent, [
      { type: 'session_started' },
      { type: 'user_transcript_final', text: 'hi', isFinal: true },
      { type: 'agent_transcript_final', text: 'hello', isFinal: true },
      closed,
      { type: 'usage', json: '{}' },
    ])
    const types: string[] = []
    for (const t of [
      'session_started',
      'user_transcript_final',
      'agent_transcript_final',
      'closed',
      'usage',
    ] as const) {
      agent.on(t, (e) => types.push(e.type))
    }
    await runToEnd(agent, [])
    expect(types).toEqual([
      'session_started',
      'user_transcript_final',
      'agent_transcript_final',
      'closed',
    ])
    // Nothing is pulled after `closed`.
    expect(native.pullEvent).toHaveBeenCalledTimes(4)
  })

  test('a tool with a handler: listeners see tool_call first, then the stringified result is submitted', async () => {
    const order: string[] = []
    const handler = vi.fn(async (args: unknown, ctx: { callId: string }) => {
      order.push('handler')
      return { args, callId: ctx.callId }
    })
    const agent = makeAgent({ handler })
    const { submit } = fakeNative(agent, [toolCall(), closed])
    agent.on('tool_call', () => order.push('listener'))
    await runToEnd(agent, [])
    await vi.waitFor(() => expect(submit).toHaveBeenCalled())
    expect(order).toEqual(['listener', 'handler'])
    expect(submit).toHaveBeenCalledWith(
      'c1',
      JSON.stringify({ args: { tz: 'UTC' }, callId: 'c1' }),
      false,
      'handler',
    )
  })

  test('a string handler result is submitted as is', async () => {
    const agent = makeAgent({ handler: () => '12:00' })
    const { submit } = fakeNative(agent, [toolCall(), closed])
    await runToEnd(agent, [])
    await vi.waitFor(() => expect(submit).toHaveBeenCalledWith('c1', '12:00', false, 'handler'))
  })

  test('a throwing handler submits an error result with the message', async () => {
    const agent = makeAgent({
      handler: () => {
        throw new Error('clock broke')
      },
    })
    const { submit } = fakeNative(agent, [toolCall(), closed])
    await runToEnd(agent, [])
    await vi.waitFor(() =>
      expect(submit).toHaveBeenCalledWith('c1', 'clock broke', true, 'handler'),
    )
  })

  test('invalid arguments JSON submits an error result and does not call the handler', async () => {
    const handler = vi.fn()
    const agent = makeAgent({ handler })
    const { submit } = fakeNative(agent, [toolCall('c9', '{oops'), closed])
    await runToEnd(agent, [])
    await vi.waitFor(() => expect(submit).toHaveBeenCalled())
    expect(handler).not.toHaveBeenCalled()
    expect(submit.mock.calls[0]?.[0]).toBe('c9')
    expect(submit.mock.calls[0]?.[2]).toBe(true)
  })

  test('a tool without a handler is not auto-answered', async () => {
    const agent = makeAgent()
    const { submit } = fakeNative(agent, [toolCall(), closed])
    const calls: RealtimeEvent[] = []
    agent.on('tool_call', (e) => calls.push(e))
    await runToEnd(agent, [])
    await flush()
    expect(calls).toHaveLength(1)
    expect(submit).not.toHaveBeenCalled()
  })

  test('a throwing listener does not stop the loop', async () => {
    const agent = makeAgent()
    fakeNative(agent, [{ type: 'session_started' }, { type: 'agent_speaking_start' }, closed])
    const seen: string[] = []
    agent.on('session_started', () => {
      throw new Error('listener bug')
    })
    agent.on('agent_speaking_start', (e) => seen.push(e.type))
    await runToEnd(agent, [])
    expect(seen).toEqual(['agent_speaking_start'])
  })

  test('submitToolResult stringifies objects and passes strings through', async () => {
    const agent = makeAgent()
    const { submit } = fakeNative(agent, [])
    await agent.submitToolResult('c1', { time: '12:00' })
    await agent.submitToolResult('c2', 'plain', true)
    expect(submit).toHaveBeenNthCalledWith(1, 'c1', '{"time":"12:00"}', undefined, 'host')
    expect(submit).toHaveBeenNthCalledWith(2, 'c2', 'plain', true, 'host')
  })

  test('getConversation passes the native snapshot through', () => {
    const agent = makeAgent()
    const items: JsConversationItem[] = [
      {
        kind: 'user',
        id: 'u1',
        text: 'hi',
        textSource: 'vendor_final',
        startedAtMs: 1,
        endedAtMs: 5,
      },
      {
        kind: 'agent',
        id: 'a1',
        text: 'hello there',
        heardText: 'hello',
        interrupted: true,
        playedMs: 400,
        textSource: 'assembled_deltas',
        startedAtMs: 6,
        endedAtMs: 20,
      },
      {
        kind: 'tool_call',
        id: 't1',
        callId: 'c1',
        name: 'get_time',
        arguments: '{}',
        output: '12:00',
        isError: false,
        source: 'handler',
        cancelled: false,
        startedAtMs: 10,
        endedAtMs: 12,
      },
    ]
    vi.spyOn(agent.getNativeAgent(), 'conversation').mockReturnValue(items)
    expect(agent.getConversation()).toEqual(items)
  })

  test('conversation_item events carry the mapped item', async () => {
    const agent = makeAgent()
    fakeNative(agent, [
      {
        type: 'conversation_item',
        item: { kind: 'agent', id: 'a1', text: 'x', playedMs: 0, startedAtMs: 1 },
      },
      closed,
    ])
    const items: unknown[] = []
    agent.on('conversation_item', (e) => items.push(e.item))
    await runToEnd(agent, [])
    expect(items).toEqual([{ kind: 'agent', id: 'a1', text: 'x', playedMs: 0, startedAtMs: 1 }])
  })

  test('events() yields every event, including closed, then ends', async () => {
    const agent = makeAgent()
    fakeNative(agent, [{ type: 'session_started' }, { type: 'agent_speaking_end' }, closed])
    const iterator = agent.events()
    await agent.start({ inboundTrack: inbound })
    const types: string[] = []
    for await (const event of iterator) types.push(event.type)
    expect(types).toEqual(['session_started', 'agent_speaking_end', 'closed'])
    await agent.stop()
  })

  test('stop ends the pull loop when no closed event arrives', async () => {
    const agent = makeAgent()
    fakeNative(agent, [])
    await agent.start({ inboundTrack: inbound })
    await agent.stop()
    const rest = await (async () => {
      const out: string[] = []
      for await (const e of agent.events()) out.push(e.type)
      return out
    })()
    expect(rest).toEqual([])
  })

  test('every native event kind maps to an SDK event of the same type', () => {
    const kinds = [
      'session_started',
      'user_transcript_partial',
      'user_transcript_final',
      'agent_transcript_partial',
      'agent_transcript_final',
      'tool_call',
      'tool_result',
      'tool_call_cancelled',
      'interrupted',
      'agent_speaking_start',
      'agent_speaking_end',
      'response_end',
      'conversation_item',
      'vendor_event',
      'usage',
      'error',
      'closed',
    ]
    expect(kinds).toHaveLength(17)
    for (const type of kinds) {
      const item: JsConversationItem = { kind: 'user', id: 'u', text: 't', startedAtMs: 0 }
      const mapped = toRealtimeEvent({
        type,
        item: type === 'conversation_item' ? item : undefined,
      })
      expect(mapped?.type).toBe(type)
    }
    expect(toRealtimeEvent({ type: 'bogus' })).toBeNull()
  })
})

describe('RealtimeVoiceAgent inboundMode js', () => {
  /** A native fake whose event stream stays open until `stop` (like a live session). */
  function liveNative(agent: RealtimeVoiceAgent) {
    const native = agent.getNativeAgent()
    let release!: () => void
    const open = new Promise<void>((resolve) => {
      release = resolve
    })
    vi.spyOn(native, 'start').mockResolvedValue(undefined)
    vi.spyOn(native, 'stop').mockImplementation(async () => release())
    const startNative = vi.spyOn(native, 'startNativeInbound').mockReturnValue(undefined)
    const push = vi.spyOn(native, 'pushInboundPcm').mockResolvedValue(undefined)
    vi.spyOn(native, 'pullEvent').mockImplementation(async () => {
      await open
      return null
    })
    return { push, startNative }
  }

  test('reads frames, pushes them natively, and ends on stop', async () => {
    const agent = makeAgent()
    const { push, startNative } = liveNative(agent)
    const frame = Buffer.alloc(3840)
    const readSample = vi.fn(async () => {
      await flush()
      return frame
    })
    await agent.start({
      inboundTrack: { readSample } as unknown as RemoteAudioTrack,
      inboundMode: 'js',
    })
    await vi.waitFor(() => expect(push.mock.calls.length).toBeGreaterThan(2))
    expect(push).toHaveBeenCalledWith(frame, 20)
    expect(startNative).not.toHaveBeenCalled()
    await agent.stop()
    const reads = readSample.mock.calls.length
    await new Promise((resolve) => setTimeout(resolve, 50))
    expect(readSample.mock.calls.length).toBe(reads)
  })

  test('logs a read error once and keeps retrying', async () => {
    const agent = makeAgent()
    liveNative(agent)
    const log = vi.spyOn(console, 'error').mockImplementation(() => undefined)
    const readSample = vi.fn(async () => {
      throw new Error('boom')
    })
    await agent.start({
      inboundTrack: { readSample } as unknown as RemoteAudioTrack,
      inboundMode: 'js',
    })
    await vi.waitFor(() => expect(readSample.mock.calls.length).toBeGreaterThan(3), {
      timeout: 2000,
    })
    await agent.stop()
    const lines = log.mock.calls.filter((c) =>
      String(c[0]).includes('realtime inbound read failed'),
    )
    expect(lines).toHaveLength(1)
    log.mockRestore()
  })

  test('ends when the agent stops accepting audio', async () => {
    const agent = makeAgent()
    const { push } = liveNative(agent)
    push.mockRejectedValue(new Error('not running'))
    const readSample = vi.fn(async () => Buffer.alloc(3840))
    await agent.start({
      inboundTrack: { readSample } as unknown as RemoteAudioTrack,
      inboundMode: 'js',
    })
    await vi.waitFor(() => expect(push).toHaveBeenCalledTimes(1))
    await new Promise((resolve) => setTimeout(resolve, 50))
    expect(readSample).toHaveBeenCalledTimes(1)
    await agent.stop()
  })

  test('js mode pushes frames while the provider session is still opening', async () => {
    const agent = makeAgent()
    const { push } = liveNative(agent)
    let opened!: () => void
    vi.spyOn(agent.getNativeAgent(), 'start').mockImplementation(
      () => new Promise<void>((resolve) => (opened = resolve)),
    )
    const readSample = vi.fn(async () => {
      await flush()
      return Buffer.alloc(3840)
    })
    const starting = agent.start({
      inboundTrack: { readSample } as unknown as RemoteAudioTrack,
      inboundMode: 'js',
    })
    await vi.waitFor(() => expect(push.mock.calls.length).toBeGreaterThan(2), { timeout: 2000 })
    opened()
    await starting
    await agent.stop()
  })

  test('native mode starts the inbound loop before the provider session is open', async () => {
    const agent = makeAgent()
    const { startNative } = liveNative(agent)
    let opened!: () => void
    vi.spyOn(agent.getNativeAgent(), 'start').mockImplementation(
      () => new Promise<void>((resolve) => (opened = resolve)),
    )
    const starting = agent.start({ inboundTrack: inbound })
    await flush()
    expect(startNative).toHaveBeenCalledTimes(1)
    opened()
    await starting
    await agent.stop()
  })

  test('a failed start stops the inbound loop and the native agent', async () => {
    const agent = makeAgent()
    const { push } = liveNative(agent)
    const native = agent.getNativeAgent()
    vi.spyOn(native, 'start').mockRejectedValue(new Error('missing api key'))
    const readSample = vi.fn(async () => {
      await flush()
      return Buffer.alloc(3840)
    })
    await expect(
      agent.start({
        inboundTrack: { readSample } as unknown as RemoteAudioTrack,
        inboundMode: 'js',
      }),
    ).rejects.toThrow('missing api key')
    expect(native.stop).toHaveBeenCalledTimes(1)
    await new Promise((resolve) => setTimeout(resolve, 20))
    const reads = readSample.mock.calls.length
    await new Promise((resolve) => setTimeout(resolve, 50))
    expect(readSample.mock.calls.length).toBeLessThanOrEqual(reads + 1)
    expect(push.mock.calls.length).toBeLessThanOrEqual(reads)
  })

  test('the default mode still starts the native inbound loop', async () => {
    const agent = makeAgent()
    const { push, startNative } = liveNative(agent)
    await agent.start({ inboundTrack: inbound })
    expect(startNative).toHaveBeenCalledTimes(1)
    expect(push).not.toHaveBeenCalled()
    await agent.stop()
  })
})

/** Real native agent with the offline scripted `mock` provider. */
describe('RealtimeVoiceAgent detachMedia and resume', () => {
  const FRAME_MS = 20
  const frame = Buffer.alloc(3840, 1)
  const sleep = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms))

  /** An outbound track without a peer connection that counts the agent's non-silent frames. */
  function outbound(id: string) {
    const track = new LocalAudioTrack(id, 'resume-test')
    const heard = { frames: 0 }
    track.setWriteSampleTee((data) => {
      if (data.some((b) => b !== 0)) heard.frames += 1
    })
    return { track, heard }
  }

  /** An inbound track that delivers `count` frames at once and then waits like a dead peer. */
  function inboundFrames(count: number) {
    let left = count
    let releaseLast!: (pcm: Buffer) => void
    const last = new Promise<Buffer>((resolve) => (releaseLast = resolve))
    const readSample = vi.fn(async () => {
      if (left > 0) {
        left -= 1
        return frame
      }
      return last
    })
    return { track: { readSample } as unknown as RemoteAudioTrack, readSample, releaseLast }
  }

  /** The mock answers every 1000 ms of caller audio with one turn. */
  const TURN_FRAMES = 1000 / FRAME_MS

  function mockAgent() {
    const agent = new RealtimeVoiceAgent({ provider: 'mock', postSpeechSilenceMs: 0 })
    const seen: string[] = []
    for (const type of [
      'session_started',
      'response_end',
      'agent_speaking_start',
      'agent_speaking_end',
    ] as const) {
      agent.on(type, () => seen.push(type))
    }
    const count = (type: string) => seen.filter((t) => t === type).length
    const userTurns = () => agent.getConversation().filter((i) => i.kind === 'user').length
    return { agent, count, userTurns }
  }

  test('moves the session to new tracks: conversation, listeners and held audio are kept', async () => {
    const { agent, count, userTurns } = mockAgent()
    const first = outbound('first')
    agent.attach({ outboundTrack: first.track })
    await agent.start({ inboundTrack: inboundFrames(TURN_FRAMES).track, inboundMode: 'js' })
    await vi.waitFor(() => expect(first.heard.frames).toBeGreaterThan(3), { timeout: 5000 })

    agent.detachMedia()
    await sleep(100) // the tee runs on the JS thread: let its queued calls arrive
    const heardFirst = first.heard.frames
    expect(heardFirst).toBeLessThan(24)
    await sleep(700)
    expect(first.heard.frames).toBe(heardFirst)
    expect(count('agent_speaking_end')).toBe(0)
    expect(agent.isRunning()).toBe(true)

    const second = outbound('second')
    const next = inboundFrames(TURN_FRAMES)
    await agent.resume({ outboundTrack: second.track, inboundTrack: next.track, inboundMode: 'js' })
    await vi.waitFor(() => expect(count('response_end')).toBe(2), { timeout: 5000 })
    await vi.waitFor(() => expect(heardFirst + second.heard.frames).toBeGreaterThanOrEqual(48), {
      timeout: 5000,
    })
    expect(first.heard.frames).toBe(heardFirst)
    expect(userTurns()).toBe(2)
    expect(count('session_started')).toBe(1)
    await agent.stop()
    expect(agent.isRunning()).toBe(false)
  }, 30_000)

  test('a frame the old readSample returns after the resume does not reach the agent', async () => {
    const { agent } = mockAgent()
    const push = vi.spyOn(agent.getNativeAgent(), 'pushInboundPcm')
    agent.attach({ outboundTrack: outbound('a').track })
    const old = inboundFrames(2)
    await agent.start({ inboundTrack: old.track, inboundMode: 'js' })
    await vi.waitFor(() => expect(old.readSample).toHaveBeenCalledTimes(3))
    agent.detachMedia()
    const next = inboundFrames(1)
    await agent.resume({
      outboundTrack: outbound('b').track,
      inboundTrack: next.track,
      inboundMode: 'js',
    })
    await vi.waitFor(() => expect(next.readSample).toHaveBeenCalledTimes(2))
    old.releaseLast(frame)
    await sleep(50)
    expect(push).toHaveBeenCalledTimes(3)
    expect(old.readSample).toHaveBeenCalledTimes(3)
    await agent.stop()
  })

  test('waits for a frame that is on its way before it attaches the new track', async () => {
    const { agent } = mockAgent()
    const native = agent.getNativeAgent()
    let settle!: () => void
    vi.spyOn(native, 'pushInboundPcm').mockImplementation(
      () => new Promise<void>((resolve) => (settle = resolve)),
    )
    const nativeResume = vi.spyOn(native, 'resume')
    agent.attach({ outboundTrack: outbound('a').track })
    await agent.start({ inboundTrack: inboundFrames(1).track, inboundMode: 'js' })
    await vi.waitFor(() => expect(settle).toBeDefined())
    agent.detachMedia()
    const options = {
      outboundTrack: outbound('b').track,
      inboundTrack: inboundFrames(0).track,
      inboundMode: 'js' as const,
    }
    const superseded = agent.resume(options)
    agent.detachMedia()
    const resumed = agent.resume(options)
    await flush()
    expect(nativeResume).not.toHaveBeenCalled()
    settle()
    await expect(superseded).rejects.toThrow('detached again')
    await resumed
    expect(nativeResume).toHaveBeenCalledTimes(1)
    await agent.stop()
  })

  test('resume rejects on an attached, an unstarted and a stopped agent', async () => {
    const { agent } = mockAgent()
    const options = () => ({
      outboundTrack: outbound('x').track,
      inboundTrack: inboundFrames(0).track,
      inboundMode: 'js' as const,
    })
    await expect(agent.resume(options())).rejects.toThrow('running agent')
    agent.attach({ outboundTrack: outbound('a').track })
    await agent.start({ inboundTrack: inboundFrames(0).track, inboundMode: 'js' })
    await expect(agent.resume(options())).rejects.toThrow('detached agent')
    agent.detachMedia()
    await agent.stop()
    await expect(agent.resume(options())).rejects.toThrow('running agent')
  })

  test('an unreadable inbound track leaves the agent detached, and a retry works', async () => {
    const { agent } = mockAgent()
    agent.attach({ outboundTrack: outbound('a').track })
    await agent.start({ inboundTrack: inboundFrames(0).track, inboundMode: 'js' })
    agent.detachMedia()
    const startNative = vi
      .spyOn(agent.getNativeAgent(), 'startNativeInbound')
      .mockImplementation(() => {
        throw new Error('no remote track')
      })
    const outboundTrack = outbound('b').track
    await expect(agent.resume({ outboundTrack, inboundTrack: inbound })).rejects.toThrow(
      'no remote track',
    )
    startNative.mockRestore()
    await agent.resume({
      outboundTrack,
      inboundTrack: inboundFrames(0).track,
      inboundMode: 'js',
    })
    await agent.stop()
  })

  test('the native inbound loop reads a second peer connection after a detach', async () => {
    const loops = [await createVoiceLoopback(), await createVoiceLoopback()]
    const { agent, userTurns } = mockAgent()
    try {
      const sendTurn = async (track: LocalAudioTrack) => {
        const anchor = performance.now()
        for (let n = 0; n < TURN_FRAMES + 20; n++) {
          await track.writeSample(frame, FRAME_MS)
          const wait = anchor + (n + 1) * FRAME_MS - performance.now()
          if (wait > 0) await sleep(wait)
        }
      }
      const mixGraph = new AudioMixGraph()
      agent.attach({ outboundTrack: outbound('a').track })
      await agent.start({ inboundTrack: loops[0].userInbound, mixGraph, participantId: 'caller' })
      await sendTurn(loops[0].agentOut)
      await vi.waitFor(() => expect(userTurns()).toBe(1), { timeout: 10_000 })

      // Detached and resumed in one go: the aborted loop may still be ending.
      agent.detachMedia()
      await agent.resume({
        outboundTrack: outbound('b').track,
        inboundTrack: loops[1].userInbound,
        mixGraph,
        participantId: 'caller',
      })
      await sendTurn(loops[1].agentOut)
      await vi.waitFor(() => expect(userTurns()).toBe(2), { timeout: 10_000 })
    } finally {
      await agent.stop()
      for (const loop of loops) await loop.cleanup()
    }
  }, 60_000)
})
