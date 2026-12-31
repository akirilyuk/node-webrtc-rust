import { describe, expect, test } from 'vitest'

import { toJsConfig } from '../src/voice/VoiceAgent'

describe('languageId.endpoint', () => {
  test('maps endpoint, apiKey and timeoutMs', () => {
    const js = toJsConfig({
      languageId: {
        modelPath: 'm',
        endpoint: 'http://pod:50051',
        apiKey: 'k',
        timeoutMs: 1200,
      },
    })
    expect(js?.languageId?.endpoint).toBe('http://pod:50051')
    expect(js?.languageId?.apiKey).toBe('k')
    expect(js?.languageId?.timeoutMs).toBe(1200)
  })

  test('omitted fields stay undefined', () => {
    const js = toJsConfig({ languageId: { modelPath: 'm' } })
    expect(js?.languageId?.endpoint).toBeUndefined()
    expect(js?.languageId?.apiKey).toBeUndefined()
    expect(js?.languageId?.timeoutMs).toBeUndefined()
  })
})
