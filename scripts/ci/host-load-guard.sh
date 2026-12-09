#!/usr/bin/env bash
# Host-load guard for timing-sensitive release-gate steps (test.load-client-starved).
# A CPU-starved host makes wall-clock-bounded work (STT split scans, ICE, pacing) fail for reasons
# that are not product defects. This helper waits for headroom before a step and, after a failure,
# tells a starved host apart from a real failure.
#
# Usage:
#   bash scripts/ci/host-load-guard.sh wait [label]            wait until load1 < threshold (bounded)
#   bash scripts/ci/host-load-guard.sh monitor <peakfile> [s]  sample load1 every s seconds (default 3),
#                                                              keep the maximum in <peakfile>; run in the background
#   bash scripts/ci/host-load-guard.sh verdict <peak> <rc>     rc=0 -> 0; rc!=0 and peak >= threshold -> prints
#                                                              INCONCLUSIVE and exits 75; otherwise exits rc
#   bash scripts/ci/host-load-guard.sh threshold               print the threshold
#
# Env:
#   HOST_LOAD_MAX_RATIO     threshold = ratio * ncpu (default 0.7)
#   HOST_LOAD_WAIT_MAX_S    bound of `wait` (default 1800); on timeout exit 75 (INCONCLUSIVE)
#   HOST_LOAD_SELF_ALLOWANCE  added to the threshold for `verdict` (default 4): the peak includes the step's
#                           own load and its parallel siblings, so only a peak above wait threshold + allowance
#                           makes a failure INCONCLUSIVE
#   HOST_LOAD_POLL_S        poll interval of `wait` (default 5)
#   HOST_LOAD_GUARD         0 disables, 1 forces on. Default: off under GitHub Actions (shared runners
#                           report their own test load), on elsewhere.
#   HOST_LOAD_SAMPLE_CMD    test hook: command that prints load1
#   HOST_LOAD_NCPU          test hook: ncpu override
# Load source: macOS `sysctl -n vm.loadavg`, Linux /proc/loadavg. With none, the guard is a no-op.
# Exit 75 = INCONCLUSIVE (host load): not a pass, not a product failure.
set -uo pipefail

INCONCLUSIVE_RC=75
MODE="${1:-}"

guard_enabled() {
  case "${HOST_LOAD_GUARD:-}" in
    0) return 1 ;;
    1) return 0 ;;
  esac
  [[ -z "${GITHUB_ACTIONS:-}" ]]
}

sample_load1() {
  if [[ -n "${HOST_LOAD_SAMPLE_CMD:-}" ]]; then
    bash -c "$HOST_LOAD_SAMPLE_CMD" 2>/dev/null | head -n1
  elif [[ -r /proc/loadavg ]]; then
    awk '{print $1}' /proc/loadavg
  elif command -v sysctl >/dev/null 2>&1 && sysctl -n vm.loadavg >/dev/null 2>&1; then
    sysctl -n vm.loadavg | tr -d '{}' | awk '{print $1}'
  fi
}

ncpu() {
  if [[ -n "${HOST_LOAD_NCPU:-}" ]]; then
    echo "$HOST_LOAD_NCPU"
  elif command -v nproc >/dev/null 2>&1; then
    nproc
  else
    sysctl -n hw.ncpu 2>/dev/null || echo 1
  fi
}

threshold() {
  awk -v r="${HOST_LOAD_MAX_RATIO:-0.7}" -v n="$(ncpu)" 'BEGIN { printf "%.2f", r * n }'
}

is_number() { [[ "${1:-}" =~ ^[0-9]+([.][0-9]+)?$ ]]; }
ge() { awk -v a="$1" -v b="$2" 'BEGIN { exit !(a >= b) }'; }
now_ms() { echo $(( $(date +%s) * 1000 )); }

case "$MODE" in
  threshold)
    threshold
    ;;
  wait)
    label="${2:-step}"
    guard_enabled || exit 0
    cur="$(sample_load1)"
    if ! is_number "$cur"; then
      echo "[host-load] no load source; guard is a no-op ($label)" >&2
      exit 0
    fi
    thr="$(threshold)"
    start_ms="$(now_ms)"
    max_s="${HOST_LOAD_WAIT_MAX_S:-1800}"
    poll_s="${HOST_LOAD_POLL_S:-5}"
    deadline=$(( SECONDS + max_s ))
    waited=0
    while ge "$cur" "$thr"; do
      if [[ "$SECONDS" -ge "$deadline" ]]; then
        echo "[host-load] INCONCLUSIVE: host stayed above threshold before $label (load1=$cur, threshold=$thr, waitedMs=$(( $(now_ms) - start_ms )))" >&2
        exit "$INCONCLUSIVE_RC"
      fi
      if [[ "$waited" -eq 0 ]]; then
        echo "[host-load] waiting before $label: load1=$cur >= threshold=$thr (max ${max_s}s)" >&2
        waited=1
      fi
      sleep "$poll_s"
      cur="$(sample_load1)"
      is_number "$cur" || exit 0
    done
    if [[ "$waited" -eq 1 ]]; then
      echo "[host-load] proceeding with $label: load1=$cur < threshold=$thr waitedMs=$(( $(now_ms) - start_ms ))" >&2
    fi
    exit 0
    ;;
  monitor)
    peakfile="${2:?peak file}"
    every="${3:-3}"
    guard_enabled || exit 0
    peak=0
    echo 0 >"$peakfile"
    while true; do
      cur="$(sample_load1)"
      if is_number "$cur" && ge "$cur" "$peak" && [[ "$cur" != "$peak" ]]; then
        peak="$cur"
        echo "$peak" >"$peakfile"
      fi
      sleep "$every"
    done
    ;;
  verdict)
    peak="${2:?peak}"
    rc="${3:?rc}"
    [[ "$rc" -eq 0 ]] && exit 0
    guard_enabled || exit "$rc"
    is_number "$peak" || exit "$rc"
    wthr="$(threshold)"
    thr="$(awk -v t="$wthr" -v a="${HOST_LOAD_SELF_ALLOWANCE:-4}" 'BEGIN { printf "%.2f", t + a }')"
    echo "[host-load] verdict: peak load1=$peak, wait threshold=$wthr, verdict threshold=$thr (self allowance ${HOST_LOAD_SELF_ALLOWANCE:-4})" >&2
    if ge "$peak" "$thr"; then
      echo "INCONCLUSIVE: host load (peak load1=$peak, threshold=$thr)" >&2
      exit "$INCONCLUSIVE_RC"
    fi
    exit "$rc"
    ;;
  *)
    echo "Usage: $0 {wait [label]|monitor <peakfile> [s]|verdict <peak> <rc>|threshold}" >&2
    exit 2
    ;;
esac
