#!/usr/bin/env bash
# Guard: under `set -o pipefail`, never pipe anything into `grep -q`.
#
# `grep -q` (also -qE, -Eq, -qx, -E -q, --quiet, --silent) exits on its first match. Whatever writes
# into the pipe (echo, printf, git, grep, sed, awk, cat, ...) can still be writing: its next write
# hits a closed pipe, the writer dies with SIGPIPE (141) and pipefail fails the pipeline although
# grep matched. It depends on scheduling and on output size: sherpa-e2e-groups.test.sh failed on
# main 35537821 ("must be in the serial group") and passed on the next run; build.yml's musl LID
# gate (`git diff --name-only | grep -qE`) could skip the sherpa build on a large PR.
# Use a here-string instead: grep -q PATTERN <<<"$(producer)", or grep -c, or capture first.
#
# 1. The mechanism, made deterministic with a delayed second write: the pipe form fails, the
#    here-string form passes.
# 2. Scanner self-test on fixtures.
# 3. Scan: every tracked scripts/**/*.sh that enables pipefail, and .github/workflows/*.yml (run:
#    steps default to `bash -eo pipefail`). A line may carry `# sigpipe-safe: <reason>`; a marker
#    without a reason does not count.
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

# A single pipe (not ||), grep, any flags, then a quiet flag.
PATTERN='(^|[^|])\|[[:space:]]*grep([[:space:]]+(-[A-Za-z]+|--[a-z-]+(=[^[:space:]]*)?))*[[:space:]]+(-[A-Za-z]*q[A-Za-z]*|--quiet|--silent)([[:space:]]|$)'
# Prints offending "<line>:<text>"; skips comment lines and lines with a reasoned allow marker.
scan() {
  grep -nE "$PATTERN" "$1" | grep -vE '^[0-9]+:[[:space:]]*#' | grep -vE '# sigpipe-safe:[[:space:]]*[^[:space:]]' || true
}

# 2. Self-test.
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
cat >"$tmp/bad.sh" <<'FIX'
set -euo pipefail
  printf '%s\n' "${serial[@]}" | grep -qx "$name" || fail "x"
if echo "$FILES" | grep -qE '^crates/'; then :; fi
if git diff --name-only "$A...$B" | grep -qE '^crates/speech/'; then :; fi
grep -v '^#' "$f" | grep -E -q -- "$flag" || fail "x"
git grep -n X -- .github | grep --quiet .
ldconfig -p | grep -q lib # sigpipe-safe:
FIX
cat >"$tmp/good.sh" <<'FIX'
set -euo pipefail
grep -qx "$name" <<<"$(printf '%s\n' "${serial[@]}")" || fail "x"
[[ "$(printf '%s\n' "$names" | grep -c .)" -eq 3 ]]
grep -q a "$f" || grep -q b "$f" || fail "x"
# echo "$x" | grep -q y   (comment)
ldconfig -p | grep -q lib # sigpipe-safe: ldconfig output is read in full before grep starts
FIX
[[ "$(scan "$tmp/bad.sh" | wc -l | tr -d ' ')" == 6 ]] || fail "scanner must flag all 6 bad lines, got: $(scan "$tmp/bad.sh")"
[[ -z "$(scan "$tmp/good.sh")" ]] || fail "scanner flagged a safe line: $(scan "$tmp/good.sh")"

# 3. Scan.
hits=""
while IFS= read -r f; do
  [[ "$f" == scripts/ci/pipefail-grep-q-scan.test.sh ]] && continue  # its own reproduction and fixtures
  case "$f" in
    .github/workflows/*) ;;
    *) grep -q 'pipefail' "$f" || continue ;;
  esac
  out="$(scan "$f")"
  [[ -z "$out" ]] || hits+="$(sed "s|^|$f:|" <<<"$out")"$'\n'
done < <(git ls-files 'scripts/*.sh' 'scripts/**/*.sh' '.github/workflows/*.yml' '.github/workflows/*.yaml')
[[ -z "$hits" ]] || { printf '%s' "$hits" >&2; fail "pipe into grep -q under pipefail; use grep -q PATTERN <<<\"\$(producer)\""; }
echo "pipefail-grep-q-scan.test.sh: OK"
