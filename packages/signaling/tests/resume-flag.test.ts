import { describe, expect, test } from 'vitest'

import { SignalingClient, SignalingServer } from '../src'
import type { PeerJoinedInfo } from '../src'
import { parseSignalingMessage } from '../src/parse-message'

function parse(value: Record<string, unknown>): Record<string, unknown> | null {
  return parseSignalingMessage(JSON.stringify(value)) as Record<string, unknown> | null
}

describe('resume on join / peer-joined (validator)', () => {
  test('join keeps resume only when it is true, never rejects', () => {
    expect(parse({ type: 'join', room: 'r', peerId: 'p', resume: true })).toEqual({
      type: 'join',
      room: 'r',
      peerId: 'p',
      resume: true,
    })
    for (const bad of ['yes', 1, false, null, {}]) {
      const msg = parse({ type: 'join', room: 'r', peerId: 'p', resume: bad })
      expect(msg).toEqual({ type: 'join', room: 'r', peerId: 'p' })
    }
  })

  test('peer-joined keeps resume only when true and drops an unknown participantKind', () => {
    expect(
      parse({ type: 'peer-joined', peerId: 'p', participantKind: 'phone', resume: true }),
    ).toEqual({ type: 'peer-joined', peerId: 'p', participantKind: 'phone', resume: true })
    expect(
      parse({ type: 'peer-joined', peerId: 'p', participantKind: 'pstn', resume: 'yes' }),
    ).toEqual({ type: 'peer-joined', peerId: 'p' })
    expect(parse({ type: 'peer-joined', peerId: 'p', resume: 1 })).toEqual({
      type: 'peer-joined',
      peerId: 'p',
    })
  })
})

describe('resume on the wire (server → client peer-joined)', () => {
  async function announce(joiner: {
    participantKind?: 'browser' | 'phone'
    resume?: boolean
  }): Promise<PeerJoinedInfo | undefined> {
    const server = new SignalingServer({ port: 0, pingIntervalMs: 0 })
    await server.listen(0, '127.0.0.1')
    const url = `ws://127.0.0.1:${server.port}`
    const host = new SignalingClient({ url, room: 'r', peerId: 'host' })
    const peer = new SignalingClient({ url, room: 'r', peerId: 'client-1', ...joiner })
    try {
      await host.connect()
      const announced = new Promise<PeerJoinedInfo | undefined>((resolve) => {
        host.on('peer-joined', (peerId: string, info?: PeerJoinedInfo) => {
          if (peerId === 'client-1') resolve(info)
        })
      })
      await peer.connect()
      return await announced
    } finally {
      peer.disconnect()
      host.disconnect()
      await server.close()
    }
  }

  test('a phone join with resume is announced with participantKind and resume', async () => {
    expect(await announce({ participantKind: 'phone', resume: true })).toEqual({
      participantKind: 'phone',
      resume: true,
    })
  })

  test('a plain join is announced as browser without resume', async () => {
    expect(await announce({})).toEqual({ participantKind: 'browser' })
  })

  test('resume: false is not sent', async () => {
    expect(await announce({ participantKind: 'phone', resume: false })).toEqual({
      participantKind: 'phone',
    })
  })

  test('existing peers are announced back to the joiner with their kind and no resume', async () => {
    const server = new SignalingServer({ port: 0, pingIntervalMs: 0 })
    await server.listen(0, '127.0.0.1')
    const url = `ws://127.0.0.1:${server.port}`
    const phone = new SignalingClient({
      url,
      room: 'r',
      peerId: 'client-1',
      participantKind: 'phone',
      resume: true,
    })
    const host = new SignalingClient({ url, room: 'r', peerId: 'host' })
    try {
      await phone.connect()
      const announced = new Promise<PeerJoinedInfo | undefined>((resolve) => {
        host.on('peer-joined', (peerId: string, info?: PeerJoinedInfo) => {
          if (peerId === 'client-1') resolve(info)
        })
      })
      await host.connect()
      expect(await announced).toEqual({ participantKind: 'phone' })
    } finally {
      host.disconnect()
      phone.disconnect()
      await server.close()
    }
  })
})
