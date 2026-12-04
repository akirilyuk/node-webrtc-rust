/**
 * `autoNegotiate` handles offers, answers and ICE candidates from any room member. When the peer
 * connection refuses one (malformed SDP or candidate), the listener's promise used to reject with
 * no handler: an unhandled rejection, which stops the Node process by default.
 */
import { EventEmitter } from 'node:events'

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

import { autoNegotiate } from '../src'
import type { AutoNegotiateErrorContext } from '../src'

const unhandled: unknown[] = []
const onUnhandled = (reason: unknown): void => {
  unhandled.push(reason)
}

async function flush(): Promise<void> {
  for (let i = 0; i < 5; i++) {
    await new Promise<void>((resolve) => setImmediate(resolve))
  }
}

function fakeSignaling(): EventEmitter & Record<string, unknown> {
  const emitter = new EventEmitter() as EventEmitter & Record<string, unknown>
  emitter.peerId = 'local'
  emitter.sendOffer = vi.fn()
  emitter.sendAnswer = vi.fn()
  emitter.sendIceCandidate = vi.fn()
  return emitter
}

function rejectingPc(): Record<string, unknown> {
  const fail = (): Promise<never> => Promise.reject(new Error('refused by peer connection'))
  return {
    setRemoteDescription: vi.fn(fail),
    addIceCandidate: vi.fn(fail),
    createOffer: vi.fn(fail),
    createAnswer: vi.fn(fail),
    setLocalDescription: vi.fn(fail),
    gatheringComplete: vi.fn(fail),
    onicecandidate: null,
  }
}

const OFFER = { peerId: 'remote', sdp: { type: 'offer', sdp: 'not sdp' } }
const ANSWER = { peerId: 'remote', sdp: { type: 'answer', sdp: 'not sdp' } }
const CANDIDATE = {
  peerId: 'remote',
  candidate: { candidate: 'candidate:x', sdpMid: '0', sdpMLineIndex: 0 },
}

describe('autoNegotiate peer input errors', () => {
  beforeEach(() => {
    unhandled.length = 0
    process.on('unhandledRejection', onUnhandled)
  })

  afterEach(() => {
    process.off('unhandledRejection', onUnhandled)
    vi.restoreAllMocks()
  })

  it('reports offer / answer / ice-candidate failures to onError with their context', async () => {
    const signaling = fakeSignaling()
    const seen: Array<{ context: AutoNegotiateErrorContext; message: string }> = []
    const stop = autoNegotiate({
      pc: rejectingPc() as never,
      signaling: signaling as never,
      polite: true,
      onError: (error, context) => {
        seen.push({ context, message: (error as Error).message })
      },
    })

    signaling.emit('offer', OFFER)
    signaling.emit('answer', ANSWER)
    signaling.emit('ice-candidate', CANDIDATE)
    await flush()
    stop()

    expect(unhandled).toEqual([])
    expect(seen).toEqual([
      { context: 'offer', message: 'refused by peer connection' },
      { context: 'answer', message: 'refused by peer connection' },
      { context: 'ice-candidate', message: 'refused by peer connection' },
    ])
  })

  it('without onError, logs one metadata-only warning per failure', async () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => undefined)
    const signaling = fakeSignaling()
    const stop = autoNegotiate({
      pc: rejectingPc() as never,
      signaling: signaling as never,
      polite: false,
    })

    signaling.emit('peer-joined', 'remote')
    signaling.emit('ice-candidate', CANDIDATE)
    await flush()
    stop()

    expect(unhandled).toEqual([])
    expect(warn).toHaveBeenCalledTimes(2)
    const lines = warn.mock.calls.map((c) => String(c[0]))
    expect(lines[0]).toBe(
      '[signaling] autoNegotiate peer-joined failed: Error: refused by peer connection',
    )
    expect(lines[1]).toBe(
      '[signaling] autoNegotiate ice-candidate failed: Error: refused by peer connection',
    )
    expect(lines.join('\n')).not.toContain('candidate:x')
  })

  it('teardown removes only its own listeners', () => {
    const signaling = fakeSignaling()
    const other = (): void => undefined
    signaling.on('offer', other)
    const stop = autoNegotiate({
      pc: rejectingPc() as never,
      signaling: signaling as never,
      polite: true,
    })
    stop()

    expect(signaling.listenerCount('peer-joined')).toBe(0)
    expect(signaling.listenerCount('answer')).toBe(0)
    expect(signaling.listenerCount('ice-candidate')).toBe(0)
    expect(signaling.listeners('offer')).toEqual([other])
  })

  it('an onError that throws falls back to one console.warn', async () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => undefined)
    const signaling = fakeSignaling()
    const stop = autoNegotiate({
      pc: rejectingPc() as never,
      signaling: signaling as never,
      polite: true,
      onError: () => {
        throw new Error('reporter')
      },
    })

    signaling.emit('ice-candidate', CANDIDATE)
    await flush()
    stop()

    expect(unhandled).toEqual([])
    expect(warn).toHaveBeenCalledTimes(1)
    expect(String(warn.mock.calls[0]?.[0])).toBe(
      '[signaling] autoNegotiate ice-candidate failed: Error: reporter',
    )
  })
})
