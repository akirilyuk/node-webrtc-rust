import { describe, expect, test } from 'vitest'

import {
  REJECT_LOG_MAX_KEYS,
  REJECT_LOG_WINDOW_MS,
  RejectLogLimiter,
} from '../src/reject-log-limiter'

function setup() {
  let t = 1_000
  const limiter = new RejectLogLimiter(() => t)
  return {
    limiter,
    advance: (ms: number) => {
      t += ms
    },
  }
}

describe('RejectLogLimiter', () => {
  test('logs the first reject from an IP and suppresses the rest within the window', () => {
    const { limiter, advance } = setup()
    expect(limiter.check('1.1.1.1')).toEqual({ action: 'log', suppressed: 0 })
    for (let i = 0; i < 5; i++) {
      advance(1000)
      expect(limiter.check('1.1.1.1')).toEqual({ action: 'skip' })
    }
  })

  test('logs again after the window with the suppressed count', () => {
    const { limiter, advance } = setup()
    limiter.check('1.1.1.1')
    limiter.check('1.1.1.1')
    limiter.check('1.1.1.1')
    advance(REJECT_LOG_WINDOW_MS)
    expect(limiter.check('1.1.1.1')).toEqual({ action: 'log', suppressed: 2 })
    expect(limiter.check('1.1.1.1')).toEqual({ action: 'skip' })
  })

  test('a different IP logs independently', () => {
    const { limiter } = setup()
    limiter.check('1.1.1.1')
    expect(limiter.check('2.2.2.2')).toEqual({ action: 'log', suppressed: 0 })
  })

  test('at the key bound a new key is not tracked and yields one global line per window', () => {
    const { limiter, advance } = setup()
    for (let i = 0; i < REJECT_LOG_MAX_KEYS; i++) {
      expect(limiter.check(`ip-${i}`).action).toBe('log')
    }
    expect(limiter.check('overflow-a')).toEqual({ action: 'global' })
    expect(limiter.check('overflow-b')).toEqual({ action: 'skip' })
    expect(limiter.check('overflow-a')).toEqual({ action: 'skip' })
    // Tracked keys still behave normally.
    expect(limiter.check('ip-0')).toEqual({ action: 'skip' })
    // Next window: the table is full of expired keys, so eviction makes room instead.
    advance(REJECT_LOG_WINDOW_MS)
    expect(limiter.check('overflow-a')).toEqual({ action: 'log', suppressed: 0 })
  })

  test('the global line repeats once per window while the table stays full of live keys', () => {
    const { limiter, advance } = setup()
    for (let i = 0; i < REJECT_LOG_MAX_KEYS; i++) limiter.check(`ip-${i}`)
    expect(limiter.check('x')).toEqual({ action: 'global' })
    advance(REJECT_LOG_WINDOW_MS - 1)
    expect(limiter.check('y')).toEqual({ action: 'skip' })
  })

  test('expired keys are evicted to make room', () => {
    const { limiter, advance } = setup()
    for (let i = 0; i < REJECT_LOG_MAX_KEYS; i++) limiter.check(`ip-${i}`)
    advance(REJECT_LOG_WINDOW_MS)
    expect(limiter.check('new')).toEqual({ action: 'log', suppressed: 0 })
    expect(limiter.check('new2')).toEqual({ action: 'log', suppressed: 0 })
  })
})
