/**
 * Regression: a closed peer connection must not keep Node's event loop alive.
 *
 * Every event forwarder in the bindings owns a referenced N-API threadsafe function, and the
 * forwarder ended only when the core dropped its event sender. webrtc-rs keeps those senders in
 * the connection's handlers after close, so one `new RTCPeerConnection()` + `close()` kept the
 * process alive forever (consumers needed `--test-force-exit`). Close now ends every forwarder of
 * the connection and its data channels once the queued events are delivered.
 *
 * Each scenario runs in a child Node process (`fixtures/peer-close-exit-child.mjs`, compiled
 * SDK from `dist/`) that closes everything and returns without `process.exit`; the child must
 * exit by itself with code 0 within the bound.
 */
import { spawn } from 'node:child_process'
import { existsSync } from 'node:fs'
import { fileURLToPath } from 'node:url'

import { describe, expect, test } from 'vitest'

const CHILD = fileURLToPath(new URL('./fixtures/peer-close-exit-child.mjs', import.meta.url))
const SDK_DIST = fileURLToPath(new URL('../dist/cjs/index.js', import.meta.url))
/** The loopback scenario connects, opens a channel and exchanges one message: ~1 s locally. */
const EXIT_BOUND_MS = 10_000

interface ChildResult {
  code: number | null
  signal: NodeJS.Signals | null
  timedOut: boolean
  waitedMs: number
  output: string
}

function runChild(scenario: string): Promise<ChildResult> {
  return new Promise((resolve, reject) => {
    const started = Date.now()
    const child = spawn(process.execPath, [CHILD, scenario], { stdio: ['ignore', 'pipe', 'pipe'] })
    let output = ''
    child.stdout.on('data', (chunk: Buffer) => (output += chunk.toString()))
    child.stderr.on('data', (chunk: Buffer) => (output += chunk.toString()))
    let timedOut = false
    const timer = setTimeout(() => {
      timedOut = true
      child.kill('SIGKILL')
    }, EXIT_BOUND_MS)
    child.on('error', (error) => {
      clearTimeout(timer)
      reject(error)
    })
    child.on('exit', (code, signal) => {
      clearTimeout(timer)
      resolve({ code, signal, timedOut, waitedMs: Date.now() - started, output })
    })
  })
}

describe('closed peer connections release the event loop', () => {
  test('the compiled SDK the child loads exists', () => {
    expect(existsSync(SDK_DIST), `build the SDK first: missing ${SDK_DIST}`).toBe(true)
  })

  test.each(['bare', 'audio-track', 'loopback-data-channel'])(
    '%s: the child exits by itself after close',
    async (scenario) => {
      const result = await runChild(scenario)
      expect(
        { timedOut: result.timedOut, code: result.code, signal: result.signal },
        `scenario ${scenario} (waitedMs=${result.waitedMs}):\n${result.output}`,
      ).toEqual({ timedOut: false, code: 0, signal: null })
      expect(result.output).toContain(`closed ${scenario}`)
    },
    EXIT_BOUND_MS + 20_000,
  )
})
