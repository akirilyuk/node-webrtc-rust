import { describe, expect, test, vi } from 'vitest'

import { VoiceAgent } from '../src/voice'
import { mockVoiceConfig } from './voice-helpers'

describe('VoiceAgent.setLanguageId', () => {
  test('forwards the enabled flag to the native agent', async () => {
    const agent = new VoiceAgent(mockVoiceConfig)
    const spy = vi
      .spyOn(agent.getNativeAgent(), 'setLanguageIdEnabled')
      .mockResolvedValue(undefined)

    await agent.setLanguageId({ enabled: true })
    await agent.setLanguageId({ enabled: false })

    expect(spy).toHaveBeenNthCalledWith(1, true)
    expect(spy).toHaveBeenNthCalledWith(2, false)
  })

  test('enabling without languageId.modelPath rejects, disabling resolves', async () => {
    const agent = new VoiceAgent(mockVoiceConfig)
    await expect(agent.setLanguageId({ enabled: true })).rejects.toThrow(/modelPath not set/)
    await expect(agent.setLanguageId({ enabled: false })).resolves.toBeUndefined()
  })
})
