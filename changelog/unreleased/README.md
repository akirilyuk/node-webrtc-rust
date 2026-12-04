# Unreleased changelog fragments

Every PR that changes user-facing behaviour adds **one file** here instead of editing
`CHANGELOG.md`. Editing `## [Unreleased]` in `CHANGELOG.md` made every open PR conflict with every
merged one; separate files never do.

## Format

- Filename: a short kebab-case slug, e.g. `signaling-rejoin-same-peer.md`.
- Contents: one or more `### <heading>` sections, each followed by one or more `- ` bullets.
- Headings (Keep a Changelog): `Added`, `Changed`, `Deprecated`, `Removed`, `Fixed`, `Security`.
  Any other heading fails the check and the assembler.

```markdown
### Fixed

- **signaling:** A peer that rejoined a room with the same peer id lost its new connection. ...
```

A bullet may continue on following lines. `README.md` is ignored.

## At release

Release prep runs `node scripts/changelog-assemble.mjs X.Y.Z`. It merges all fragments (plus any
bullets already under `## [Unreleased]`) into a new `## [X.Y.Z] - <date>` section in `CHANGELOG.md`
and deletes the fragment files. See [`scripts/RELEASE.md`](../../scripts/RELEASE.md).

CI (`scripts/ci/check-changelog-unreleased.sh`) fails a PR that adds lines under `## [Unreleased]`
(release prep, which adds a `## [X.Y.Z]` heading for a version not already in the base `CHANGELOG.md`, is exempt) and validates every fragment.
