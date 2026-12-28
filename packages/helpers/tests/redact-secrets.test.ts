import { describe, expect, it } from 'vitest'

import { redactSecrets } from '../src/redact-secrets.js'

describe('redactSecrets', () => {
  it('replaces every occurrence of a secret of 6 or more characters', () => {
    expect(redactSecrets('a abcdef b abcdef', ['abcdef'])).toBe('a <redacted> b <redacted>')
  })

  it('ignores short or missing secrets', () => {
    expect(redactSecrets('pin 12345 here', ['12345', undefined])).toBe('pin 12345 here')
  })

  it('redacts Bearer values, sk- values and key query parameters', () => {
    const out = redactSecrets(
      'Authorization: Bearer abc.def-123 sk-live_XYZ wss://h/p?key=K1&api_key=K2&apikey=K3&token=T&access_token=A&x=1',
      [],
    )
    expect(out).toBe(
      'Authorization: Bearer <redacted> <redacted> wss://h/p?key=<redacted>&api_key=<redacted>&apikey=<redacted>&token=<redacted>&access_token=<redacted>&x=1',
    )
  })

  it('cuts to 500 characters', () => {
    expect(redactSecrets('x'.repeat(900), [])).toHaveLength(500)
  })

  it('redacts before cutting: a secret spanning the cut leaves no prefix', () => {
    const secret = 'SECRETVALUE123'
    const text = 'x'.repeat(495) + secret + 'tail'
    const out = redactSecrets(text, [secret])
    expect(out).not.toContain('SECRET')
    expect(out.length).toBeLessThanOrEqual(500)
  })
})
