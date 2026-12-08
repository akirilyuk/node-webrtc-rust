#!/usr/bin/env bash
# Guard for host-load-guard.sh (test.load-client-starved): wait returns at once under the threshold,
# waits and logs waitedMs when load drops, times out with 75, and a failure under high load is
# INCONCLUSIVE (75) while a failure under low load keeps its exit code.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
G="$ROOT/scripts/ci/host-load-guard.sh"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

fail() { echo "FAIL: $*" >&2; exit 1; }
export HOST_LOAD_GUARD=1 HOST_LOAD_NCPU=10 HOST_LOAD_MAX_RATIO=0.7 HOST_LOAD_POLL_S=1
# threshold = 7.00

[[ "$(bash "$G" threshold)" == "7.00" ]] || fail "threshold != 7.00"

# A sample command that replays a file of values, one per call, and repeats the last one.
seq_cmd() {
  echo "f=$1; head -n1 \$f; if [ \$(wc -l <\$f) -gt 1 ]; then sed 1d \$f >\$f.n; mv \$f.n \$f; fi"
}

# 1. below threshold: returns immediately, silent
HOST_LOAD_SAMPLE_CMD='echo 3.5' bash "$G" wait t >"$TMP/1.out" 2>&1 || fail "wait below threshold failed"
[[ ! -s "$TMP/1.out" ]] || fail "wait below threshold printed: $(cat "$TMP/1.out")"
echo "ok: below threshold returns immediately"

# 2. above, then below: waits, logs waitedMs, proceeds
printf '20\n20\n2\n' >"$TMP/seq"
HOST_LOAD_SAMPLE_CMD="$(seq_cmd "$TMP/seq")" HOST_LOAD_WAIT_MAX_S=30 \
  bash "$G" wait t >"$TMP/2.out" 2>&1 || fail "wait above-then-below failed"
grep -q 'waiting before t: load1=20' "$TMP/2.out" || fail "missing waiting line: $(cat "$TMP/2.out")"
grep -Eq 'proceeding with t: load1=2 < threshold=7.00 waitedMs=[0-9]+' "$TMP/2.out" || fail "missing waitedMs line: $(cat "$TMP/2.out")"
echo "ok: waits then proceeds, logs waitedMs"

# 3. always above: times out with 75
rc=0
HOST_LOAD_SAMPLE_CMD='echo 50' HOST_LOAD_WAIT_MAX_S=2 bash "$G" wait t >"$TMP/3.out" 2>&1 || rc=$?
[[ "$rc" -eq 75 ]] || fail "timeout rc $rc != 75"
grep -q 'INCONCLUSIVE' "$TMP/3.out" || fail "timeout must say INCONCLUSIVE"
echo "ok: always above times out with 75"

# 4. failure with peak above threshold: INCONCLUSIVE, 75
rc=0
bash "$G" verdict 60 1 >"$TMP/4.out" 2>&1 || rc=$?
[[ "$rc" -eq 75 ]] || fail "verdict high-peak rc $rc != 75"
grep -q '^INCONCLUSIVE: host load (peak load1=60, threshold=11.00)$' "$TMP/4.out" || fail "verdict text: $(cat "$TMP/4.out")"
echo "ok: failure under high load is INCONCLUSIVE"

# 5. failure with peak below threshold: normal failure; a pass under load stays a pass
rc=0
bash "$G" verdict 3 1 >"$TMP/5.out" 2>&1 || rc=$?
[[ "$rc" -eq 1 ]] || fail "verdict low-peak rc $rc != 1"
if grep -q INCONCLUSIVE "$TMP/5.out"; then fail "low-peak failure must not be INCONCLUSIVE"; fi
bash "$G" verdict 99 0 >/dev/null 2>&1 || fail "a pass under load must stay a pass"
echo "ok: low-load failure is a normal failure; pass under load passes"

# 6. monitor records the peak
printf '4\n9\n' >"$TMP/mseq"
HOST_LOAD_SAMPLE_CMD="$(seq_cmd "$TMP/mseq")" bash "$G" monitor "$TMP/peak" 1 >/dev/null 2>&1 &
mp=$!
sleep 3.5
kill "$mp" 2>/dev/null || true
wait "$mp" 2>/dev/null || true
[[ "$(cat "$TMP/peak")" == "9" ]] || fail "monitor peak $(cat "$TMP/peak") != 9"
echo "ok: monitor keeps the peak"

# 7. disabled / GitHub Actions default / no source: no-ops
HOST_LOAD_GUARD=0 HOST_LOAD_SAMPLE_CMD='echo 99' bash "$G" wait t || fail "disabled guard must no-op"
env -u HOST_LOAD_GUARD GITHUB_ACTIONS=true HOST_LOAD_SAMPLE_CMD='echo 99' bash "$G" wait t || fail "default under GitHub Actions must no-op"
rc=0
env -u HOST_LOAD_GUARD GITHUB_ACTIONS=true bash "$G" verdict 99 3 >/dev/null 2>&1 || rc=$?
[[ "$rc" -eq 3 ]] || fail "verdict under GitHub Actions default must keep rc (got $rc)"
HOST_LOAD_SAMPLE_CMD='echo n/a' bash "$G" wait t >"$TMP/7.out" 2>&1 || fail "no load source must no-op"
grep -q 'no load source' "$TMP/7.out" || fail "no-source log line missing"
echo "ok: disabled, GitHub Actions default and no-source are no-ops"

# 8. run-sherpa-roundtrip-e2e.sh wiring (stub npm that fails and prints a scan-bound warning)
fr="$TMP/fr"
mkdir -p "$fr/scripts/ci" "$fr/bin"
cp "$ROOT/scripts/ci/run-sherpa-roundtrip-e2e.sh" "$ROOT/scripts/ci/host-load-guard.sh" "$fr/scripts/ci/"
: >"$fr/scripts/export-sherpa-local-models.sh"
echo 'ensure_speaker_fixtures() { :; }' >"$fr/scripts/ci/ensure-speaker-fixtures.sh"
cat >"$fr/bin/npm" <<'STUB'
#!/usr/bin/env bash
echo "split scan total bound 1000ms exceeded, cut at the previous window start"
sleep 2
exit 1
STUB
chmod +x "$fr/bin/npm"
run_rt() {
  local rrc=0
  PATH="$fr/bin:$PATH" SHERPA_E2E_AUDIO_TAP=0 SHERPA_ROUNDTRIP_E2E_RETRIES=0 HOST_LOAD_SAMPLE_S=1 \
    /bin/bash "$fr/scripts/ci/run-sherpa-roundtrip-e2e.sh" start:roundtrip-counting >"$TMP/rt.out" 2>&1 || rrc=$?
  sleep 2
  if pgrep -f "$fr/scripts/ci/host-load-guard.sh monitor" >/dev/null; then fail "monitor left running after the step"; fi
  return "$rrc"
}
rc=0; HOST_LOAD_SAMPLE_CMD='echo 5' run_rt || rc=$?
[[ "$rc" -eq 1 ]] || fail "failure under low load must exit 1 (got $rc)"
grep -q "'scan total bound' warnings in pass1: 1" "$TMP/rt.out" || fail "scan-bound count missing"
if grep -q INCONCLUSIVE "$TMP/rt.out"; then fail "low-load failure must not be INCONCLUSIVE"; fi
# load rises after the wait check: first sample 5 (passes the wait), later samples 60
printf '5\n60\n' >"$TMP/rseq"
rc=0; HOST_LOAD_SAMPLE_CMD="$(seq_cmd "$TMP/rseq")" run_rt || rc=$?
[[ "$rc" -eq 75 ]] || fail "failure under high load must exit 75 (got $rc)"
grep -q '^INCONCLUSIVE: host load (peak load1=60' "$TMP/rt.out" || fail "INCONCLUSIVE line missing: $(cat "$TMP/rt.out")"
rc=0; HOST_LOAD_WAIT_DONE=1 HOST_LOAD_SAMPLE_CMD='echo 60' HOST_LOAD_WAIT_MAX_S=1 run_rt || rc=$?
[[ "$rc" -eq 75 ]] || fail "WAIT_DONE run under high load must exit 75 via the verdict (got $rc)"
if grep -q 'waiting before' "$TMP/rt.out"; then fail "HOST_LOAD_WAIT_DONE=1 must skip the inner wait"; fi
echo "ok: roundtrip step: low-load failure is 1, high-load failure is INCONCLUSIVE 75"

# 10. self-allowance: wait threshold 5.6 (ncpu 8), verdict threshold 9.6
rc=0; HOST_LOAD_NCPU=8 bash "$G" verdict 8 1 >"$TMP/10a.out" 2>&1 || rc=$?
[[ "$rc" -eq 1 ]] || fail "peak 8 under 9.6 must be a normal failure (got $rc)"
grep -q 'wait threshold=5.60, verdict threshold=9.60' "$TMP/10a.out" || fail "verdict must log both thresholds: $(cat "$TMP/10a.out")"
rc=0; HOST_LOAD_NCPU=8 bash "$G" verdict 12 1 >/dev/null 2>&1 || rc=$?
[[ "$rc" -eq 75 ]] || fail "peak 12 must be INCONCLUSIVE (got $rc)"
echo "ok: self-allowance widens the verdict threshold, both numbers logged"

# 9. the headroom wait runs outside the step cap (run_one_roundtrip, dry command, 2 s cap)
printf '20\n20\n20\n2\n' >"$TMP/wseq"
rc=0
SHERPA_E2E_ONLY=start:roundtrip-counting CI_SHERPA_COUNTING_ROUNDTRIP_TIMEOUT_SEC=2 SHERPA_E2E_DRY_COMMAND='exit 0'   HOST_LOAD_SAMPLE_CMD="$(seq_cmd "$TMP/wseq")" HOST_LOAD_WAIT_MAX_S=30   bash "$ROOT/scripts/ci/run-sherpa-example-ci.sh" roundtrips >"$TMP/9a.out" 2>&1 || rc=$?
[[ "$rc" -eq 0 ]] || fail "wait beyond the step cap must still pass (rc $rc): $(tail -5 "$TMP/9a.out")"
grep -q 'proceeding with start:roundtrip-counting' "$TMP/9a.out" || fail "proceeding line missing"
rc=0
SHERPA_E2E_ONLY=start:roundtrip-counting CI_SHERPA_COUNTING_ROUNDTRIP_TIMEOUT_SEC=2 SHERPA_E2E_DRY_COMMAND='exit 0'   HOST_LOAD_SAMPLE_CMD='echo 50' HOST_LOAD_WAIT_MAX_S=2   bash "$ROOT/scripts/ci/run-sherpa-example-ci.sh" roundtrips >"$TMP/9b.out" 2>&1 || rc=$?
[[ "$rc" -eq 75 ]] || fail "starved wait must exit 75 (got $rc)"
echo "ok: wait runs outside the step cap"
