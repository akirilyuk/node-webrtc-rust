#!/usr/bin/env bash
# Every `FROM node:*-alpine*` under docker/ pins the Alpine release (node:<v>-alpineX.Y), and the
# Alpine CI image's OCI labels name the same release. A floating node:<v>-alpine moves to the next
# Alpine release on its own and breaks the consumers of the Sherpa libs built on the old one.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

check_dir() {
  local dir="$1" bad
  bad="$(grep -rniE '^[[:space:]]*FROM[[:space:]]+(--[^[:space:]]+[[:space:]]+)*node:[^[:space:]]*alpine' "$dir" \
    | grep -vE 'node:[0-9]+(\.[0-9]+)*-alpine[0-9]+\.[0-9]+([[:space:]@]|$)' || true)"
  if [ -n "$bad" ]; then
    echo "FAIL: FROM node:*-alpine without an alpineX.Y suffix:" >&2
    echo "$bad" >&2
    return 1
  fi
}

# The guard itself: a floating tag fails, a pinned one passes.
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
printf 'FROM node:24-alpine\n' >"$tmp/Dockerfile"
if check_dir "$tmp" 2>/dev/null; then echo "FAIL: floating node:24-alpine was not flagged" >&2; exit 1; fi
printf 'FROM node:24-alpine3.24 AS x\n' >"$tmp/Dockerfile"
check_dir "$tmp"

check_dir docker

df=docker/ci/Dockerfile.alpine
rel="$(sed -nE 's/^FROM[[:space:]]+node:[0-9.]+-alpine([0-9]+\.[0-9]+).*/\1/p' "$df" | head -n 1)"
[ -n "$rel" ] || { echo "FAIL: $df has no FROM node:<v>-alpineX.Y" >&2; exit 1; }
grep -q "org.opencontainers.image.base.name=\"docker.io/library/node:[0-9.]*-alpine$rel\"" "$df" || {
  echo "FAIL: $df base.name label does not name alpine$rel" >&2; exit 1; }
grep -q "io.node-webrtc-rust.alpine-release=\"$rel\"" "$df" || {
  echo "FAIL: $df alpine-release label is not $rel" >&2; exit 1; }

echo "docker-alpine-base-pinned.test.sh: all checks passed"
