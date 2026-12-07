import { spawnSync } from 'node:child_process'
import { readFileSync } from 'node:fs'
import { join } from 'node:path'
import { pathToFileURL } from 'node:url'
import { afterEach, describe, expect, it, vi } from 'vitest'
import {
  finishedFileCount,
  RUN_GUARD_NOT_FINISHED,
  runGuardVerdict,
  withRunGuard,
  RunCompletionGuard,
} from '../../../scripts/vitest/run-guard'

const REPO_ROOT = join(__dirname, '../../..')
const GUARD_URL = pathToFileURL(join(REPO_ROOT, 'scripts/vitest/run-guard.ts')).href

const armed = { armed: true, watch: false, finished: true, queued: 12, completed: 12 }

describe('runGuardVerdict', () => {
  it('turns exit 0 before onFinished into exit 1', () => {
    expect(runGuardVerdict({ ...armed, finished: false }, 0)).toEqual({
      code: 1,
      reason: RUN_GUARD_NOT_FINISHED,
    })
  })

  it('turns exit 0 with fewer finished files than queued into exit 1', () => {
    expect(runGuardVerdict({ ...armed, completed: 3 }, 0)).toEqual({
      code: 1,
      reason: '[vitest] 3 of 12 test files finished',
    })
  })

  it('keeps exit 0 for a complete run', () => {
    expect(runGuardVerdict(armed, 0)).toEqual({ code: 0 })
  })

  it("never changes vitest's own non-zero exit", () => {
    expect(runGuardVerdict({ ...armed, finished: false }, 1)).toEqual({ code: 1 })
    expect(runGuardVerdict({ ...armed, completed: 0 }, 130)).toEqual({ code: 130 })
  })

  it('does nothing in watch mode or when the reporter never ran (--reporter override)', () => {
    expect(runGuardVerdict({ ...armed, watch: true, finished: false }, 0)).toEqual({ code: 0 })
    expect(runGuardVerdict({ ...armed, armed: false, finished: false }, 0)).toEqual({ code: 0 })
  })

  it('keeps exit 0 when no files were collected (passWithNoTests)', () => {
    expect(runGuardVerdict({ armed: true, watch: false, finished: false }, 0)).toEqual({ code: 0 })
  })

  it('a sharded run is not count-checked', () => {
    expect(runGuardVerdict({ ...armed, sharded: true, completed: 6 }, 0)).toEqual({ code: 0 })
    expect(runGuardVerdict({ ...armed, sharded: true, finished: false }, 0).code).toBe(1)
  })

  it('keeps exit 0 when the queued count is unknown', () => {
    expect(runGuardVerdict({ ...armed, queued: undefined, completed: 0 }, 0)).toEqual({ code: 0 })
  })
})

describe('finishedFileCount', () => {
  it('counts files with a result and whole-file skips, not files that never ran', () => {
    const files = [
      { mode: 'run', result: { state: 'pass' } },
      { mode: 'run', result: { state: 'fail' } },
      { mode: 'skip', result: undefined },
      { mode: 'run', result: undefined },
    ] as Parameters<typeof finishedFileCount>[0]
    expect(finishedFileCount(files)).toBe(3)
  })
})

describe('withRunGuard', () => {
  afterEach(() => {
    vi.unstubAllEnvs()
  })

  it("adds the guard after vitest's default reporter", () => {
    vi.stubEnv('GITHUB_ACTIONS', '')
    const { reporters } = withRunGuard({ testTimeout: 1 })
    expect(reporters[0]).toBe('default')
    expect(reporters[1]).toBeInstanceOf(RunCompletionGuard)
  })

  it('adds github-actions under GitHub Actions', () => {
    vi.stubEnv('GITHUB_ACTIONS', 'true')
    const { reporters } = withRunGuard({ testTimeout: 1 })
    expect(reporters.slice(0, 2)).toEqual(['default', 'github-actions'])
    expect(reporters[2]).toBeInstanceOf(RunCompletionGuard)
    expect(reporters).toHaveLength(3)
  })

  it('keeps configured reporters', () => {
    const { reporters } = withRunGuard({ reporters: ['verbose'] })
    expect(reporters[0]).toBe('verbose')
    expect(reporters).toHaveLength(2)
  })
})

// The exit hook in a real process: the guard armed by onInit, then process.exit.
function runGuardedProcess(body: string): { status: number | null; stderr: string } {
  const source = `const m = await import(${JSON.stringify(GUARD_URL)});
const g = new m.RunCompletionGuard();
g.onInit({ config: { watch: false } });
${body}`
  const r = spawnSync(process.execPath, ['--import', 'tsx', '--input-type=module', '-e', source], {
    cwd: REPO_ROOT,
    encoding: 'utf8',
    timeout: 30_000,
  })
  return { status: r.status, stderr: r.stderr }
}

describe('run guard exit hook (child process)', () => {
  it('process.exit(0) mid-run exits 1 with the named message', () => {
    const r = runGuardedProcess("g.onPathsCollected(['a', 'b']); process.exit(0)")
    expect(r.stderr).toContain(RUN_GUARD_NOT_FINISHED)
    expect(r.status).toBe(1)
  })

  it('an event loop that drains mid-run exits 1', () => {
    const r = runGuardedProcess("g.onPathsCollected(['a'])")
    expect(r.stderr).toContain(RUN_GUARD_NOT_FINISHED)
    expect(r.status).toBe(1)
  })

  it('onInit only, then process.exit(0) keeps exit 0', () => {
    const r = runGuardedProcess('process.exit(0)')
    expect(r.stderr).not.toContain('[vitest]')
    expect(r.status).toBe(0)
  })

  it('a finished run keeps exit 0', () => {
    const r = runGuardedProcess(
      "g.onPathsCollected(['a']); g.onFinished([{ mode: 'run', result: { state: 'pass' } }]); process.exit(0)",
    )
    expect(r.stderr).not.toContain('[vitest]')
    expect(r.status).toBe(0)
  })

  it("a failing run keeps vitest's own exit code", () => {
    const r = runGuardedProcess('process.exit(3)')
    expect(r.status).toBe(3)
  })
})

describe('every vitest config installs the run guard', () => {
  const configs = [
    'examples/voice-agent-local-sherpa-multi-client/vitest.config.ts',
    'examples/voice-agent-local-sherpa/vitest.config.ts',
    'packages/helpers/vitest.config.ts',
    'packages/sdk/vitest.config.ts',
    'packages/signaling/vitest.config.ts',
    'packages/voice-catalog/vitest.config.ts',
  ]

  it('the list matches the vitest configs in git', () => {
    const r = spawnSync('git', ['ls-files', '*vitest.config.*', '**/vitest.config.*'], {
      cwd: REPO_ROOT,
      encoding: 'utf8',
    })
    const tracked = [...new Set(r.stdout.split('\n').filter(Boolean))].sort()
    expect(tracked).toEqual([...configs].sort())
  })

  it.each(configs)('%s wraps its test options in withRunGuard', (path) => {
    const source = readFileSync(join(REPO_ROOT, path), 'utf8')
    expect(source).toMatch(/test:\s*withRunGuard\(/)
  })
})
