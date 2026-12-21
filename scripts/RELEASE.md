# Release guide

How to publish `@node-webrtc-rust/*` packages to npm — from your machine or via GitHub Actions.

## Packages published

| Package                           | Description                                                  |
| --------------------------------- | ------------------------------------------------------------ |
| `@node-webrtc-rust/voice-catalog` | STT/TTS vendor allowlists and documentation links (pure TS)  |
| `@node-webrtc-rust/bindings`      | Main package; downloads platform-specific optional deps      |
| `@node-webrtc-rust/bindings-*`    | One package per platform (darwin/linux/win `.node` binaries) |
| `@node-webrtc-rust/signaling`     | WebSocket signaling helpers                                  |
| `@node-webrtc-rust/sdk`           | TypeScript WebRTC + conference + voice API                   |
| `@node-webrtc-rust/helpers`       | Session pod, voice session host, PCM utilities               |

Publish order (enforced by all scripts and CI): **voice-catalog → platform bindings → bindings → signaling → sdk → helpers**.

---

## Branch vs tag naming

Use **different ref names** for prep work and publish triggers so `git push` never collides.

| Ref                           | Pattern              | Example              | Lifetime           |
| ----------------------------- | -------------------- | -------------------- | ------------------ |
| **Prep branch** (PR → `main`) | `release-prep/X.Y.Z` | `release-prep/0.5.2` | Delete after merge |
| **Publish tag** (CI trigger)  | `release/X.Y.Z`      | `release/0.5.2`      | Permanent          |

Prep branches hold CHANGELOG + `package.json` bumps. Tags point at the merged commit on `main` and trigger [`.github/workflows/release.yml`](../.github/workflows/release.yml).

**Push tags** with an explicit ref (safe even if a stale prep branch existed):

```bash
git push origin refs/tags/release/0.5.2
```

---

## One-time setup

### npm organization

Create the scope once: [npmjs.com/org/create](https://www.npmjs.com/org/create) → organization name **`node-webrtc-rust`**.

Your npm user needs publish access to the org.

### Authentication

**Local scripts:** pass a token or use `npm login`.

```bash
export NPM_TOKEN=npm_...   # Automation or Publish token with org access
npm whoami                   # verify
```

**GitHub Actions:** add repository secret **`NPM_TOKEN`** (same token type). The release workflow writes it to `~/.npmrc` before `npm publish`.

Never commit tokens. `release-local.sh` uses a temp `.npmrc_release` file (git-ignored).

### CI Docker image (`ci` branch)

Linux build and test jobs use `ghcr.io/<owner>/node-webrtc-rust/ci-build:latest`.

Pipeline details: [`scripts/ci/README.md`](ci/README.md).

Rebuild the image when `docker/ci/Dockerfile` changes:

1. Merge Dockerfile changes to the **`ci`** branch (or push directly to `ci`).
2. Wait for [CI Docker image](https://github.com/akirilyuk/node-webrtc-rust/actions/workflows/ci-image.yml) to finish.

PR and release workflows always pull `:latest`; they do not rebuild the image.

---

## Package versions in git vs npm

Two places versions matter:

| Where                    | When bumped                                      | Committed to git?  |
| ------------------------ | ------------------------------------------------ | ------------------ |
| **npm registry**         | In CI/local **immediately before** `npm publish` | No                 |
| **git (`package.json`)** | On the **release prep PR**, **before** the tag   | **Yes — required** |

CI [`release.yml`](../.github/workflows/release.yml) always rewrites versions in the publish job workspace from the tag (`release/X.Y.Z` → `X.Y.Z`), then publishes. That ephemeral bump does **not** update `main`. If git is never bumped, the repo drifts (e.g. npm at `0.4.0`, git still at `0.1.5`).

**Rule:** committed `package.json` versions must match the version you are about to tag **before** `git push origin refs/tags/release/X.Y.Z`. Do **not** rely on a hand-edited post-publish commit on `main` for the lockfile — merge the automated post-release PR (see [Package-lock.json after release](#package-lockjson-after-release)).

**`package-lock.json`** is updated in a **separate automated PR after publish** (see [Package-lock.json after release](#package-lockjson-after-release)). Do not commit stub optional binding entries during release prep.

CI publish still runs `npm version` + `napi version` + [`set-release-deps.sh`](ci/set-release-deps.sh) before `npm publish`; release prep should already match the tag version in git.

---

## Package-lock.json after release

`@node-webrtc-rust/bindings` lists six **optional** platform packages (`bindings-darwin-arm64`, `bindings-linux-x64-gnu`, …). `package-lock.json` must record each with a full npm resolution (`version`, `resolved`, `integrity`).

If release prep runs `npm install` **before** those versions exist on npm, the lockfile can contain **stub** entries (`"optional": true` only). Then every `npm ci` fails with an opaque **`Invalid Version:`** error.

### End-to-end release flow (git + npm + lockfile)

```mermaid
flowchart TD
  prep[Release prep PR to main]
  tag[Push tag release/X.Y.Z]
  wf[Release workflow]
  pub[Publish to npm]
  sync[Job sync-main-package-lock]
  pr[PR chore/post-release-package-lock-X.Y.Z]
  merge[Merge post-release PR]

  prep -->|"SKIP_LOCK_REFRESH=1 bump package.json"| tag
  tag --> wf
  wf --> pub
  pub --> sync
  sync -->|"checkout main, refresh lock from npm"| pr
  pr --> merge
  merge -->|"main green for npm ci"| done[Done]
```

| Step                     | Who                           | What lands on `main`                                                               |
| ------------------------ | ----------------------------- | ---------------------------------------------------------------------------------- |
| 1. Release prep PR       | Human                         | `CHANGELOG.md`, all `package.json` @ `X.Y.Z` (lock may be unchanged or stale — OK) |
| 2. Tag `release/X.Y.Z`   | Human                         | Triggers [`.github/workflows/release.yml`](../.github/workflows/release.yml)       |
| 3. Publish job           | CI                            | npm packages @ `X.Y.Z` (does not commit to `main`)                                 |
| 4. **Post-release PR**   | CI (`sync-main-package-lock`) | `package-lock.json` + any version alignment from registry                          |
| 5. Merge post-release PR | CI (auto-merge, App token)    | `main` valid for `npm ci` (human only if checks fail or the branch falls behind)   |

**Checklist after each tag:**

- [ ] Release workflow finished green (including **Publish**).
- [ ] PR **`chore(ci): sync package-lock after release X.Y.Z`** was created, ran CI, and auto-merged (see Actions run for the tag). Intervene only if checks failed.
- [ ] Confirm **`Package-lock optional bindings`** job is green on `main` afterward.

Until step 5, `main` may fail the always-on **`validate-package-lock`** CI job — expected.

### Scripts

| Script                                                                                        | When to use                                                                                     |
| --------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------- |
| [`bump-workspace-versions.sh`](ci/bump-workspace-versions.sh)                                 | Bump all workspace `package.json` / internal pins to one version                                |
| [`refresh-package-lock-optional-bindings.sh`](ci/refresh-package-lock-optional-bindings.sh)   | Prune stubs + `npm install` to rewrite optional binding lock entries (requires packages on npm) |
| [`validate-package-lock-optional-bindings.sh`](ci/validate-package-lock-optional-bindings.sh) | Fail fast if stubs remain (used in CI before `npm ci`)                                          |
| [`post-release-sync-main-package-lock.sh`](ci/post-release-sync-main-package-lock.sh)         | Full bump + refresh after publish (same as post-release CI job)                                 |

**Release prep** (platform packages **not** on npm yet):

```bash
SKIP_LOCK_REFRESH=1 bash scripts/ci/bump-workspace-versions.sh 0.4.0
git add package.json packages/ examples/
git commit -m "chore(repo): release prep 0.4.0"
```

**After npm publish** (automated on tag push, or manual):

```bash
git checkout main && git pull
bash scripts/ci/post-release-sync-main-package-lock.sh 0.4.0
# commit + PR, or merge the bot PR from the Release workflow
```

**Never** hand-edit `package-lock.json` lines for `@node-webrtc-rust/bindings-*` — use `refresh-package-lock-optional-bindings.sh`.

### CI guards (always on)

| Job / hook                   | Workflow                                                                                                                                                                              | Path filter                      |
| ---------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------- |
| **`validate-package-lock`**  | PR ([`build.yml`](../.github/workflows/build.yml)), push to `main` ([`build-main.yml`](../.github/workflows/build-main.yml)), tag ([`release.yml`](../.github/workflows/release.yml)) | **None — always runs**           |
| Before `npm ci`              | [`run-pr-quality.sh`](ci/run-pr-quality.sh), [`npm-ci-workspace.sh`](ci/npm-ci-workspace.sh), release TS verify                                                                       | Same validate script             |
| Pre-push                     | [`run-pre-push-gates.sh`](ci/run-pre-push-gates.sh)                                                                                                                                   | When `package-lock.json` changed |
| **`sync-main-package-lock`** | [`release.yml`](../.github/workflows/release.yml) only                                                                                                                                | After successful **Publish**     |

Local:

```bash
npm run ci:validate:package-lock
```

Pipeline details: [`scripts/ci/README.md`](ci/README.md).

### Post-release PR (automation)

Job **`Sync main package-lock (PR)`** in [`release.yml`](../.github/workflows/release.yml):

1. Runs only when **`publish`** succeeded.
2. Checks out **`main`** (not the tag ref).
3. Runs [`post-release-sync-main-package-lock.sh`](ci/post-release-sync-main-package-lock.sh) with the tag version.
4. Mints a token from the release-bot GitHub App ([`actions/create-github-app-token`](https://github.com/actions/create-github-app-token)) and opens a PR with it via [`peter-evans/create-pull-request`](https://github.com/peter-evans/create-pull-request) — branch `chore/post-release-package-lock-X.Y.Z`, labels `dependencies`, `automation`. Secrets: **`RELEASE_BOT_APP_ID`**, **`RELEASE_BOT_APP_PRIVATE_KEY`**. App permissions: Contents (read and write), Pull requests (read and write), Workflows (read and write); installed only on this repo. If a secret is missing the job fails with a named error (there is no `GITHUB_TOKEN` fallback: that PR cannot merge).
5. Skips opening a PR if there is no diff.
6. **Normal PR CI:** a push by the App starts the regular `pull_request` run of `build.yml` (no `action_required` wait, no dispatch; checks from a dispatched run do not count for a PR). The `main` ruleset requires the `Test` check.
7. **Auto-merges:** GraphQL `enablePullRequestAutoMerge` with `SQUASH` via `actions/github-script` (repo has `allow_auto_merge` and `delete_branch_on_merge`). A merge made by the App's auto-merge is an App event, so [`build-main.yml`](../.github/workflows/build-main.yml) runs on it.
8. **Janitor:** [`scripts/ci/lock-pr-janitor.cjs`](ci/lock-pr-janitor.cjs) runs in the release job right after the PR is opened and hourly from [`lock-pr-janitor.yml`](../.github/workflows/lock-pr-janitor.yml) (GitHub-hosted runner). It keeps the newest open lock PR (highest version), closes older ones with "superseded by #N" and deletes their branches, enables auto-merge on the kept PR if it is off, and calls `update-branch` (with the App token, which starts PR CI) when the kept PR is BEHIND, which can only happen if the ruleset turns strict again.

**Lock PR still open after 2 h?** Check, in order:

1. The Release run's **Sync main package-lock (PR)** job: a failure in "Require release-bot App secrets" or "Mint release-bot token" means a secret is missing or the App is no longer installed on this repo (Settings → GitHub Apps).
2. The PR's author: it must be the release-bot App. A PR by `app/github-actions` has a `pull_request` run waiting at `action_required` and cannot merge by itself.
3. The last [Lock PR janitor](../.github/workflows/lock-pr-janitor.yml) run: its log line `lock-pr-janitor: keep #N …` names the kept PR and what it did. Run it by hand with `gh workflow run lock-pr-janitor.yml --ref main`.
4. The PR's checks: a failing `Test` is a real failure; fix it on `main`, then the next release's lock PR supersedes this one.

If the job could not open the PR at all, open it manually from branch `chore/post-release-package-lock-X.Y.Z` (compare link is printed in the failed workflow log).

### `SKIP_LOCK_REFRESH`

| Value       | Behavior                                                                                                                                                                                                     |
| ----------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `1`         | [`bump-workspace-versions.sh`](ci/bump-workspace-versions.sh) updates `package.json` only — **no** lock refresh or validate (use in release prep and [`release-local.sh`](release-local.sh) before publish). |
| unset / `0` | Bump + **required** lock refresh + validate (fails if platform packages are not on npm). Used by post-release sync.                                                                                          |

---

## Changelog workflow

User-facing release notes live in **[`CHANGELOG.md`](../CHANGELOG.md)** at the repo root ( [Keep a Changelog](https://keepachangelog.com/) style).

| When                   | Action                                                                                                                                                                                            |
| ---------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **During development** | Each PR adds one fragment `changelog/unreleased/<slug>.md` ([format](../changelog/unreleased/README.md)); do **not** edit `[Unreleased]` (CI fails the PR)                                        |
| **Release prep PR**    | On branch `release-prep/X.Y.Z`: finalize `[X.Y.Z]`, `SKIP_LOCK_REFRESH=1` bump, PR → `main` (see [Package-lock.json after release](#package-lockjson-after-release))                              |
| **On tag push**        | CI publishes npm + GitHub Release; the release-bot App opens the post-release package-lock PR, which merges by itself; release notes via [`changelog-release-body.sh`](changelog-release-body.sh) |

Preview release notes locally:

```bash
bash scripts/changelog-release-body.sh 0.3.0
```

---

## Release via GitHub Actions (recommended)

Use this for **all six platform binaries** and a consistent CI run before publish.

### 1. Prepare release (PR — do not commit directly on `main`)

1. Feature work is already merged to **`main`** via normal PRs.
2. Create branch **`release-prep/X.Y.Z`** from `main` (e.g. `release-prep/0.5.2`).
3. On that branch:
   - Finalize [`CHANGELOG.md`](../CHANGELOG.md): run `node scripts/changelog-assemble.mjs X.Y.Z` (add `--dry-run` to preview). It writes `## [X.Y.Z] - <date>` below an empty `[Unreleased]` from all fragments and deletes them; commit the result.
   - Bump **all** publishable package versions and internal pins to `X.Y.Z` with `SKIP_LOCK_REFRESH=1` (see [Package versions in git vs npm](#package-versions-in-git-vs-npm)). Do **not** commit a broken `package-lock.json` from a pre-publish refresh.
4. Open PR **`release-prep/X.Y.Z` → `main`**, wait for Build & Test green, **merge**.
5. Delete the prep branch locally and on origin (avoids confusion with the tag name).

### 2. Tag and publish (after merge)

**Required:** pull **latest `origin/main`** in the primary checkout and run **full local CI** before creating the tag. A green `release-prep/X.Y.Z` PR is **not** enough — PR Build & Test can skip `run-pr-quality.sh` (`eslint .`) when detect-changes treats the diff as non-code. Release **always** runs that script.

```bash
git fetch origin main
git checkout main
git pull origin main
# HEAD must be the intended merge; package.json versions already X.Y.Z

bash scripts/ci/run-release-tag-local-ci.sh
```

That wrapper runs `build:native`, the native export check (`scripts/ci/check-native-exports.mjs`), `run-pr-quality.sh`, and `run-pr-tests-full.sh`, then writes `.test-logs/release-tag-gate/<sha>.json`. All must exit 0. The wrapper records HEAD at start and stamps only that SHA; if HEAD moves during the run (for example the shared checkout is pulled), the stamp writer refuses and writes nothing, so re-run on the new HEAD. Do not hand-run `build:native` to fix a Release quality failure: the Release quality job uses the previous published binding on purpose, so fix the test instead (it must be `*.integration.test.ts` if it needs new native APIs). Cursor **denies** `git tag release/…` / tag push without that stamp. On macOS it also sets `WEBRTC_LOOPBACK_ONLY_CANDIDATES=1` and `WEBRTC_INCLUDE_LOOPBACK_CANDIDATES=1`, because the application firewall drops inbound UDP on en0 (IPv4 and IPv6) for unsigned test binaries and ICE could otherwise nominate an en0 pair.

`npm run ci:verify:release-ts` may fail with **`ETARGET`** for `@node-webrtc-rust/bindings@X.Y.Z` **before the first npm publish**. That is expected. Do **not** skip the wrapper because of it (0.9.6: agent skipped local `eslint .` after ETARGET and tagged a broken main).

Then tag the **merge commit** on `main` (lockfile sync comes **after** publish):

```bash
git tag release/0.5.2
git push origin refs/tags/release/0.5.2
```

Do not tag from a stale local `main`, a feature worktree, or the prep branch. Do **not** retag the **same** SHA after a Release quality failure — fix on `main` first, **delete** the broken tag, then tag the **new** SHA after a fresh `run-release-tag-local-ci.sh`.

### 3. Merge post-release package-lock PR

When the Release workflow finishes, the automated PR **`chore(ci): sync package-lock after release X.Y.Z`** runs CI and auto-merges into `main`; check it landed. See [checklist](#end-to-end-release-flow-git--npm--lockfile).

Supported **tag** forms (not branch names):

```text
release/0.2.0
release/0.2.0-beta.1
release/0.2.0-rc.1
```

The segment after `release/` must match committed `package.json` versions. CI uses the tag for publish metadata and re-applies the same bump in the runner before `npm publish`.

### What the workflow does

[`.github/workflows/release.yml`](../.github/workflows/release.yml):

1. **Build** — full matrix (3× Linux in CI container, macOS ×2, Windows ×1)
2. **Test** — format, lint, typecheck, `cargo test`, `npm test` (with coturn)
3. **Publish** — stage artifacts, bump versions in workspace, build TS, publish to npm (including `@node-webrtc-rust/helpers`)
4. **GitHub Release** — creates a release with the matching section from `CHANGELOG.md`
5. **Sync main package-lock** — checks out `main`, runs [`post-release-sync-main-package-lock.sh`](ci/post-release-sync-main-package-lock.sh), opens PR `chore/post-release-package-lock-X.Y.Z` → `main` with the release-bot App token (normal `pull_request` CI), enables auto-merge, and closes superseded lock PRs

Required secrets: **`NPM_TOKEN`**, **`GITHUB_TOKEN`** (publish, release), **`RELEASE_BOT_APP_ID`** and **`RELEASE_BOT_APP_PRIVATE_KEY`** (automated lock PR).

Release prep PR bumps git `package.json` versions; the **post-release PR** updates `package-lock.json` from npm so `main` stays valid for `npm ci`. Merge that PR promptly after each tag.

### Partial publish / registry lag

`npm publish` can succeed while the package stays invisible for a long time (npm eventual consistency; the 33 MB `bindings-linux-arm64-gnu` tarball took ~17 min in release 0.9.18, and the 87 MB `bindings-darwin-x64` tarball took ~90 min in 0.9.34). The publish step handles this in two ways:

- **Strict verify** (`wait-for-npm-package.sh`): polls `npm view` and `GET https://registry.npmjs.org/{package}/{version}` with backoff for about 30 min (`NPM_REGISTRY_VERIFY_ATTEMPTS`, `NPM_REGISTRY_VERIFY_MAX_SLEEP`).
- **Deferred verify for platform binding packages** (`NPM_PUBLISH_DEFER_VERIFY=1`): a platform package that is not yet visible is recorded in `NPM_PUBLISH_PENDING_FILE`, and the loop moves on to the next platform package. `wait-for-pending-npm-packages.sh` then waits (shared 2 h budget, `NPM_REGISTRY_VERIFY_TOTAL_SECONDS`, default 7200; the `Publish release` job has `timeout-minutes: 180`) and fails naming every package still missing. Only after that do `bindings` -> `signaling` -> `sdk` -> `helpers` publish, each with strict verify, so no package is published before its dependencies are resolvable.

If the job still fails with `Not on npm registry after publish`:

1. Wait until the package is visible (`npm view <pkg>@<version> version`).
2. Re-run only the failed jobs: `gh run rerun <run-id> --failed -R akirilyuk/node-webrtc-rust`. This is a resume of a partial publish, not a flaky-test re-run: `publish-npm-if-needed.sh` skips versions already on the registry and continues with the rest.
3. Alternatively, run **Publish npm package if needed** (`publish-npm-if-needed.yml`) for the remaining package(s).

**npm registry lag note:** a publish job can fail after a partial publish. Wait until `npm view <pkg>@<ver> version` succeeds, then run `gh run rerun <id> --failed`. Publish skips versions that already exist.

### Catch-up: repo behind npm (e.g. after 0.4.0 without a version PR)

If npm already has `X.Y.Z` but git does not:

1. Branch from `main` (e.g. `chore/sync-versions-0.4.0`).
2. Run post-release sync (packages already on npm):

   ```bash
   bash scripts/ci/post-release-sync-main-package-lock.sh 0.4.0
   ```

3. PR → `main`, merge.
4. Then run the normal [prepare release](#1-prepare-release-pr--do-not-commit-directly-on-main) flow for the next version (`0.4.1`, etc.).

---

## Local release

Two scripts live under `scripts/`. Pick based on how many platforms you can build locally.

### Quick release — current platform only

[`release-local.sh`](release-local.sh) — best for **patch releases** when only your host `.node` matters, or for testing the publish flow.

```bash
./scripts/release-local.sh <version> <npm-token> [--dry-run] [--otp=CODE]
```

Examples:

```bash
./scripts/release-local.sh 0.2.0 "$NPM_TOKEN" --dry-run
./scripts/release-local.sh 0.2.0 "$NPM_TOKEN" --otp=123456
```

Behavior:

- Detects host OS/arch and looks for a matching `.node` in `packages/bindings/`, `prebuilt/`, or `artifacts/`
- Rebuilds with `npm run build:local` only if missing
- Bumps all package versions via [`bump-workspace-versions.sh`](ci/bump-workspace-versions.sh) with `SKIP_LOCK_REFRESH=1` before publish
- Publishes **only platform packages that have a `.node` file** (typically one on a dev machine)
- Verifies the native binding loads before publish

After a successful publish (for CI releases, versions are already on `main` from the prep PR):

```bash
bash scripts/ci/post-release-sync-main-package-lock.sh 0.2.0
git add -A && git commit -m "chore(repo): sync package-lock after release 0.2.0"
git tag release/0.2.0 && git push origin refs/tags/release/0.2.0
```

Pushing the tag on GitHub also runs the automated post-release PR on `main` ([Package-lock.json after release](#package-lockjson-after-release)).

Prefer the [GitHub Actions](#release-via-github-actions-recommended) PR + tag flow so publish and lock sync stay consistent.

### Full release — all six platforms (macOS)

[`release-publish.sh`](release-publish.sh) — builds Linux + macOS on a Mac; **Windows `.node` must be supplied** (CI artifact or manual build).

```bash
export NPM_TOKEN=npm_...
./scripts/release-publish.sh <version> [--dry-run] [--force-build] [--otp=CODE]
# or: npm run release:publish -- 0.2.0
```

Prerequisites on macOS: Docker (optional for Linux-only CI verify), `cmake`, `zig`, Rust stable with cross targets.

Place prebuilt binaries under any of:

- `packages/bindings/node-webrtc-rust.<platform>.node` (see `index.js` naming)
- `packages/bindings/prebuilt/bindings-<rust-triple>/`
- `packages/bindings/artifacts/bindings-<rust-triple>/` (populated by the script)

Windows is never cross-compiled locally — copy from a Windows CI artifact or build on Windows, then re-run.

---

## Pre-release checks

**Mandatory before `git tag release/X.Y.Z`** — see [Tag and publish](#2-tag-and-publish-after-merge). Agent rule: [`.cursor/rules/release-tag-local-ci.mdc`](../.cursor/rules/release-tag-local-ci.mdc).

Release NAPI builds (CI `release.yml`, `build-main.yml`, and [`release-publish.sh`](release-publish.sh)) always pass **`--features otel`** so published `@node-webrtc-rust/bindings` include OpenTelemetry. Local `npm run build:native` / PR debug builds do not unless you pass the feature explicitly.

Mirror PR / Release quality locally (same commands as the tag gate):

```bash
npm run ci:validate:package-lock # fast lockfile check (no npm ci)
bash scripts/ci/run-pr-quality.sh # Release Typecheck & lint (always; eslint .)
npm run build:native             # host .node for npm test
npm run ci:verify                # full PR check suite on host
npm run ci:verify:release-ts     # release publish TS path
npm run ci:verify:linux          # optional: native matrix cross-builds in Docker
```

Dry-run publish packaging on a PR: the **Publish (dry-run)** job in [Build & Test](../.github/workflows/build.yml) runs `npm publish --dry-run --workspaces` when native or TS code changes.

---

## Troubleshooting

| Issue                                                    | Fix                                                                                                                                                                                                                       |
| -------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `npm ci` / CI **`Invalid Version:`**                     | Stub optional bindings in `package-lock.json`. Run `npm run ci:validate:package-lock` to list stubs. After packages are on npm: `bash scripts/ci/refresh-package-lock-optional-bindings.sh` or merge the post-release PR. |
| `main` red after release prep, before post-release PR    | Expected until **`chore/post-release-package-lock-X.Y.Z`** merges. Do not “fix” by hand-editing stubs.                                                                                                                    |
| `bump-workspace-versions.sh` fails on refresh            | Use `SKIP_LOCK_REFRESH=1` before publish; run `post-release-sync-main-package-lock.sh` after publish.                                                                                                                     |
| Release **Typecheck & lint** fails after a green prep PR | PR quality skipped `eslint .`. Run `bash scripts/ci/run-pr-quality.sh` on latest `main`; fix and merge **before** tagging. Do not retag the failed SHA.                                                                   |
| No post-release PR after tag                             | Check Release workflow job **Sync main package-lock**; verify `publish` succeeded and the release-bot App secrets/installation. Re-run locally: `bash scripts/ci/post-release-sync-main-package-lock.sh X.Y.Z` on `main`. |
| Post-release PR conflicts                                | Rebase branch on `main`, or close bot PR and run sync script locally.                                                                                                                                                     |
| `shopt: not found` in CI                                 | Linux container steps use `shell: bash`                                                                                                                                                                                   |
| `EOTP` / 2FA on npm                                      | Re-run local script with `--otp=123456`                                                                                                                                                                                   |
| `403` on scoped publish                                  | Scripts use `npm publish --access public`                                                                                                                                                                                 |
| Double publish of platform pkgs                          | Publish main bindings with `--ignore-scripts`                                                                                                                                                                             |
| Missing Windows binary locally                           | CI release tag workflow or add `node-webrtc-rust.win32-x64-msvc.node`                                                                                                                                                     |
| Zig / Opus link errors on Linux                          | `OPUS_STATIC=1` and `CMAKE_POLICY_VERSION_MINIMUM=3.5`                                                                                                                                                                    |
