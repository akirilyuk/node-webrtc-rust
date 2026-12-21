#!/usr/bin/env bash
# Guard: the release job `sync-main-package-lock` must open the lock PR with the release-bot App
# token (GITHUB_TOKEN PRs get no usable pull_request CI; dispatched checks do not count for a PR),
# and the hourly janitor workflow must exist. Includes negative controls.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"

# Print the sync-main-package-lock job block of a release.yml.
job_block() {
  awk '
    /^  sync-main-package-lock:$/ { on = 1; print; next }
    on && /^  [a-z0-9-]+:$/ { exit }
    on { print }
  ' "$1"
}

# check_files <release.yml> <janitor.yml>: returns non-zero with a named message per failure.
check_files() {
  local release="$1" janitor="$2" block rc=0 tok
  block="$(job_block "$release")"
  if [ -z "$block" ]; then
    echo "FAIL: job sync-main-package-lock not found in $release" >&2
    return 1
  fi
  fail() { echo "FAIL: $1" >&2; rc=1; }

  printf '%s\n' "$block" | grep -q 'actions/create-github-app-token@' || fail "job does not use actions/create-github-app-token"
  printf '%s\n' "$block" | grep -q 'secrets.RELEASE_BOT_APP_ID' || fail "job does not use secrets.RELEASE_BOT_APP_ID"
  tok="$(printf '%s\n' "$block" | awk '
    /uses: peter-evans\/create-pull-request@/ { on = 1; next }
    on && /^      - / { exit }
    on && /^          token:/ { sub(/^          token:[ ]*/, ""); print; exit }
  ')"
  [ "$tok" = '${{ steps.app-token.outputs.token }}' ] || fail "create-pull-request token is not the App token (got: ${tok:-none})"
  if printf '%s\n' "$block" | grep -q 'createWorkflowDispatch'; then fail "job still uses createWorkflowDispatch"; fi
  if printf '%s\n' "$block" | grep -q 'github\.token'; then fail "job still uses github.token"; fi
  if printf '%s\n' "$block" | grep -q 'REPO_SYNC_PAT'; then fail "job still uses REPO_SYNC_PAT"; fi
  printf '%s\n' "$block" | grep -q 'lock-pr-janitor\.cjs' || fail "job does not run lock-pr-janitor.cjs"

  if [ ! -f "$janitor" ]; then
    fail "janitor workflow missing: $janitor"
  else
    grep -q 'schedule:' "$janitor" || fail "janitor workflow has no schedule:"
    grep -q 'lock-pr-janitor\.cjs' "$janitor" || fail "janitor workflow does not run lock-pr-janitor.cjs"
  fi
  return $rc
}

REL=.github/workflows/release.yml
JAN=.github/workflows/lock-pr-janitor.yml

check_files "$REL" "$JAN"
echo "ok: real files pass"

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

# Negative control 1: create-pull-request token back to github.token.
awk '
  /uses: peter-evans\/create-pull-request@/ { on = 1 }
  on && /^          token:/ { print "          token: ${{ github.token }}"; on = 0; next }
  { print }
' "$REL" >"$TMP/neg-token.yml"
if check_files "$TMP/neg-token.yml" "$JAN" 2>/dev/null; then
  echo "FAIL: negative control (github.token) passed" >&2
  exit 1
fi
echo "ok: github.token control fails"

# Negative control 2: a createWorkflowDispatch line added to the job.
awk '{ print } /^  sync-main-package-lock:$/ { print "    # createWorkflowDispatch" }' "$REL" >"$TMP/neg-dispatch.yml"
if check_files "$TMP/neg-dispatch.yml" "$JAN" 2>/dev/null; then
  echo "FAIL: negative control (createWorkflowDispatch) passed" >&2
  exit 1
fi
echo "ok: createWorkflowDispatch control fails"
