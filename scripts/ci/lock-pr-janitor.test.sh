#!/usr/bin/env bash
# Unit tests for lock-pr-janitor.cjs (planner + run() against a fake client).
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"
node --test scripts/ci/lock-pr-janitor.node-test.cjs
