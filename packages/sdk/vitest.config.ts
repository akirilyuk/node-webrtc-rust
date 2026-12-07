import { defineConfig } from 'vitest/config'
import { workerCap } from '../../scripts/vitest/cap'
import { withRunGuard } from '../../scripts/vitest/run-guard'

export default defineConfig(async () => ({
  // withRunGuard: exit 1 when the run ends before onFinished. See scripts/vitest/run-guard.ts.
  test: withRunGuard({
    environment: 'node',
    testTimeout: 60_000,
    hookTimeout: 60_000,
    // WebRTC peer tests flake when files run in parallel (shared ICE ports) — same as
    // `cargo test … peer_connection_test -- --test-threads=1` in run-pr-integration.sh.
    fileParallelism: false,
    // Files run serially, so one slot is enough. Host-wide worker cap on a dev machine; {} in CI. See scripts/vitest/cap.ts.
    ...(await workerCap({ want: 1 })),
  }),
}))
