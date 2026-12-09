import { describe, expect, test } from 'vitest'

import { autoNegotiate, SignalingClient, SignalingServer } from '@node-webrtc-rust/signaling'

import { LocalAudioTrack, RemoteAudioTrack, RTCPeerConnection } from '../src'
import { AudioMixGraph, quatIdentity, vec3Zero } from '../src/mix'
import { defaultIceConfig, delay, waitForClosed, waitForConnection } from './helpers'
import {
  appendStereoChannels,
  assertTwoSinePanSides,
  FRAME_COUNT,
  sineStereoFrame,
  SAMPLES_PER_CHANNEL,
} from './mix-test-helpers'

// Same-process loopback: do not set WEBRTC_NAT_1TO1_IPS. That rewrite is for
// browser ↔ Node on a public NIC; in CI it left ICE in `connecting` until timeout.
// Match packages/sdk/tests/e2e.test.ts (defaultIceConfig + autoNegotiate).

interface PeerPairHandles {
  hostPc: RTCPeerConnection
  clientPc: RTCPeerConnection
  hostSig: SignalingClient
  clientSig: SignalingClient
}

/**
 * Everything a test run created. {@link connectPeerPair} registers each pair and track here
 * as soon as it exists, so a connect that throws (timeout) still leaves them to
 * {@link releaseResources}. Leaked peers kept ICE running into the next test.
 */
interface CreatedResources {
  pairs: PeerPairHandles[]
  tracks: Array<LocalAudioTrack | RemoteAudioTrack>
}

interface ConnectOptions {
  /** Bound on each `waitForConnection` (default: the helper's 20 s). */
  connectTimeoutMs?: number
  /** Puts the receiver in another room so the pair never negotiates (timeout test). */
  receiverRoom?: string
}

async function connectPeerPair(
  wsUrl: string,
  room: string,
  clientId: string,
  role: 'client-sends' | 'host-sends',
  created: CreatedResources,
  options: ConnectOptions = {},
): Promise<{
  pair: PeerPairHandles
  hostOutbound?: LocalAudioTrack
  hostInbound?: RemoteAudioTrack
  clientOutbound?: LocalAudioTrack
  clientInbound?: RemoteAudioTrack
}> {
  const hostPc = new RTCPeerConnection(defaultIceConfig)
  const clientPc = new RTCPeerConnection(defaultIceConfig)
  // Registered before anything below can throw; the signaling clients are filled in next.
  const pair = { hostPc, clientPc } as PeerPairHandles
  created.pairs.push(pair)

  let hostOutbound: LocalAudioTrack | undefined
  let clientOutbound: LocalAudioTrack | undefined
  let hostInbound: RemoteAudioTrack | undefined
  let clientInbound: RemoteAudioTrack | undefined

  const senderPc = role === 'client-sends' ? clientPc : hostPc
  const receiverPc = role === 'client-sends' ? hostPc : clientPc
  const outbound = new LocalAudioTrack(
    role === 'client-sends' ? `${clientId}-out` : `${clientId}-host-out`,
    `stream-${clientId}`,
  )
  created.tracks.push(outbound)
  await senderPc.addTrack(outbound)
  if (role === 'client-sends') {
    clientOutbound = outbound
  } else {
    hostOutbound = outbound
  }

  const receiverRoom = options.receiverRoom ?? room
  const hostSig = new SignalingClient({
    url: wsUrl,
    room: role === 'client-sends' ? receiverRoom : room,
    peerId: `host-${clientId}`,
  })
  const clientSig = new SignalingClient({
    url: wsUrl,
    room: role === 'client-sends' ? room : receiverRoom,
    peerId: clientId,
  })
  pair.hostSig = hostSig
  pair.clientSig = clientSig

  const senderSig = role === 'client-sends' ? clientSig : hostSig
  const receiverSig = role === 'client-sends' ? hostSig : clientSig
  autoNegotiate({ pc: senderPc, signaling: senderSig, polite: false })
  autoNegotiate({ pc: receiverPc, signaling: receiverSig, polite: true })

  const remoteTrackPromise = new Promise<RemoteAudioTrack>((resolve) => {
    receiverPc.ontrack = (event) => {
      if (event.track instanceof RemoteAudioTrack) {
        resolve(event.track)
      }
    }
  })

  await senderSig.connect()
  await receiverSig.connect()
  await waitForConnection(senderPc, options.connectTimeoutMs)
  await waitForConnection(receiverPc, options.connectTimeoutMs)

  await outbound.writeSample(Buffer.alloc(960), 5)
  const inbound = await remoteTrackPromise
  created.tracks.push(inbound)
  if (role === 'client-sends') {
    hostInbound = inbound
  } else {
    clientInbound = inbound
  }

  return {
    pair,
    hostOutbound,
    hostInbound,
    clientOutbound,
    clientInbound,
  }
}

function setupMixGraph(c1X: number, c3X: number): AudioMixGraph {
  const graph = new AudioMixGraph()
  for (const id of ['c1', 'c2', 'c3']) {
    graph.addInput(id)
  }
  graph.setPositionalEnabled(true)
  graph.setPose('c2', { position: vec3Zero(), orientation: quatIdentity() })
  graph.setPose('c1', {
    position: { ...vec3Zero(), x: c1X },
    orientation: quatIdentity(),
  })
  graph.setPose('c3', {
    position: { ...vec3Zero(), x: c3X },
    orientation: quatIdentity(),
  })
  graph.setListenerSources('c2', ['c1', 'c3'])
  return graph
}

async function closePeerPair(pair: PeerPairHandles): Promise<void> {
  await Promise.all([pair.hostPc.closeAsync(), pair.clientPc.closeAsync()])
  await Promise.all([waitForClosed(pair.hostPc), waitForClosed(pair.clientPc)])
  pair.hostSig?.disconnect()
  pair.clientSig?.disconnect()
}

/** Stops every created track, then closes every created pair (each pair once). */
async function releaseResources(created: CreatedResources): Promise<void> {
  for (const track of created.tracks) {
    track.stop()
  }
  for (const pair of created.pairs) {
    await closePeerPair(pair)
  }
}

async function readSampleWithTimeout(
  track: RemoteAudioTrack,
  label: string,
  timeoutMs = 30_000,
): Promise<Buffer> {
  return Promise.race([
    track.readSample(),
    delay(timeoutMs).then(() => {
      throw new Error(`readSample timeout for ${label} after ${timeoutMs}ms`)
    }),
  ])
}

async function runThreePeerPositionalMix(
  runId: string,
  c1X: number,
  c3X: number,
  expect440OnRight: boolean,
): Promise<void> {
  const server = new SignalingServer({ port: 0 })
  await server.listen(0, '127.0.0.1')
  const wsUrl = `ws://127.0.0.1:${server.port}`

  const created: CreatedResources = { pairs: [], tracks: [] }

  try {
    // Inside the try: a connect that times out still closes every peer created so far.
    const c1 = await connectPeerPair(wsUrl, `mix-three-${runId}-c1`, 'c1', 'client-sends', created)
    const c2 = await connectPeerPair(wsUrl, `mix-three-${runId}-c2`, 'c2', 'host-sends', created)
    const c3 = await connectPeerPair(wsUrl, `mix-three-${runId}-c3`, 'c3', 'client-sends', created)

    expect(c1.clientOutbound).toBeDefined()
    expect(c1.hostInbound).toBeDefined()
    expect(c2.hostOutbound).toBeDefined()
    expect(c2.clientInbound).toBeDefined()
    expect(c3.clientOutbound).toBeDefined()
    expect(c3.hostInbound).toBeDefined()

    const clientTrackC1 = c1.clientOutbound!
    const hostInboundC1 = c1.hostInbound!
    const hostOutboundC2 = c2.hostOutbound!
    const clientInboundC2 = c2.clientInbound!
    const clientTrackC3 = c3.clientOutbound!
    const hostInboundC3 = c3.hostInbound!

    const mixGraph = setupMixGraph(c1X, c3X)

    const phaseRefC1 = { value: 0 }
    const phaseRefC3 = { value: 0 }

    await clientTrackC1.writeSample(Buffer.alloc(960), 5)
    await clientTrackC3.writeSample(Buffer.alloc(960), 5)
    await hostOutboundC2.writeSample(Buffer.alloc(960), 5)

    const senders = (async () => {
      for (let i = 0; i < FRAME_COUNT + 4; i++) {
        await clientTrackC1.writeSample(sineStereoFrame(440, 10_000, phaseRefC1.value), 20)
        await clientTrackC3.writeSample(sineStereoFrame(880, 10_000, phaseRefC3.value), 20)
        phaseRefC1.value += SAMPLES_PER_CHANNEL
        phaseRefC3.value += SAMPLES_PER_CHANNEL
      }
    })()

    const left: number[] = []
    const right: number[] = []

    for (let i = 0; i < FRAME_COUNT; i++) {
      const pcm1 = await readSampleWithTimeout(hostInboundC1, 'hostInboundC1')
      const pcm3 = await readSampleWithTimeout(hostInboundC3, 'hostInboundC3')
      mixGraph.pushFrame('c1', pcm1)
      mixGraph.pushFrame('c3', pcm3)
      const mixed = mixGraph.renderOutput('c2')
      await hostOutboundC2.writeSample(mixed, 20)
      const pcm2 = await readSampleWithTimeout(clientInboundC2, 'clientInboundC2')
      appendStereoChannels(left, right, pcm2)
    }

    await senders

    assertTwoSinePanSides(Int16Array.from(left), Int16Array.from(right), expect440OnRight)
  } finally {
    await releaseResources(created)
    await server.close()
  }
}

describe('three-peer WebRTC positional mix', () => {
  test('host mixes c1+c3 over WebRTC and c2 hears 440 Hz right / 880 Hz left', async () => {
    await runThreePeerPositionalMix('right', 3, -3, true)
  }, 90_000)

  test('swapped source poses flip stereo sides over three-peer WebRTC path', async () => {
    await runThreePeerPositionalMix('swap', -3, 3, false)
  }, 90_000)

  test('a connect that times out still closes every created peer, with ICE state in the error', async () => {
    const server = new SignalingServer({ port: 0 })
    await server.listen(0, '127.0.0.1')
    const wsUrl = `ws://127.0.0.1:${server.port}`
    const created: CreatedResources = { pairs: [], tracks: [] }
    try {
      // c1 connects; c2's receiver sits in another room, so c2 never negotiates and times out.
      await connectPeerPair(wsUrl, 'mix-three-timeout-c1', 'c1', 'client-sends', created)
      const error = await connectPeerPair(
        wsUrl,
        'mix-three-timeout-c2',
        'c2',
        'host-sends',
        created,
        {
          connectTimeoutMs: 500,
          receiverRoom: 'mix-three-timeout-elsewhere',
        },
      ).then(
        () => undefined,
        (e: unknown) => e,
      )
      expect(error).toBeInstanceOf(Error)
      const message = (error as Error).message
      expect(message).toMatch(/^timed out waiting for connection \(state=new\)/)
      expect(message).toContain('iceConnectionState=new')
      expect(message).toContain('iceGatheringState=')
      expect(message).toMatch(/selectedPair=none pairs=0|pairs=unavailable/)
      expect(created.pairs).toHaveLength(2)
    } finally {
      await releaseResources(created)
      await server.close()
    }
    for (const pair of created.pairs) {
      expect(pair.hostPc.connectionState).toBe('closed')
      expect(pair.clientPc.connectionState).toBe('closed')
    }
  }, 30_000)
})
