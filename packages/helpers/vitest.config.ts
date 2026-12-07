import { defineConfig } from 'vitest/config'
import { workerCap } from '../../scripts/vitest/cap'
import { withRunGuard } from '../../scripts/vitest/run-guard'

// Only applies the worker cap; everything else stays at vitest defaults.
export default defineConfig(async () => ({
  // withRunGuard: exit 1 when the run ends before onFinished. See scripts/vitest/run-guard.ts.
  test: withRunGuard({
    // Host-wide worker cap on a dev machine; {} in CI. See scripts/vitest/cap.ts.
    ...(await workerCap()),
  }),
}))
