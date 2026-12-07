import { defineConfig } from 'vitest/config'
import { workerCap } from '../../scripts/vitest/cap'
import { withRunGuard } from '../../scripts/vitest/run-guard'

export default defineConfig(async () => ({
  // withRunGuard: exit 1 when the run ends before onFinished. See scripts/vitest/run-guard.ts.
  test: withRunGuard({
    environment: 'node',
    testTimeout: 60_000,
    hookTimeout: 60_000,
    // Native bindings are not safe to share across vitest worker threads.
    pool: 'forks',
    fileParallelism: false,
    // Files run serially, so one slot is enough. Host-wide worker cap on a dev machine; {} in CI. See scripts/vitest/cap.ts.
    ...(await workerCap({ want: 1 })),
  }),
}))
