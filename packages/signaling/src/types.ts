import type { IncomingMessage, Server as HttpServer } from 'http'

import type {
  RTCIceCandidateInit,
  RTCPeerConnection,
  RTCSessionDescriptionInit,
} from '@node-webrtc-rust/sdk'

import type { SignalingClient } from './client'

/** Options for {@link SignalingServer}. */
export interface SignalingServerOptions {
  /** Preferred listen port when using the built-in HTTP server. */
  port?: number
  /** Attach to an existing HTTP server instead of creating one. */
  server?: HttpServer
  /** WebSocket path when using a custom HTTP server. */
  path?: string
  /** WebSocket ping interval; set to 0 to disable liveness checks. */
  pingIntervalMs?: number
  /**
   * Upper bound for `close()`: clients still open after this are terminated and the HTTP server's
   * remaining connections are closed with `httpServer.closeAllConnections()`. In attached mode
   * (`server` option) this also drops the caller's other in-flight HTTP requests on that server.
   * Default 2000.
   */
  closeTimeoutMs?: number
  /**
   * Largest accepted WebSocket message in bytes. A larger message closes that connection with
   * code 1009. Default 262144 (256 KiB). Applies in every mode (own server, attached server).
   */
  maxPayloadBytes?: number
  /**
   * Per-connection token bucket counted on every received message before parsing: `burst`
   * messages at once, refilled at `perSecond`. An empty bucket closes that connection with
   * code 1008 (`rate limit`). Default `{ burst: 200, perSecond: 50 }`; `false` disables it.
   */
  rateLimit?: { burst: number; perSecond: number } | false
  /**
   * Called for each WebSocket upgrade on the signaling path before the handshake, in both modes
   * (own server and attached server). Returning `true` accepts the upgrade; `false`, any other
   * value or a throw answers HTTP 403 and the connection never opens. Default: accept every
   * upgrade.
   */
  verifyUpgrade?: (request: IncomingMessage) => boolean
  /**
   * When `true`, `offer`, `answer` and `ice-candidate` messages are forwarded only from a socket
   * whose `join` for that room is still current, and their `peerId` is set to that joined id;
   * other messages are dropped. Default `false` (forward as received).
   */
  requireJoinedSender?: boolean
  /**
   * When `true`, the first join of a peer id that carries a `peerKey` binds the id to that key for
   * the room's lifetime; a later join of that id without the same key is closed with 1008 and the
   * existing peer is kept. Joins without a key behave as before. A join that repeats the recorded
   * key is announced with {@link PeerJoinedInfo.peerKeyVerified}. Default `false`.
   */
  protectPeerIds?: boolean
}

/** Options for {@link SignalingClient}. */
export interface SignalingClientOptions {
  /** WebSocket URL, e.g. `ws://localhost:8080`. */
  url: string
  /** Room name; peers in the same room can exchange SDP/ICE. */
  room: string
  /** Stable peer id; a random id is generated when omitted. */
  peerId?: string
  /** Sent as the `join` frame's `participantKind` (omitted when unset; the server assumes `"browser"`). */
  participantKind?: ParticipantKind
  /**
   * Sent as `resume: true` on the `join` frame: this join re-attaches signaling to a peer
   * connection that is still up (signaling-only drop), so the far side may keep it instead of
   * re-offering. Omit for a join with a new peer connection.
   */
  resume?: boolean
  /**
   * Key sent on every `join`. Default: a random value made once per client instance. Pass your own
   * to rejoin the same peer id from a new instance. Must be 16-256 characters from `A-Z`, `a-z`,
   * `0-9`, `_` and `-`; the constructor throws a `TypeError` otherwise.
   */
  peerKey?: string
  /**
   * Extra HTTP headers sent on the WebSocket upgrade request (Node only). They are not included
   * in connection error metadata.
   */
  headers?: Record<string, string>
}

/** Second argument of the client `peer-joined` event (fields the server announced for that peer). */
export type PeerJoinedInfo = {
  /** The joined peer's validated kind; absent from older servers. */
  participantKind?: ParticipantKind
  /** True only when the joined peer sent `resume: true` on its `join` frame. */
  resume?: boolean
  /**
   * True only when this join carried the `peerKey` that the server had already recorded for the peer
   * id in this room, so it comes from the same client as the earlier join. Absent for a first join,
   * a join without a key, a server without `protectPeerIds` and older servers.
   */
  peerKeyVerified?: boolean
}

/** Arguments for {@link autoNegotiate}. */
export interface AutoNegotiateOptions {
  /** Local peer connection to negotiate. */
  pc: RTCPeerConnection
  /** Connected signaling client in the same room as the remote peer. */
  signaling: SignalingClient
  /**
   * When `true`, this peer yields on offer glare (waits for the remote offer).
   * When `false`, this peer creates the initial offer when a remote peer joins.
   */
  polite: boolean
  /**
   * Called when handling remote input fails: the peer connection refused an offer, answer or ICE
   * candidate (for example malformed SDP from another room member), or creating the offer for a
   * newly joined peer failed. Negotiation goes on with the next message.
   *
   * Default: one `console.warn` line with the context and the error name and message only.
   */
  onError?: (error: unknown, context: AutoNegotiateErrorContext) => void
}

/** Which remote input {@link AutoNegotiateOptions.onError} reports on. */
export type AutoNegotiateErrorContext = 'peer-joined' | 'offer' | 'answer' | 'ice-candidate'

/**
 * Kind of participant behind a `join`. Only `"browser"` and `"phone"` exist; any other value on the
 * wire is treated as absent.
 */
export type ParticipantKind = 'browser' | 'phone'

/** Payload of the {@link SignalingServer} `join` event. */
export type JoinEvent = {
  room: string
  peerId: string
  /** `"browser"` unless the join frame carried a valid `participantKind`. */
  participantKind: ParticipantKind
}

/** Wire protocol messages exchanged over the signaling WebSocket. */
export type SignalingMessage =
  | {
      type: 'join'
      room: string
      peerId: string
      participantKind?: ParticipantKind
      /** Optional; only `true` is kept by the validator (anything else is treated as absent). */
      resume?: true
      /**
       * Secret the joining client chose for this peer id. Servers with `protectPeerIds` require it
       * on later joins of the same id. Never forwarded.
       */
      peerKey?: string
    }
  | {
      type: 'offer'
      room: string
      peerId: string
      targetPeerId: string
      sdp: RTCSessionDescriptionInit
    }
  | {
      type: 'answer'
      room: string
      peerId: string
      targetPeerId: string
      sdp: RTCSessionDescriptionInit
    }
  | {
      type: 'ice-candidate'
      room: string
      peerId: string
      targetPeerId: string
      candidate: RTCIceCandidateInit
    }
  | {
      type: 'peer-joined'
      peerId: string
      participantKind?: ParticipantKind
      resume?: true
      /** Set by the server's own key check, see {@link PeerJoinedInfo.peerKeyVerified}. */
      peerKeyVerified?: true
    }
  | { type: 'peer-left'; peerId: string }

/** Payload for the `offer` client event. */
export type OfferEvent = { peerId: string; sdp: RTCSessionDescriptionInit }
/** Payload for the `answer` client event. */
export type AnswerEvent = { peerId: string; sdp: RTCSessionDescriptionInit }
/** Payload for the `ice-candidate` client event. */
export type IceCandidateEvent = { peerId: string; candidate: RTCIceCandidateInit }
