#!/usr/bin/env bash
# Guards the Sherpa roundtrip groups in run-sherpa-example-ci.sh and its job pool:
#   1. every start:roundtrip* / start:record script of the example is in exactly one of
#      SHERPA_ROUNDTRIP_E2E_SERIAL / SHERPA_ROUNDTRIP_E2E_PARALLEL, except the reviewed not-in-CI
#      list (the load benchmarks, which were never part of the CI list); no duplicates;
#   2. the timing-sensitive scripts (barge-in, utterance timing, ...) are in the serial group;
#   3. the pool runs at most SHERPA_E2E_PARALLEL scripts at a time, reports a failing name after
#      draining, leaves no background process, keeps list order at width 1 and runs the serial
#      group after the parallel group. The pool is driven without real roundtrips through the hidden
#      hooks SHERPA_E2E_DRY_COMMAND (replaces the roundtrip; $1 = npm script) and SHERPA_E2E_ONLY;
#   4. run-sherpa-roundtrip-e2e.sh runs ensure_speaker_fixtures before start:roundtrip-noisy-bystander
#      and `ensure_speaker_fixtures nopause` before start:roundtrip-noisy-bystander-nopause (every
#      path that runs them, including the stress workflow) and not before other scripts.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"
CI_SCRIPT="scripts/ci/run-sherpa-example-ci.sh"
PKG="examples/voice-agent-local-sherpa/package.json"

fail() { echo "sherpa-e2e-groups.test.sh: $*" >&2; exit 1; }

# Scripts that exist in package.json but were never in the CI list (load benchmarks; the CI variant
# is start:roundtrip-load-ci). Adding a name here needs a reason.
NOT_IN_CI=(start:roundtrip-load start:roundtrip-load-cached)

groups="$(bash "$CI_SCRIPT" groups)"
serial=() parallel=()
while read -r kind name; do
  case "$kind" in
    serial) serial+=("$name") ;;
    parallel) parallel+=("$name") ;;
    *) fail "unexpected groups line: $kind $name" ;;
  esac
done <<<"$groups"
[[ ${#serial[@]} -gt 0 && ${#parallel[@]} -gt 0 ]] || fail "both groups must be non-empty"

# 1. Membership.
dups="$(printf '%s\n' "${serial[@]}" "${parallel[@]}" | sort | uniq -d)"
[[ -z "$dups" ]] || fail "in more than one place: $dups"

pkg_scripts="$(grep -oE '^[[:space:]]*"start:(roundtrip[A-Za-z0-9-]*|record)"' "$PKG" | tr -d ' "' | sort)"
[[ -n "$pkg_scripts" ]] || fail "found no start:roundtrip*/start:record scripts in $PKG"
expected="$pkg_scripts"
for name in "${NOT_IN_CI[@]}"; do
  grep -qx "$name" <<<"$pkg_scripts" || fail "not-in-CI entry $name is not a script in $PKG (stale)"
  expected="$(grep -vx "$name" <<<"$expected")"
done
actual="$(printf '%s\n' "${serial[@]}" "${parallel[@]}" | sort)"
if [[ "$actual" != "$expected" ]]; then
  echo "expected (package.json minus not-in-CI):" >&2; echo "$expected" >&2
  echo "actual (serial + parallel):" >&2; echo "$actual" >&2
  fail "the two groups must cover exactly the roundtrip scripts that run in CI"
fi
# The CI list had 19 entries when the list was split; fewer means an entry was dropped.
[[ $(( ${#serial[@]} + ${#parallel[@]} )) -ge 19 ]] || fail "fewer than the 19 original roundtrip entries"

# step-timeouts (read by roundtrip-ci-step-budget.test.ts) covers both groups.
caps="$(bash "$CI_SCRIPT" step-timeouts | cut -d' ' -f1 | sort)"
[[ "$caps" == "$actual" ]] || fail "step-timeouts must list exactly the entries of both groups"

# 2. Timing-sensitive and CPU-heavy (10-session lid-multi) scripts stay serial.
for name in start:roundtrip-utterance-timing start:roundtrip-c1-timeouts start:roundtrip-slow-final \
  start:roundtrip-barge-in start:roundtrip-barge-in-buffered start:roundtrip-noisy-bystander start:roundtrip-noisy-bystander-nopause \
  start:roundtrip-counting-barge-recovery start:roundtrip-concurrent-multi-client start:roundtrip-load-ci start:roundtrip-barge-replay \
  start:roundtrip-counting-echo-lid-multi; do
  # Here-string, not a pipe: under pipefail, grep -q exiting on an early match makes printf's next
  # line-buffered write die with SIGPIPE (141), and the pipeline fails although the name is there.
  grep -qx "$name" <<<"$(printf '%s\n' "${serial[@]}")" || fail "$name must be in the serial group"
done
for name in "${serial[@]}"; do
  case "$name" in
    start:roundtrip-utterance-timing | start:roundtrip-c1-timeouts | start:roundtrip-slow-final | \
      start:roundtrip-barge-in | start:roundtrip-barge-in-buffered | start:roundtrip-noisy-bystander | start:roundtrip-noisy-bystander-nopause | \
      start:roundtrip-counting-barge-recovery | \
      start:roundtrip-concurrent-multi-client | start:roundtrip-load-ci | start:roundtrip-barge-replay | start:roundtrip-counting-echo-lid-multi) ;;
    *) fail "$name is in the serial group but not in the reviewed timing-sensitive list" ;;
  esac
done

# Width: SHERPA_E2E_PARALLEL, else 3 on CI and 1 elsewhere.
# 2, not 3: with ~1 core per roundtrip the voice pipeline starves and STT mishears (reproduced 2026-10-23).
[[ "$(env -u SHERPA_E2E_PARALLEL CI=true bash "$CI_SCRIPT" parallel-width)" == 2 ]] || fail "default width on CI must be 2 (CPU headroom per roundtrip)"
[[ "$(env -u SHERPA_E2E_PARALLEL -u CI bash "$CI_SCRIPT" parallel-width)" == 1 ]] || fail "default width off CI must be 1"
[[ "$(SHERPA_E2E_PARALLEL=5 CI=true bash "$CI_SCRIPT" parallel-width)" == 5 ]] || fail "SHERPA_E2E_PARALLEL must override"
if SHERPA_E2E_PARALLEL=0 bash "$CI_SCRIPT" parallel-width >/dev/null 2>&1; then fail "width 0 must be rejected"; fi

# 3. Pool behaviour.
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
only_parallel="$(IFS=,; echo "${parallel[*]}")"
# Run the roundtrip phase with the dry hook. Usage: pool <width> <only> <dry command> <out file>; echoes the exit code.
# HOST_LOAD_GUARD=0: every member first waits in host-load-guard.sh for headroom (load1 below
# 0.7 x ncpu, polled every 5 s). On a loaded host (the local release gate next to a cargo build)
# that wait delayed members by whole poll periods, so this test measured the guard, not the pool.
# The guard has its own test (host-load-guard.test.sh).
pool() {
  local width="$1" only="$2" dry="$3" out="$4" rc=0
  HOST_LOAD_GUARD=0 SHERPA_E2E_PARALLEL="$width" SHERPA_E2E_ONLY="$only" SHERPA_E2E_DRY_COMMAND="$dry" \
    SHERPA_E2E_LOG_DIR="$tmp/logs" CI_STEP_TIMEOUT_DISABLE=1 \
    bash "$CI_SCRIPT" roundtrips >"$out" 2>&1 || rc=$?
  echo "$rc"
}

# Width 1 behaves like the serial runner: list order, plain step output, no pool header.
rm -rf "$tmp/logs"
rc="$(pool 1 "" 'echo "ran $1"' "$tmp/w1.out")"
[[ "$rc" == 0 ]] || { cat "$tmp/w1.out" >&2; fail "width 1 run failed (exit $rc)"; }
# start:roundtrip-barge-in runs a second time right after itself with SHERPA_VAD_PROVIDER=adaptive.
expected_order="$(printf 'ran %s\n' "${parallel[@]}" "${serial[@]}" | awk '{print} $2 == "start:roundtrip-barge-in" {print}')"
[[ "$(grep -E '^ran ' "$tmp/w1.out")" == "$expected_order" ]] || fail "width 1 must run the parallel group then the serial group in list order"
if grep -q '\[sherpa e2e parallel\]' "$tmp/w1.out"; then fail "width 1 must not use the pool"; fi
[[ ! -d "$tmp/logs" ]] || fail "width 1 must not write pool logs"

# 4. Every path that runs start:roundtrip-noisy-bystander gets its generated scenes: the stress
#    workflow calls run-sherpa-roundtrip-e2e.sh directly, so that script must run the fixture step
#    before npm (and only for that script). Driven with a copy of the script, a stub helper and a stub npm.
FIXTURE_HELPER="scripts/ci/ensure-speaker-fixtures.sh"
[[ -f "$FIXTURE_HELPER" ]] || fail "missing $FIXTURE_HELPER"
bash -c "ROOT='$ROOT'; source '$FIXTURE_HELPER'; declare -F ensure_speaker_fixtures >/dev/null" \
  || fail "$FIXTURE_HELPER must define ensure_speaker_fixtures"
for flag in '--main-levels -26' '--min-turn-gap-ms 2500' '--bystander-db -15' '--babble-clear-ms 1000' '--babble-clear-pull' '--long-bystanders 2' '--long-bystander-db -6' '--only s3_test_m15'; do
  # Code lines only: the helper's header comment names the flags too.
  grep -qF -- "$flag" <<<"$(grep -v '^[[:space:]]*#' "$FIXTURE_HELPER")" || fail "$FIXTURE_HELPER lost the scene arg: $flag"
done
for flag in '--other-to-caller 8' '--only s4_test_n' 'speaker-fixtures-nopause'; do
  grep -qF -- "$flag" <<<"$(grep -v '^[[:space:]]*#' "$FIXTURE_HELPER")" || fail "$FIXTURE_HELPER lost the no-pause scene arg: $flag"
done
grep -qF 'ensure_speaker_fixtures nopause' "$CI_SCRIPT" \
  || fail "$CI_SCRIPT must generate the no-pause scenes before its roundtrip steps"
# Re-roll mode: the stress workflow input reaches the helper, which then ignores the stamp and
# generates from an empty cache (fresh Piper roll per iteration, as on fresh CI containers).
grep -qF -- '"${SPEAKER_FIXTURES_REROLL:-0}"' <<<"$(grep -v '^[[:space:]]*#' "$FIXTURE_HELPER")" \
  || fail "$FIXTURE_HELPER must honour SPEAKER_FIXTURES_REROLL"
grep -q 'args+=(--cache "$cache_dir")' "$FIXTURE_HELPER" \
  || fail "$FIXTURE_HELPER re-roll must pass a fresh --cache dir"
grep -qE "SPEAKER_FIXTURES_REROLL: \\$\\{\\{ inputs.reroll_fixtures" .github/workflows/sherpa-e2e-stress.yml \
  || fail "sherpa-e2e-stress.yml must map input reroll_fixtures to SPEAKER_FIXTURES_REROLL"
grep -qE '^source "\$ROOT/scripts/ci/ensure-speaker-fixtures.sh"' "$CI_SCRIPT" \
  || fail "$CI_SCRIPT calls ensure_speaker_fixtures but does not source $FIXTURE_HELPER"
fr="$tmp/fixture-root"
mkdir -p "$fr/scripts/ci" "$fr/bin"
cp scripts/ci/run-sherpa-roundtrip-e2e.sh "$fr/scripts/ci/"
: >"$fr/scripts/export-sherpa-local-models.sh"
cat >"$fr/scripts/ci/ensure-speaker-fixtures.sh" <<'STUB'
ensure_speaker_fixtures() { echo "fixtures${1:+ $1}" >>"$FIXTURE_CALLS"; }
STUB
cat >"$fr/bin/npm" <<'STUB'
#!/usr/bin/env bash
echo "npm $2" >>"$FIXTURE_CALLS"
STUB
chmod +x "$fr/bin/npm"
for s in start:roundtrip-noisy-bystander start:roundtrip-noisy-bystander-nopause start:roundtrip-counting; do
  : >"$tmp/fixture-calls"
  FIXTURE_CALLS="$tmp/fixture-calls" PATH="$fr/bin:$PATH" SHERPA_E2E_AUDIO_TAP=0 \
    bash "$fr/scripts/ci/run-sherpa-roundtrip-e2e.sh" "$s" >/dev/null 2>&1 \
    || fail "run-sherpa-roundtrip-e2e.sh $s failed with stubs"
  if [[ "$s" == start:roundtrip-noisy-bystander ]]; then
    expected="$(printf 'fixtures\nnpm %s' "$s")"
  elif [[ "$s" == start:roundtrip-noisy-bystander-nopause ]]; then
    expected="$(printf 'fixtures nopause\nnpm %s' "$s")"
  else
    expected="npm $s"
  fi
  [[ "$(cat "$tmp/fixture-calls")" == "$expected" ]] \
    || fail "run-sherpa-roundtrip-e2e.sh $s: expected calls [$expected], got [$(tr '\n' ' ' <"$tmp/fixture-calls")] (noisy-bystander needs ensure_speaker_fixtures before npm)"
done

# Re-roll behaviour, driven through the real helper with a stub ci-step.sh: once per process tree,
# a fresh --cache dir that is removed afterwards (also on failure), no stamp; a normal call after it
# regenerates and stamps the args.
rr="$tmp/reroll-root"
rr_out="$rr/examples/voice-agent-local-sherpa/.models/speaker-fixtures"
mkdir -p "$rr/scripts/ci" "$rr/examples/voice-agent-local-sherpa/.models/speaker"
echo model >"$rr/examples/voice-agent-local-sherpa/.models/speaker/nemo_en_titanet_small.onnx"
rr_phrases="$rr/examples/voice-agent-local-sherpa/stt-phrase-qualification.json"
echo '{"phrases":[]}' >"$rr_phrases"
rr_exclusions="$rr/examples/voice-agent-local-sherpa/stt-phrase-exclusions.json"
echo '{"excluded":[]}' >"$rr_exclusions"
cat >"$rr/scripts/ci/ci-step.sh" <<'STUB'
#!/usr/bin/env bash
echo "$*" >>"$REROLL_CALLS"
cache="" out=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --cache) cache="$2"; shift ;;
    --out) out="$2"; shift ;;
  esac
  shift
done
if [[ -n "$cache" ]]; then
  [[ -d "$cache" ]] || exit 3
  echo "$cache" >>"$REROLL_CACHES"
fi
mkdir -p "$out" && echo '{}' >"$out/manifest.json"
exit "${STUB_RC:-0}"
STUB
export REROLL_CALLS="$tmp/reroll-calls" REROLL_CACHES="$tmp/reroll-caches"
: >"$REROLL_CALLS"
: >"$REROLL_CACHES"
rr_run() {
  env -u SPEAKER_FIXTURES_REROLLED bash -c \
    "ROOT='$rr'; source '$ROOT/$FIXTURE_HELPER'; ensure_speaker_fixtures${2:+ && ensure_speaker_fixtures}" \
    >/dev/null 2>&1 <<<"" && return 0
  return 1
}
rr_lines() { wc -l <"$REROLL_CALLS" | tr -d ' '; }
SPEAKER_FIXTURES_REROLL=1 rr_run once twice || fail "re-roll: two calls in one process failed"
[[ "$(rr_lines)" == 1 ]] || fail "re-roll: two calls in one process must generate once, got $(rr_lines)"
grep -qF -- '--cache ' "$REROLL_CALLS" || fail "re-roll: generation must pass --cache"
[[ ! -e "$(tail -n 1 "$REROLL_CACHES")" ]] || fail "re-roll: cache dir $(tail -n 1 "$REROLL_CACHES") left behind"
[[ ! -e "$rr_out/.speaker-fixtures-args" ]] || fail "re-roll: must not write the stamp"
SPEAKER_FIXTURES_REROLL=1 rr_run once || fail "re-roll: a second process failed"
[[ "$(rr_lines)" == 2 ]] || fail "re-roll: a new process must generate again, got $(rr_lines) calls"
if STUB_RC=1 SPEAKER_FIXTURES_REROLL=1 rr_run once; then fail "re-roll: a failed generation must return non-zero"; fi
[[ "$(wc -l <"$REROLL_CACHES" | tr -d ' ')" == 3 ]] || fail "re-roll: the failing call did not reach the generator with a cache"
[[ ! -e "$(tail -n 1 "$REROLL_CACHES")" ]] || fail "re-roll: cache dir of the failed call left behind"
rr_run once || fail "normal call after re-roll failed"
[[ "$(rr_lines)" == 4 ]] || fail "normal call after re-roll must generate, got $(rr_lines) calls"
last="$(tail -n 1 "$REROLL_CALLS")"
[[ "$last" != *"--cache "* ]] || fail "normal call must not pass --cache"
rr_sha="$(shasum -a 256 "$rr_phrases" | cut -d' ' -f1)"
rr_ex_sha="$(shasum -a 256 "$rr_exclusions" | cut -d' ' -f1)"
[[ -f "$rr_out/.speaker-fixtures-args" && "$(cat "$rr_out/.speaker-fixtures-args")" == "${last#*--example speaker_fixtures -- } phrases-sha256=$rr_sha exclusions-sha256=$rr_ex_sha" ]] \
  || fail "normal call must stamp exactly the generator args, the phrase table hash and the exclusion list hash"
rr_run once || fail "normal call with an unchanged stamp failed"
[[ "$(rr_lines)" == 4 ]] || fail "unchanged args and phrase table must not regenerate, got $(rr_lines) calls"
echo '{"phrases":[{"phrase":"x"}]}' >"$rr_phrases"
rr_run once || fail "normal call after a phrase table change failed"
[[ "$(rr_lines)" == 5 ]] || fail "a changed phrase table must regenerate the scenes, got $(rr_lines) calls"
echo '{"excluded":[{"phrase":"x","reason":"r"}]}' >"$rr_exclusions"
rr_run once || fail "normal call after an exclusion list change failed"
[[ "$(rr_lines)" == 6 ]] || fail "a changed exclusion list must regenerate the scenes, got $(rr_lines) calls"

if ! bash -c '(( BASH_VERSINFO[0] > 4 || (BASH_VERSINFO[0] == 4 && BASH_VERSINFO[1] >= 3) ))'; then
  echo "sherpa-e2e-groups.test.sh: bash < 4.3 (no wait -n); skipping the width > 1 cases"
  echo "sherpa-e2e-groups.test.sh: OK (width 1 only)"
  exit 0
fi

# Width 3: the pool runs exactly 3 members at a time, every entry has a log. Asserted on concurrency,
# not wall-clock (a loaded host stretches any timing). Each member appends "start <name>" to an event
# file, then waits at a barrier until its batch of 3 (by its rank among the "start" lines; the last
# batch: all entries) has started, then
# appends "end <name>" and exits. A pool that runs fewer than 3 at a time never fills a batch: the
# member gives up after a bound that only a broken pool reaches and records "barrier <name>". The
# appends are ordered (O_APPEND), and the pool starts a member only after another exited, so the
# running count replayed from the file never exceeds the pool's real concurrency.
rm -rf "$tmp/logs"
ev="$tmp/w3.events"
: >"$ev"
n_par=${#parallel[@]}
w3_dry="echo \"start \$1\" >>'$ev'
i=\$(grep '^start ' '$ev' | grep -nx \"start \$1\" | head -n 1 | cut -d: -f1)
target=\$(( (i + 2) / 3 * 3 )); (( target > $n_par )) && target=$n_par
ok=0
for _ in \$(seq 1 400); do
  if [[ \$(grep -c '^start ' '$ev') -ge \$target ]]; then ok=1; break; fi
  sleep 0.05
done
[[ \$ok == 1 ]] || echo \"barrier \$1\" >>'$ev'
echo \"ran \$1\"
echo \"end \$1\" >>'$ev'"
rc="$(pool 3 "$only_parallel" "$w3_dry" "$tmp/w3.out")"
[[ "$rc" == 0 ]] || { cat "$tmp/w3.out" >&2; fail "width 3 run failed (exit $rc)"; }
max_running="$(awk '$1 == "start" {r++; if (r > m) m = r} $1 == "end" {r--} END {print m + 0}' "$ev")"
[[ "$max_running" -le 3 ]] || fail "width 3 ran up to $max_running members at a time (expected at most 3)"
if grep -q '^barrier ' "$ev"; then
  fail "width 3: the pool never had 3 members running at once (barrier not reached: $(grep '^barrier ' "$ev" | tr '\n' ' '))"
fi
[[ "$max_running" == 3 ]] || fail "width 3 ran at most $max_running members at a time (expected exactly 3)"
[[ "$(grep -c '^start ' "$ev")" == "$n_par" && "$(grep -c '^end ' "$ev")" == "$n_par" ]] \
  || fail "width 3: expected $n_par starts and ends, got: $(tr '\n' ' ' <"$ev")"
for name in "${parallel[@]}"; do
  [[ -s "$tmp/logs/$name.log" ]] || fail "no log for $name"
  grep -Fq "==> [sherpa e2e parallel] $name (exit 0)" "$tmp/w3.out" || fail "no header for $name"
  grep -Fq "ran $name" "$tmp/logs/$name.log" || fail "log of $name lacks its own output"
done

# Width 3 on the full list: the whole parallel group is reported before the first serial script starts.
rm -rf "$tmp/logs"
rc="$(pool 3 "" 'echo "ran $1"' "$tmp/full.out")"
[[ "$rc" == 0 ]] || { cat "$tmp/full.out" >&2; fail "full width 3 run failed (exit $rc)"; }
last_header="$(grep -n '^==> \[sherpa e2e parallel\]' "$tmp/full.out" | tail -1 | cut -d: -f1)"
first_serial="$(grep -n "^ran ${serial[0]}\$" "$tmp/full.out" | head -1 | cut -d: -f1)"
[[ -n "$last_header" && -n "$first_serial" && "$last_header" -lt "$first_serial" ]] \
  || fail "the serial group must start after the parallel group has finished"
serial_expected="$(printf 'ran %s\n' "${serial[@]}" | awk '{print} $2 == "start:roundtrip-barge-in" {print}')"
[[ "$(grep -E '^ran ' "$tmp/full.out" | tail -n "$(printf '%s\n' "$serial_expected" | wc -l | tr -d ' ')")" == "$serial_expected" ]] \
  || fail "the serial group must run in list order"

# One failing entry: non-zero exit, the name is reported, the others still ran, nothing is left behind.
marker="sherpa-e2e-groups-marker-$$"
rm -rf "$tmp/logs"
rc="$(pool 3 "$only_parallel" "# $marker
if [[ \"\$1\" == start:record ]]; then echo failing-on-purpose; exit 3; fi
sleep 1" "$tmp/fail.out")"
[[ "$rc" != 0 ]] || fail "a failing entry must make the run fail"
grep -Fq "==> [sherpa e2e parallel] start:record (exit 3)" "$tmp/fail.out" || fail "failing entry header missing"
grep -Fq "FAILED (1/${#parallel[@]}): start:record (exit 3)" "$tmp/fail.out" || fail "failing name not reported"
grep -Fq "failing-on-purpose" "$tmp/fail.out" || fail "the failing entry's log must be printed"
for name in "${parallel[@]}"; do
  grep -Fq "==> [sherpa e2e parallel] $name (exit" "$tmp/fail.out" || fail "$name did not finish after a sibling failed"
done
if pgrep -f "$marker" >/dev/null 2>&1; then fail "background processes left after a failed run"; fi

# A signal mid-run kills the whole pool (needs pgrep to find the children).
if command -v pgrep >/dev/null 2>&1; then
  rm -rf "$tmp/logs"
  marker="sherpa-e2e-groups-kill-$$"
  HOST_LOAD_GUARD=0 SHERPA_E2E_PARALLEL=3 SHERPA_E2E_ONLY="$only_parallel" SHERPA_E2E_DRY_COMMAND="# $marker
sleep 30" SHERPA_E2E_LOG_DIR="$tmp/logs" CI_STEP_TIMEOUT_DISABLE=1 \
    bash "$CI_SCRIPT" roundtrips >"$tmp/kill.out" 2>&1 &
  runner=$!
  for _ in $(seq 1 50); do
    [[ "$(pgrep -f "$marker" | wc -l)" -ge 3 ]] && break
    sleep 0.2
  done
  pgrep -f "$marker" >/dev/null || fail "pool never started its members"
  kill -TERM "$runner" 2>/dev/null || true
  wait "$runner" 2>/dev/null || true
  sleep 1
  if pgrep -f "$marker" >/dev/null 2>&1; then
    pkill -f "$marker" 2>/dev/null || true
    fail "SIGTERM left pool members running"
  fi
fi

echo "sherpa-e2e-groups.test.sh: OK"
