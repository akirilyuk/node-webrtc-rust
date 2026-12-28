import { describe, expect, test } from 'vitest'

import { ConferenceServer } from '../src/conference'

const PAIRS = 5000

describe('ConferenceRoom calls take effect in call order', () => {
  test('unawaited setMixingEnabled pairs end in the second value', async () => {
    const server = new ConferenceServer()
    const room = await server.createRoom('mix-order')
    let wrong = 0
    for (let i = 0; i < PAIRS; i++) {
      const last = i % 2 === 0
      await Promise.all([room.setMixingEnabled(!last), room.setMixingEnabled(last)])
      if ((await room.isMixingEnabled()) !== last) wrong++
    }
    expect(wrong).toBe(0)
    await server.destroyRoom('mix-order')
  }, 120_000)

  test('an unawaited isMixingEnabled sees the setMixingEnabled before it', async () => {
    const server = new ConferenceServer()
    const room = await server.createRoom('mix-read-order')
    let wrong = 0
    for (let i = 0; i < PAIRS; i++) {
      const value = i % 2 === 0
      const [, seen] = await Promise.all([room.setMixingEnabled(value), room.isMixingEnabled()])
      if (seen !== value) wrong++
    }
    expect(wrong).toBe(0)
    await server.destroyRoom('mix-read-order')
  }, 120_000)

  test('invalid signaling JSON still rejects the promise', async () => {
    const server = new ConferenceServer()
    const room = await server.createRoom('bad-json')
    await expect(room.handleSignalingMessage('not json')).rejects.toBeDefined()
    await server.destroyRoom('bad-json')
  })
})
