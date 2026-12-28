import { timingSafeEqual } from 'crypto'
import { EventEmitter } from 'events'
import { createServer, type IncomingMessage, type Server as HttpServer } from 'http'

import { WebSocket, WebSocketServer } from 'ws'

import { debugEvent, debugFn } from './debug'
import { validateSignalingMessage } from './parse-message'
import {
  MessageRateLimiter,
  SIGNALING_RATE_BURST,
  SIGNALING_RATE_PER_SEC,
} from './message-rate-limiter'
import {
  REJECT_LOG_LIMIT_REACHED_LINE,
  REJECT_LOG_WINDOW_MS,
  RejectLogLimiter,
} from './reject-log-limiter'
import type { JoinEvent, ParticipantKind, SignalingMessage, SignalingServerOptions } from './types'

/** Default cap for one WebSocket message (256 KiB). */
export const SIGNALING_MAX_PAYLOAD_BYTES = 256 * 1024

interface Peer {
  id: string
  room: string
  socket: WebSocket
  kind: ParticipantKind
}

/**
 * Minimal room-based WebSocket signaling server for SDP and ICE relay.
 *
 * Peers join a named room, receive `peer-joined` notifications, and exchange
 * targeted `offer`, `answer`, and `ice-candidate` messages.
 *
 * Emits `join` ({@link JoinEvent}: room, peerId, `participantKind`) after each join. `participantKind`
 * comes from the optional `participantKind` field of the `join` frame (`"browser"` or `"phone"`,
 * default `"browser"`); it is only trustworthy behind a gateway that overwrites it.
 *
 * Every message is shape-validated and malformed ones are ignored. Each message is capped at
 * `maxPayloadBytes` (default 256 KiB; larger closes the connection with 1009) and each connection
 * is limited by a token bucket, `rateLimit` (default burst 200, 50/s; over it closes with 1008).
 */
export class SignalingServer extends EventEmitter {
  private readonly wss: WebSocketServer
  private readonly attachedServer?: HttpServer
  private readonly rooms = new Map<string, Map<string, Peer>>()
  private httpServer: HttpServer | null = null
  private listeningPort = 0
  private readonly pingIntervalMs: number
  private readonly closeTimeoutMs: number
  private pingTimer: NodeJS.Timeout | null = null
  private readonly rejectLog = new RejectLogLimiter()
  private readonly rateLimit: { burst: number; perSecond: number } | false
  private readonly requireJoinedSender: boolean
  private readonly protectPeerIds: boolean
  /** room -> peer id -> key recorded from that id's first keyed join. */
  private readonly peerKeys = new Map<string, Map<string, string>>()

  /** @param options - Optional HTTP server attachment or WebSocket path. */
  constructor(options: SignalingServerOptions = {}) {
    super()
    this.attachedServer = options.server
    this.pingIntervalMs = options.pingIntervalMs ?? 5_000
    this.closeTimeoutMs = Math.max(0, options.closeTimeoutMs ?? 2_000)
    this.rateLimit =
      options.rateLimit === false
        ? false
        : (options.rateLimit ?? { burst: SIGNALING_RATE_BURST, perSecond: SIGNALING_RATE_PER_SEC })
    const maxPayload = options.maxPayloadBytes ?? SIGNALING_MAX_PAYLOAD_BYTES
    this.requireJoinedSender = options.requireJoinedSender === true
    this.protectPeerIds = options.protectPeerIds === true
    const verify = options.verifyUpgrade
    const verifyClient = verify
      ? (
          info: { req: IncomingMessage },
          done: (ok: boolean, code?: number, message?: string) => void,
        ): void => {
          let ok = false
          try {
            ok = verify(info.req) === true
          } catch {
            ok = false
          }
          if (ok) done(true)
          else done(false, 403, 'Forbidden')
        }
      : undefined
    this.wss = options.server
      ? new WebSocketServer({
          server: options.server,
          path: options.path,
          maxPayload,
          ...(verifyClient ? { verifyClient } : {}),
        })
      : new WebSocketServer({
          noServer: true,
          maxPayload,
          ...(verifyClient ? { verifyClient } : {}),
        })
  }

  /**
   * The participant kind a peer announced in its `join` frame (`"browser"` when absent or invalid),
   * or `undefined` when the peer is not in the room. The value is only trustworthy behind a
   * gateway that overwrites it from verified credentials (the VoiceThere signaling-gateway does);
   * a directly exposed server returns whatever the client sent.
   */
  getParticipantKind(room: string, peerId: string): ParticipantKind | undefined {
    return this.rooms.get(room)?.get(peerId)?.kind
  }

  /** Port the HTTP server is listening on after {@link listen}. */
  get port(): number {
    return this.listeningPort
  }

  /**
   * Starts the HTTP server and WebSocket upgrade handler.
   * @param port - Port to bind; use `0` for an ephemeral port.
   * @param host - Optional interface to bind (for example `'127.0.0.1'`). When omitted the server
   *   binds the wildcard address. Loopback-only callers (tests) should pass `'127.0.0.1'` so another
   *   server bound to the same port on `127.0.0.1` cannot take over their connections.
   */
  listen(port = 8080, host?: string): Promise<void> {
    debugFn('signaling::SignalingServer', 'listen', `port=${port} host=${host ?? '*'}`)
    if (this.httpServer) {
      return Promise.resolve()
    }

    if (this.attachedServer) {
      const httpServer = this.attachedServer
      this.httpServer = httpServer
      return new Promise((resolve, reject) => {
        this.wss.on('connection', (socket, req) => this.handleConnection(socket, req))
        this.startPingTimer()

        const onListening = () => {
          const address = httpServer.address()
          this.listeningPort = typeof address === 'object' && address ? address.port : port
          resolve()
        }

        if (httpServer.listening) {
          onListening()
          return
        }

        if (host === undefined) {
          httpServer.listen(port, onListening)
        } else {
          httpServer.listen(port, host, onListening)
        }
        httpServer.on('error', reject)
      })
    }

    return new Promise((resolve, reject) => {
      this.httpServer = createServer()
      this.httpServer.on('upgrade', (request, socket, head) => {
        this.wss.handleUpgrade(request, socket, head, (ws) => {
          this.wss.emit('connection', ws, request)
        })
      })
      const onListening = () => {
        const address = this.httpServer?.address()
        this.listeningPort = typeof address === 'object' && address ? address.port : port
        this.wss.on('connection', (socket, req) => this.handleConnection(socket, req))
        this.startPingTimer()
        resolve()
      }
      if (host === undefined) {
        this.httpServer.listen(port, onListening)
      } else {
        this.httpServer.listen(port, host, onListening)
      }
      this.httpServer.on('error', reject)
    })
  }

  /**
   * Closes every client socket (joined or not) and the underlying HTTP/WebSocket servers.
   * Resolves within `closeTimeoutMs` plus a short grace: sockets still open after the bound are
   * terminated and `httpServer.closeAllConnections()` is called. In attached mode this also drops
   * the caller's other in-flight HTTP requests on that server.
   */
  close(): Promise<void> {
    debugFn('signaling::SignalingServer', 'close')
    this.stopPingTimer()
    for (const socket of this.wss.clients) {
      try {
        socket.close(1001, 'server shutting down')
      } catch {
        // best-effort: the terminate fallback below covers it
      }
    }
    this.rooms.clear()
    this.peerKeys.clear()

    const httpServer = this.httpServer
    const forceTimer = setTimeout(() => {
      for (const socket of this.wss.clients) {
        socket.terminate()
      }
      httpServer?.closeAllConnections?.()
    }, this.closeTimeoutMs)
    forceTimer.unref()

    return new Promise((resolve, reject) => {
      this.wss.close((error) => {
        if (error) {
          clearTimeout(forceTimer)
          reject(error)
          return
        }
        if (this.httpServer) {
          this.httpServer.close(() => {
            clearTimeout(forceTimer)
            resolve()
          })
          this.httpServer = null
        } else {
          clearTimeout(forceTimer)
          resolve()
        }
      })
    })
  }

  private handleConnection(socket: WebSocket, req?: IncomingMessage): void {
    // Never X-Forwarded-For: it is client-controlled and would let a flood pick its own key.
    const sourceIp = req?.socket?.remoteAddress ?? 'unknown'

    // ws emits 'error' for protocol violations (oversize message, bad frame). Without a listener
    // it is thrown as an uncaught exception and exits the process; ws closes the socket itself.
    socket.on('error', (error) => {
      debugEvent('signaling::SignalingServer', 'socket-error', error.message)
      this.logLimited(
        sourceIp,
        (suppressed) =>
          `[signaling] socket error from ${sourceIp}: ${error.message}${suppressedNote(suppressed)}`,
        undefined,
        'warn',
      )
    })
    debugEvent('signaling::SignalingServer', 'connection')
    let peer: Peer | null = null
    // room -> peer id this socket most recently joined as.
    const joins = new Map<string, string>()

    const trackedSocket = socket as WebSocket & { isAlive?: boolean }
    trackedSocket.isAlive = true
    socket.on('pong', () => {
      trackedSocket.isAlive = true
    })

    const bucket = this.rateLimit
      ? new MessageRateLimiter(this.rateLimit.burst, this.rateLimit.perSecond)
      : null
    let rateLimited = false

    socket.on('message', (raw) => {
      if (rateLimited) return
      // Counted before parsing: valid and malformed messages cost the same.
      if (bucket && !bucket.take()) {
        rateLimited = true
        this.logLimited(
          sourceIp,
          (suppressed) =>
            `[signaling] message rate limit exceeded from ${sourceIp}; closing socket${suppressedNote(suppressed)}`,
          undefined,
          'warn',
        )
        try {
          socket.close(1008, 'rate limit')
        } catch {
          socket.terminate()
        }
        return
      }
      try {
        this.handleMessage(
          socket,
          sourceIp,
          raw.toString(),
          (next) => {
            peer = next
            joins.set(next.room, next.id)
          },
          joins,
        )
      } catch (error) {
        // Never let a handler error escape the ws listener: it would exit the process.
        this.logLimited(
          sourceIp,
          (suppressed) =>
            `[signaling] message handler failed from ${sourceIp}; closing socket${suppressedNote(suppressed)}`,
          error,
          'error',
        )
        try {
          socket.close(1011, 'internal error')
        } catch {
          socket.terminate()
        }
      }
    })

    socket.on('close', () => {
      if (!peer) return
      debugEvent('signaling::SignalingServer', 'disconnect', `peerId=${peer.id}`)
      if (peer.id.startsWith('client-')) {
        logSignalingRoom('disconnect', { room: peer.room, peerId: peer.id })
      }
      const room = this.rooms.get(peer.room)
      // A rejoin with the same peerId replaces this socket's entry and closes this
      // socket. Its close must not evict the replacement or announce peer-left.
      if (room?.get(peer.id)?.socket !== socket) return
      room.delete(peer.id)
      if (room.size === 0) {
        this.rooms.delete(peer.room)
        this.peerKeys.delete(peer.room)
      }
      this.broadcast(peer.room, { type: 'peer-left', peerId: peer.id }, peer.id)
    })
  }

  private handleMessage(
    socket: WebSocket,
    sourceIp: string,
    raw: string,
    setPeer: (peer: Peer) => void,
    joins: ReadonlyMap<string, string>,
  ): void {
    const result = validateSignalingMessage(raw)
    if (!('message' in result)) {
      debugEvent(
        'signaling::SignalingServer',
        'message',
        `ignored malformed message: ${result.reason}`,
      )
      this.logLimited(
        sourceIp,
        (suppressed) =>
          `[signaling] ignored malformed message from ${sourceIp}: ${result.reason} ` +
          `(further rejects from this IP are suppressed for ${REJECT_LOG_WINDOW_MS / 60_000} min)${suppressedNote(suppressed)}`,
        undefined,
        'warn',
      )
      return
    }
    const message = result.message

    debugEvent('signaling::SignalingServer', 'message', `type=${message.type}`)

    switch (message.type) {
      case 'join': {
        const admission = this.protectPeerIds
          ? this.admitJoin(socket, sourceIp, message)
          : 'unverified'
        if (admission === 'refused') return
        const kind: ParticipantKind = message.participantKind === 'phone' ? 'phone' : 'browser'
        const peer: Peer = { id: message.peerId, room: message.room, socket, kind }
        setPeer(peer)
        let room = this.rooms.get(message.room)
        if (!room) {
          room = new Map()
          this.rooms.set(message.room, room)
        }
        const peersBeforeJoin = room.size
        const existing = room.get(message.peerId)
        if (existing && existing.socket !== socket) {
          // Replace stale socket (tab refresh / reconnect with same peerId).
          existing.socket.close()
          room.delete(message.peerId)
        }
        let peerJoinedNotifies = 0
        for (const other of room.values()) {
          if (other.id !== message.peerId) {
            send(other.socket, {
              type: 'peer-joined',
              peerId: message.peerId,
              participantKind: kind,
              ...(message.resume === true ? { resume: true as const } : {}),
              // Only this server's own key check sets it, never a field of the join.
              ...(admission === 'key-matched' ? { peerKeyVerified: true as const } : {}),
            })
            // Present peers are listed without `peerKeyVerified`: they are not joining now.
            send(socket, { type: 'peer-joined', peerId: other.id, participantKind: other.kind })
            peerJoinedNotifies += 2
          }
        }
        room.set(message.peerId, peer)
        if (message.peerId.startsWith('client-')) {
          logSignalingRoom('join', {
            room: message.room,
            peerId: message.peerId,
            peersBeforeJoin,
            peersAfterJoin: room.size,
            peerJoinedNotifies,
            replacedStaleSocket: existing != null && existing.socket !== socket,
          })
        }
        const joinEvent: JoinEvent = {
          room: message.room,
          peerId: message.peerId,
          participantKind: kind,
        }
        this.emit('join', joinEvent)
        break
      }
      case 'offer':
      case 'answer':
      case 'ice-candidate': {
        if (!this.requireJoinedSender) {
          this.forward(message.room, message.targetPeerId, message)
          break
        }
        const joinedId = joins.get(message.room)
        if (
          joinedId === undefined ||
          this.rooms.get(message.room)?.get(joinedId)?.socket !== socket
        ) {
          this.logLimited(
            sourceIp,
            (suppressed) =>
              `[signaling] dropped ${message.type} from a socket not joined to that room from ${sourceIp}${suppressedNote(suppressed)}`,
            undefined,
            'warn',
          )
          break
        }
        this.forward(message.room, message.targetPeerId, { ...message, peerId: joinedId })
        break
      }
      default:
        break
    }
  }

  /**
   * Checks a join against the key recorded for its peer id and records a first key.
   * `key-matched`: the join carried the key that was already recorded. `unverified`: admitted
   * without such a match (no key, or the first one). `refused`: the socket was closed and nothing
   * else changed.
   */
  private admitJoin(
    socket: WebSocket,
    sourceIp: string,
    message: { room: string; peerId: string; peerKey?: string },
  ): 'key-matched' | 'unverified' | 'refused' {
    const keys = this.peerKeys.get(message.room)
    const recorded = keys?.get(message.peerId)
    if (recorded !== undefined) {
      if (message.peerKey !== undefined && keysEqual(recorded, message.peerKey)) {
        return 'key-matched'
      }
      this.logLimited(
        sourceIp,
        (suppressed) =>
          `[signaling] refused join for a peer id bound to another key from ${sourceIp}${suppressedNote(suppressed)}`,
        undefined,
        'warn',
      )
      socket.close(1008, 'peer id in use')
      return 'refused'
    }
    if (message.peerKey === undefined) return 'unverified'
    if (keys !== undefined && keys.size >= MAX_KEYED_PEERS_PER_ROOM) {
      this.logLimited(
        sourceIp,
        (suppressed) =>
          `[signaling] refused join: too many keyed peer ids in a room from ${sourceIp}${suppressedNote(suppressed)}`,
        undefined,
        'warn',
      )
      socket.close(1008, 'too many peers')
      return 'refused'
    }
    if (keys === undefined) {
      this.peerKeys.set(message.room, new Map([[message.peerId, message.peerKey]]))
    } else {
      keys.set(message.peerId, message.peerKey)
    }
    return 'unverified'
  }

  private logLimited(
    key: string,
    line: (suppressed: number) => string,
    error: unknown,
    level: 'warn' | 'error',
  ): void {
    const decision = this.rejectLog.check(key)
    if (decision.action === 'skip') return
    const log = level === 'warn' ? console.warn : console.error
    if (decision.action === 'global') {
      log(REJECT_LOG_LIMIT_REACHED_LINE)
    } else if (error === undefined) {
      log(line(decision.suppressed))
    } else {
      log(line(decision.suppressed), error)
    }
  }

  private startPingTimer(): void {
    if (this.pingIntervalMs <= 0 || this.pingTimer) return
    this.pingTimer = setInterval(() => {
      for (const client of this.wss.clients) {
        if (client.readyState !== WebSocket.OPEN) continue
        const trackedClient = client as WebSocket & { isAlive?: boolean }
        if (trackedClient.isAlive === false) {
          trackedClient.terminate()
          continue
        }
        trackedClient.isAlive = false
        trackedClient.ping()
      }
    }, this.pingIntervalMs)
  }

  private stopPingTimer(): void {
    if (!this.pingTimer) return
    clearInterval(this.pingTimer)
    this.pingTimer = null
  }

  private forward(roomId: string, targetPeerId: string, message: SignalingMessage): void {
    debugFn(
      'signaling::SignalingServer',
      'forward',
      `room=${roomId}, targetPeerId=${targetPeerId}, type=${message.type}`,
    )
    const peer = this.rooms.get(roomId)?.get(targetPeerId)
    if (peer) {
      send(peer.socket, message)
    }
  }

  private broadcast(roomId: string, message: SignalingMessage, excludePeerId?: string): void {
    const room = this.rooms.get(roomId)
    if (!room) return
    for (const [peerId, peer] of room) {
      if (peerId !== excludePeerId) {
        send(peer.socket, message)
      }
    }
  }
}

/** Most keyed peer ids one room records; a new keyed id beyond it is refused. */
const MAX_KEYED_PEERS_PER_ROOM = 1024

function keysEqual(a: string, b: string): boolean {
  const left = Buffer.from(a)
  const right = Buffer.from(b)
  return left.length === right.length && timingSafeEqual(left, right)
}

function suppressedNote(suppressed: number): string {
  return suppressed > 0 ? ` suppressed=${suppressed}` : ''
}

function send(socket: WebSocket, message: SignalingMessage): void {
  debugFn('signaling::SignalingServer', 'send', `type=${message.type}`)
  if (socket.readyState === WebSocket.OPEN) {
    socket.send(JSON.stringify(message))
  }
}

/** Always-on room events for Loki triage (join / disconnect). */
function logSignalingRoom(event: string, detail: Record<string, unknown>): void {
  console.log(`[signaling-room] ${event} ${JSON.stringify(detail)}`)
}
