#!/usr/bin/env bash
# Tests for scripts/changelog-assemble.mjs (fragments -> CHANGELOG release section).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
ASM="$ROOT/scripts/changelog-assemble.mjs"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

fail() { echo "FAIL: $*" >&2; exit 1; }

new_root() {
  local d="$TMP/$1"
  mkdir -p "$d/changelog/unreleased"
  cat >"$d/CHANGELOG.md" <<'MD'
# Changelog

---

## [Unreleased]

### Fixed

- existing unreleased fix

## [1.0.0] - 2026-01-01

### Added

- first
MD
  echo "# readme" >"$d/changelog/unreleased/README.md"
  printf '### Security\n\n- sec one\n  continued line\n' >"$d/changelog/unreleased/b-sec.md"
  printf '### Added\n\n- added one\n\n### Fixed\n\n- fixed two\n' >"$d/changelog/unreleased/a-add.md"
  echo "$d"
}

echo "==> grouping, ordering, merge of existing [Unreleased], fragment deletion, README kept"
d="$(new_root ok)"
node "$ASM" 1.1.0 --date 2026-02-02 --root "$d" >/dev/null
out="$(cat "$d/CHANGELOG.md")"
want_order="$(grep -nE '^(## \[|### )' <<<"$out" | sed 's/^[0-9]*://' | tr '\n' '|')"
[[ "$want_order" == '## [Unreleased]|## [1.1.0] - 2026-02-02|### Added|### Fixed|### Security|## [1.0.0] - 2026-01-01|### Added|' ]] \
  || fail "heading order: $want_order"
grep -q 'existing unreleased fix' <<<"$out" || fail "existing Unreleased bullet lost"
# fixed bullets: existing first, then fragment
[[ "$(grep -n 'existing unreleased fix\|fixed two' "$d/CHANGELOG.md" | cut -d: -f2 | tr '\n' '|')" == '- existing unreleased fix|- fixed two|' ]] || fail "bullet order"
grep -q '^  continued line$' "$d/CHANGELOG.md" || fail "continuation line lost"
# Unreleased must be empty: next heading after it is the new version
grep -q '^## \[1.1.0\] - 2026-02-02$' <<<"$(awk '/^## \[Unreleased\]/{f=1;next} f&&NF{print;exit}' "$d/CHANGELOG.md")" || fail "[Unreleased] not empty"
[[ ! -e "$d/changelog/unreleased/a-add.md" && ! -e "$d/changelog/unreleased/b-sec.md" ]] || fail "fragments not deleted"
[[ -f "$d/changelog/unreleased/README.md" ]] || fail "README deleted"
# release-body extraction matches
body="$(awk -v ver=1.1.0 '/^## \[/{if(f)exit; if($0 ~ "^## \\[" ver "\\]")f=1} f{print}' "$d/CHANGELOG.md")"
grep -q 'sec one' <<<"$body" || fail "release body missing bullets"
echo "ok"

echo "==> dry-run prints the section and changes nothing"
d="$(new_root dry)"
cp "$d/CHANGELOG.md" "$TMP/before.md"
printed="$(node "$ASM" 1.1.0 --date 2026-02-02 --dry-run --root "$d")"
grep -q '^## \[1.1.0\] - 2026-02-02$' <<<"$printed" || fail "dry-run output"
cmp -s "$TMP/before.md" "$d/CHANGELOG.md" || fail "dry-run changed CHANGELOG"
[[ -e "$d/changelog/unreleased/a-add.md" ]] || fail "dry-run deleted a fragment"
echo "ok"

echo "==> refuses an existing version"
d="$(new_root dup)"
if node "$ASM" 1.0.0 --root "$d" 2>"$TMP/err"; then fail "duplicate version accepted"; fi
grep -q 'already has' "$TMP/err" || fail "duplicate message"
[[ -e "$d/changelog/unreleased/a-add.md" ]] || fail "fragment deleted on refusal"
echo "ok"

echo "==> unknown heading exits non-zero naming the file"
d="$(new_root bad)"
printf '### Misc\n\n- x\n' >"$d/changelog/unreleased/c-bad.md"
if node "$ASM" 1.1.0 --root "$d" 2>"$TMP/err"; then fail "unknown heading accepted"; fi
grep -q 'c-bad.md' "$TMP/err" || fail "error does not name the file"
[[ -e "$d/changelog/unreleased/a-add.md" ]] || fail "fragment deleted on error"
echo "ok"

echo "==> --check: valid root exits 0 and changes nothing"
d="$(new_root chk)"
cp "$d/CHANGELOG.md" "$TMP/before.md"
node "$ASM" --check --root "$d" >/dev/null || fail "--check failed on a valid root"
cmp -s "$TMP/before.md" "$d/CHANGELOG.md" || fail "--check changed CHANGELOG"
[[ -e "$d/changelog/unreleased/a-add.md" ]] || fail "--check deleted a fragment"
echo "ok"

echo "==> --check: unindented continuation exits 1 naming the file"
printf '### Fixed\n\n- x\nwrapped unindented\n' >"$d/changelog/unreleased/zz-wrap.md"
if node "$ASM" --check --root "$d" 2>"$TMP/err"; then fail "--check accepted unindented continuation"; fi
grep -q 'zz-wrap.md' "$TMP/err" || fail "--check error does not name the file"
echo "ok"

echo "changelog-assemble.test.sh: OK"
