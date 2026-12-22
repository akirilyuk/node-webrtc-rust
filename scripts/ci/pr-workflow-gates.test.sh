#!/usr/bin/env bash
# Guards two PR-workflow properties:
#   1. ci.path-filter-negation-or: under dorny/paths-filter's default OR quantifier a '!' pattern
#      matched every file and forced the full pipeline on docs PRs. Any filter with a '!' pattern
#      needs `predicate-quantifier: every`.
#   2. The build.yml concurrency group is keyed on the branch, not the PR number, so a
#      workflow_dispatch run and a pull_request run of the same branch cancel each other.
#   3. The integration job runs in the ci-test container with coturn started in-process: the
#      container image and TURN_AVAILABLE are set (turn.test.ts cannot silently skip), no job step
#      calls `docker run` (Kubernetes runner pods have no Docker daemon), and run-pr-integration.sh
#      starts and stops turnserver itself.
#   4. Path-based suite selection (CI_TEST_SUITES / test_suites): empty means every suite.
#   5. ARC runners, all workflows (allowlists in the block below): no plain `runs-on: self-hosted`,
#      no docker commands, every NWR_RUNNER_* job also has container:, and every workflow that uses
#      NWR_RUNNER_* defaults run: steps to bash and sets the wildcard safe.directory through
#      GIT_CONFIG_* env. Nothing under .github mentions CARGO_VIA_CI_IMAGE. Every runs-on in build.yml
#      and reusable-test.yml uses the NWR_RUNNER_* variables.
#   6. reusable-test.yml has exactly two parallel jobs, `rust` and `node-sherpa`. Every guard of the
#      single integration job (container image, NWR runner expression, TURN_AVAILABLE, safe.directory)
#      applies to both; each computes the suites it owns (an empty intersection skips, never "all");
#      only node-sherpa stages the binding, restores the TS dist cache and uploads the native trace.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"

check_paths_filter_file() {
  local f="$1"
  if grep -q 'dorny/paths-filter' "$f" \
    && grep -Eq "^[[:space:]]*-[[:space:]]*['\"]?!" "$f" \
    && ! grep -Eq "predicate-quantifier:[[:space:]]*['\"]?every['\"]?" "$f"; then
    echo "$f: dorny/paths-filter with a '!' pattern needs predicate-quantifier: every (ci.path-filter-negation-or)" >&2
    return 1
  fi
  return 0
}

failed=0
shopt -s nullglob
for f in .github/workflows/*.yml .github/actions/*/action.yml; do
  check_paths_filter_file "$f" || failed=1
done
if [ "$failed" -ne 0 ]; then
  exit 1
fi

# Self-test: the check must bite.
tmp="$(mktemp)"
trap 'rm -f "$tmp"' EXIT
cat >"$tmp" <<'YAML'
    - uses: dorny/paths-filter@v3
      with:
        filters: |
          native:
            - 'crates/**'
            - '!**/*.md'
YAML
if check_paths_filter_file "$tmp" 2>/dev/null; then
  echo "self-test failed: negation filter without predicate-quantifier was accepted" >&2
  exit 1
fi
echo "        predicate-quantifier: 'every'" >>"$tmp"
if ! check_paths_filter_file "$tmp"; then
  echo "self-test failed: negation filter with predicate-quantifier: every was rejected" >&2
  exit 1
fi

# Concurrency key.
build=".github/workflows/build.yml"
if ! grep -Eq '^[[:space:]]*group:.*github\.head_ref \|\| github\.ref_name' "$build"; then
  echo "$build: concurrency group must be keyed on 'github.head_ref || github.ref_name' (one run per branch)" >&2
  exit 1
fi
if grep -q 'pull_request.number' "$build"; then
  echo "$build: must not key concurrency on pull_request.number (dispatched and PR runs would not collapse)" >&2
  exit 1
fi

# Integration jobs: ci-test container + in-process coturn. reusable-test.yml has exactly two jobs
# that run in parallel, and every guard below applies to each of them.
reusable=".github/workflows/reusable-test.yml"

# Names of the top-level jobs of a workflow file, one per line.
job_names() {
  awk '
    /^jobs:/ { in_jobs = 1; next }
    in_jobs && /^[^[:space:]#]/ { in_jobs = 0 }
    in_jobs && /^  [A-Za-z0-9_-]+:[[:space:]]*$/ { n = $1; sub(/:$/, "", n); print n }
  ' "$1"
}
# The text of one job (from its `  name:` line up to the next job). Check it with
# `grep -q PATTERN <<<"$(job_block …)"`, never `job_block … | grep -q`: grep -q exits at the first
# match, the still-writing awk gets SIGPIPE, and under pipefail that reads as "no match".
job_block() {
  awk -v want="$2" '
    /^jobs:/ { in_jobs = 1; next }
    in_jobs && /^[^[:space:]#]/ { in_jobs = 0 }
    in_jobs && /^  [A-Za-z0-9_-]+:[[:space:]]*$/ { cur = $1; sub(/:$/, "", cur) }
    in_jobs && cur == want { print }
  ' "$1"
}

tmp_two="$(mktemp)"
trap 'rm -f "$tmp" "${tmp_jobs:-}" "$tmp_two"' EXIT
cat >"$tmp_two" <<'YAML'
jobs:
  # comment
  first:
    name: First
    steps:
      - run: echo one
  second:
    name: Second
    steps:
      - run: echo two
YAML
if [ "$(job_names "$tmp_two" | tr '\n' ' ')" != "first second " ] || ! grep -q 'echo two' <<<"$(job_block "$tmp_two" second)" || grep -q 'echo one' <<<"$(job_block "$tmp_two" second)"; then
  echo "self-test failed: job_names/job_block did not split the jobs" >&2
  exit 1
fi

if [ "$(job_names "$reusable" | sort | tr '\n' ' ')" != "node-sherpa rust " ]; then
  echo "$reusable: must have exactly the two jobs 'rust' and 'node-sherpa' (found: $(job_names "$reusable" | tr '\n' ' '))" >&2
  exit 1
fi
for job in rust node-sherpa; do
  block="$(job_block "$reusable" "$job")"
  if ! grep -Fq 'image: ghcr.io/${{ github.repository }}/ci-build:test' <<<"$block"; then
    echo "$reusable: job $job must run in container image ghcr.io/\${{ github.repository }}/ci-build:test (Dockerfile.test)" >&2
    exit 1
  fi
  if ! grep -Eq '^    container:' <<<"$block"; then
    echo "$reusable: job $job must have a container: block" >&2
    exit 1
  fi
  # The rust job runs on the EU runners (eu-ci, A2e: it was the biggest ARC writer); node-sherpa stays on nwr-large.
  if [[ "$job" == rust ]]; then
    expected_runs_on="runs-on: \${{ inputs.runner || vars.NWR_RUNNER_RUST || 'eu-ci' }}"
  else
    expected_runs_on="runs-on: \${{ inputs.runner || vars.NWR_RUNNER_LARGE || 'nwr-large' }}"
  fi
  if ! grep -Fq "$expected_runs_on" <<<"$block"; then
    echo "$reusable: job $job must use $expected_runs_on" >&2
    exit 1
  fi
  if ! grep -Eq "^[[:space:]]*TURN_AVAILABLE:[[:space:]]*'1'" <<<"$block"; then
    echo "$reusable: job $job must set TURN_AVAILABLE: '1' (packages/sdk/tests/turn.test.ts skips silently without it)" >&2
    exit 1
  fi
  if ! grep -Eq '^[[:space:]]*GIT_CONFIG_KEY_0:[[:space:]]*safe\.directory[[:space:]]*$' <<<"$block"; then
    echo "$reusable: job $job must set GIT_CONFIG_KEY_0: safe.directory" >&2
    exit 1
  fi
  # Suite selection: the job reads inputs.test_suites, keeps only the suites it owns, skips on an
  # empty intersection and hands the (never empty) list to the script.
  if ! grep -Fq 'SUITES: ${{ inputs.test_suites }}' <<<"$block"; then
    echo "$reusable: job $job must read the suite list from inputs.test_suites" >&2
    exit 1
  fi
  if ! grep -Fq 'CI_TEST_SUITES: ${{ steps.gate.outputs.suites }}' <<<"$block"; then
    echo "$reusable: job $job must pass CI_TEST_SUITES: \${{ steps.gate.outputs.suites }} to the test script" >&2
    exit 1
  fi
  if ! grep -Fq '[[ -z "$selected" ]]' <<<"$block" || ! grep -Fq 'skip=true' <<<"$block"; then
    echo "$reusable: job $job must skip (not run everything) when none of its suites is selected" >&2
    exit 1
  fi
done
if ! grep -Fq 'OWNED="rust"' <<<"$(job_block "$reusable" rust)"; then
  echo "$reusable: job rust must own exactly the rust suite (OWNED=\"rust\")" >&2
  exit 1
fi
if ! grep -Fq 'OWNED="node,sherpa"' <<<"$(job_block "$reusable" node-sherpa)"; then
  echo "$reusable: job node-sherpa must own the node and sherpa suites (OWNED=\"node,sherpa\")" >&2
  exit 1
fi
# Only node-sherpa needs the native binding, the TS dist and the helpers native trace.
if grep -Eq 'download-artifact|ci-cache-ts-dist|upload-artifact' <<<"$(job_block "$reusable" rust)"; then
  echo "$reusable: job rust must not download the binding, restore the TS cache or upload the native trace" >&2
  exit 1
fi
for needle in 'actions/download-artifact' './.github/actions/ci-cache-ts-dist' 'actions/upload-artifact'; do
  if ! grep -Fq "$needle" <<<"$(job_block "$reusable" node-sherpa)"; then
    echo "$reusable: job node-sherpa must use $needle" >&2
    exit 1
  fi
done
if grep -Eq '^[^#]*docker run' "$reusable"; then
  echo "$reusable: must not call 'docker run' (Kubernetes runners have no Docker daemon)" >&2
  exit 1
fi
# ARC migration guards over every workflow (plan: 2026-10-20-nwr-ci-arc-migration.md):
#   a. no plain `runs-on: self-hosted`. vendor-bench.yml picks its runner by an input (`location`:
#      eu = the one old self-hosted EU runner kept for benchmarks, th = nwr-large), so it has no plain
#      line either; the allowlist below stays empty unless a workflow must pin the EU runner;
#   b. no docker commands (ARC runner pods have no Docker daemon). ci-image.yml builds images on
#      GitHub-hosted ubuntu-latest through docker/* actions (`uses:` lines), so it is exempt;
#   c. every job that runs on NWR_RUNNER_* also has container:, so the NWR_RUNNER_* fallback to
#      self-hosted runs the same YAML;
#   d. every workflow that uses NWR_RUNNER_* sets a top-level bash default shell and the wildcard
#      safe.directory env (container-mode run: steps default to `sh -e`; the job pod runs as root on
#      a workspace owned by another user);
#   e. nothing under .github mentions CARGO_VIA_CI_IMAGE (cargo is on PATH inside ci-build).
# Allowlist for (a): none (vendor-bench chooses self-hosted only through its location input).
SELF_HOSTED_ALLOWLIST=""
# Allowlist for (b): builds images with docker/* actions on ubuntu-latest.
DOCKER_ALLOWLIST="ci-image.yml"
# Allowlist for (d): the vendor-live-* jobs set `shell: bash` on the steps that need it and run no git
# commands, so they carry no workflow-level defaults.
DEFAULTS_ALLOWLIST_GLOB="vendor-live-*.yml"

in_allowlist() {
  local name="$1" list="$2" item
  for item in $list; do
    [ "$item" = "$name" ] && return 0
  done
  return 1
}

# Non-comment lines of a workflow.
code_lines() { grep -Ev '^[[:space:]]*#' "$1" || true; }

check_no_plain_self_hosted() {
  if grep -Eq '^[[:space:]]*runs-on:[[:space:]]*self-hosted[[:space:]]*$' <<<"$(code_lines "$1")"; then
    echo "$1: plain 'runs-on: self-hosted'; use \${{ vars.NWR_RUNNER_SMALL || 'nwr-small' }} (or _LARGE) with a container: block" >&2
    return 1
  fi
  return 0
}

check_no_docker_commands() {
  if code_lines "$1" | grep -Ewn 'docker' >&2; then
    echo "$1: must not contain docker commands (docker run/build/login); ARC runners have no Docker daemon" >&2
    return 1
  fi
  return 0
}

# Prints the jobs that run on NWR_RUNNER_* (or any runs-on in $2=all) but have no container: block.
# Jobs that call a reusable workflow (uses:) have no runs-on and are skipped; GitHub-hosted jobs are
# skipped.
jobs_missing_container() {
  awk '
    function flush() { if (job != "" && has_nwr && !has_container) print job }
    /^jobs:/ { in_jobs = 1; next }
    in_jobs && /^[^[:space:]#]/ { flush(); job = ""; in_jobs = 0 }
    in_jobs && /^  [A-Za-z0-9_-]+:[[:space:]]*$/ {
      flush()
      job = $1; sub(/:$/, "", job); has_nwr = 0; has_container = 0; next
    }
    in_jobs && /^    runs-on:.*NWR_RUNNER_/ { has_nwr = 1 }
    in_jobs && /^    container:/ { has_container = 1 }
    END { flush() }
  ' "$1"
}

check_nwr_jobs_have_container() {
  local missing
  missing="$(jobs_missing_container "$1")"
  if [ -n "$missing" ]; then
    echo "$1: NWR_RUNNER_* jobs without a container: block: $(echo "$missing" | tr '\n' ' ')" >&2
    echo "$1: every Linux job is a container: job so the NWR_RUNNER_* fallback to self-hosted keeps working" >&2
    return 1
  fi
  return 0
}

check_bash_default_and_safe_directory() {
  if ! awk '
    /^defaults:/ { in_defaults = 1; next }
    in_defaults && /^[^[:space:]#]/ { in_defaults = 0 }
    in_defaults && /^    shell:[[:space:]]*bash[[:space:]]*$/ { found = 1 }
    END { exit found ? 0 : 1 }
  ' "$1"; then
    echo "$1: must set 'shell: bash' under a top-level defaults.run block (container-mode run: steps default to sh -e)" >&2
    return 1
  fi
  if ! grep -Eq '^[[:space:]]*GIT_CONFIG_KEY_0:[[:space:]]*safe\.directory[[:space:]]*$' "$1"; then
    echo "$1: must set GIT_CONFIG_KEY_0: safe.directory (with GIT_CONFIG_COUNT/VALUE_0) so git works on the root-owned-vs-runner workspace" >&2
    return 1
  fi
  return 0
}

for wf in .github/workflows/*.yml; do
  name="$(basename "$wf")"
  if ! in_allowlist "$name" "$SELF_HOSTED_ALLOWLIST"; then
    check_no_plain_self_hosted "$wf" || exit 1
  fi
  if ! in_allowlist "$name" "$DOCKER_ALLOWLIST"; then
    check_no_docker_commands "$wf" || exit 1
  fi
  check_nwr_jobs_have_container "$wf" || exit 1
  if grep -q 'NWR_RUNNER_' "$wf"; then
    # shellcheck disable=SC2254
    case "$name" in
      $DEFAULTS_ALLOWLIST_GLOB) ;;
      *) check_bash_default_and_safe_directory "$wf" || exit 1 ;;
    esac
  fi
done
if grep -rn 'CARGO_VIA_CI_IMAGE' .github >&2; then
  echo ".github: CARGO_VIA_CI_IMAGE must not appear (cargo is on PATH inside the ci-build container)" >&2
  exit 1
fi

# Self-tests: each guard must bite on a minimal YAML and accept its good counterpart.
tmp_jobs="$(mktemp)"
trap 'rm -f "$tmp" "$tmp_jobs" "$tmp_two"' EXIT
cat >"$tmp_jobs" <<'YAML'
jobs:
  with-container:
    runs-on: ${{ vars.NWR_RUNNER_SMALL || 'nwr-small' }}
    container:
      image: example
    steps:
      - run: true
  no-container:
    runs-on: ${{ vars.NWR_RUNNER_SMALL || 'nwr-small' }}
    steps:
      - run: true
  github-hosted:
    runs-on: ubuntu-latest
    steps:
      - run: true
  reusable:
    uses: ./.github/workflows/reusable-test.yml
YAML
if [ "$(jobs_missing_container "$tmp_jobs")" != "no-container" ]; then
  echo "self-test failed: jobs_missing_container did not report exactly the NWR job without container:" >&2
  exit 1
fi
if check_nwr_jobs_have_container "$tmp_jobs" 2>/dev/null; then
  echo "self-test failed: an NWR job without container: was accepted" >&2
  exit 1
fi
cat >"$tmp_jobs" <<'YAML'
jobs:
  old-runner:
    runs-on: self-hosted
    steps:
      - run: true
YAML
if check_no_plain_self_hosted "$tmp_jobs" 2>/dev/null; then
  echo "self-test failed: a plain runs-on: self-hosted job was accepted" >&2
  exit 1
fi
cat >"$tmp_jobs" <<'YAML'
jobs:
  old-runner:
    # runs-on: self-hosted (comment only)
    runs-on: ubuntu-latest
    steps:
      # docker run is mentioned in a comment only
      - uses: docker/setup-buildx-action@v3
YAML
if ! check_no_plain_self_hosted "$tmp_jobs" 2>/dev/null; then
  echo "self-test failed: a commented-out self-hosted line was rejected" >&2
  exit 1
fi
cat >"$tmp_jobs" <<'YAML'
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: docker run --rm alpine true
YAML
if check_no_docker_commands "$tmp_jobs" 2>/dev/null; then
  echo "self-test failed: a docker run command was accepted" >&2
  exit 1
fi
cat >"$tmp_jobs" <<'YAML'
name: x
env:
  A: b
jobs: {}
YAML
if check_bash_default_and_safe_directory "$tmp_jobs" 2>/dev/null; then
  echo "self-test failed: a workflow without defaults.run.shell: bash was accepted" >&2
  exit 1
fi

# Runners in build.yml and reusable-test.yml come from the NWR_RUNNER_* variables with an ARC
# default, never a hard-coded runner label.
for wf in "$build" "$reusable"; do
  if grep -E '^[[:space:]]*runs-on:' "$wf" | grep -Fv 'NWR_RUNNER_' >&2; then
    echo "$wf: every runs-on must use the NWR_RUNNER_* repo variables with an ARC default (no plain self-hosted)" >&2
    exit 1
  fi
done
integration="scripts/ci/run-pr-integration.sh"
if ! grep -Eq 'turnserver-ci\.sh"? start' "$integration"; then
  echo "$integration: must call turnserver-ci.sh start (coturn runs inside the ci-test container)" >&2
  exit 1
fi
if ! grep -Eq "trap '.*turnserver-ci\.sh\"? stop.*' EXIT" "$integration"; then
  echo "$integration: must install a trap that calls turnserver-ci.sh stop" >&2
  exit 1
fi

# Path-based suite selection: empty CI_TEST_SUITES means every suite, and the PR workflow passes the
# computed list through the reusable workflow's test_suites input (default '' = all).
if ! grep -Eq '^suite_enabled\(\)' "$integration" || ! grep -Fq -- '-z "$CI_TEST_SUITES"' "$integration"; then
  echo "$integration: must define suite_enabled() with the empty-means-all rule (-z \"\$CI_TEST_SUITES\")" >&2
  exit 1
fi
if ! grep -Eq "default:[[:space:]]*''" <<<"$(awk '
  /^      test_suites:/ { in_input = 1; next }
  in_input && /^        default:/ { print; exit }
  in_input && /^      [a-z_]+:/ { exit }
' "$reusable")"; then
  echo "$reusable: input test_suites must default to '' (empty = all suites)" >&2
  exit 1
fi

# run-ci-shell-tests.sh discovers tests by glob; the only test names in it are SKIP entries
# (ci.local-gate-not-in-ci: a hand-kept list lets a new *.test.sh stay local-only).
runner="scripts/ci/run-ci-shell-tests.sh"
if ! grep -Fq 'scripts/ci/*.test.sh' "$runner" || ! grep -Eq 'for f in scripts/ci/\*\.test\.sh' "$runner"; then
  echo "$runner: must discover tests with 'for f in scripts/ci/*.test.sh'" >&2
  exit 1
fi
if grep -En '[A-Za-z0-9_-]+\.test\.sh' "$runner" | grep -Ev '^[0-9]+:[[:space:]]*(#|"[A-Za-z0-9_-]+\.test\.sh\|)' | grep -Ev '\*\.test\.sh|\$name|\.test\.sh\)|scripts/ci/\$' >/dev/null; then
  echo "$runner: names a test outside the SKIP map; tests are discovered by glob:" >&2
  grep -En '[A-Za-z0-9_-]+\.test\.sh' "$runner" | grep -Ev '^[0-9]+:[[:space:]]*(#|"[A-Za-z0-9_-]+\.test\.sh\|)' | grep -Ev '\*\.test\.sh|\$name|\.test\.sh\)|scripts/ci/\$' >&2
  exit 1
fi

# RAM target dir: on nwr-large the job pod mounts a RAM disk at /__w/_cargo-target, and
# ./.github/actions/ram-target-dir links target/ to it. It must be the step right after
# actions/checkout, before any step restores or writes target/ (cache restore, Sherpa musl libs).
ram_target_after_checkout() {
  awk '
    /^      - / {
      if (want_next) { ok = ($0 ~ /^      - uses: \.\/\.github\/actions\/ram-target-dir[[:space:]]*$/); want_next = 0; seen = 1; exit }
      if ($0 ~ /^      - uses: actions\/checkout@/) want_next = 1
    }
    END { exit (seen && ok) ? 0 : 1 }
  ' <<<"$1"
}
tmp_ram="$(mktemp)"
cat >"$tmp_ram" <<'YAML'
jobs:
  bad:
    steps:
      - uses: actions/checkout@v4

      - name: Restore target
        run: true

      - uses: ./.github/actions/ram-target-dir
YAML
if ram_target_after_checkout "$(job_block "$tmp_ram" bad)"; then
  echo "pr-workflow-gates.test.sh: ram-target-dir check accepted a step between checkout and ram-target-dir" >&2
  rm -f "$tmp_ram"; exit 1
fi
rm -f "$tmp_ram"
# General rule: every job on the large runner (runs-on names NWR_RUNNER_LARGE) that builds with cargo
# must link target/ to the RAM disk. A job counts as a cargo job when a non-comment line runs
# `cargo `, uses the ci-build-native-linux action, runs bench-vendors (the CLI spawns cargo), or
# runs a reusable-test test_script (integration scripts call cargo).
large_cargo_job() {
  grep -Eq 'runs-on:.*NWR_RUNNER_LARGE' <<<"$1" &&
    grep -Eq 'cargo |ci-build-native-linux|bench-vendors|test_script' <<<"$(grep -Ev '^[[:space:]]*#' <<<"$1")"
}
# Fixture: a large-runner cargo job without ram-target-dir must be rejected by the general rule.
tmp_gen="$(mktemp)"
cat >"$tmp_gen" <<'YAML'
jobs:
  noram:
    runs-on: ${{ vars.NWR_RUNNER_LARGE || 'nwr-large' }}
    steps:
      - uses: actions/checkout@v4

      - name: Test
        run: cargo test
YAML
fixture_block="$(job_block "$tmp_gen" noram)"
rm -f "$tmp_gen"
if ! large_cargo_job "$fixture_block"; then
  echo "pr-workflow-gates.test.sh: general ram-target-dir scan did not recognise a large-runner cargo job" >&2
  exit 1
fi
if ram_target_after_checkout "$fixture_block"; then
  echo "pr-workflow-gates.test.sh: ram-target-dir check accepted a large-runner cargo job without the step" >&2
  exit 1
fi
ram_matched=0
for wf in .github/workflows/*.yml; do
  for job in $(job_names "$wf"); do
    block="$(job_block "$wf" "$job")"
    large_cargo_job "$block" || continue
    ram_matched=$((ram_matched + 1))
    if ! ram_target_after_checkout "$block"; then
      echo "$wf: job $job runs cargo on NWR_RUNNER_LARGE and must run ./.github/actions/ram-target-dir directly after actions/checkout" >&2
      exit 1
    fi
  done
done
echo "ram-target-dir gate: $ram_matched large-runner cargo jobs checked"
# Floor: the 4 jobs that had the step before (build-linux-x64, build-linux-x64-musl, node-sherpa,
# musl-lid) plus 11 vendor-live jobs and vendor-bench; fewer means the scan above stopped finding jobs.
if [ "$ram_matched" -lt 16 ]; then
  echo "pr-workflow-gates.test.sh: ram-target-dir scan matched only $ram_matched jobs (expected at least 16)" >&2
  exit 1
fi

# TAR_OPTIONS for the symlinked target/: only the two `path: target` cache steps in
# ci-build-native-linux take it (from RAM_TARGET_TAR_OPTIONS). Job-wide, --dereference would make
# other caches store copies of node_modules/.bin links.
native_action=".github/actions/ci-build-native-linux/action.yml"
for step in 'Restore Cargo target/ (exact key)' 'Save Cargo target/ (exact key; miss only)'; do
  if ! awk -v want="    - name: $step" '
    $0 == want { inside = 1; next }
    inside && /^    - / { exit }
    inside && /^        TAR_OPTIONS: \$\{\{ env\.RAM_TARGET_TAR_OPTIONS \}\}[[:space:]]*$/ { found = 1 }
    END { exit found ? 0 : 1 }
  ' "$native_action"; then
    echo "$native_action: step '$step' must set env TAR_OPTIONS: \${{ env.RAM_TARGET_TAR_OPTIONS }}" >&2
    exit 1
  fi
done
tar_opts_lines="$(grep -rnE '^[[:space:]]*TAR_OPTIONS:|(^|[^A-Za-z0-9_])TAR_OPTIONS=' .github --include='*.yml' --include='*.yaml' | grep -Ev '^[^:]+:[0-9]+:[[:space:]]*#' || true)"
if [ "$(grep -c . <<<"$tar_opts_lines")" != "2" ] || grep -q . <<<"$(grep -v "^$native_action:" <<<"$tar_opts_lines")"; then
  echo "TAR_OPTIONS may only be set on the two target/ cache steps in $native_action; found:" >&2
  echo "$tar_opts_lines" >&2
  exit 1
fi
if ! grep -q 'RAM_TARGET_TAR_OPTIONS=--keep-directory-symlink --dereference' .github/actions/ram-target-dir/action.yml; then
  echo ".github/actions/ram-target-dir/action.yml: must export RAM_TARGET_TAR_OPTIONS=--keep-directory-symlink --dereference" >&2
  exit 1
fi

echo "pr-workflow-gates.test.sh: OK"
