import { describe, expect, test } from 'vitest'

import { VoiceAgent } from '../src/voice'
import { createVoiceLoopback, mockVoiceConfig } from './voice-helpers'

const PAIRS = 5000
const RELEASE_PAIRS = 1000

describe('VoiceAgent toggles take effect in call order', () => {
  test('unawaited setSttEnabled pairs end in the second value', async () => {
    const agent = new VoiceAgent(mockVoiceConfig)
    let wrong = 0
    for (let i = 0; i < PAIRS; i++) {
      const last = i % 2 === 0
      await Promise.all([agent.setSttEnabled(!last), agent.setSttEnabled(last)])
      if ((await agent.sttEnabled()) !== last) wrong++
    }
    expect(wrong).toBe(0)
  }, 120_000)

  test('unawaited beginSttHold + cancelSttHold pairs are never rejected', async () => {
    const { agentOut, userInbound, cleanup } = await createVoiceLoopback()
    const agent = new VoiceAgent(mockVoiceConfig)
    await agent.attach({ inboundTrack: userInbound, outboundTrack: agentOut })
    await agent.start()
    let rejected = 0
    for (let i = 0; i < PAIRS; i++) {
      const results = await Promise.allSettled([
        agent.beginSttHold({ mode: 'buffer_replay' }),
        agent.cancelSttHold(),
      ])
      if (results.some((r) => r.status === 'rejected')) {
        rejected++
        // cancel ran before begin: the hold is still on, so clear it.
        await agent.cancelSttHold().catch(() => undefined)
      }
    }
    expect(rejected).toBe(0)
    await agent.stop()
    await cleanup()
  }, 120_000)

  test('unawaited beginSttHold + releaseSttHold pairs are never rejected', async () => {
    const { agentOut, userInbound, cleanup } = await createVoiceLoopback()
    const agent = new VoiceAgent(mockVoiceConfig)
    await agent.attach({ inboundTrack: userInbound, outboundTrack: agentOut })
    await agent.start()
    let rejected = 0
    for (let i = 0; i < RELEASE_PAIRS; i++) {
      const results = await Promise.allSettled([
        agent.beginSttHold({ mode: 'buffer_replay' }),
        agent.releaseSttHold({ replay: false }),
      ])
      if (results.some((r) => r.status === 'rejected')) {
        rejected++
        // release ran before begin: the hold is still on, so clear it.
        await agent.cancelSttHold().catch(() => undefined)
      }
    }
    expect(rejected).toBe(0)
    await agent.stop()
    await cleanup()
  }, 120_000)
})
