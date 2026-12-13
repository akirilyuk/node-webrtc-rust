#!/usr/bin/env bash
# After reusable-stage-cached-bindings.yml stages planner cache hits, list the cached targets whose
# `bindings-<target>` artifact is missing from this run (cache restore failed after the planner saw
# the key, e.g. a stalled download that actions/cache reports as a miss) and emit build matrices
# for reusable-build-linux.yml / reusable-build-host.yml. Contract (scripts/ci/README.md):
# cache restore/validation failures fall back to compile.
#
# Env:
#   CACHED_LINUX_X64    JSON array of linux x64 triples the planner marked cached (default [])
#   CACHED_LINUX_ARM64  true when aarch64-unknown-linux-gnu was marked cached (default false)
#   CACHED_HOST         JSON array of macOS/Windows triples the planner marked cached (default [])
#   STAGED_ARTIFACTS    Optional: newline-separated artifact names already in this run (tests).
#                       When unset, queries the documented REST endpoint
#                       GET /repos/{owner}/{repo}/actions/runs/{run_id}/artifacts?name=<name>
#                       with GITHUB_TOKEN, GITHUB_REPOSITORY, GITHUB_RUN_ID.
#   GITHUB_OUTPUT       Optional: outputs are appended here (and always printed to stdout).
#
# Outputs: linux_x64_matrix, build_linux_musl, build_linux_arm64, host_matrix, missing_targets.
set -euo pipefail

cached_linux_x64="${CACHED_LINUX_X64:-[]}"
cached_linux_arm64="${CACHED_LINUX_ARM64:-false}"
cached_host="${CACHED_HOST:-[]}"
[[ -z "$cached_linux_x64" ]] && cached_linux_x64='[]'
[[ -z "$cached_host" ]] && cached_host='[]'

targets=()
while IFS= read -r t; do
  [[ -n "$t" ]] && targets+=("$t")
done < <(
  CACHED_LINUX_X64="$cached_linux_x64" CACHED_HOST="$cached_host" python3 -c '
import json, os
for key in ("CACHED_LINUX_X64", "CACHED_HOST"):
    for t in json.loads(os.environ[key]):
        print(t)
'
)
if [[ "$cached_linux_arm64" == "true" ]]; then
  targets+=("aarch64-unknown-linux-gnu")
fi

artifact_present() {
  local name="$1"
  if [[ -n "${STAGED_ARTIFACTS+x}" ]]; then
    grep -qxF -- "$name" <<<"$STAGED_ARTIFACTS"
    return
  fi
  : "${GITHUB_TOKEN:?GITHUB_TOKEN required}"
  : "${GITHUB_REPOSITORY:?GITHUB_REPOSITORY required}"
  : "${GITHUB_RUN_ID:?GITHUB_RUN_ID required}"
  local body count
  body="$(curl -fsSL --retry 3 --retry-all-errors \
    -H "Authorization: Bearer ${GITHUB_TOKEN}" \
    -H "Accept: application/vnd.github+json" \
    -H "X-GitHub-Api-Version: 2022-11-28" \
    "https://api.github.com/repos/${GITHUB_REPOSITORY}/actions/runs/${GITHUB_RUN_ID}/artifacts?per_page=100&name=${name}")"
  count="$(NAME="$name" python3 -c '
import json, os, sys
data = json.load(sys.stdin)
name = os.environ["NAME"]
print(sum(1 for a in data.get("artifacts") or [] if a.get("name") == name and not a.get("expired")))
' <<<"$body")"
  [[ "$count" -gt 0 ]]
}

linux_x64=()
host=()
missing=()
build_musl=false
build_arm64=false
for t in ${targets[@]+"${targets[@]}"}; do
  if artifact_present "bindings-${t}"; then
    echo "staged from cache: ${t}" >&2
    continue
  fi
  echo "::warning::Cached ${t} was not staged (cache restore failed) — compiling it instead." >&2
  missing+=("\"${t}\"")
  case "$t" in
    x86_64-unknown-linux-gnu) linux_x64+=("{\"target\":\"${t}\"}") ;;
    x86_64-unknown-linux-musl) build_musl=true ;;
    aarch64-unknown-linux-gnu) build_arm64=true ;;
    x86_64-apple-darwin | aarch64-apple-darwin) host+=("{\"target\":\"${t}\",\"os\":\"macos-latest\"}") ;;
    x86_64-pc-windows-msvc) host+=("{\"target\":\"${t}\",\"os\":\"windows-latest\"}") ;;
    *)
      echo "Unknown cached target: ${t}" >&2
      exit 1
      ;;
  esac
done

join() {
  local IFS=,
  printf '[%s]' "$*"
}

out="linux_x64_matrix=$(join ${linux_x64[@]+"${linux_x64[@]}"})
build_linux_musl=${build_musl}
build_linux_arm64=${build_arm64}
host_matrix=$(join ${host[@]+"${host[@]}"})
missing_targets=$(join ${missing[@]+"${missing[@]}"})"
printf '%s\n' "$out"
if [[ -n "${GITHUB_OUTPUT:-}" ]]; then
  printf '%s\n' "$out" >>"$GITHUB_OUTPUT"
fi
