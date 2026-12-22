#!/usr/bin/env bash
# Guard: the release.yml `publish` job stages native bindings without redundant copies.
#
# Why: the 0.31.0 publish job wrote ~8 GB on the shared staging node disk; three of its four
# binary writes were copies of the same six .node files (validate cp into packages/bindings/,
# stage cp into artifacts/, napi artifacts). The validate + stage steps now checksum and read
# the downloaded files in place. This test fails if those steps
#   - `cp` a .node file again, or
#   - create a hard link or symlink (ln, cp -l / --link, cp -s / --symbolic-link): `napi artifacts`
#     rewrites packages/bindings/*.node and npm/*/*.node with writeFile, which truncates a
#     shared inode and would empty the downloaded original.
# Negative fixtures prove both checks fire.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
WORKFLOW="$ROOT/.github/workflows/release.yml"
FIRST_STEP="Validate staged binding manifests"
NEXT_STEP="Set workspace package versions"

# Print the lines from the validate step up to (not including) the step after stage.
staging_steps() {
  awk -v first="- name: $FIRST_STEP" -v next_step="- name: $NEXT_STEP" '
    index($0, first) { on = 1 }
    index($0, next_step) { on = 0 }
    on { print }
  ' "$1"
}

# Exit 0 when the staging steps of workflow file $1 are clean; print the offending lines and exit 1 otherwise.
check_staging() {
  local body bad=0
  body="$(staging_steps "$1")"
  if [[ -z "$body" ]]; then
    echo "staging steps not found in $1 (step names changed?)" >&2
    return 1
  fi
  if ! grep -q "napi artifacts" <<<"$body"; then
    echo "stage step no longer runs napi artifacts in $1: re-check this guard" >&2
    return 1
  fi
  # Comment lines are prose, not commands.
  body="$(grep -v '^[[:space:]]*#' <<<"$body")"
  if grep -nE '(^|[;&|[:space:]])cp[[:space:]].*\.node' <<<"$body" >&2; then
    echo "^ publish staging copies a .node file (validate/stage read ci-artifacts in place)" >&2
    bad=1
  fi
  if grep -nE '(^|[;&|[:space:]])ln[[:space:]]|(^|[;&|[:space:]])cp[[:space:]]+(-[a-zA-Z]*[ls]|.*--link|.*--symbolic-link)' <<<"$body" >&2; then
    echo "^ publish staging creates a link; napi artifacts rewrites its destinations (truncates a shared inode)" >&2
    bad=1
  fi
  return "$bad"
}

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

echo "==> release.yml publish staging steps are clean"
check_staging "$WORKFLOW"
echo "ok: release.yml"

# Fixture helper: a minimal workflow with the two staging steps and the given step bodies.
fixture() {
  local out="$1" validate_body="$2" stage_body="$3"
  cat >"$out" <<EOF
jobs:
  publish:
    steps:
      - name: $FIRST_STEP
        run: |
$validate_body
      - name: Stage binding artifacts
        run: |
$stage_body
      - name: $NEXT_STEP
        run: |
          cp a.node b.node
EOF
}

expect_fail() {
  local name="$1" file="$2"
  if check_staging "$file" 2>"$TMP/$name.err"; then
    echo "FAIL: guard accepted fixture $name" >&2
    exit 1
  fi
  echo "ok: rejects $name"
}

echo "==> fixture: clean staging (copy after the stage step is out of scope)"
fixture "$TMP/clean.yml" \
  '          cp "$dir/manifest.json" "packages/bindings/native-manifests/x.json"' \
  '          npx napi artifacts --dir ../../ci-artifacts'
check_staging "$TMP/clean.yml"
echo "ok: clean fixture"

echo "==> fixture: validate copies .node into packages/bindings (pre-2026-12-22 shape)"
fixture "$TMP/cp-validate.yml" \
  '          cp "$dir"/*.node packages/bindings/' \
  '          npx napi artifacts --dir ../../ci-artifacts'
expect_fail cp-validate "$TMP/cp-validate.yml"

echo "==> fixture: stage copies .node into artifacts/"
fixture "$TMP/cp-stage.yml" \
  '          :' \
  '          cp "$dir"/*.node "$dest/"
          npx napi artifacts --dir artifacts'
expect_fail cp-stage "$TMP/cp-stage.yml"

echo "==> fixture: hard link into packages/bindings/ while napi artifacts writes there"
fixture "$TMP/ln-root.yml" \
  '          ln "$dir"/x.node packages/bindings/x.node' \
  '          npx napi artifacts --dir ../../ci-artifacts'
expect_fail ln-root "$TMP/ln-root.yml"

echo "==> fixture: cp -l link farm"
fixture "$TMP/cp-l.yml" \
  '          :' \
  '          cp -al ../../ci-artifacts artifacts
          npx napi artifacts --dir artifacts'
expect_fail cp-l "$TMP/cp-l.yml"

echo "==> fixture: symlink"
fixture "$TMP/ln-s.yml" \
  '          :' \
  '          ln -s ../../ci-artifacts artifacts
          npx napi artifacts --dir artifacts'
expect_fail ln-s "$TMP/ln-s.yml"

echo "ok: release-publish-staging"
