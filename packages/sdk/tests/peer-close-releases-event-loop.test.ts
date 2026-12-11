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
/** After the child prints `closed <scenario>`, it must exit within this bound. */
const EXIT_AFTER_CLOSE_MS = 5_000
/** Whole child run, spawn to exit, generous for a loaded CI host (the loopback setup ~1 s locally). */
const SPAWN_BOUND_MS = 30_000

interface ChildResult {
  code: number | null
  signal: NodeJS.Signals | null
  /** The child was killed: it did not exit within EXIT_AFTER_CLOSE_MS after its marker. */
  exitTimedOut: boolean
  /** The child was killed: it did not finish within SPAWN_BOUND_MS. */
  spawnTimedOut: boolean
  /** From the `closed <scenario>` marker to exit; null when the marker never came. */
  exitAfterCloseMs: number | null
  output: string
}

function runChild(scenario: string): Promise<ChildResult> {
  return new Promise((resolve, reject) => {
    const marker = `closed ${scenario}`
    const child = spawn(process.execPath, [CHILD, scenario], { stdio: ['ignore', 'pipe', 'pipe'] })
    let output = ''
    let markerAt: number | null = null
    let exitTimedOut = false
    let spawnTimedOut = false
    let exitTimer: NodeJS.Timeout | undefined
    const spawnTimer = setTimeout(() => {
      spawnTimedOut = true
      child.kill('SIGKILL')
    }, SPAWN_BOUND_MS)
    child.stdout.on('data', (chunk: Buffer) => {
      output += chunk.toString()
      if (markerAt === null && output.includes(marker)) {
        markerAt = Date.now()
        exitTimer = setTimeout(() => {
          exitTimedOut = true
          child.kill('SIGKILL')
        }, EXIT_AFTER_CLOSE_MS)
      }
    })
    child.stderr.on('data', (chunk: Buffer) => (output += chunk.toString()))
    const clearTimers = (): void => {
      clearTimeout(spawnTimer)
      clearTimeout(exitTimer)
    }
    child.on('error', (error) => {
      clearTimers()
      reject(error)
    })
    child.on('exit', (code, signal) => {
      clearTimers()
      resolve({
        code,
        signal,
        exitTimedOut,
        spawnTimedOut,
        exitAfterCloseMs: markerAt === null ? null : Date.now() - markerAt,
        output,
      })
    })
  })
}

describe('closed peer connections release the event loop', () => {
  test('the compiled SDK the child loads exists', () => {
    expect(existsSync(SDK_DIST), `build the SDK first: missing ${SDK_DIST}`).toBe(true)
  })

  test.each(['bare', 'audio-track', 'loopback-data-channel', 'loopback-dtmf-tee'])(
    '%s: the child exits by itself after close',
    async (scenario) => {
      const result = await runChild(scenario)
      expect(result.output, `scenario ${scenario} never printed its marker`).toContain(
        `closed ${scenario}`,
      )
      expect(
        {
          exitTimedOut: result.exitTimedOut,
          spawnTimedOut: result.spawnTimedOut,
          code: result.code,
          signal: result.signal,
        },
        `scenario ${scenario} (exitAfterCloseMs=${result.exitAfterCloseMs}):\n${result.output}`,
      ).toEqual({ exitTimedOut: false, spawnTimedOut: false, code: 0, signal: null })
    },
    SPAWN_BOUND_MS + 10_000,
  )
})
