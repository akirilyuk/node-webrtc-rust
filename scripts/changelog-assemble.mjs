#!/usr/bin/env node
// Assemble changelog/unreleased/*.md fragments into a new CHANGELOG.md release section.
// Usage: node scripts/changelog-assemble.mjs <X.Y.Z> [--date YYYY-MM-DD] [--dry-run] [--root <dir>]
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

export const HEADINGS = ['Added', 'Changed', 'Deprecated', 'Removed', 'Fixed', 'Security']

function fail(msg) {
  console.error(`changelog-assemble: ${msg}`)
  process.exit(1)
}

/** Parse `### Heading` sections with `- ` bullets. Returns Map heading -> string[] (bullet blocks). */
export function parseSections(text, label) {
  const out = new Map()
  let current = null
  let bullet = null
  const flush = () => {
    if (bullet !== null && current !== null) {
      out.get(current).push(bullet.join('\n').replace(/\s+$/, ''))
    }
    bullet = null
  }
  for (const line of text.split('\n')) {
    const h = /^### (.+?)\s*$/.exec(line)
    if (h) {
      flush()
      if (!HEADINGS.includes(h[1])) {
        fail(`${label}: unknown heading "### ${h[1]}" (expected one of ${HEADINGS.join(', ')})`)
      }
      current = h[1]
      if (!out.has(current)) out.set(current, [])
      continue
    }
    if (line.trim() === '') {
      if (bullet !== null) bullet.push('')
      continue
    }
    if (/^- /.test(line)) {
      flush()
      if (current === null) fail(`${label}: bullet before any "### " heading`)
      bullet = [line]
      continue
    }
    if (bullet !== null && /^\s/.test(line)) {
      bullet.push(line)
      continue
    }
    fail(`${label}: unexpected line outside a bullet: ${line}`)
  }
  flush()
  return out
}

function parseArgs(argv) {
  const opts = { version: null, date: null, dryRun: false, root: null, check: false }
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i]
    if (a === '--dry-run') opts.dryRun = true
    else if (a === '--check') opts.check = true
    else if (a === '--date') opts.date = argv[++i]
    else if (a === '--root') opts.root = argv[++i]
    else if (a.startsWith('--')) fail(`unknown option ${a}`)
    else if (opts.version === null) opts.version = a
    else fail(`unexpected argument ${a}`)
  }
  return opts
}

function listFragments(fragDir) {
  return fs.existsSync(fragDir)
    ? fs
        .readdirSync(fragDir)
        .filter((f) => f.endsWith('.md') && f !== 'README.md')
        .sort()
    : []
}

/** --check: parse [Unreleased] and every fragment; fail() on the first error, write nothing. */
function checkOnly(lines, fragDir) {
  const start = lines.findIndex((l) => /^## \[Unreleased\]/.test(l))
  if (start >= 0) {
    let end = lines.findIndex((l, i) => i > start && /^## \[/.test(l))
    if (end < 0) end = lines.length
    parseSections(lines.slice(start + 1, end).join('\n'), 'CHANGELOG.md [Unreleased]')
  }
  const files = listFragments(fragDir)
  for (const f of files) {
    parseSections(fs.readFileSync(path.join(fragDir, f), 'utf8'), `changelog/unreleased/${f}`)
  }
  console.log(`changelog-assemble: --check OK (${files.length} fragment(s))`)
}

function main() {
  const opts = parseArgs(process.argv.slice(2))
  if (!opts.check && (!opts.version || !/^\d+\.\d+\.\d+$/.test(opts.version))) {
    fail(
      'usage: changelog-assemble.mjs <X.Y.Z> [--date YYYY-MM-DD] [--dry-run] [--root <dir>] | --check [--root <dir>]',
    )
  }
  const date = opts.date ?? new Date().toISOString().slice(0, 10)
  if (!/^\d{4}-\d{2}-\d{2}$/.test(date)) fail(`bad --date ${date}`)
  const root = path.resolve(
    opts.root ?? path.join(path.dirname(fileURLToPath(import.meta.url)), '..'),
  )
  const changelogPath = path.join(root, 'CHANGELOG.md')
  const fragDir = path.join(root, 'changelog', 'unreleased')

  const lines = fs.readFileSync(changelogPath, 'utf8').split('\n')
  if (opts.check) {
    checkOnly(lines, fragDir)
    return
  }
  const esc = opts.version.replace(/\./g, '\\.')
  if (lines.some((l) => new RegExp(`^## \\[${esc}\\]`).test(l))) {
    fail(`CHANGELOG.md already has a "## [${opts.version}]" section`)
  }
  const start = lines.findIndex((l) => /^## \[Unreleased\]/.test(l))
  if (start < 0) fail('CHANGELOG.md has no "## [Unreleased]" heading')
  let end = lines.findIndex((l, i) => i > start && /^## \[/.test(l))
  if (end < 0) end = lines.length

  const merged = new Map(HEADINGS.map((h) => [h, []]))
  const add = (map) => {
    for (const [h, bullets] of map) merged.get(h).push(...bullets)
  }
  add(parseSections(lines.slice(start + 1, end).join('\n'), 'CHANGELOG.md [Unreleased]'))

  const files = listFragments(fragDir)
  for (const f of files) {
    add(parseSections(fs.readFileSync(path.join(fragDir, f), 'utf8'), `changelog/unreleased/${f}`))
  }

  const parts = [`## [${opts.version}] - ${date}`, '']
  let count = 0
  for (const h of HEADINGS) {
    const bullets = merged.get(h)
    if (bullets.length === 0) continue
    count += bullets.length
    parts.push(`### ${h}`, '', ...bullets, '')
  }
  if (count === 0) fail('no fragments and nothing under [Unreleased]: nothing to release')
  const section = parts.join('\n')

  if (opts.dryRun) {
    process.stdout.write(`${section}\n`)
    return
  }
  const next = [
    ...lines.slice(0, start + 1),
    '',
    ...section.split('\n'),
    ...(end < lines.length ? [] : ['']),
    ...lines.slice(end),
  ]
  fs.writeFileSync(changelogPath, next.join('\n').replace(/\n{3,}/g, '\n\n'))
  for (const f of files) fs.unlinkSync(path.join(fragDir, f))
  console.log(
    `changelog-assemble: wrote [${opts.version}] with ${count} bullet(s), removed ${files.length} fragment(s)`,
  )
}

main()
