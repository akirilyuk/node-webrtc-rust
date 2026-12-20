import { describe, expect, test } from 'vitest'

import { RTCPeerConnection, type RTCSessionDescription } from '../src'
import { describeIceState, waitForConnection, waitForMessage, waitForOpen } from './helpers'
import {
  startTcpDelayProxy,
  startUdpDelayProxy,
  type DelayProxy,
  type DelayProxyOptions,
} from './turn-delay-proxy'

const turnAvailable = process.env.TURN_AVAILABLE === '1'
const turnHost = process.env.TURN_URL ?? 'turn:localhost:3478'

const turnConfig = {
  iceServers: [
    {
      urls: turnHost,
      username: 'testuser',
      credential: 'testpass',
    },
  ],
  iceTransportPolicy: 'relay' as const,
}

/**
 * Host and port of the TURN server behind the delay proxies (the same one `turnHost` names).
 * Only `turn:host[:port][?query]` is supported; anything else throws instead of silently
 * pointing the proxy at the default server.
 */
function upstreamOf(url: string): { upstreamHost: string; upstreamPort: number } {
  const match = /^turn:([^:?/[\]]+)(?::(\d+))?(?:\?.*)?$/.exec(url)
  if (!match) throw new Error(`TURN_URL not supported by the delay proxy: ${url}`)
  const host = match[1]
  return {
    upstreamHost: host === 'localhost' ? '127.0.0.1' : host,
    upstreamPort: Number(match[2] ?? 3478),
  }
}

/**
 * Rejects with `describeState()` text when `work` has not settled after `ms`. Vitest fails a
 * test at its timeout but does not stop its body, so a test that must clean up in `finally`
 * needs its own deadline shorter than the test timeout.
 */
async function withDeadline<T>(
  work: Promise<T>,
  ms: number,
  describeState: () => Promise<string>,
): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | undefined
  const deadline = new Promise<never>((_, reject) => {
    timer = setTimeout(() => {
      void describeState().then(
        (state) => reject(new Error(`no relay connection within ${ms} ms: ${state}`)),
        reject,
      )
    }, ms)
  })
  try {
    return await Promise.race([work, deadline])
  } finally {
    clearTimeout(timer)
  }
}

/** A relay-only configuration whose only ICE server is `url`: no other path to the TURN server. */
function relayConfigFor(url: string) {
  return {
    iceServers: [{ urls: url, username: 'testuser', credential: 'testpass' }],
    iceTransportPolicy: 'relay' as const,
  }
}

function assertSdpReady(desc: RTCSessionDescription, label: string): void {
  if (!desc.sdp.includes('ice-ufrag')) {
    throw new Error(`${label} SDP missing ice-ufrag (len=${desc.sdp.length})`)
  }
}

async function exchangeSdp(pc1: RTCPeerConnection, pc2: RTCPeerConnection): Promise<void> {
  const dc1 = pc1.createDataChannel('turn-test')

  const offer = await pc1.createOffer()
  await pc1.setLocalDescription(offer)
  await pc1.gatheringComplete()

  const localOffer = pc1.localDescription!
  assertSdpReady(localOffer, 'offer')
  await pc2.setRemoteDescription(localOffer)
  const answer = await pc2.createAnswer()
  await pc2.setLocalDescription(answer)
  await pc2.gatheringComplete()

  const localAnswer = pc2.localDescription!
  assertSdpReady(localAnswer, 'answer')
  await pc1.setRemoteDescription(localAnswer)

  const dc2Promise = new Promise<typeof dc1>((resolve) => {
    pc2.ondatachannel = (event) => resolve(event.channel)
  })

  const dc2 = await dc2Promise
  await waitForOpen(dc1)
  await waitForOpen(dc2)
  await waitForConnection(pc1)
  await waitForConnection(pc2)

  dc1.send('turn relay works')
  const message = await waitForMessage(dc2)
  expect(message.data).toBe('turn relay works')
}

type Row = Record<string, unknown>

/**
 * The local candidate of the selected pair (nominated and succeeded), read from `getStats()`.
 * Uses the `candidate-pair` fields `nominated`, `state` and `localCandidateId`, and the
 * `local-candidate` fields `candidateType` and `relayProtocol` (how a relay candidate reaches its
 * TURN server: `udp`, `tcp` or `tls`; absent for other candidates).
 */
async function selectedLocalCandidate(pc: RTCPeerConnection): Promise<Row> {
  const report = await pc.getStats()
  for (const stat of report.values()) {
    const pair = stat as Row
    if (pair.type !== 'candidate-pair' || pair.nominated !== true || pair.state !== 'succeeded') {
      continue
    }
    const local = report.get(String(pair.localCandidateId)) as Row | undefined
    if (local) return local
  }
  throw new Error('no selected candidate pair in getStats()')
}

describe.skipIf(!turnAvailable)('TURN relay integration', () => {
  test('peers connect via TURN relay and exchange DataChannel messages', async () => {
    const pc1 = new RTCPeerConnection(turnConfig)
    const pc2 = new RTCPeerConnection(turnConfig)

    try {
      await exchangeSdp(pc1, pc2)
      // The server is reached over the transport its URL names (UDP unless it says `transport=tcp`).
      const transport = turnHost.includes('transport=tcp') ? 'tcp' : 'udp'
      for (const pc of [pc1, pc2]) {
        const local = await selectedLocalCandidate(pc)
        expect(local.candidateType).toBe('relay')
        expect(local.relayProtocol).toBe(transport)
      }
    } finally {
      pc1.close()
      pc2.close()
    }
  })
})

/**
 * The same relay-only connection with the TURN server behind a proxy that delays everything the
 * server sends by `delayMs`, over UDP and over TCP. The selected pair must be a relay, and the
 * proxy's byte counters are the proof of which transport carried the traffic: the configuration holds one URL, the proxy, so a client
 * that fell back to another path would leave the counters at 0 and the test would fail.
 */
describe.skipIf(!turnAvailable)('TURN relay through a delaying proxy', () => {
  const cases: Array<{ transport: 'udp' | 'tcp'; delayMs: number }> = [
    { transport: 'tcp', delayMs: 0 },
    { transport: 'udp', delayMs: 150 },
    { transport: 'tcp', delayMs: 150 },
    { transport: 'udp', delayMs: 300 },
    { transport: 'tcp', delayMs: 300 },
  ]

  test.each(cases)(
    'connects and exchanges data over $transport with a $delayMs ms server delay',
    async ({ transport, delayMs }) => {
      const options: DelayProxyOptions = { ...upstreamOf(turnHost), delayMs }
      const proxy: DelayProxy =
        transport === 'tcp' ? await startTcpDelayProxy(options) : await startUdpDelayProxy(options)
      const url =
        transport === 'tcp'
          ? `turn:127.0.0.1:${proxy.port}?transport=tcp`
          : `turn:127.0.0.1:${proxy.port}`
      let pc1: RTCPeerConnection | undefined
      let pc2: RTCPeerConnection | undefined

      try {
        pc1 = new RTCPeerConnection(relayConfigFor(url))
        pc2 = new RTCPeerConnection(relayConfigFor(url))
        const [a, b] = [pc1, pc2]
        await withDeadline(exchangeSdp(a, b), 25_000, async () =>
          (await Promise.all([describeIceState(a), describeIceState(b)])).join(' | '),
        )

        for (const pc of [a, b]) {
          const local = await selectedLocalCandidate(pc)
          expect(local.candidateType).toBe('relay')
          expect(local.relayProtocol).toBe(transport)
        }
        expect(proxy.bytesToServer()).toBeGreaterThan(0)
        expect(proxy.bytesToClient()).toBeGreaterThan(0)
      } finally {
        pc1?.close()
        pc2?.close()
        await proxy.close()
      }
    },
    30_000,
  )
})

describe('TURN test helpers', () => {
  test('withDeadline rejects with the state when the work never settles', async () => {
    await expect(
      withDeadline(new Promise(() => {}), 20, async () => 'ice=checking'),
    ).rejects.toThrow(/ice=checking/)
  })

  test('upstreamOf parses the TURN url', () => {
    expect(upstreamOf('turn:localhost:3478')).toEqual({
      upstreamHost: '127.0.0.1',
      upstreamPort: 3478,
    })
    expect(upstreamOf('turn:turn.example.com')).toEqual({
      upstreamHost: 'turn.example.com',
      upstreamPort: 3478,
    })
    expect(() => upstreamOf('turns:h:5349')).toThrow(/not supported/)
    expect(() => upstreamOf('turn:[::1]:3478')).toThrow(/not supported/)
  })
})
