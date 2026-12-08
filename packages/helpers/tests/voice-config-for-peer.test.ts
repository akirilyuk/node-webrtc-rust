import { EventEmitter } from 'node:events'
import { beforeEach, describe, expect, it, vi } from 'vitest'

const events: string[] = []
const constructed: unknown[] = []

vi.mock('@node-webrtc-rust/sdk/voice', async (importOriginal) => {
  const actual = await importOriginal<typeof SdkVoice>()
  class SpyVoiceAgent extends actual.VoiceAgent {
    constructor(config?: ConstructorParameters<typeof actual.VoiceAgent>[0]) {
      super(config)
      constructed.push(config)
      events.push(`construct:${config?.stt?.language ?? 'none'}`)
    }
  }
  return { ...actual, VoiceAgent: SpyVoiceAgent }
})

import type * as SdkVoice from '@node-webrtc-rust/sdk/voice'
import type { VoiceAgentConfig } from '@node-webrtc-rust/sdk/voice'
import { VoiceAgentSessionHost } from '../src/voice-agent-session-host.js'

type BuildAccess = VoiceAgentSessionHost & {
  connectClientBuildSession: (
    peerId: string,
    budgetLease: string,
    hooks: {
      reoffer?: boolean
      onPeerCreated: (pc: { close: () => void }) => void
      onAgentCreated: (agent: unknown) => void
      onRegistered: (built: { pc: unknown; agent?: unknown }) => void
    },
  ) => Promise<void>
  sessions: Map<string, { pc: { close: () => void }; bargeFlushesTts: boolean }>
}

class FakeSignaling extends EventEmitter {
  room = 'sess-1'
  sendIceCandidate = vi.fn()
  sendOffer = vi.fn()
}

const projectConfig = {
  stt: { provider: 'mock', language: 'en' },
  tts: { provider: 'mock' },
} as VoiceAgentConfig

function cfg(lang: string): VoiceAgentConfig {
  return { stt: { provider: 'mock', language: lang }, tts: { provider: 'mock', voice: lang } }
}

async function build(
  host: BuildAccess,
  peerId: string,
  reoffer = false,
): Promise<{ close: () => void }> {
  let pc!: { close: () => void }
  await host.connectClientBuildSession(peerId, 'lease', {
    reoffer,
    onPeerCreated: (p) => {
      pc = p
    },
    onAgentCreated: () => undefined,
    onRegistered: () => undefined,
  })
  return pc
}

function makeHost(
  voiceConfigForPeer?: (ctx: { sessionId: string; peerId: string }) => VoiceAgentConfig | undefined,
  log: (m: string) => void = () => undefined,
): BuildAccess {
  return new VoiceAgentSessionHost(new FakeSignaling() as never, [], {
    voiceConfig: projectConfig,
    voiceConfigForPeer,
    log,
  }) as unknown as BuildAccess
}

describe('voiceConfigForPeer', () => {
  beforeEach(() => {
    events.length = 0
    constructed.length = 0
  })

  it('constructs each peer agent with its own config, before start()', async () => {
    const calls: Array<{ sessionId: string; peerId: string }> = []
    const host = makeHost((ctx) => {
      calls.push(ctx)
      events.push(`option:${ctx.peerId}`)
      return ctx.peerId === 'client-a' ? cfg('de') : cfg('fr')
    })
    const a = await build(host, 'client-a')
    const b = await build(host, 'client-b')
    expect(calls).toEqual([
      { sessionId: 'sess-1', peerId: 'client-a' },
      { sessionId: 'sess-1', peerId: 'client-b' },
    ])
    expect(constructed).toEqual([cfg('de'), cfg('fr')])
    // The option runs right before each construction; no agent has started yet.
    expect(events).toEqual(['option:client-a', 'construct:de', 'option:client-b', 'construct:fr'])
    a.close()
    b.close()
  })

  it('uses the project config when the option returns undefined or is not set', async () => {
    const host = makeHost(() => undefined)
    const plain = makeHost()
    const a = await build(host, 'client-a')
    const b = await build(plain, 'client-b')
    expect(constructed).toEqual([projectConfig, projectConfig])
    a.close()
    b.close()
  })

  it('falls back to the project config, logs metadata only, and still builds the peer', async () => {
    const log = vi.fn()
    const host = makeHost(() => {
      throw new Error('secret-detail-do-not-log')
    }, log)
    const a = await build(host, 'client-a')
    expect(constructed).toEqual([projectConfig])
    expect(host.sessions.has('client-a')).toBe(true)
    const lines = log.mock.calls.map((c) => String(c[0]))
    expect(lines.some((l) => l.includes('voiceConfigForPeer threw'))).toBe(true)
    expect(lines.join('\n')).not.toContain('secret-detail-do-not-log')
    a.close()
  })

  it('calls the option again for a reconnect of the same peer', async () => {
    let n = 0
    const host = makeHost(() => cfg(n++ === 0 ? 'de' : 'es'))
    const first = await build(host, 'client-a')
    first.close()
    host.sessions.delete('client-a')
    const second = await build(host, 'client-a', true)
    expect(constructed).toEqual([cfg('de'), cfg('es')])
    second.close()
  })

  it('takes bargeFlushesTts from the per-peer config', async () => {
    const host = makeHost(() => ({
      ...cfg('de'),
      vad: { bargeIn: { flushTts: false } },
    }))
    const a = await build(host, 'client-a')
    expect(host.sessions.get('client-a')?.bargeFlushesTts).toBe(false)
    a.close()
  })
})
