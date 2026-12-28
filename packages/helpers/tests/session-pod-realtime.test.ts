import { SignalingServer } from '@node-webrtc-rust/signaling'
import { describe, expect, it, vi } from 'vitest'

import { SessionPod } from '../src/session-pod.js'
import {
  REALTIME_AND_VOICE_CONFIG_EXCLUSIVE,
  REALTIME_TTS_BROADCAST_UNSUPPORTED,
  VOICE_OR_REALTIME_CONFIG_REQUIRED,
} from '../src/voice-agent-session-host.js'

type PodAccess = SessionPod & {
  slots: Map<string, { host: unknown }>
}

const base = { signalingUrl: 'ws://127.0.0.1/ws', iceServers: [] }
const realtimeConfig = { provider: 'openai' } as never

describe('SessionPod realtime options', () => {
  it('validates the config options like the host', () => {
    const voiceConfig = {} as never
    expect(() => new SessionPod({} as never, { ...base, voiceConfig, realtimeConfig })).toThrow(
      REALTIME_AND_VOICE_CONFIG_EXCLUSIVE,
    )
    expect(
      () =>
        new SessionPod({} as never, {
          ...base,
          voiceConfig,
          realtimeConfigForPeer: () => undefined,
        }),
    ).toThrow(/realtimeConfig or realtimeConfigForPeer/)
    expect(() => new SessionPod({} as never, base)).toThrow(VOICE_OR_REALTIME_CONFIG_REQUIRED)
    expect(
      () => new SessionPod({} as never, { ...base, realtimeConfig, ttsBroadcast: true }),
    ).toThrow(REALTIME_TTS_BROADCAST_UNSUPPORTED)
    expect(() => new SessionPod({} as never, { ...base, realtimeConfig })).not.toThrow()
    expect(() => new SessionPod({} as never, { ...base, voiceConfig })).not.toThrow()
  })

  it('getRealtimeAgent resolves the agent through the session slot', () => {
    const pod = new SessionPod({} as never, { ...base, realtimeConfig }) as PodAccess
    const agent = { stop: async () => undefined }
    pod.slots.set('sess-1', {
      host: { getRealtimeAgent: (id: string) => (id === 'client-a' ? agent : undefined) },
    })
    expect(pod.getRealtimeAgent('sess-1', 'client-a')).toBe(agent)
    expect(pod.getRealtimeAgent('sess-1', 'client-b')).toBeUndefined()
    expect(pod.getRealtimeAgent('nope', 'client-a')).toBeUndefined()
  })

  it('passes the session id as the 4th argument of realtimeHandler.onRealtimeEvent', async () => {
    const server = new SignalingServer({ pingIntervalMs: 0 })
    await server.listen(0, '127.0.0.1')
    const onRealtimeEvent = vi.fn()
    const pod = new SessionPod(server, {
      ...base,
      signalingUrl: `ws://127.0.0.1:${server.port}/ws`,
      realtimeConfig,
      sessionMode: 'data-only',
      realtimeHandler: { onRealtimeEvent },
    }) as PodAccess & {
      slots: Map<
        string,
        {
          host: {
            options: {
              realtimeHandler?: {
                onRealtimeEvent?: (peerId: string, event: unknown, agent: unknown) => void
              }
            }
          }
        }
      >
    }
    try {
      await pod.ensureSession('sess-1')
      const hostHandler = pod.slots.get('sess-1')!.host.options.realtimeHandler
      const event = { type: 'session_started' }
      const agent = {}
      hostHandler!.onRealtimeEvent!('client-a', event, agent)
      expect(onRealtimeEvent).toHaveBeenCalledWith('client-a', event, agent, 'sess-1')
    } finally {
      await pod.close().catch(() => undefined)
      await server.close().catch(() => undefined)
    }
  })
  it('passes onRealtimeStartFailed on to the host handler, with or without onRealtimeEvent', async () => {
    type HostHandler = {
      onRealtimeEvent?: unknown
      onRealtimeStartFailed?: (ctx: unknown, failure: { message: string }) => void
    }
    type Pod = SessionPod & {
      slots: Map<string, { host: { options: { realtimeHandler?: HostHandler } } }>
    }
    const server = new SignalingServer({ pingIntervalMs: 0 })
    await server.listen(0, '127.0.0.1')
    const signalingUrl = `ws://127.0.0.1:${server.port}/ws`
    const onRealtimeStartFailed = vi.fn()
    const onRealtimeEvent = vi.fn()
    const failedOnly = new SessionPod(server, {
      ...base,
      signalingUrl,
      realtimeConfig,
      sessionMode: 'data-only',
      realtimeHandler: { onRealtimeStartFailed },
    }) as Pod
    const eventOnly = new SessionPod(server, {
      ...base,
      signalingUrl,
      realtimeConfig,
      sessionMode: 'data-only',
      realtimeHandler: { onRealtimeEvent },
    }) as Pod
    try {
      await failedOnly.ensureSession('sess-1')
      const a = failedOnly.slots.get('sess-1')!.host.options.realtimeHandler!
      expect(a.onRealtimeEvent).toBeUndefined()
      const ctx = { roomId: 'sess-1' }
      a.onRealtimeStartFailed!(ctx, { message: 'm' })
      expect(onRealtimeStartFailed).toHaveBeenCalledWith(ctx, { message: 'm' })

      await eventOnly.ensureSession('sess-2')
      const b = eventOnly.slots.get('sess-2')!.host.options.realtimeHandler!
      expect(b.onRealtimeEvent).toBeDefined()
      expect(b.onRealtimeStartFailed).toBeUndefined()
    } finally {
      await failedOnly.close().catch(() => undefined)
      await eventOnly.close().catch(() => undefined)
      await server.close().catch(() => undefined)
    }
  })

  it('passes rejoinGraceMs as the park time and the session id to onRealtimeResumed', async () => {
    const server = new SignalingServer({ pingIntervalMs: 0 })
    await server.listen(0, '127.0.0.1')
    const onRealtimeResumed = vi.fn()
    const pod = new SessionPod(server, {
      ...base,
      signalingUrl: `ws://127.0.0.1:${server.port}/ws`,
      realtimeConfig,
      sessionMode: 'data-only',
      rejoinGraceMs: 1234,
      realtimeHandler: { onRealtimeResumed },
    })
    try {
      await pod.ensureSession('sess-1')
      const { host } = (pod as PodAccess).slots.get('sess-1') as {
        host: {
          options: {
            realtimeParkMs?: number
            realtimeHandler: { onRealtimeResumed: (peerId: string, agent: unknown) => void }
          }
        }
      }
      expect(host.options.realtimeParkMs).toBe(1234)
      const agent = {}
      host.options.realtimeHandler.onRealtimeResumed('client-a', agent)
      expect(onRealtimeResumed).toHaveBeenCalledWith('client-a', agent, 'sess-1')
    } finally {
      await pod.close().catch(() => undefined)
      await server.close().catch(() => undefined)
    }
  })

  it('isPeerTransportUp asks the host of the session and is false for an unknown one', () => {
    const pod = new SessionPod({} as never, { ...base, realtimeConfig }) as PodAccess
    pod.slots.set('sess-1', { host: { isPeerTransportUp: (id: string) => id === 'client-a' } })
    expect(pod.isPeerTransportUp('sess-1', 'client-a')).toBe(true)
    expect(pod.isPeerTransportUp('sess-1', 'client-b')).toBe(false)
    expect(pod.isPeerTransportUp('nope', 'client-a')).toBe(false)
  })

  it('isPeerSignalingJoined asks the host of the session and is false for an unknown one', () => {
    const pod = new SessionPod({} as never, { ...base, realtimeConfig }) as PodAccess
    pod.slots.set('sess-1', { host: { isPeerSignalingJoined: (id: string) => id === 'client-a' } })
    expect(pod.isPeerSignalingJoined('sess-1', 'client-a')).toBe(true)
    expect(pod.isPeerSignalingJoined('sess-1', 'client-b')).toBe(false)
    expect(pod.isPeerSignalingJoined('nope', 'client-a')).toBe(false)
  })
})
