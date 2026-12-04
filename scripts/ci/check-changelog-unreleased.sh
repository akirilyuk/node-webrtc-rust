#!/usr/bin/env bash
# PRs must not add lines under "## [Unreleased]" in CHANGELOG.md: add a fragment
# changelog/unreleased/<slug>.md instead (see changelog/unreleased/README.md).
# Release prep (the PR adds a new "## [X.Y.Z]" heading) is exempt. Every fragment is validated.
#
# Usage: check-changelog-unreleased.sh [base-branch]   (default: $GITHUB_BASE_REF or main)
#   Diffs origin/<base>...HEAD. CHANGELOG_BASE_REF overrides the whole ref (tests).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

BASE="${1:-${GITHUB_BASE_REF:-main}}"
BASE_REF="${CHANGELOG_BASE_REF:-origin/$BASE}"
HEADINGS='Added|Changed|Deprecated|Removed|Fixed|Security'
status=0

# 1. Validate fragments.
shopt -s nullglob
for f in changelog/unreleased/*.md; do
  [[ "$(basename "$f")" == "README.md" ]] && continue
  if ! grep -qE "^### ($HEADINGS)[[:space:]]*\$" "$f"; then
    echo "::error file=$f::fragment needs at least one '### <Added|Changed|Deprecated|Removed|Fixed|Security>' heading" >&2
    status=1
  fi
  if ! grep -qE '^- ' "$f"; then
    echo "::error file=$f::fragment needs at least one '- ' bullet" >&2
    status=1
  fi
  bad="$(grep -E '^### ' "$f" | grep -vE "^### ($HEADINGS)[[:space:]]*\$" || true)"
  if [[ -n "$bad" ]]; then
    echo "::error file=$f::unknown heading: $bad" >&2
    status=1
  fi
done

# The assembler is the single validator: every fragment (and [Unreleased]) must parse.
node scripts/changelog-assemble.mjs --check --root "$ROOT" || status=1

# 2. CHANGELOG.md diff: no added lines inside [Unreleased] unless this is release prep.
diff_out="$(git diff -U0 "$BASE_REF"...HEAD -- CHANGELOG.md)"
if [[ -n "$diff_out" ]]; then
  if grep -qE '^\+## \[[0-9]+\.[0-9]+\.[0-9]+' <<<"$diff_out"; then
    echo "release prep: new version heading added, [Unreleased] edits allowed"
  else
    # Section of the head CHANGELOG.md that is [Unreleased].
    ustart="$(grep -nE '^## \[Unreleased\]' CHANGELOG.md | head -1 | cut -d: -f1 || true)"
    if [[ -n "$ustart" ]]; then
      uend="$(awk -v s="$ustart" 'NR>s && /^## \[/ {print NR; exit}' CHANGELOG.md)"
      uend="${uend:-$(awk 'END{print NR+1}' CHANGELOG.md)}"
      # Added line numbers (new side) from the hunk headers and the + lines.
      added="$(awk '
        /^@@/ { h = 1; match($0, /\+[0-9]+/); n = substr($0, RSTART + 1, RLENGTH - 1) + 0; next }
        !h && /^(\+\+\+|---)/ { next }
        /^\+/ { print n; n++ }
      ' <<<"$diff_out")"
      while IFS= read -r ln; do
        [[ -z "$ln" ]] && continue
        if ((ln > ustart && ln < uend)); then
          text="$(sed -n "${ln}p" CHANGELOG.md)"
          [[ -z "${text//[[:space:]]/}" ]] && continue
          echo "::error file=CHANGELOG.md,line=$ln::do not edit [Unreleased]; add changelog/unreleased/<slug>.md instead" >&2
          status=1
        fi
      done <<<"$added"
    fi
  fi
fi

if [[ "$status" -ne 0 ]]; then
  echo "See changelog/unreleased/README.md" >&2
  exit 1
fi
echo "check-changelog-unreleased: OK"
