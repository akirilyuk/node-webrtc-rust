import { randomBytes } from 'crypto'
import { EventEmitter } from 'events'

import WebSocket from 'ws'

import { createConnectionError, dispatchConnectionError } from '@node-webrtc-rust/sdk'
import { debugEvent, debugFn } from './debug'
import { PEER_KEY_PATTERN, parseSignalingMessage } from './parse-message'
import { assertSdpHasIceCredentials } from './sdp-ice-guard'
import type {
  AnswerEvent,
  IceCandidateEvent,
  OfferEvent,
  PeerJoinedInfo,
  SignalingClientOptions,
  SignalingMessage,
} from './types'

/**
 * WebSocket signaling client for a single room.
 *
 * Emits `disconnected` with the WebSocket close `(code: number, reason: string)`; listeners may ignore both.
 * Emits `peer-joined`, `offer`, `answer`, and `ice-candidate` events for use
 * with {@link autoNegotiate} or custom negotiation logic.
 */
/**
 * Closes a socket the client no longer uses. Closing a socket whose handshake is still pending makes
 * `ws` emit `error` ("WebSocket was closed before the connection was established") on the next tick;
 * with the client's listeners removed that would be an uncaught exception, so a no-op listener stays.
 */
function discardSocket(ws: WebSocket): void {
  ws.removeAllListeners()
  ws.on('error', () => {})
  ws.close()
}

export class SignalingClient extends EventEmitter {
  private ws: WebSocket | null = null
  /** This client's peer id (used as the `peerId` field in outbound messages). */
  readonly peerId: string
  /** Room this client joined. */
  readonly room: string
  private readonly url: string
  private readonly participantKind: SignalingClientOptions['participantKind']
  private readonly resume: boolean
  private readonly peerKey: string
  private readonly headers: Record<string, string> | undefined

  constructor(options: SignalingClientOptions) {
    super()
    this.url = options.url
    this.participantKind = options.participantKind
    this.resume = options.resume === true
    if (options.peerKey !== undefined && !PEER_KEY_PATTERN.test(options.peerKey)) {
      throw new TypeError('peerKey must be 16-256 characters from A-Z, a-z, 0-9, "_" and "-"')
    }
    this.peerKey = options.peerKey ?? randomBytes(32).toString('hex')
    this.headers =
      options.headers && Object.keys(options.headers).length > 0
        ? { ...options.headers }
        : undefined
    this.room = options.room
    this.peerId = options.peerId ?? randomPeerId()
  }

  private notifySocketError(error: Error, context: 'connect' | 'socket'): void {
    debugEvent('signaling::SignalingClient', 'error', `context=${context} message=${error.message}`)
    const tagged = createConnectionError(
      error.message,
      {
        subsystem: 'signaling',
        room: this.room,
        peerId: this.peerId,
        phase: context,
        url: this.url,
      },
      error,
    )
    dispatchConnectionError(tagged, { emitter: this })
  }

  private attachWebSocketHandlers(
    ws: WebSocket,
    connectHandlers?: {
      onResolved?: () => void
      onRejected?: (error: Error) => void
    },
  ): void {
    let connectPending = connectHandlers != null

    ws.once('open', () => {
      connectPending = false
      debugEvent('signaling::SignalingClient', 'connected')
      this.send({
        type: 'join',
        room: this.room,
        peerId: this.peerId,
        peerKey: this.peerKey,
        ...(this.participantKind ? { participantKind: this.participantKind } : {}),
        ...(this.resume ? { resume: true as const } : {}),
      })
      this.emit('connected')
      connectHandlers?.onResolved?.()
    })
    ws.on('error', (error) => {
      const err = error instanceof Error ? error : new Error(String(error))
      this.notifySocketError(err, connectPending ? 'connect' : 'socket')
      if (connectPending) {
        connectPending = false
        connectHandlers?.onRejected?.(err)
      }
    })
    ws.on('message', (raw) => this.handleMessage(raw.toString()))
    ws.on('close', (code: number, reason: Buffer) => {
      debugEvent('signaling::SignalingClient', 'disconnected')
      this.emit('disconnected', code, reason.toString())
    })
  }

  /** Opens the WebSocket and sends a `join` message for {@link room}. */
  connect(): Promise<void> {
    debugFn('signaling::SignalingClient', 'connect', `url=${this.url}, room=${this.room}`)
    if (this.ws && this.ws.readyState === WebSocket.OPEN) {
      return Promise.resolve()
    }

    if (this.ws) {
      discardSocket(this.ws)
      this.ws = null
    }

    return new Promise((resolve, reject) => {
      const ws = this.headers
        ? new WebSocket(this.url, { headers: this.headers })
        : new WebSocket(this.url)
      this.ws = ws
      this.attachWebSocketHandlers(ws, {
        onResolved: resolve,
        onRejected: reject,
      })
    })
  }

  /** Closes the WebSocket connection. */
  disconnect(): void {
    debugFn('signaling::SignalingClient', 'disconnect')
    if (this.ws) {
      discardSocket(this.ws)
      this.ws = null
    }
  }

  /** Sends an SDP offer to a specific peer in the room. */
  sendOffer(targetPeerId: string, sdp: OfferEvent['sdp']): void {
    const meta = assertSdpHasIceCredentials(sdp?.sdp, 'offer')
    debugFn(
      'signaling::SignalingClient',
      'sendOffer',
      `targetPeerId=${targetPeerId} sdp_len=${meta.sdpLen} ice_ufrag=${meta.hasIceUfrag}`,
    )
    this.send({
      type: 'offer',
      room: this.room,
      peerId: this.peerId,
      targetPeerId,
      sdp,
    })
  }

  /** Sends an SDP answer to a specific peer in the room. */
  sendAnswer(targetPeerId: string, sdp: AnswerEvent['sdp']): void {
    const meta = assertSdpHasIceCredentials(sdp?.sdp, 'answer')
    debugFn(
      'signaling::SignalingClient',
      'sendAnswer',
      `targetPeerId=${targetPeerId} sdp_len=${meta.sdpLen} ice_ufrag=${meta.hasIceUfrag}`,
    )
    this.send({
      type: 'answer',
      room: this.room,
      peerId: this.peerId,
      targetPeerId,
      sdp,
    })
  }

  /** Sends a trickle ICE candidate to a specific peer in the room. */
  sendIceCandidate(targetPeerId: string, candidate: IceCandidateEvent['candidate']): void {
    debugFn('signaling::SignalingClient', 'sendIceCandidate', `targetPeerId=${targetPeerId}`)
    this.send({
      type: 'ice-candidate',
      room: this.room,
      peerId: this.peerId,
      targetPeerId,
      candidate,
    })
  }

  private handleMessage(raw: string): void {
    const message = parseSignalingMessage(raw)
    if (!message) {
      return
    }

    debugEvent('signaling::SignalingClient', 'message', `type=${message.type}`)

    switch (message.type) {
      case 'peer-joined':
        this.emit('peer-joined', message.peerId, {
          ...(message.participantKind ? { participantKind: message.participantKind } : {}),
          ...(message.resume === true ? { resume: true } : {}),
          ...(message.peerKeyVerified === true ? { peerKeyVerified: true } : {}),
        } satisfies PeerJoinedInfo)
        break
      case 'peer-left':
        this.emit('peer-left', message.peerId)
        break
      case 'offer':
        this.emit('offer', { peerId: message.peerId, sdp: message.sdp } satisfies OfferEvent)
        break
      case 'answer':
        this.emit('answer', { peerId: message.peerId, sdp: message.sdp } satisfies AnswerEvent)
        break
      case 'ice-candidate':
        this.emit('ice-candidate', {
          peerId: message.peerId,
          candidate: message.candidate,
        } satisfies IceCandidateEvent)
        break
      default:
        break
    }
  }

  private send(message: SignalingMessage): void {
    debugFn('signaling::SignalingClient', 'send', `type=${message.type}`)
    if (this.ws?.readyState === WebSocket.OPEN) {
      this.ws.send(JSON.stringify(message))
    }
  }
}

function randomPeerId(): string {
  return `peer-${Math.random().toString(36).slice(2, 10)}`
}

export type { SignalingClientOptions } from './types'
