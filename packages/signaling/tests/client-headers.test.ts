import { afterEach, describe, expect, test } from 'vitest'

import { SignalingClient, SignalingServer } from '../src'

describe('SignalingClient headers', () => {
  let server: SignalingServer | undefined
  afterEach(async () => {
    await server?.close().catch(() => undefined)
    server = undefined
  })

  test('headers reach the server verifier; without headers the client still connects', async () => {
    const seen: Array<string | string[] | undefined> = []
    server = new SignalingServer({
      pingIntervalMs: 0,
      verifyUpgrade: (req) => {
        seen.push(req.headers['x-test-credential'])
        return true
      },
    })
    await server.listen(0, '127.0.0.1')
    const url = `ws://127.0.0.1:${server.port}`

    const withHeaders = new SignalingClient({
      url,
      room: 'r',
      headers: { 'x-test-credential': 'abc' },
    })
    await withHeaders.connect()
    withHeaders.disconnect()

    const plain = new SignalingClient({ url, room: 'r' })
    await plain.connect()
    plain.disconnect()

    expect(seen).toEqual(['abc', undefined])
  })

  test('a connect error does not carry the header value', async () => {
    server = new SignalingServer({ pingIntervalMs: 0, verifyUpgrade: () => false })
    await server.listen(0, '127.0.0.1')
    const secret = 'secret-value-123'
    const client = new SignalingClient({
      url: `ws://127.0.0.1:${server.port}`,
      room: 'r',
      headers: { 'x-test-credential': secret },
    })
    const err = await client.connect().then(
      () => undefined,
      (e: unknown) => e as Error,
    )
    expect(err).toBeInstanceOf(Error)
    const dump = JSON.stringify({
      message: err!.message,
      ...(err as unknown as Record<string, unknown>),
    })
    expect(dump).not.toContain(secret)
  })
})
