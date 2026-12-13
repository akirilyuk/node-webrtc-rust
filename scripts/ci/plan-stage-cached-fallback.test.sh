#!/usr/bin/env bash
# Pins the stage-cached compile fallback: a planner cache hit whose restore fails (release 0.29.1:
# musl download stalled, actions/cache reported a miss, stage-cached failed, test/publish skipped)
# must compile that target instead of failing the release.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

script=scripts/ci/plan-stage-cached-fallback.sh
wf=.github/workflows/reusable-stage-cached-bindings.yml
cache_action=.github/actions/native-binding-cache/action.yml

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

run_plan() {
  env -u GITHUB_OUTPUT bash "$script" 2>/dev/null
}

expect_line() {
  local out="$1" line="$2" label="$3"
  grep -qxF -- "$line" <<<"$out" || fail "$label: expected '$line', got:"$'\n'"$out"
}

# 1. Everything staged → no fallback builds.
out="$(CACHED_LINUX_X64='["x86_64-unknown-linux-gnu","x86_64-unknown-linux-musl"]' \
  CACHED_LINUX_ARM64=true \
  CACHED_HOST='["x86_64-apple-darwin","aarch64-apple-darwin","x86_64-pc-windows-msvc"]' \
  STAGED_ARTIFACTS=$'bindings-x86_64-unknown-linux-gnu\nbindings-x86_64-unknown-linux-musl\nbindings-aarch64-unknown-linux-gnu\nbindings-x86_64-apple-darwin\nbindings-aarch64-apple-darwin\nbindings-x86_64-pc-windows-msvc' \
  run_plan)"
expect_line "$out" 'linux_x64_matrix=[]' "all staged"
expect_line "$out" 'build_linux_musl=false' "all staged"
expect_line "$out" 'build_linux_arm64=false' "all staged"
expect_line "$out" 'host_matrix=[]' "all staged"
expect_line "$out" 'missing_targets=[]' "all staged"
echo "ok: all staged → no fallback"

# 2. The 0.29.1 case: musl planner hit, restore failed, others staged → compile musl only.
out="$(CACHED_LINUX_X64='["x86_64-unknown-linux-gnu","x86_64-unknown-linux-musl"]' \
  CACHED_LINUX_ARM64=false CACHED_HOST='[]' \
  STAGED_ARTIFACTS='bindings-x86_64-unknown-linux-gnu' run_plan)"
expect_line "$out" 'linux_x64_matrix=[]' "musl miss"
expect_line "$out" 'build_linux_musl=true' "musl miss"
expect_line "$out" 'build_linux_arm64=false' "musl miss"
expect_line "$out" 'host_matrix=[]' "musl miss"
expect_line "$out" 'missing_targets=["x86_64-unknown-linux-musl"]' "musl miss"
echo "ok: musl restore miss → build_linux_musl"

# 3. gnu (main run 49064985601), arm64 and windows missing → matching matrices.
out="$(CACHED_LINUX_X64='["x86_64-unknown-linux-gnu"]' CACHED_LINUX_ARM64=true \
  CACHED_HOST='["aarch64-apple-darwin","x86_64-pc-windows-msvc"]' \
  STAGED_ARTIFACTS='bindings-aarch64-apple-darwin' run_plan)"
expect_line "$out" 'linux_x64_matrix=[{"target":"x86_64-unknown-linux-gnu"}]' "multi miss"
expect_line "$out" 'build_linux_arm64=true' "multi miss"
expect_line "$out" 'host_matrix=[{"target":"x86_64-pc-windows-msvc","os":"windows-latest"}]' "multi miss"
echo "ok: gnu/arm64/windows misses → matrices"

# 4. Nothing cached → nothing to do; GITHUB_OUTPUT receives the outputs.
tmp="$(mktemp)"
trap 'rm -f "$tmp"' EXIT
CACHED_LINUX_X64='' CACHED_HOST='' STAGED_ARTIFACTS='' GITHUB_OUTPUT="$tmp" bash "$script" >/dev/null 2>&1
expect_line "$(cat "$tmp")" 'host_matrix=[]' "GITHUB_OUTPUT"
expect_line "$(cat "$tmp")" 'build_linux_musl=false' "GITHUB_OUTPUT"
echo "ok: empty plan writes GITHUB_OUTPUT"

# 5. Unknown target fails closed.
if CACHED_LINUX_X64='["riscv64gc-unknown-linux-gnu"]' STAGED_ARTIFACTS='' run_plan >/dev/null; then
  fail "unknown target must fail"
fi
echo "ok: unknown target fails"

# 5b. REST branch (no STAGED_ARTIFACTS): fake curl on PATH; an expired artifact does not count.
stub="$(mktemp -d)"
trap 'rm -f "$tmp"; rm -rf "$stub"' EXIT
cat >"$stub/curl" <<'STUB'
#!/usr/bin/env bash
url="${*: -1}"
case "$url" in
  *"/actions/runs/4242/artifacts?"*"name=bindings-x86_64-unknown-linux-gnu") name=bindings-x86_64-unknown-linux-gnu; expired=false ;;
  *"/actions/runs/4242/artifacts?"*"name=bindings-x86_64-unknown-linux-musl") name=bindings-x86_64-unknown-linux-musl; expired=true ;;
  *) echo "unexpected url: $url" >&2; exit 22 ;;
esac
printf '{"total_count":1,"artifacts":[{"name":"%s","expired":%s}]}\n' "$name" "$expired"
STUB
chmod +x "$stub/curl"
out="$(env -u STAGED_ARTIFACTS -u GITHUB_OUTPUT PATH="$stub:$PATH" GITHUB_TOKEN=fake \
  GITHUB_REPOSITORY=o/r GITHUB_RUN_ID=4242 \
  CACHED_LINUX_X64='["x86_64-unknown-linux-gnu","x86_64-unknown-linux-musl"]' \
  bash "$script" 2>/dev/null)" || fail "REST branch run failed"
expect_line "$out" 'linux_x64_matrix=[]' "REST branch"
expect_line "$out" 'build_linux_musl=true' "REST branch (expired artifact counts as missing)"
echo "ok: REST artifact lookup (live staged, expired missing)"

# 6. Workflow contract (text checks: the quality host has no PyYAML).
python3 - "$wf" "$cache_action" <<'PY' || fail "stage-cached fallback workflow contract"
import re
import sys
from pathlib import Path

text = Path(sys.argv[1]).read_text(encoding="utf-8")
action = Path(sys.argv[2]).read_text(encoding="utf-8")


def job(name: str) -> str:
    m = re.search(rf"(?ms)^  {re.escape(name)}:\n(.*?)(?=^  [a-zA-Z0-9_-]+:\n|\Z)", text)
    if not m:
        raise SystemExit(f"missing job: {name}")
    return m.group(1)


for stage in ("stage-linux-x64", "stage-linux-arm64", "stage-host"):
    b = job(stage)
    if "retry_restore: 'true'" not in b:
        raise SystemExit(f"{stage}: must retry the cache restore")
    if "id: stage" not in b or 'echo "staged=false"' not in b or 'echo "staged=true"' not in b:
        raise SystemExit(f"{stage}: must report staged=true/false instead of failing on a miss")
    # A miss exits 0 only when compile_fallback is on; otherwise fail closed.
    if 'inputs.compile_fallback }}" != "true"' not in b:
        raise SystemExit(f"{stage}: miss must fail closed when compile_fallback is false")
    # Provenance refresh still runs (and can fail the job) on a real hit.
    if "write-native-artifact-manifest.sh" not in b:
        raise SystemExit(f"{stage}: manifest refresh missing")
    if "if: steps.stage.outputs.staged == 'true'" not in b:
        raise SystemExit(f"{stage}: upload must be gated on staged == 'true'")

plan = job("fallback-plan")
if "needs: [stage-linux-x64, stage-linux-arm64, stage-host]" not in plan:
    raise SystemExit("fallback-plan must need all stage jobs")
for cond in ("!cancelled()", "inputs.compile_fallback"):
    if cond not in plan:
        raise SystemExit(f"fallback-plan if: missing {cond}")
for stage in ("stage-linux-x64", "stage-linux-arm64", "stage-host"):
    if f"needs.{stage}.result != 'failure'" not in plan:
        raise SystemExit(f"fallback-plan must skip when {stage} failed hard")
if "scripts/ci/plan-stage-cached-fallback.sh" not in plan:
    raise SystemExit("fallback-plan must run plan-stage-cached-fallback.sh")

linux = job("fallback-build-linux")
if "uses: ./.github/workflows/reusable-build-linux.yml" not in linux:
    raise SystemExit("fallback-build-linux must reuse reusable-build-linux.yml")
for out in ("linux_x64_matrix", "build_linux_musl", "build_linux_arm64"):
    if f"needs.fallback-plan.outputs.{out}" not in linux:
        raise SystemExit(f"fallback-build-linux must pass {out}")
for name in ("fallback-build-linux", "fallback-build-host"):
    b = job(name)
    # Without an explicit status function GitHub adds success(), which skips the job when any
    # stage leg was skipped (e.g. only arm64 cached) and the missing binding is never built.
    for cond in ("!cancelled()", "needs.fallback-plan.result == 'success'"):
        if cond not in b:
            raise SystemExit(f"{name} if: missing {cond}")

host = job("fallback-build-host")
if "uses: ./.github/workflows/reusable-build-host.yml" not in host or "needs.fallback-plan.outputs.host_matrix" not in host:
    raise SystemExit("fallback-build-host must reuse reusable-build-host.yml with host_matrix")

if not re.search(r"(?m)^      compile_fallback:\n(?:        .*\n)*?        default: true$", text):
    raise SystemExit("compile_fallback must default to true (ship features on)")

# Composite: second restore only on retry_restore + first-restore miss, before validation.
retry = action.find("id: restore-retry")
validate = action.find("id: validate")
if retry < 0 or validate < 0 or retry > validate:
    raise SystemExit("native-binding-cache: restore-retry must run before validate")
if "inputs.retry_restore == 'true' && steps.restore.outputs.cache-hit != 'true'" not in action:
    raise SystemExit("native-binding-cache: retry must be gated on retry_restore + miss")
PY
echo "ok: stage-cached fallback workflow contract"

# 7. Callers gate test/publish on stage-cached success, which now includes the fallback compile.
for f in .github/workflows/release.yml .github/workflows/build-main.yml; do
  grep -q "uses: ./.github/workflows/reusable-stage-cached-bindings.yml" "$f" \
    || fail "$f must stage cached bindings through the reusable workflow"
  grep -q "needs.stage-cached.result == 'success' || needs.stage-cached.result == 'skipped'" "$f" \
    || fail "$f test gate on stage-cached changed"
done
echo "ok: release + main callers use the fallback-capable stage workflow"
