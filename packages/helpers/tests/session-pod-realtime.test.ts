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
})
