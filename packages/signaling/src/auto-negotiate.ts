import {
  RTCIceCandidate,
  RTCSessionDescription,
  type RTCIceCandidateInit,
  type RTCPeerConnectionIceEvent,
  type RTCSessionDescriptionInit,
} from '@node-webrtc-rust/sdk'

import { debugFn } from './debug'
import type { AutoNegotiateErrorContext, AutoNegotiateOptions } from './types'

const ERROR_TEXT_MAX = 200

function defaultOnError(error: unknown, context: AutoNegotiateErrorContext): void {
  const text =
    error instanceof Error ? `${error.name}: ${error.message}` : `NonError: ${String(error)}`
  const trimmed = text.length > ERROR_TEXT_MAX ? `${text.slice(0, ERROR_TEXT_MAX)}…` : text
  console.warn(`[signaling] autoNegotiate ${context} failed: ${trimmed}`)
}

/**
 * Wires a {@link RTCPeerConnection} to a {@link SignalingClient} for automatic
 * SDP and trickle ICE exchange.
 *
 * The impolite peer (`polite: false`) creates an offer when a remote peer joins.
 * The polite peer (`polite: true`) answers incoming offers and handles offer glare
 * by ignoring concurrent offers while making its own.
 *
 * @param options - Peer connection, connected signaling client, and role.
 * @returns Teardown function that removes all signaling listeners.
 */
export function autoNegotiate(options: AutoNegotiateOptions): () => void {
  const { pc, signaling, polite } = options
  const onError = options.onError ?? defaultOnError
  /** Attaches the rejection handler: remote input must never raise an unhandled rejection. */
  const guard =
    <A extends unknown[]>(context: AutoNegotiateErrorContext, fn: (...args: A) => Promise<void>) =>
    (...args: A): void => {
      let work: Promise<void>
      try {
        work = fn(...args)
      } catch (error: unknown) {
        work = Promise.reject(error)
      }
      work.catch((error: unknown) => {
        try {
          onError(error, context)
        } catch (reportError: unknown) {
          defaultOnError(reportError, context)
        }
      })
    }
  debugFn('signaling::autoNegotiate', 'start', `polite=${polite}`)
  const knownPeers = new Set<string>()
  let makingOffer = false

  const onPeerJoined = async (peerId: string) => {
    debugFn('signaling::autoNegotiate', 'onPeerJoined', `peerId=${peerId}`)
    if (peerId === signaling.peerId || knownPeers.has(peerId)) {
      return
    }
    knownPeers.add(peerId)
    wireIceToPeer(peerId)
    if (!polite) {
      makingOffer = true
      try {
        debugFn('signaling::autoNegotiate', 'createOffer', `peerId=${peerId}`)
        const offer = await pc.createOffer()
        await pc.setLocalDescription(offer)
        await pc.gatheringComplete()
        signaling.sendOffer(peerId, pc.localDescription!.toJSON())
      } finally {
        makingOffer = false
      }
    }
  }

  const wireIceToPeer = (peerId: string) => {
    pc.onicecandidate = (event: RTCPeerConnectionIceEvent) => {
      if (event.candidate) {
        signaling.sendIceCandidate(peerId, event.candidate.toJSON())
      }
    }
  }

  const onOffer = async ({ peerId, sdp }: { peerId: string; sdp: RTCSessionDescriptionInit }) => {
    debugFn('signaling::autoNegotiate', 'onOffer', `peerId=${peerId}`)
    if (!polite && makingOffer) {
      return
    }
    wireIceToPeer(peerId)
    await pc.setRemoteDescription(new RTCSessionDescription(sdp))
    const answer = await pc.createAnswer()
    await pc.setLocalDescription(answer)
    await pc.gatheringComplete()
    signaling.sendAnswer(peerId, pc.localDescription!.toJSON())
  }

  const onAnswer = async ({ peerId, sdp }: { peerId: string; sdp: RTCSessionDescriptionInit }) => {
    debugFn('signaling::autoNegotiate', 'onAnswer', `peerId=${peerId}`)
    await pc.setRemoteDescription(new RTCSessionDescription(sdp))
  }

  const onRemoteIce = async ({
    peerId,
    candidate,
  }: {
    peerId: string
    candidate: RTCIceCandidateInit
  }) => {
    debugFn('signaling::autoNegotiate', 'onRemoteIce', `peerId=${peerId}`)
    if (candidate.candidate) {
      await pc.addIceCandidate(new RTCIceCandidate(candidate))
    }
  }

  const peerJoinedListener = guard('peer-joined', onPeerJoined)
  const offerListener = guard('offer', onOffer)
  const answerListener = guard('answer', onAnswer)
  const iceListener = guard('ice-candidate', onRemoteIce)

  signaling.on('peer-joined', peerJoinedListener)
  signaling.on('offer', offerListener)
  signaling.on('answer', answerListener)
  signaling.on('ice-candidate', iceListener)

  return () => {
    debugFn('signaling::autoNegotiate', 'teardown')
    signaling.off('peer-joined', peerJoinedListener)
    signaling.off('offer', offerListener)
    signaling.off('answer', answerListener)
    signaling.off('ice-candidate', iceListener)
  }
}

export type { AutoNegotiateErrorContext, AutoNegotiateOptions } from './types'
