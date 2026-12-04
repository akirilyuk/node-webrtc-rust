/**
 * Voice-control messages come from the remote peer. When the application handler (or TTS) that a
 * message reaches throws or rejects, the bridge used to start it with `void`: an unhandled
 * rejection, which stops the Node process by default.
 */
import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest'

import type { RTCDataChannel } from '../src/RTCDataChannel'
import { VoiceAgent, type SpeechEvent } from '../src/voice'
import {
  forwardVoiceAgentSpeechToDataChannel,
  wireVoiceAgentToDataChannel,
} from '../src/voice/speech-event-bridge'

const unhandled: unknown[] = []
const onUnhandled = (reason: unknown): void => {
  unhandled.push(reason)
}

async function flush(): Promise<void> {
  for (let i = 0; i < 5; i++) {
    await new Promise<void>((resolve) => setImmediate(resolve))
  }
}

type FakeChannel = {
  readyState: string
  onmessage: ((event: { data: unknown }) => void) | null
  send: ReturnType<typeof vi.fn>
}

function fakeChannel(): FakeChannel {
  return { readyState: 'open', onmessage: null, send: vi.fn() }
}

describe('voice-control bridge: peer messages never raise an unhandled rejection', () => {
  beforeEach(() => {
    unhandled.length = 0
    process.on('unhandledRejection', onUnhandled)
    vi.spyOn(console, 'error').mockImplementation(() => undefined)
  })

  afterEach(() => {
    process.off('unhandledRejection', onUnhandled)
    vi.restoreAllMocks()
  })

  test('rejecting onDataChannelMessage / onDataChannelBinary / onSpeak are logged once per channel', async () => {
    const channel = fakeChannel()
    const fail = (): Promise<void> => Promise.reject(new Error('app handler failed'))
    const agent = { sendTextToTTS: vi.fn() } as unknown as VoiceAgent
    wireVoiceAgentToDataChannel(agent, channel as unknown as RTCDataChannel, {
      onDataChannelMessage: vi.fn(fail),
      onDataChannelBinary: vi.fn(fail),
      onSpeak: vi.fn(fail),
    })

    channel.onmessage!({ data: 'not json' })
    channel.onmessage!({ data: new Uint8Array([1, 2]) })
    channel.onmessage!({ data: JSON.stringify({ type: 'speak', text: 'secret words' }) })
    await flush()

    expect(unhandled).toEqual([])
    const lines = vi.mocked(console.error).mock.calls.map((c) => String(c[0]))
    expect(lines).toHaveLength(1)
    expect(lines[0]).toContain(
      'voice-control onDataChannelMessage failed: Error: app handler failed',
    )
    expect(lines.join('\n')).not.toContain('secret words')
  })

  test('a rejecting sendTextToTTS (no onSpeak) is logged, not unhandled', async () => {
    const channel = fakeChannel()
    const agent = {
      sendTextToTTS: vi.fn(() => Promise.reject(new Error('tts refused'))),
    } as unknown as VoiceAgent
    wireVoiceAgentToDataChannel(agent, channel as unknown as RTCDataChannel)

    channel.onmessage!({ data: JSON.stringify({ type: 'speak', text: 'hello' }) })
    await flush()

    expect(unhandled).toEqual([])
    expect(agent.sendTextToTTS).toHaveBeenCalledWith('hello')
    const lines = vi.mocked(console.error).mock.calls.map((c) => String(c[0]))
    expect(lines).toEqual([
      '[sdk] voice-control sendTextToTTS failed: Error: tts refused (later errors on this channel are not logged)',
    ])
  })

  test('a speech event stream that fails is logged, not unhandled', async () => {
    const channel = fakeChannel()
    const agent = {
      // eslint-disable-next-line require-yield
      async *speechEvents(): AsyncGenerator<SpeechEvent> {
        throw new Error('stream broke')
      },
    } as unknown as VoiceAgent
    forwardVoiceAgentSpeechToDataChannel(agent, channel as unknown as RTCDataChannel)
    await flush()

    expect(unhandled).toEqual([])
    const lines = vi.mocked(console.error).mock.calls.map((c) => String(c[0]))
    expect(lines).toEqual(['[sdk] speech event forward failed: Error: stream broke'])
  })

  test('inbound stream end with a failing silence tail is logged, not unhandled', async () => {
    vi.useFakeTimers()
    try {
      const a = Object.create(VoiceAgent.prototype) as Record<string, unknown> & {
        startInboundLoop(): void
      }
      a.running = true
      a.inboundTrack = {
        readSample: vi.fn().mockRejectedValue(new Error('DataChannel is not opened')),
      }
      a.native = { processInboundPcm: vi.fn().mockRejectedValue(new Error('agent stopped')) }

      a.startInboundLoop()
      for (let i = 0; i < 10; i++) await Promise.resolve()
      a.running = false
      await vi.runAllTimersAsync()
      for (let i = 0; i < 10; i++) await Promise.resolve()
    } finally {
      vi.useRealTimers()
    }
    await flush()

    expect(unhandled).toEqual([])
    const lines = vi.mocked(console.error).mock.calls.map((c) => String(c[0]))
    expect(lines).toEqual(['[sdk] inbound silence tail failed: Error: agent stopped'])
  })
})
