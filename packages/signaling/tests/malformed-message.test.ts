import { WebSocket } from 'ws'
import { afterAll, beforeAll, describe, expect, test } from 'vitest'

import { SignalingClient, SignalingServer } from '../src'
import { parseSignalingMessage } from '../src/parse-message'

const sdp = { type: 'offer', sdp: 'v=0' }

describe('parseSignalingMessage', () => {
  test('accepts valid shapes', () => {
    expect(parseSignalingMessage('{"type":"join","room":"r","peerId":"p"}')).toMatchObject({
      type: 'join',
    })
    expect(
      parseSignalingMessage(
        JSON.stringify({ type: 'offer', room: 'r', peerId: 'a', targetPeerId: 'b', sdp }),
      ),
    ).toMatchObject({ type: 'offer' })
    expect(
      parseSignalingMessage(
        JSON.stringify({ type: 'answer', room: 'r', peerId: 'a', targetPeerId: 'b', sdp }),
      ),
    ).toMatchObject({ type: 'answer' })
    expect(
      parseSignalingMessage(
        JSON.stringify({
          type: 'ice-candidate',
          room: 'r',
          peerId: 'a',
          targetPeerId: 'b',
          candidate: { candidate: 'x' },
        }),
      ),
    ).toMatchObject({ type: 'ice-candidate' })
    expect(parseSignalingMessage('{"type":"peer-joined","peerId":"p"}')).toMatchObject({
      type: 'peer-joined',
    })
    expect(parseSignalingMessage('{"type":"peer-left","peerId":"p"}')).toMatchObject({
      type: 'peer-left',
    })
  })

  test.each([
    'null',
    '42',
    '"str"',
    '[]',
    '{}',
    '{"type":5}',
    '{"type":"unknown"}',
    '{"type":"join","room":"r"}',
    '{"type":"join","peerId":1,"room":"r"}',
    '{"type":"join","peerId":"","room":"r"}',
    '{"type":"join","peerId":"p","room":null}',
    '{"type":"offer","room":"r"}',
    '{"type":"offer","room":"r","peerId":"a","targetPeerId":"b"}',
    '{"type":"ice-candidate","room":"r","peerId":"a","targetPeerId":"b","candidate":null}',
    '{"type":"peer-joined"}',
    'not json',
  ])('rejects %s', (raw) => {
    expect(parseSignalingMessage(raw)).toBeNull()
  })
})

describe('SignalingServer malformed messages', () => {
  let server: SignalingServer
  const crashes: unknown[] = []
  const onUncaught = (error: unknown): void => {
    crashes.push(error)
  }

  beforeAll(async () => {
    process.on('uncaughtException', onUncaught)
    server = new SignalingServer({ port: 0 })
    await server.listen(0, '127.0.0.1')
  })

  afterAll(async () => {
    process.off('uncaughtException', onUncaught)
    await server.close()
  })

  test('survives malformed messages and keeps serving normal peers', async () => {
    const payloads = [
      'null',
      '42',
      '"str"',
      '[]',
      '{}',
      '{"type":5}',
      '{"type":"join","room":"r"}',
      '{"type":"join","peerId":1,"room":"r"}',
      '{"type":"join","peerId":"p","room":null}',
      '{"type":"offer","room":"r"}',
      'not json',
    ]
    for (const payload of payloads) {
      const ws = new WebSocket(`ws://127.0.0.1:${server.port}`)
      await new Promise<void>((resolve, reject) => {
        ws.once('open', () => resolve())
        ws.once('error', reject)
      })
      ws.send(payload)
      await new Promise((resolve) => setTimeout(resolve, 20))
      ws.close()
    }

    const url = `ws://127.0.0.1:${server.port}`
    const a = new SignalingClient({ url, room: 'r', peerId: 'a' })
    const b = new SignalingClient({ url, room: 'r', peerId: 'b' })
    const aSawB = new Promise<string>((resolve) => a.once('peer-joined', resolve))
    const bSawA = new Promise<string>((resolve) => b.once('peer-joined', resolve))
    const offer = new Promise<{ peerId: string }>((resolve) => b.once('offer', resolve))
    await a.connect()
    await b.connect()
    await expect(aSawB).resolves.toBe('b')
    await expect(bSawA).resolves.toBe('a')

    a.sendOffer('b', {
      type: 'offer',
      sdp: 'v=0\r\na=ice-ufrag:AbCd\r\na=ice-pwd:abcdefghijklmnopqrstuvwx\r\n',
    })
    await expect(offer).resolves.toMatchObject({ peerId: 'a' })

    a.disconnect()
    b.disconnect()
    expect(crashes).toEqual([])
  })
})
