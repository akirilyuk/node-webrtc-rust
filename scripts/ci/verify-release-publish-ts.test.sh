#!/usr/bin/env bash
# Guard: verify-release-publish-ts.sh leaves the working tree as it found it
# (package-lock.json included), also when the build fails, and keeps
# uncommitted edits. Runs the script only in a throwaway repo with fake npm and
# a fake build (the script deletes node_modules, so never run it here).
set -euo pipefail
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

fail() { echo "FAIL: $*" >&2; exit 1; }

BIN="$TMP/bin"
mkdir -p "$BIN"
cat >"$BIN/npm" <<'NPM'
#!/usr/bin/env bash
set -euo pipefail
case "${1:-}" in
  ci) exit 0 ;;
  version)
    node -e "
      const fs = require('fs');
      const v = process.argv[1];
      const p = JSON.parse(fs.readFileSync('package.json', 'utf8'));
      p.version = v;
      fs.writeFileSync('package.json', JSON.stringify(p, null, 2) + '\n');
      const lf = '../../package-lock.json';
      const l = JSON.parse(fs.readFileSync(lf, 'utf8'));
      l.packages['packages/bindings'].version = v;
      fs.writeFileSync(lf, JSON.stringify(l, null, 2) + '\n');
      const pf = 'npm/darwin-arm64/package.json';
      const q = JSON.parse(fs.readFileSync(pf, 'utf8'));
      q.version = v;
      fs.writeFileSync(pf, JSON.stringify(q, null, 2) + '\n');
    " "$2"
    # like the real npm: the package's "version" script (napi version) stages the bumped files
    git add package.json npm/darwin-arm64/package.json
    # a `git add` that was killed leaves its lock file next to the index
    if [[ -n "${FAKE_INDEX_LOCK:-}" ]]; then : >"$GIT_INDEX_FILE.lock"; fi
    ;;
  *) exit 1 ;;
esac
NPM
chmod +x "$BIN/npm"

cat >"$BIN/cp" <<'CP'
#!/usr/bin/env bash
if [[ -n "${FAKE_CP_FAIL_ONCE:-}" && ! -e "$FAKE_CP_FAIL_ONCE" ]]; then
  : >"$FAKE_CP_FAIL_ONCE"
  head -c 5 "$2" >"$3"
  exit 1
fi
exec /bin/cp "$@"
CP
chmod +x "$BIN/cp"

# make_repo <dir>: small git repo with the files the script touches.
make_repo() {
  local d="$1" f
  mkdir -p "$d/scripts/ci"
  (
    cd "$ROOT"
    for f in package.json package-lock.json $(git ls-files 'packages/*package.json'); do
      mkdir -p "$d/$(dirname "$f")"
      cp -p "$f" "$d/$f"
    done
  )
  for f in verify-release-publish-ts.sh set-release-deps.sh validate-package-lock-optional-bindings.sh; do
    cp -p "$ROOT/scripts/ci/$f" "$d/scripts/ci/$f"
  done
  cat >"$d/scripts/ci/build-ts-workspace.sh" <<'BUILD'
#!/usr/bin/env bash
set -euo pipefail
node -e "
  const fs = require('fs');
  const p = require('./packages/bindings/package.json').version;
  const l = JSON.parse(fs.readFileSync('package-lock.json', 'utf8')).packages['packages/bindings'].version;
  fs.appendFileSync(process.env.FAKE_BUILD_LOG, 'pkg=' + p + ' lock=' + l + '\n');
"
exit "${FAKE_BUILD_STATUS:-0}"
BUILD
  printf 'node_modules\ndist\n' >"$d/.gitignore"
  (
    cd "$d"
    git init -q
    git add -A
    git -c user.name=ci -c user.email=ci@example.invalid -c commit.gpgsign=false commit -q -m init
  )
}

# run_script <repo> [status var assignments via env]: returns script exit code.
run_script() {
  local d="$1" rc=0
  (cd "$d" && PATH="$BIN:$PATH" FAKE_BUILD_LOG="$d/../build.log" bash scripts/ci/verify-release-publish-ts.sh >"$d/../run.out" 2>&1) || rc=$?
  return "$rc"
}

sha() { shasum -a 1 "$1" | cut -d' ' -f1; }

# 1. clean tree stays clean
R1="$TMP/r1/repo"; mkdir -p "$TMP/r1"; make_repo "$R1"
: >"$TMP/r1/build.log"
run_script "$R1" || { cat "$TMP/r1/run.out" >&2; fail "clean run exited non-zero"; }
[[ -z "$(git -C "$R1" status --porcelain)" ]] || fail "clean run left changes: $(git -C "$R1" status --porcelain)"
[[ "$(grep -o '9\.9\.9-verify' "$TMP/r1/build.log" | wc -l | tr -d ' ')" == "2" ]] \
  || fail "bump did not happen (build saw: $(cat "$TMP/r1/build.log"))"
echo "ok: clean tree stays clean"

# 2. clean after a failed build
R2="$TMP/r2/repo"; mkdir -p "$TMP/r2"; make_repo "$R2"
: >"$TMP/r2/build.log"
rc=0
FAKE_BUILD_STATUS=3 run_script "$R2" || rc=$?
[[ "$rc" == "3" ]] || fail "failed build should exit 3, got $rc"
[[ -z "$(git -C "$R2" status --porcelain)" ]] || fail "failed run left changes: $(git -C "$R2" status --porcelain)"
echo "ok: clean after a failed build"

# 3. uncommitted edits survive
R3="$TMP/r3/repo"; mkdir -p "$TMP/r3"; make_repo "$R3"
: >"$TMP/r3/build.log"
(
  cd "$R3"
  node -e "
    const fs = require('fs');
    const p = JSON.parse(fs.readFileSync('packages/sdk/package.json', 'utf8'));
    p.localEdit = true;
    fs.writeFileSync('packages/sdk/package.json', JSON.stringify(p, null, 2) + '\n');
    require('child_process').execFileSync('git', ['add', 'packages/sdk/package.json']);
    p.localUnstaged = true;
    fs.writeFileSync('packages/sdk/package.json', JSON.stringify(p, null, 2) + '\n');
    const l = JSON.parse(fs.readFileSync('package-lock.json', 'utf8'));
    l.localEdit = true;
    fs.writeFileSync('package-lock.json', JSON.stringify(l, null, 2) + '\n');
  "
)
before_pkg="$(sha "$R3/packages/sdk/package.json")"
before_lock="$(sha "$R3/package-lock.json")"
git -C "$R3" diff --cached >"$TMP/r3/cached.before"
git -C "$R3" diff >"$TMP/r3/diff.before"
[[ -s "$TMP/r3/cached.before" && -s "$TMP/r3/diff.before" ]] || fail "fixture: expected staged and unstaged edits"
run_script "$R3" || { cat "$TMP/r3/run.out" >&2; fail "run with local edits exited non-zero"; }
[[ "$(sha "$R3/packages/sdk/package.json")" == "$before_pkg" ]] || fail "packages/sdk/package.json changed"
[[ "$(sha "$R3/package-lock.json")" == "$before_lock" ]] || fail "package-lock.json changed"
git -C "$R3" diff --cached | cmp -s - "$TMP/r3/cached.before" || fail "staged changes differ after the run"
git -C "$R3" diff | cmp -s - "$TMP/r3/diff.before" || fail "unstaged changes differ after the run"
echo "ok: uncommitted edits survive"

# 4. the check sees the leak: script without package-lock.json in bumped_files
R4="$TMP/r4/repo"; mkdir -p "$TMP/r4"; make_repo "$R4"
: >"$TMP/r4/build.log"
S4="$R4/scripts/ci/verify-release-publish-ts.sh"
sed '/^    echo package-lock\.json$/d' "$S4" >"$S4.new"
mv "$S4.new" "$S4"
chmod +x "$S4"
cmp -s "$S4" "$ROOT/scripts/ci/verify-release-publish-ts.sh" && fail "leak fixture: script edit changed nothing"
git -C "$R4" -c user.name=ci -c user.email=ci@example.invalid -c commit.gpgsign=false commit -q -am fixture
run_script "$R4" || { cat "$TMP/r4/run.out" >&2; fail "leak fixture run exited non-zero"; }
[[ "$(git -C "$R4" status --porcelain)" == " M package-lock.json" ]] \
  || fail "leak fixture: expected ' M package-lock.json', got: $(git -C "$R4" status --porcelain)"
echo "ok: the check sees the leak"

# 5. a failed snapshot changes nothing
R5="$TMP/r5/repo"; mkdir -p "$TMP/r5"; make_repo "$R5"
: >"$TMP/r5/build.log"
before_lock="$(sha "$R5/package-lock.json")"
rc=0
FAKE_CP_FAIL_ONCE="$TMP/r5/once" run_script "$R5" || rc=$?
[[ -e "$TMP/r5/once" ]] || fail "failed snapshot: the cp fault never fired"
[[ "$rc" == "1" ]] || fail "failed snapshot should exit 1, got $rc"
[[ "$(sha "$R5/package-lock.json")" == "$before_lock" ]] || fail "failed snapshot: package-lock.json changed"
[[ -z "$(git -C "$R5" status --porcelain)" ]] || fail "failed snapshot left changes: $(git -C "$R5" status --porcelain)"
echo "ok: a failed snapshot changes nothing"

# 6. a leftover index lock is not copied into the repo
R6="$TMP/r6/repo"; mkdir -p "$TMP/r6"; make_repo "$R6"
: >"$TMP/r6/build.log"
FAKE_INDEX_LOCK=1 run_script "$R6" || { cat "$TMP/r6/run.out" >&2; fail "run with an index lock exited non-zero"; }
[[ -z "$(git -C "$R6" status --porcelain)" ]] || fail "index lock run left changes: $(git -C "$R6" status --porcelain)"
echo "ok: a leftover index lock is not copied into the repo"

echo "verify-release-publish-ts.test.sh: OK"
