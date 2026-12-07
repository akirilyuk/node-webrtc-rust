#!/usr/bin/env bash
# Guard: under `set -o pipefail`, never pipe a bash `echo`/`printf` into `grep -q`.
#
# Bash's echo/printf write each line with its own write(2) when stdout is a pipe. `grep -q` exits on
# its first match, so a later write hits a closed pipe, the writer dies with SIGPIPE (141) and
# pipefail fails the pipeline although grep matched. It depends on scheduling: it passed locally and
# on one CI run and failed on another (sherpa-e2e-groups.test.sh, "must be in the serial group",
# main 35537821). Use a here-string instead: grep -q PATTERN <<<"$var".
#
# 1. The mechanism, made deterministic with a delayed second write: the pipe form fails, the
#    here-string form passes.
# 2. Scan: every scripts/**/*.sh that enables pipefail has no `echo|printf ... | grep -q` line.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"
fail() { echo "pipefail-grep-q-scan.test.sh: $*" >&2; exit 1; }

# 1. Reproduction.
if bash -c 'set -o pipefail; { printf "%s\n" a b; sleep 0.3; printf "%s\n" c; } | grep -qx a'; then
  fail "expected the pipe form to fail with SIGPIPE under pipefail (reproduction broke)"
fi
bash -c 'set -o pipefail; grep -qx a <<<"$({ printf "%s\n" a b; sleep 0.3; printf "%s\n" c; })"' \
  || fail "the here-string form must pass"

# 2. Scan. A producer builtin, a pipe, then grep with a flag cluster containing q.
PATTERN='(^|[^[:alnum:]_])(printf|echo)[[:space:]][^|]*\|[[:space:]]*grep([[:space:]]+-[A-Za-z]+)*[[:space:]]+-[A-Za-z]*q[A-Za-z]*([[:space:]]|$)'
scan() { grep -nE "$PATTERN" "$1" | grep -vE '^[0-9]+:[[:space:]]*#' || true; }

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
cat >"$tmp/bad.sh" <<'FIX'
set -euo pipefail
  printf '%s\n' "${serial[@]}" | grep -qx "$name" || fail "x"
if echo "$FILES" | grep -qE '^crates/'; then :; fi
FIX
cat >"$tmp/good.sh" <<'FIX'
set -euo pipefail
grep -qx "$name" <<<"$(printf '%s\n' "${serial[@]}")" || fail "x"
[[ "$(printf '%s\n' "$names" | grep -c .)" -eq 3 ]]
# echo "$x" | grep -q y   (comment)
FIX
[[ "$(scan "$tmp/bad.sh" | wc -l | tr -d ' ')" == 2 ]] || fail "scanner must flag both incident shapes"
[[ -z "$(scan "$tmp/good.sh")" ]] || fail "scanner flagged a safe line: $(scan "$tmp/good.sh")"

hits=""
while IFS= read -r f; do
  grep -q 'pipefail' "$f" || continue
  out="$(scan "$f")"
  [[ -z "$out" ]] || hits+="$(sed "s|^|$f:|" <<<"$out")"$'\n'
done < <(git ls-files 'scripts/*.sh' 'scripts/**/*.sh')
[[ -z "$hits" ]] || { printf '%s' "$hits" >&2; fail "echo/printf piped into grep -q under pipefail; use grep -q PATTERN <<<\"\$var\""; }
echo "pipefail-grep-q-scan.test.sh: OK"
