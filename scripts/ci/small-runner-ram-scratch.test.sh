#!/usr/bin/env bash
# Guards two nwr-small node-disk write fixes (staging ARC, 2026-12-22):
#   1. build-main.yml "Assemble native main bundle" links ci-artifacts/ and native-main-bundle/
#      to /__w/_ram (RAM disk on nwr-small job pods) before it downloads the binding artifacts.
#   2. Tests that spawn a child with a scrubbed env (`PATH: process.env.PATH` only) also forward
#      RUSTUP_HOME and CARGO_HOME. The bench CLI runs `rustc --version`; without RUSTUP_HOME
#      rustup falls back to ~/.rustup and downloads the whole rust-toolchain.toml toolchain
#      (0.65 GB) in every Typecheck & lint job instead of using the ci-build image's /usr/local.
# Each check has a negative fixture so it cannot pass vacuously.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"

# Prints the lines of job $2 in workflow $1 (from "  <job>:" to the next two-space job key).
job_block() {
  awk -v job="  $2:" '
    $0 == job { inside = 1; next }
    inside && /^  [A-Za-z0-9_-]+:[[:space:]]*$/ { exit }
    inside { print }
  ' "$1"
}

check_assemble_ram_scratch() {
  local f="$1" block link_line dl_line d
  block="$(job_block "$f" assemble-native-bundle)"
  if [ -z "$block" ]; then
    echo "$f: job assemble-native-bundle not found" >&2
    return 1
  fi
  dl_line="$(grep -n 'uses: actions/download-artifact@' <<<"$block" | head -1 | cut -d: -f1)"
  if [ -z "$dl_line" ]; then
    echo "$f: assemble-native-bundle has no actions/download-artifact step" >&2
    return 1
  fi
  link_line="$(grep -n 'ln -s "/__w/_ram/\$d" "\$GITHUB_WORKSPACE/\$d"' <<<"$block" | head -1 | cut -d: -f1)"
  if [ -z "$link_line" ] || [ "$link_line" -ge "$dl_line" ]; then
    echo "$f: assemble-native-bundle must link its scratch dirs to /__w/_ram before download-artifact" >&2
    return 1
  fi
  for d in ci-artifacts native-main-bundle; do
    if ! grep -Eq "for d in ([^;]* )?$d( |;)" <<<"$block"; then
      echo "$f: assemble-native-bundle RAM scratch loop must include $d" >&2
      return 1
    fi
  done
  if ! grep -q 'mkdir -p "/__w/_ram/\$d"' <<<"$block"; then
    echo "$f: assemble-native-bundle must mkdir -p /__w/_ram/<dir> (works without the RAM mount)" >&2
    return 1
  fi
  return 0
}

check_toolchain_env_forwarded() {
  local f="$1" n_path n_rustup n_cargo
  n_path="$(grep -c 'PATH: process\.env\.PATH' "$f" || true)"
  n_rustup="$(grep -c 'RUSTUP_HOME: process\.env\.RUSTUP_HOME' "$f" || true)"
  n_cargo="$(grep -c 'CARGO_HOME: process\.env\.CARGO_HOME' "$f" || true)"
  if [ "$n_rustup" -lt "$n_path" ] || [ "$n_cargo" -lt "$n_path" ]; then
    echo "$f: $n_path scrubbed child env(s) with PATH but RUSTUP_HOME x$n_rustup, CARGO_HOME x$n_cargo; forward both (rustup otherwise downloads the toolchain into ~/.rustup)" >&2
    return 1
  fi
  return 0
}

failed=0
echo "==> Assemble native main bundle uses the /__w/_ram scratch"
check_assemble_ram_scratch .github/workflows/build-main.yml || failed=1

echo "==> scrubbed child envs forward RUSTUP_HOME and CARGO_HOME"
while IFS= read -r f; do
  check_toolchain_env_forwarded "$f" || failed=1
done < <(git ls-files -- '*.mjs' '*.js' '*.ts' '*.cjs' | xargs grep -l 'PATH: process\.env\.PATH' 2>/dev/null || true)
[ "$failed" -eq 0 ] || exit 1

# Negative fixtures: both checks must bite.
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

cat >"$tmp/build-main.yml" <<'YAML'
jobs:
  assemble-native-bundle:
    name: Assemble native main bundle
    steps:
      - uses: actions/checkout@v4
      - name: Download all binding artifacts
        uses: actions/download-artifact@v4
        with:
          path: ci-artifacts
  other:
    steps:
      - run: ln -s "/__w/_ram/$d" "$GITHUB_WORKSPACE/$d"
YAML
if check_assemble_ram_scratch "$tmp/build-main.yml" 2>/dev/null; then
  echo "self-test failed: Assemble without the /__w/_ram link was accepted" >&2
  exit 1
fi

cat >"$tmp/link-after.yml" <<'YAML'
jobs:
  assemble-native-bundle:
    steps:
      - uses: actions/download-artifact@v4
      - run: |
          for d in ci-artifacts native-main-bundle; do
            mkdir -p "/__w/_ram/$d"
            ln -s "/__w/_ram/$d" "$GITHUB_WORKSPACE/$d"
          done
YAML
if check_assemble_ram_scratch "$tmp/link-after.yml" 2>/dev/null; then
  echo "self-test failed: /__w/_ram link after download-artifact was accepted" >&2
  exit 1
fi

cat >"$tmp/scrubbed.test.mjs" <<'JS'
spawnSync(process.execPath, [cli], {
  env: {
    PATH: process.env.PATH,
    RUSTUP_HOME: process.env.RUSTUP_HOME,
  },
})
JS
if check_toolchain_env_forwarded "$tmp/scrubbed.test.mjs" 2>/dev/null; then
  echo "self-test failed: scrubbed env without CARGO_HOME was accepted" >&2
  exit 1
fi

echo "small-runner-ram-scratch.test.sh: OK"
