import { describe, expect, test } from 'vitest'
import WebSocket from 'ws'

import { SignalingServer } from '../src'
import type { JoinEvent } from '../src'
import { parseSignalingMessage } from '../src/parse-message'

function open(url: string): Promise<WebSocket> {
  return new Promise((resolve, reject) => {
    const ws = new WebSocket(url)
    ws.once('open', () => resolve(ws))
    ws.once('error', reject)
  })
}

async function joinWith(extra: Record<string, unknown>): Promise<{
  event: JoinEvent
  stored: string | undefined
}> {
  const server = new SignalingServer({ port: 0, pingIntervalMs: 0 })
  await server.listen(0, '127.0.0.1')
  try {
    const joined = new Promise<JoinEvent>((resolve) => server.once('join', resolve))
    const ws = await open(`ws://127.0.0.1:${server.port}`)
    ws.send(JSON.stringify({ type: 'join', room: 'r', peerId: 'p', ...extra }))
    const event = await joined
    const stored = server.getParticipantKind('r', 'p')
    ws.close()
    return { event, stored }
  } finally {
    await server.close()
  }
}

describe('participantKind on join', () => {
  test('phone is exposed on the join event and peer info', async () => {
    const { event, stored } = await joinWith({ participantKind: 'phone' })
    expect(event).toEqual({ room: 'r', peerId: 'p', participantKind: 'phone' })
    expect(stored).toBe('phone')
  })

  test('missing defaults to browser', async () => {
    const { event, stored } = await joinWith({})
    expect(event.participantKind).toBe('browser')
    expect(stored).toBe('browser')
  })

  test.each(['admin', 5, null, {}, 'PHONE'])('invalid value %j is treated as absent', async (v) => {
    const { event, stored } = await joinWith({ participantKind: v })
    expect(event.participantKind).toBe('browser')
    expect(stored).toBe('browser')
  })

  test('unknown peer has no kind', async () => {
    const server = new SignalingServer({ port: 0, pingIntervalMs: 0 })
    expect(server.getParticipantKind('r', 'nobody')).toBeUndefined()
  })

  test('validator keeps browser/phone and drops other values without rejecting', () => {
    const j = (k: unknown) =>
      parseSignalingMessage(
        JSON.stringify({ type: 'join', room: 'r', peerId: 'p', participantKind: k }),
      )
    expect(j('phone')).toMatchObject({ participantKind: 'phone' })
    expect(j('browser')).toMatchObject({ participantKind: 'browser' })
    const bad = j('admin')
    expect(bad).not.toBeNull()
    expect(bad).not.toHaveProperty('participantKind')
  })
})
