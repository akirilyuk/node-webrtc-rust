#!/usr/bin/env bash
# Tests for scripts/ci/check-changelog-unreleased.sh in a temp git repo.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

fail() { echo "FAIL: $*" >&2; exit 1; }

R="$TMP/repo"
mkdir -p "$R/scripts/ci" "$R/changelog/unreleased"
cp "$ROOT/scripts/ci/check-changelog-unreleased.sh" "$R/scripts/ci/"
cp "$ROOT/scripts/changelog-assemble.mjs" "$R/scripts/"
cd "$R"
git init -q -b main
git config user.email t@example.com
git config user.name t
git config commit.gpgsign false
cat >CHANGELOG.md <<'MD'
# Changelog

## [Unreleased]

## [1.0.0] - 2026-01-01

### Added

- first
MD
echo "# readme" >changelog/unreleased/README.md
git add -A && git commit -q -m base
BASE="$(git rev-parse HEAD)"

run() { CHANGELOG_BASE_REF="$BASE" bash scripts/ci/check-changelog-unreleased.sh >"$TMP/out" 2>&1; }
reset() { git checkout -q -f "$BASE" && git clean -qfd; }

echo "==> a line added under [Unreleased] fails"
reset
python3 -I - <<'PY'
p = "CHANGELOG.md"
s = open(p).read().replace("## [Unreleased]\n", "## [Unreleased]\n\n### Fixed\n\n- sneaky\n", 1)
open(p, "w").write(s)
PY
git commit -qam x
if run; then fail "Unreleased edit passed"; fi
grep -q 'changelog/unreleased' "$TMP/out" || fail "message missing fragment hint"
echo "ok"

echo "==> fragment-only passes"
reset
printf '### Security\n\n- fix\n' >changelog/unreleased/sec.md
git add -A && git commit -qm y
run || { cat "$TMP/out"; fail "fragment-only failed"; }
echo "ok"

echo "==> release prep (new version heading) passes"
reset
python3 -I - <<'PY'
p = "CHANGELOG.md"
s = open(p).read().replace("## [Unreleased]\n", "## [Unreleased]\n\n## [1.1.0] - 2026-02-02\n\n### Fixed\n\n- rel\n", 1)
open(p, "w").write(s)
PY
git commit -qam z
run || { cat "$TMP/out"; fail "release prep failed"; }
echo "ok"

echo "==> editing an existing version heading does not exempt"
reset
python3 -I - <<'PY'
p = "CHANGELOG.md"
s = open(p).read().replace("## [1.0.0] - 2026-01-01", "## [1.0.0] - 2026-01-02", 1)
s = s.replace("## [Unreleased]\n", "## [Unreleased]\n\n### Fixed\n\n- sneaky\n", 1)
open(p, "w").write(s)
PY
git commit -qam edit-existing
if run; then fail "existing version heading edit exempted the check"; fi
grep -q 'changelog/unreleased' "$TMP/out" || fail "message missing fragment hint"
echo "ok"

echo "==> malformed fragments fail"
reset
printf 'just text\n' >changelog/unreleased/nohead.md
git add -A && git commit -qm m1
if run; then fail "headingless fragment passed"; fi
reset
printf '### Fixed\n\nno bullet\n' >changelog/unreleased/nobullet.md
git add -A && git commit -qm m2
if run; then fail "bulletless fragment passed"; fi
reset
printf '### Misc\n\n- x\n' >changelog/unreleased/unk.md
git add -A && git commit -qm m3
if run; then fail "unknown heading passed"; fi
reset
printf '### Fixed\n\n- x\nwrapped unindented\n' >changelog/unreleased/wrap.md
git add -A && git commit -qm m4
if run; then fail "unindented continuation passed"; fi
grep -q 'wrap.md' "$TMP/out" || fail "message does not name wrap.md"
echo "ok"

echo "==> Unreleased at EOF without trailing newline fails"
reset
printf '# Changelog\n\n## [Unreleased]\n\n### Fixed\n' >CHANGELOG.md
git commit -qam eof-base
BASE="$(git rev-parse HEAD)"
printf '\n- sneaky' >>CHANGELOG.md
git commit -qam eof-head
if run; then fail "bullet at EOF without newline passed"; fi
grep -q 'CHANGELOG.md,line=7' "$TMP/out" || fail "wrong line for EOF bullet: $(cat "$TMP/out")"
echo "ok"

echo "==> added line starting with ++ does not shift later line numbers"
reset
printf '# Changelog\n\n## [Unreleased]\n\n### Fixed\n\n## [1.0.0] - 2026-01-01\n' >CHANGELOG.md
git commit -qam pp-base
BASE="$(git rev-parse HEAD)"
printf '# Changelog\n\n## [Unreleased]\n\n### Fixed\n++ x\n- sneaky\n\n## [1.0.0] - 2026-01-01\n' >CHANGELOG.md
git commit -qam pp-head
if run; then fail "++ line case passed"; fi
grep -q 'CHANGELOG.md,line=7' "$TMP/out" || fail "wrong line number for '- sneaky': $(cat "$TMP/out")"
echo "ok"

echo "check-changelog-unreleased.test.sh: OK"
