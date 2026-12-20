import { expect, test } from 'vitest'

import { LocalAudioTrack, RTCPeerConnection } from '../src'
import { defaultIceConfig, waitForConnection } from './helpers'

/** Connects `track` to a new remote peer and counts the remote's `ontrack` events. */
async function connect(track: LocalAudioTrack) {
  const local = new RTCPeerConnection(defaultIceConfig)
  const remote = new RTCPeerConnection(defaultIceConfig)
  let tracks = 0
  remote.ontrack = () => {
    tracks += 1
  }
  await local.addTrack(track)
  await local.setLocalDescription(await local.createOffer())
  await local.gatheringComplete()
  await remote.setRemoteDescription(local.localDescription!)
  await remote.setLocalDescription(await remote.createAnswer())
  await remote.gatheringComplete()
  await local.setRemoteDescription(remote.localDescription!)
  await waitForConnection(local)
  await waitForConnection(remote)
  return { local, remote, tracks: () => tracks }
}

test('a track added to a second connection while the first is open is heard there', async () => {
  const track = new LocalAudioTrack('shared', 'shared-stream')
  const frame = Buffer.alloc(3840)
  const peers: RTCPeerConnection[] = []
  let writeError: unknown
  let writing = Promise.resolve()
  const writer = setInterval(() => {
    writing = writing
      .then(() => track.writeSample(frame, 20))
      .catch((error: unknown) => {
        writeError ??= error
      })
  }, 20)

  try {
    const first = await connect(track)
    peers.push(first.local, first.remote)
    await expect.poll(first.tracks, { timeout: 5000 }).toBe(1)

    const second = await connect(track)
    peers.push(second.local, second.remote)
    await expect.poll(second.tracks, { timeout: 5000 }).toBe(1)
    expect(writeError).toBeUndefined()
  } finally {
    clearInterval(writer)
    await writing
    for (const peer of peers) peer.close()
  }
})
