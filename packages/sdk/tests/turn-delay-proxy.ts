/**
 * Delay proxies for the TURN tests: a TCP and a UDP forwarder that sit between the peers and a
 * TURN server and hold back everything the server sends (server-to-client) by a fixed time. That
 * models a TURN server whose round trip is `delayMs`. They need no root and no `tc`, so they also
 * run on macOS.
 *
 * - Order is kept: one queue per TCP connection and one per UDP client, released in arrival order.
 * - UDP uses one upstream socket per client address, because a TURN server tells clients apart by
 *   their source address.
 * - Both listen on 127.0.0.1 with port 0 (the OS picks the port) and count the bytes they forward
 *   in each direction, so a test can prove which transport carried the traffic.
 * - `close()` destroys every socket and clears every timer.
 */
import dgram from 'node:dgram'
import net from 'node:net'

export interface DelayProxy {
  /** Port the proxy listens on (127.0.0.1). */
  readonly port: number
  /** Bytes forwarded client to server so far. */
  bytesToServer(): number
  /** Bytes forwarded server to client so far (counted when sent, after the delay). */
  bytesToClient(): number
  /** Stop listening, destroy every socket and drop everything still held back. */
  close(): Promise<void>
}

export interface DelayProxyOptions {
  upstreamHost: string
  upstreamPort: number
  /** Delay applied to server-to-client traffic, in ms. 0 forwards without a timer. */
  delayMs: number
}

/** Releases items in arrival order, each `delayMs` after it arrived. */
class DelayQueue<T> {
  private readonly items: Array<{ due: number; item: T }> = []
  private timer: ReturnType<typeof setTimeout> | undefined
  private closed = false

  constructor(
    private readonly delayMs: number,
    private readonly release: (item: T) => void,
  ) {}

  push(item: T): void {
    if (this.closed) return
    if (this.delayMs <= 0 && this.items.length === 0) {
      this.release(item)
      return
    }
    this.items.push({ due: Date.now() + this.delayMs, item })
    this.arm()
  }

  close(): void {
    this.closed = true
    this.items.length = 0
    if (this.timer !== undefined) clearTimeout(this.timer)
    this.timer = undefined
  }

  private arm(): void {
    if (this.timer !== undefined || this.closed) return
    const head = this.items[0]
    if (!head) return
    this.timer = setTimeout(
      () => {
        this.timer = undefined
        const now = Date.now()
        while (!this.closed && this.items[0] && this.items[0].due <= now) {
          this.release(this.items.shift()!.item)
        }
        this.arm()
      },
      Math.max(0, head.due - Date.now()),
    )
  }
}

export function startTcpDelayProxy(options: DelayProxyOptions): Promise<DelayProxy> {
  const sockets = new Set<net.Socket>()
  const queues = new Set<DelayQueue<Buffer>>()
  let toServer = 0
  let toClient = 0
  let closed = false

  const server = net.createServer((client) => {
    const upstream = net.connect(options.upstreamPort, options.upstreamHost)
    sockets.add(client)
    sockets.add(upstream)
    client.setNoDelay(true)
    upstream.setNoDelay(true)

    const queue = new DelayQueue<Buffer>(options.delayMs, (chunk) => {
      if (client.writable) {
        toClient += chunk.length
        client.write(chunk)
      }
    })
    queues.add(queue)

    // Bytes the client sends before the upstream connect finishes are buffered by write().
    client.on('data', (chunk) => {
      toServer += chunk.length
      upstream.write(chunk)
    })
    upstream.on('data', (chunk) => queue.push(chunk))

    const drop = (): void => {
      queue.close()
      queues.delete(queue)
      client.destroy()
      upstream.destroy()
      sockets.delete(client)
      sockets.delete(upstream)
    }
    // An error handler on every socket: an unhandled 'error' would crash the test process.
    client.on('error', drop)
    upstream.on('error', drop)
    client.on('close', drop)
    upstream.on('close', drop)
  })
  server.on('error', () => {})

  return new Promise((resolve, reject) => {
    server.once('error', reject)
    server.listen(0, '127.0.0.1', () => {
      server.off('error', reject)
      const address = server.address() as net.AddressInfo
      resolve({
        port: address.port,
        bytesToServer: () => toServer,
        bytesToClient: () => toClient,
        close: () =>
          new Promise<void>((done) => {
            if (closed) return done()
            closed = true
            for (const queue of queues) queue.close()
            queues.clear()
            for (const socket of sockets) socket.destroy()
            sockets.clear()
            server.close(() => done())
          }),
      })
    })
  })
}

export function startUdpDelayProxy(options: DelayProxyOptions): Promise<DelayProxy> {
  interface Flow {
    upstream: dgram.Socket
    queue: DelayQueue<Buffer>
  }
  const flows = new Map<string, Flow>()
  let toServer = 0
  let toClient = 0
  let closed = false

  const front = dgram.createSocket('udp4')
  front.on('error', () => {})

  const flowFor = (address: string, port: number): Flow => {
    const key = `${address}:${port}`
    const existing = flows.get(key)
    if (existing) return existing
    const upstream = dgram.createSocket('udp4')
    upstream.on('error', () => {})
    const queue = new DelayQueue<Buffer>(options.delayMs, (chunk) => {
      if (closed) return
      toClient += chunk.length
      front.send(chunk, port, address)
    })
    upstream.on('message', (chunk) => queue.push(chunk))
    const flow = { upstream, queue }
    flows.set(key, flow)
    return flow
  }

  front.on('message', (chunk, remote) => {
    if (closed) return
    toServer += chunk.length
    flowFor(remote.address, remote.port).upstream.send(
      chunk,
      options.upstreamPort,
      options.upstreamHost,
    )
  })

  return new Promise((resolve, reject) => {
    front.once('error', reject)
    front.bind(0, '127.0.0.1', () => {
      front.off('error', reject)
      resolve({
        port: front.address().port,
        bytesToServer: () => toServer,
        bytesToClient: () => toClient,
        close: () =>
          new Promise<void>((done) => {
            if (closed) return done()
            closed = true
            for (const flow of flows.values()) {
              flow.queue.close()
              flow.upstream.close()
            }
            flows.clear()
            front.close(() => done())
          }),
      })
    })
  })
}
