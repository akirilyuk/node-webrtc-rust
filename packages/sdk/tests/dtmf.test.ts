import { beforeEach, describe, expect, test, vi } from 'vitest'

// The wrappers are tested against a fake native layer: the real RFC 4733 behaviour is covered
// by the Rust integration test `crates/core/tests/dtmf.rs`.
const sendDtmf = vi.fn()
vi.mock('@node-webrtc-rust/bindings', () => ({
  JsLocalAudioTrack: class {
    id = 'local-1'
    kind = 'audio'
    enabled = true
    sendDtmf = sendDtmf
  },
}))

import { LocalAudioTrack } from '../src/LocalAudioTrack'
import { RemoteAudioTrack } from '../src/RemoteAudioTrack'

describe('LocalAudioTrack.sendDtmf', () => {
  beforeEach(() => sendDtmf.mockReset())

  test('passes digits and timing through and returns the native result', async () => {
    sendDtmf.mockResolvedValue('sent')
    const track = new LocalAudioTrack('local-1', 's')
    await expect(track.sendDtmf('12,#', { durationMs: 120, gapMs: 50 })).resolves.toBe('sent')
    expect(sendDtmf).toHaveBeenCalledWith('12,#', 120, 50)
  })

  test('leaves timing undefined so the native defaults (100/70) apply', async () => {
    sendDtmf.mockResolvedValue('unsupported')
    const track = new LocalAudioTrack('local-1', 's')
    await expect(track.sendDtmf('1')).resolves.toBe('unsupported')
    expect(sendDtmf).toHaveBeenCalledWith('1', undefined, undefined)
  })

  test('returns invalid_digits from the native layer unchanged', async () => {
    sendDtmf.mockResolvedValue('invalid_digits')
    const track = new LocalAudioTrack('local-1', 's')
    await expect(track.sendDtmf('x')).resolves.toBe('invalid_digits')
  })
})

describe('RemoteAudioTrack.onDtmf', () => {
  function fakeRemote() {
    let listener: ((digit: string) => void) | undefined
    const native = {
      id: 'remote-7',
      kind: 'audio',
      enabled: true,
      setDtmfListener: vi.fn((cb?: (digit: string) => void) => {
        listener = cb
      }),
    }
    return { native, emit: (d: string) => listener?.(d) }
  }

  test('delivers { trackId, digit } per tone, in order', () => {
    const { native, emit } = fakeRemote()
    const track = new RemoteAudioTrack(native as never)
    const got: Array<{ trackId: string; digit: string }> = []
    track.onDtmf((e) => got.push(e))
    for (const d of ['1', '2', '3', '#']) emit(d)
    expect(got).toEqual([
      { trackId: 'remote-7', digit: '1' },
      { trackId: 'remote-7', digit: '2' },
      { trackId: 'remote-7', digit: '3' },
      { trackId: 'remote-7', digit: '#' },
    ])
  })

  test('null clears the native listener', () => {
    const { native } = fakeRemote()
    const track = new RemoteAudioTrack(native as never)
    track.onDtmf(() => undefined)
    track.onDtmf(null)
    expect(native.setDtmfListener).toHaveBeenLastCalledWith(undefined)
  })
})
