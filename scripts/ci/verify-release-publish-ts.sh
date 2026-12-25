#!/usr/bin/env bash
# Mirror release.yml publish job "Build TypeScript packages" preconditions.
#
# Remote publish runs:
#   npm ci --ignore-scripts
#   (napi artifacts + set-release-deps version bump)
#   bash scripts/ci/build-ts-workspace.sh
#
# npm ci installs a registry copy of @node-webrtc-rust/bindings under
# packages/sdk/node_modules/ (stale vs workspace index.d.ts). Release must
# still compile via build-ts-workspace.sh — same failure mode as run 26580426604.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
IMAGE="${CI_IMAGE_LOCAL:-node-webrtc-rust-ci-build:local}"
USE_DOCKER="${CI_VERIFY_RELEASE_TS_IN_DOCKER:-}"
VERIFY_VERSION="${VERIFY_RELEASE_VERSION:-9.9.9-verify}"

# Global: the EXIT trap runs after run_inner's locals are gone.
VERSION_BACKUP=""

# Files the version bump rewrites (npm version touches the root lockfile too).
bumped_files() {
  (
    cd "$ROOT"
    echo package-lock.json
    find packages \( -name node_modules -o -name dist \) -prune -o -type f -name package.json -print
  )
}

snapshot_versions() {
  local f dir index
  dir="$(mktemp -d)"
  while IFS= read -r f; do
    mkdir -p "$dir/$(dirname "$f")"
    cp -p "$ROOT/$f" "$dir/$f"
  done < <(bumped_files)
  # `npm version` in packages/bindings runs `napi version`, which stages the
  # bumped files with `git add`. Give this run a private copy of the index so
  # the caller's index (and its staged edits) is never changed. The copy lives
  # in $dir/git-index; restore_versions skips it and its lock file.
  if index="$(git -C "$ROOT" rev-parse --path-format=absolute --git-path index 2>/dev/null)" && [[ -f "$index" ]]; then
    cp -p "$index" "$dir/git-index"
    export GIT_INDEX_FILE="$dir/git-index"
  fi
  # Set last: a partial snapshot must never be restored over good files.
  VERSION_BACKUP="$dir"
}

# Put the saved copies back byte for byte (uncommitted edits survive). No git:
# the docker mode runs as another user where git may refuse the mounted repo.
restore_versions() {
  local status=$?
  if [[ -z "$VERSION_BACKUP" ]]; then
    exit "$status"
  fi
  if [[ ! -d "$VERSION_BACKUP" ]]; then
    echo "ERROR: saved copies are missing: $VERSION_BACKUP" >&2
    exit 1
  fi
  local f
  while IFS= read -r f; do
    if ! cp -p "$VERSION_BACKUP/$f" "$ROOT/$f"; then
      echo "ERROR: could not restore $f; saved copies are in $VERSION_BACKUP" >&2
      exit 1
    fi
  done < <(cd "$VERSION_BACKUP" && find . -type f ! -path './git-index*' | sed 's|^\./||')
  rm -rf "$VERSION_BACKUP"
  exit "$status"
}

run_inner() {
  local verify_version="$1"
  local root="$2"

  cd "$root"

  trap restore_versions EXIT
  snapshot_versions

  bash "$root/scripts/ci/validate-package-lock-optional-bindings.sh"

  echo "==> clean install (release publish: npm ci --ignore-scripts)"
  rm -rf node_modules
  find packages -maxdepth 2 -name node_modules -type d -exec rm -rf {} + 2>/dev/null || true
  rm -rf packages/voice-catalog/dist packages/sdk/dist packages/signaling/dist packages/helpers/dist

  npm ci --ignore-scripts

  if [[ ! -f packages/sdk/node_modules/@node-webrtc-rust/bindings/index.d.ts ]]; then
    echo "WARN: expected nested registry bindings under packages/sdk/node_modules — regression signal weakened" >&2
  else
    echo "==> nested registry bindings present (release publish layout OK)"
  fi

  echo "==> simulate release version bump ($verify_version)"
  (
    cd packages/bindings
    npm version "$verify_version" --no-git-tag-version --allow-same-version >/dev/null
  )
  bash scripts/ci/set-release-deps.sh "$verify_version"

  echo "==> build-ts-workspace (release publish compile)"
  bash scripts/ci/build-ts-workspace.sh

  echo "==> Release publish TypeScript path OK"
}

if [[ -n "$USE_DOCKER" ]]; then
  echo "==> Using CI Docker image: $IMAGE"
  docker build -t "$IMAGE" "$ROOT/docker/ci" >/dev/null
  docker run --rm \
    -e VERIFY_RELEASE_VERSION="$VERIFY_VERSION" \
    -v "$ROOT:/workspace" \
    -w /workspace \
    "$IMAGE" \
    bash -lc "bash scripts/ci/verify-release-publish-ts.sh"
  exit 0
fi

run_inner "$VERIFY_VERSION" "$ROOT"
