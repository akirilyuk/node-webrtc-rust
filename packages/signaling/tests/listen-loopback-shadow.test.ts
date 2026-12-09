import { readdirSync, readFileSync } from 'node:fs'
import { createServer, type Server } from 'node:http'
import type { AddressInfo } from 'node:net'
import { join, relative, resolve } from 'node:path'

import { afterEach, describe, expect, test } from 'vitest'
import WebSocket from 'ws'

import { SignalingServer } from '../src'

/**
 * A wildcard listener (`::` / `0.0.0.0`) can be shadowed on some operating systems: a second
 * server may bind the same port on `127.0.0.1` specifically, and loopback connections then go to
 * the more specific socket. Test suites run files in parallel and start many loopback servers on
 * ephemeral ports, so a signaling test that connects to `127.0.0.1:<port>` could reach an
 * unrelated HTTP server (404 / 401 instead of a WebSocket upgrade).
 */

const servers: Server[] = []
const signaling: SignalingServer[] = []

afterEach(async () => {
  for (const server of servers.splice(0)) {
    await new Promise<void>((resolve) => server.close(() => resolve()))
  }
  for (const server of signaling.splice(0)) {
    await server.close()
  }
})

/** Tries to bind a plain HTTP server answering 401 on `127.0.0.1:<port>`. Resolves `null` on EADDRINUSE. */
async function tryBindLoopbackShadow(port: number): Promise<Server | null> {
  const shadow = createServer((_req, res) => {
    res.statusCode = 401
    res.end()
  })
  servers.push(shadow)
  return new Promise<Server | null>((resolve, reject) => {
    shadow.once('error', (error: NodeJS.ErrnoException) => {
      if (error.code === 'EADDRINUSE') {
        resolve(null)
        return
      }
      reject(error)
    })
    shadow.listen(port, '127.0.0.1', () => resolve(shadow))
  })
}

function connectOutcome(port: number): Promise<string> {
  return new Promise((resolve) => {
    const socket = new WebSocket(`ws://127.0.0.1:${port}/ws`)
    socket.once('open', () => {
      socket.close()
      resolve('open')
    })
    socket.once('error', (error) => resolve(error.message))
  })
}

describe('SignalingServer loopback binding', () => {
  test('wildcard listen(0) can be shadowed by a 127.0.0.1 bind on the same port (OS-dependent)', async (ctx) => {
    const server = new SignalingServer({ pingIntervalMs: 0 })
    signaling.push(server)
    await server.listen(0)

    const shadow = await tryBindLoopbackShadow(server.port)
    if (!shadow) {
      ctx.skip(
        'this OS rejects a 127.0.0.1 bind on a port already held by a wildcard listener (EADDRINUSE); shadowing hazard not reproducible here',
      )
      return
    }

    const outcome = await connectOutcome(server.port)
    expect(outcome).toBe('Unexpected server response: 401')
  })

  test('listen(0, "127.0.0.1") cannot be shadowed and accepts the WebSocket upgrade', async () => {
    const server = new SignalingServer({ pingIntervalMs: 0 })
    signaling.push(server)
    await server.listen(0, '127.0.0.1')

    const address = (
      server as unknown as { httpServer?: Server }
    ).httpServer?.address() as AddressInfo
    expect(address.address).toBe('127.0.0.1')

    const shadow = await tryBindLoopbackShadow(server.port)
    expect(shadow).toBeNull()

    const outcome = await connectOutcome(server.port)
    expect(outcome).toBe('open')
  })

  // The reverse order: another process already holds 127.0.0.1:<port>, and a later wildcard
  // listen is handed (or binds) that same port. macOS accepts this bind, so loopback clients reach
  // the foreign listener ("socket hang up" / "Unexpected server response"). This is what broke the
  // roundtrip-counting-echo-lid-multi harness while a container runtime held thousands of
  // loopback ports.
  test('wildcard listen on a port already held on 127.0.0.1 hands loopback clients to the holder (OS-dependent)', async (ctx) => {
    const holder = await tryBindLoopbackShadow(0)
    if (!holder) throw new Error('could not bind a 127.0.0.1 holder')
    const port = (holder.address() as AddressInfo).port

    const server = new SignalingServer({ pingIntervalMs: 0 })
    signaling.push(server)
    const bound = await server.listen(port).then(
      () => true,
      (error: NodeJS.ErrnoException) => {
        if (error.code === 'EADDRINUSE') return false
        throw error
      },
    )
    if (!bound) {
      ctx.skip(
        'this OS rejects a wildcard bind on a port held on 127.0.0.1; hazard not reproducible here',
      )
      return
    }

    const outcome = await connectOutcome(port)
    expect(outcome).toBe('Unexpected server response: 401')
  })

  test('listen(port, "127.0.0.1") refuses a port already held on 127.0.0.1', async () => {
    const holder = await tryBindLoopbackShadow(0)
    if (!holder) throw new Error('could not bind a 127.0.0.1 holder')
    const port = (holder.address() as AddressInfo).port

    const server = new SignalingServer({ pingIntervalMs: 0 })
    signaling.push(server)
    await expect(server.listen(port, '127.0.0.1')).rejects.toMatchObject({ code: 'EADDRINUSE' })
  })
})

/** Repo root (packages/signaling/tests → ../../..). */
const REPO_ROOT = resolve(__dirname, '../../..')
const SCAN_ROOTS = ['examples', 'packages']
const SKIP_DIRS = new Set(['node_modules', 'dist', 'target', '.models', '.test-logs'])
const SELF = relative(REPO_ROOT, __filename)

function* sourceFiles(dir: string): Generator<string> {
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    if (entry.isDirectory()) {
      if (!SKIP_DIRS.has(entry.name)) yield* sourceFiles(join(dir, entry.name))
    } else if (/\.(ts|mts|js|mjs)$/.test(entry.name) && !entry.name.endsWith('.d.ts')) {
      yield join(dir, entry.name)
    }
  }
}

/**
 * True when a source line starts a server on an ephemeral port without naming a host, so it binds
 * the wildcard address: `listen(0)`, `listen(0, callback)`, `listen({ port: 0 })` or
 * `new WebSocketServer({ port: 0 })` with no `host`.
 */
export function isWildcardEphemeralListen(line: string): boolean {
  if (/\.listen\(\s*0\s*(\)|,(?!\s*['"`]))/.test(line)) return true
  const hasHost = /\bhost\b/.test(line)
  if (!hasHost && /\.listen\(\s*\{[^}]*\bport:\s*0\b/.test(line)) return true
  if (!hasHost && /new\s+WebSocketServer\(\s*\{[^}]*\bport:\s*0\b/.test(line)) return true
  return false
}

describe('loopback harness servers bind 127.0.0.1 (source guard)', () => {
  test.each([
    ['server.listen(0)', true],
    ['httpServer.listen(0, () => r())', true],
    ['srv.listen({ port: 0 })', true],
    ['new WebSocketServer({ port: 0 })', true],
    ["server.listen(0, '127.0.0.1')", false],
    ["srv.listen({ port: 0, host: '127.0.0.1' })", false],
    ['server.listen(PORT)', false],
  ])('isWildcardEphemeralListen flags every wildcard ephemeral form: %s → %s', (line, expected) => {
    expect(isWildcardEphemeralListen(line)).toBe(expected)
  })

  test('no example or package source starts a wildcard ephemeral listener', () => {
    const offenders: string[] = []
    for (const root of SCAN_ROOTS) {
      for (const file of sourceFiles(join(REPO_ROOT, root))) {
        const rel = relative(REPO_ROOT, file)
        if (rel === SELF) continue
        readFileSync(file, 'utf8')
          .split('\n')
          .forEach((line, index) => {
            if (isWildcardEphemeralListen(line))
              offenders.push(`${rel}:${index + 1}: ${line.trim()}`)
          })
      }
    }
    expect(offenders).toEqual([])
  })
})
