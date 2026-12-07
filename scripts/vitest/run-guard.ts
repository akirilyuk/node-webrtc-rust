// Run-completion guard for every package vitest config.
//
// A vitest main process that ends before its reporters see onFinished (the event
// loop drained, or something called process.exit(0) mid-run) exits 0 with no
// summary: a false green that skipped the remaining test files (2026-12-08, nwr
// packages/signaling: 3 of 12 files, exit 0). This reporter records onFinished
// and the number of files that finished, and a main-process 'exit' hook turns
// such an exit 0 into exit 1:
//   - exit 0 before onFinished                     -> 1, "[vitest] run ended before onFinished"
//   - exit 0 with fewer finished files than queued -> 1, "[vitest] N of M test files finished"
// No file list yet (--passWithNoTests with no match exits before onFinished) keeps 0.
// A sharded run is not count-checked: onPathsCollected lists every file before sharding.
// A non-zero exit from vitest itself is never changed, watch mode is skipped, and
// a run whose --reporter flag replaces the config reporters never arms the hook
// (vitest drops config reporters then), so it is not affected either.
//
// Keep this file free of TypeScript-only runtime syntax: tests load it through tsx.
import type { Reporter, File } from 'vitest'

export const RUN_GUARD_NOT_FINISHED = '[vitest] run ended before onFinished'

export type RunGuardState = {
  armed: boolean
  watch: boolean
  sharded?: boolean
  finished: boolean
  queued?: number
  completed?: number
}

// Exit code the process should end with, and the reason when it is changed.
export function runGuardVerdict(
  state: RunGuardState,
  code: number,
): { code: number; reason?: string } {
  if (code !== 0 || !state.armed || state.watch) return { code }
  if (!state.finished) {
    return state.queued === undefined ? { code } : { code: 1, reason: RUN_GUARD_NOT_FINISHED }
  }
  if (
    !state.sharded &&
    state.queued !== undefined &&
    state.completed !== undefined &&
    state.completed < state.queued
  ) {
    return {
      code: 1,
      reason: `[vitest] ${state.completed} of ${state.queued} test files finished`,
    }
  }
  return { code }
}

// A file counts as finished when it has a result (pass, fail, or a collect error)
// or was skipped as a whole.
export function finishedFileCount(files: readonly Pick<File, 'mode' | 'result'>[]): number {
  return files.filter((f) => f.result !== undefined || f.mode === 'skip' || f.mode === 'todo')
    .length
}

const STATE_KEY = Symbol.for('vitest.run-guard.state')
type WithState = { [STATE_KEY]?: RunGuardState }

// One state and one exit hook per process: vite may load the config more than once.
function processState(): RunGuardState {
  const g = globalThis as WithState
  let state = g[STATE_KEY]
  if (!state) {
    const created: RunGuardState = { armed: false, watch: false, finished: false }
    state = created
    g[STATE_KEY] = created
    process.on('exit', (code) => {
      const verdict = runGuardVerdict(created, code)
      if (verdict.reason) {
        process.stderr.write(`${verdict.reason}\n`)
        process.exitCode = verdict.code
      }
    })
  }
  return state
}

export class RunCompletionGuard implements Reporter {
  onInit(ctx: { config: { watch: boolean; shard?: unknown } }): void {
    const state = processState()
    state.armed = true
    state.watch = Boolean(ctx.config.watch)
    state.sharded = Boolean((ctx.config as { shard?: unknown }).shard)
    state.finished = false
    state.queued = undefined
    state.completed = undefined
  }

  onPathsCollected(paths?: string[]): void {
    if (paths) processState().queued = paths.length
  }

  onFinished(files?: File[]): void {
    const state = processState()
    state.finished = true
    if (files) state.completed = finishedFileCount(files)
  }
}

// Config helper: keeps the configured reporters (or vitest's defaults: 'default', plus
// 'github-actions' under GitHub Actions) and adds the guard.
export function withRunGuard<T extends { reporters?: unknown }>(
  test: T,
): T & { reporters: unknown[] } {
  const configured =
    test.reporters === undefined
      ? ['default', ...(process.env.GITHUB_ACTIONS === 'true' ? ['github-actions'] : [])]
      : test.reporters
  const reporters = Array.isArray(configured) ? [...configured] : [configured]
  return { ...test, reporters: [...reporters, new RunCompletionGuard()] }
}
