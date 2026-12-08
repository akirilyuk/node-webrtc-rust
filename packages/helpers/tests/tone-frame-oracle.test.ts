import { describe, expect, it } from 'vitest'

import {
  assertNoToneFramesStereo,
  assertToneAbsentStereo,
  SAMPLES_PER_CHANNEL,
} from './mix-three-client-helpers.js'

const TTS_HZ = 480
const TTS_ENERGY_POWER_MIN = 1e6

/** `frames` frames of digital silence with a sine of `amp` at `hz` in frame `at`. */
function windowWith(frames: number, at: number, hz: number, amp: number): Int16Array {
  const out = new Int16Array(frames * SAMPLES_PER_CHANNEL)
  for (let n = 0; n < SAMPLES_PER_CHANNEL; n++) {
    out[at * SAMPLES_PER_CHANNEL + n] = Math.round(amp * Math.sin((2 * Math.PI * hz * n) / 48_000))
  }
  return out
}

describe('assertNoToneFramesStereo', () => {
  it('a one-LSB decoder-tail frame in digital silence fails the window-wide check but is not a reply', () => {
    // Shape of PR #662 CI (N4): settled, then 0,0,<tail frame>,0... while the server wrote zeros.
    const w = windowWith(50, 2, TTS_HZ, 1)
    expect(() => assertToneAbsentStereo(w, w, TTS_HZ, 'old')).toThrow(/unexpected 480 Hz tone/)
    const max = assertNoToneFramesStereo(w, w, TTS_HZ, TTS_ENERGY_POWER_MIN, 'new')
    expect(max).toBeGreaterThan(0)
    expect(max).toBeLessThan(TTS_ENERGY_POWER_MIN)
  })

  it('a reply frame at TTS level fails', () => {
    const w = windowWith(50, 7, TTS_HZ, 12_000)
    expect(() => assertNoToneFramesStereo(w, w, TTS_HZ, TTS_ENERGY_POWER_MIN, 'reply')).toThrow(
      /480 Hz tone in frame 7/,
    )
  })

  it('a reply frame on one channel only fails', () => {
    const silent = new Int16Array(50 * SAMPLES_PER_CHANNEL)
    const w = windowWith(50, 0, TTS_HZ, 12_000)
    expect(() =>
      assertNoToneFramesStereo(silent, w, TTS_HZ, TTS_ENERGY_POWER_MIN, 'right'),
    ).toThrow(/frame 0/)
  })

  it('a loud 700 Hz mic frame (leakage into the 480 Hz bin) is not a reply', () => {
    const w = windowWith(50, 3, 700, 12_000)
    expect(() => assertNoToneFramesStereo(w, w, TTS_HZ, TTS_ENERGY_POWER_MIN, 'mic')).not.toThrow()
  })
})
