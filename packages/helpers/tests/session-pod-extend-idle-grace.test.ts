import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

import {
  DEFAULT_SESSION_REJOIN_GRACE_MS,
  SessionPod,
  type SessionPodOptions,
} from '../src/session-pod.js'
import type { VoiceSessionContext, VoiceSessionHandler } from '../src/voice-session-handler.js'

const SESSION = 'sess-1'
const REJOIN_MS = DEFAULT_SESSION_REJOIN_GRACE_MS
const EXTENDED_MS = 15_000
/** The pod looks for the last client at once and then every 25 ms. */
const POLL_MS = 25

type PodAccess = SessionPod & {
  slots: Map<string, unknown>
  idleExtensions: Map<string, number>
  wrapVoiceHandler: (id: string, handler?: VoiceSessionHandler) => Required<VoiceSessionHandler>
  teardownSessionOnce: (id: string) => Promise<void>
}

describe('SessionPod.extendIdleGrace', () => {
  beforeEach(() => {
    vi.useFakeTimers()
  })
  afterEach(() => {
    vi.useRealTimers()
  })

  function setup(handler: VoiceSessionHandler = {}, options: Partial<SessionPodOptions> = {}) {
    const pod = new SessionPod({} as never, {
      signalingUrl: 'ws://127.0.0.1/ws',
      iceServers: [],
      voiceConfig: {} as never,
      log: () => undefined,
      ...options,
    }) as PodAccess
    const host = { activeClientCount: 0, realtimeParkRemainingMs: () => 0 }
    pod.slots.set(SESSION, { sessionId: SESSION, host })
    const closed = vi.spyOn(pod, 'teardownSessionOnce').mockImplementation(async (id) => {
      pod.slots.delete(id)
    })
    const hooks = pod.wrapVoiceHandler(SESSION, handler)
    const ctx = { peerId: 'client-a' } as VoiceSessionContext
    return { pod, host, closed, hooks, ctx }
  }
  /** Open until `ms` from now, closed within one poll after that. 0: closed at once. */
  async function expectClosesAfter(closed: { mock: { calls: unknown[] } }, ms: number) {
    if (ms > 0) await vi.advanceTimersByTimeAsync(ms - 1)
    expect(closed.mock.calls).toHaveLength(0)
    await vi.advanceTimersByTimeAsync(POLL_MS + 2)
    expect(closed.mock.calls).toHaveLength(1)
  }

  it('without a call the slot closes after the rejoin grace', async () => {
    const { hooks, ctx, closed } = setup()
    void hooks.onPeerDisconnected(ctx, 'transport')
    await expectClosesAfter(closed, REJOIN_MS)
  })

  it('called in onPeerDisconnected, before the grace starts: the slot stays that long', async () => {
    const onPeerDisconnected = vi.fn(() => {
      expect(pod.extendIdleGrace(SESSION, EXTENDED_MS)).toBe(true)
    })
    const { pod, hooks, ctx, closed } = setup({ onPeerDisconnected })
    void hooks.onPeerDisconnected(ctx, 'transport')
    expect(onPeerDisconnected).toHaveBeenCalledTimes(1)
    await expectClosesAfter(closed, EXTENDED_MS)
  })

  it('the time counts from the empty slot, not from the call', async () => {
    const { pod, host, hooks, ctx, closed } = setup()
    host.activeClientCount = 1
    void hooks.onPeerDisconnected(ctx, 'transport')
    pod.extendIdleGrace(SESSION, EXTENDED_MS)
    await vi.advanceTimersByTimeAsync(4_000)
    host.activeClientCount = 0
    await expectClosesAfter(closed, EXTENDED_MS)
  })

  it('called while the grace runs: the slot stays that long after the client left', async () => {
    const { pod, hooks, ctx, closed } = setup()
    void hooks.onPeerDisconnected(ctx, 'transport')
    await vi.advanceTimersByTimeAsync(3_000)
    expect(pod.extendIdleGrace(SESSION, EXTENDED_MS)).toBe(true)
    await expectClosesAfter(closed, EXTENDED_MS - 3_000)
  })

  it('never shortens the grace, before or while it runs', async () => {
    const { pod, hooks, ctx, closed } = setup()
    void hooks.onPeerDisconnected(ctx, 'transport')
    expect(pod.extendIdleGrace(SESSION, 1_000)).toBe(true)
    await vi.advanceTimersByTimeAsync(2_000)
    expect(pod.extendIdleGrace(SESSION, 2_500)).toBe(true)
    await expectClosesAfter(closed, REJOIN_MS - 2_000)
  })

  it('ends with a join: the next loss has the normal grace', async () => {
    const { pod, host, hooks, ctx, closed } = setup()
    void hooks.onPeerDisconnected(ctx, 'transport')
    pod.extendIdleGrace(SESSION, EXTENDED_MS)
    await vi.advanceTimersByTimeAsync(10_000)
    host.activeClientCount = 1
    void hooks.onPeerConnected(ctx)
    expect(pod.idleExtensions.size).toBe(0)
    await vi.advanceTimersByTimeAsync(60_000)
    expect(closed).not.toHaveBeenCalled()
    host.activeClientCount = 0
    void hooks.onPeerDisconnected(ctx, 'transport')
    await expectClosesAfter(closed, REJOIN_MS)
  })

  it.each<[string, 'transport' | 'hangup', number]>([
    ['is lost', 'transport', REJOIN_MS],
    ['hangs up', 'hangup', 0],
  ])('another client that stayed %s later: no extension', async (_name, reason, closesAfter) => {
    const { pod, host, hooks, ctx, closed } = setup()
    host.activeClientCount = 1
    void hooks.onPeerDisconnected(ctx, 'transport')
    pod.extendIdleGrace(SESSION, EXTENDED_MS)
    await vi.advanceTimersByTimeAsync(30_000)
    host.activeClientCount = 0
    void hooks.onPeerDisconnected({ peerId: 'client-b' } as VoiceSessionContext, reason)
    await expectClosesAfter(closed, closesAfter)
  })

  it('a client that joined but never connected ends it too', async () => {
    const { pod, host, hooks, ctx, closed } = setup({}, { neverConnectedRejoinGraceMs: 2_000 })
    host.activeClientCount = 1
    void hooks.onPeerDisconnected(ctx, 'transport')
    pod.extendIdleGrace(SESSION, EXTENDED_MS)
    await vi.advanceTimersByTimeAsync(30_000)
    host.activeClientCount = 0
    void hooks.onPeerSignalingLost({ peerId: 'client-b' } as VoiceSessionContext)
    await expectClosesAfter(closed, 2_000)
  })

  it('touches only the given session', async () => {
    const { pod, hooks, ctx, closed } = setup()
    pod.slots.set('sess-2', { sessionId: 'sess-2', host: { activeClientCount: 0 } })
    void hooks.onPeerDisconnected(ctx, 'transport')
    expect(pod.extendIdleGrace('sess-2', EXTENDED_MS)).toBe(true)
    await expectClosesAfter(closed, REJOIN_MS)
    expect(pod.slots.has('sess-2')).toBe(true)
  })

  it('returns false for an unknown session and for one that is closing', async () => {
    const { pod, closed } = setup()
    expect(pod.extendIdleGrace('nobody', EXTENDED_MS)).toBe(false)
    let finish!: () => void
    closed.mockImplementation(() => new Promise<void>((resolve) => (finish = resolve)))
    const teardown = pod.teardownSession(SESSION)
    expect(pod.extendIdleGrace(SESSION, EXTENDED_MS)).toBe(false)
    finish()
    await teardown
  })

  it.each([0, -1, Number.NaN, Number.POSITIVE_INFINITY, 300_001])('rejects %d ms', (graceMs) => {
    const { pod } = setup()
    expect(() => pod.extendIdleGrace(SESSION, graceMs)).toThrow(RangeError)
  })

  it('accepts the upper bound; without idle teardown it starts no timer', () => {
    const { pod } = setup({}, { teardownIdleSessions: false })
    expect(pod.extendIdleGrace(SESSION, 300_000)).toBe(true)
    expect(vi.getTimerCount()).toBe(0)
  })
})
