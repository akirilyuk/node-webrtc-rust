import { describe, expect, test } from 'vitest'

import { prewarmIceServers } from '../src'

describe('prewarmIceServers', () => {
  test('IP-literal STUN url needs no lookup and is not skipped', async () => {
    const out = await prewarmIceServers([{ urls: 'stun:127.0.0.1:3478' }])
    expect(out).toEqual({ skipped: [] })
  })

  test('unresolvable .invalid host is reported in skipped', async () => {
    const out = await prewarmIceServers([{ urls: ['stun:nwr-prewarm-test.invalid:3478'] }])
    expect(out.skipped).toHaveLength(1)
    expect(out.skipped[0]).toContain('stun:nwr-prewarm-test.invalid:3478')
  })
})
