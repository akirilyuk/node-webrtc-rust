import { describe, expect, test } from 'vitest'

import { LocalAudioTrack, RemoteAudioTrack, RTCPeerConnection } from '../src'
import { defaultIceConfig, waitForConnection } from './helpers'

/**
 * W3C `addTrack` reuses the transceiver a remote offer created when its sender has no
 * track and has never sent. An answerer that calls `addTrack` after
 * `setRemoteDescription(offer)` must answer the offered audio m-line `sendrecv`, and
 * the offerer must receive its audio. Before the vendored webrtc patch the answer said
 * `recvonly` and the offerer never got a track.
 */

function audioDirection(sdp: string): string | undefined {
  let inAudio = false
  for (const line of sdp.split(/\r?\n/)) {
    if (line.startsWith('m=')) {
      inAudio = line.startsWith('m=audio')
      continue
    }
    if (inAudio) {
      const match = /^a=(sendrecv|sendonly|recvonly|inactive)$/.exec(line)
      if (match) return match[1]
    }
  }
  return undefined
}

describe('addTrack after setRemoteDescription(offer)', () => {
  test('answer is sendrecv and the offerer receives the answerer audio', async () => {
    const offerer = new RTCPeerConnection(defaultIceConfig)
    const answerer = new RTCPeerConnection(defaultIceConfig)
    const offerTrack = new LocalAudioTrack('offer-audio', 'offer-stream')
    const answerTrack = new LocalAudioTrack('answer-audio', 'answer-stream')

    try {
      await offerer.addTrack(offerTrack)
      const remoteAtOfferer = new Promise<RemoteAudioTrack>((resolve) => {
        offerer.ontrack = (event) => {
          if (event.track instanceof RemoteAudioTrack) resolve(event.track)
        }
      })

      await offerer.setLocalDescription(await offerer.createOffer())
      await offerer.gatheringComplete()
      expect(audioDirection(offerer.localDescription!.sdp)).toBe('sendrecv')

      await answerer.setRemoteDescription(offerer.localDescription!)
      await answerer.addTrack(answerTrack)
      expect(await answerer.getTransceivers()).toHaveLength(1)

      await answerer.setLocalDescription(await answerer.createAnswer())
      await answerer.gatheringComplete()
      expect(audioDirection(answerer.localDescription!.sdp)).toBe('sendrecv')
      await offerer.setRemoteDescription(answerer.localDescription!)

      await waitForConnection(offerer)
      await waitForConnection(answerer)

      await answerTrack.writeSample(Buffer.alloc(960), 5)
      await answerTrack.writeSample(Buffer.alloc(3840), 20)

      const remote = await remoteAtOfferer
      const pcm = await remote.readSample()
      expect(pcm.length).toBe(3840)
    } finally {
      offerer.close()
      answerer.close()
    }
  })

  test('a second addTrack of the same kind creates a new transceiver', async () => {
    const offerer = new RTCPeerConnection(defaultIceConfig)
    const answerer = new RTCPeerConnection(defaultIceConfig)
    try {
      await offerer.addTrack(new LocalAudioTrack('offer-audio', 'offer-stream'))
      await offerer.setLocalDescription(await offerer.createOffer())
      await answerer.setRemoteDescription(offerer.localDescription!)

      await answerer.addTrack(new LocalAudioTrack('answer-audio-1', 'answer-stream'))
      await answerer.addTrack(new LocalAudioTrack('answer-audio-2', 'answer-stream'))
      expect(await answerer.getTransceivers()).toHaveLength(2)
    } finally {
      offerer.close()
      answerer.close()
    }
  })

  test('addTrack before setRemoteDescription still answers sendrecv on one transceiver', async () => {
    const offerer = new RTCPeerConnection(defaultIceConfig)
    const answerer = new RTCPeerConnection(defaultIceConfig)
    try {
      await answerer.addTrack(new LocalAudioTrack('answer-audio', 'answer-stream'))
      await offerer.addTrack(new LocalAudioTrack('offer-audio', 'offer-stream'))
      await offerer.setLocalDescription(await offerer.createOffer())
      await answerer.setRemoteDescription(offerer.localDescription!)

      expect(await answerer.getTransceivers()).toHaveLength(1)
      const answer = await answerer.createAnswer()
      expect(audioDirection(answer.sdp)).toBe('sendrecv')
    } finally {
      offerer.close()
      answerer.close()
    }
  })
})
