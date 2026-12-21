'use strict'
const test = require('node:test')
const assert = require('node:assert/strict')
const { planLockPrActions, run } = require('./lock-pr-janitor.cjs')

const ref = (v) => `chore/post-release-package-lock-${v}`
const pr = (number, v, extra = {}) => ({
  number,
  headRef: ref(v),
  headSha: 'sha' + number,
  mergeableState: 'clean',
  autoMerge: true,
  ...extra,
})

test('highest version wins, numeric', () => {
  const plan = planLockPrActions([pr(721, '0.30.2'), pr(730, '0.30.10'), pr(727, '0.30.4')])
  assert.equal(plan.keep.number, 730)
  assert.deepEqual(
    plan.close.map((c) => [c.number, c.comment]),
    [
      [721, 'superseded by #730'],
      [727, 'superseded by #730'],
    ],
  )
})

test('single clean PR with auto-merge', () => {
  const plan = planLockPrActions([pr(727, '0.30.4')])
  assert.equal(plan.close.length, 0)
  assert.equal(plan.updateBranch, false)
  assert.equal(plan.enableAutoMerge, false)
})

test('behind newest gets update', () => {
  assert.equal(planLockPrActions([pr(1, '0.1.0', { mergeableState: 'behind' })]).updateBranch, true)
  assert.equal(
    planLockPrActions([pr(1, '0.1.0', { mergeableState: 'blocked' })]).updateBranch,
    false,
  )
})

test('auto-merge off gets enabled', () => {
  assert.equal(planLockPrActions([pr(1, '0.1.0', { autoMerge: false })]).enableAutoMerge, true)
})

test('ignores other branches', () => {
  const plan = planLockPrActions([
    { number: 1, headRef: 'feature/x' },
    { number: 2, headRef: ref('0.31.0-rc.1') },
    { number: 3, headRef: ref('0.30') },
  ])
  assert.deepEqual(plan, { keep: null, close: [], updateBranch: false, enableAutoMerge: false })
})

test('empty', () => {
  assert.deepEqual(planLockPrActions([]), {
    keep: null,
    close: [],
    updateBranch: false,
    enableAutoMerge: false,
  })
})

test('tie on version keeps higher PR number', () => {
  const plan = planLockPrActions([pr(5, '0.2.0'), pr(9, '0.2.0')])
  assert.equal(plan.keep.number, 9)
  assert.deepEqual(
    plan.close.map((c) => c.number),
    [5],
  )
})

function fakeEnv(opts = {}) {
  const calls = []
  const details = {
    727: {
      number: 727,
      head: { ref: ref('0.30.4'), sha: 's727' },
      mergeable_state: 'clean',
      auto_merge: {},
      node_id: 'N727',
    },
    731: {
      number: 731,
      head: { ref: ref('0.30.5'), sha: 'abc' },
      mergeable_state: 'behind',
      auto_merge: null,
      node_id: 'N731',
    },
  }
  const list = [
    { number: 727, head: { ref: ref('0.30.4'), repo: { full_name: 'o/r' } } },
    { number: 731, head: { ref: ref('0.30.5'), repo: { full_name: 'o/r' } } },
    { number: 732, head: { ref: ref('0.30.9'), repo: { full_name: 'someone/node-webrtc-rust' } } },
    { number: 733, head: { ref: 'feature/x', repo: { full_name: 'o/r' } } },
  ]
  const pullsList = () => {}
  const github = {
    paginate: async (fn, args) => {
      calls.push(['paginate', fn === pullsList, args])
      return list
    },
    rest: {
      pulls: {
        list: pullsList,
        get: async ({ pull_number }) => ({ data: details[pull_number] }),
        update: async (a) => calls.push(['update', a.pull_number, a.state]),
        updateBranch: async (a) => calls.push(['updateBranch', a.pull_number, a.expected_head_sha]),
      },
      issues: { createComment: async (a) => calls.push(['createComment', a.issue_number, a.body]) },
      git: {
        deleteRef: async (a) => {
          calls.push(['deleteRef', a.ref])
          if (opts.deleteErr) throw opts.deleteErr
        },
      },
    },
    graphql: async (_q, vars) => {
      calls.push(['graphql', vars.id])
      if (opts.graphqlErr) throw opts.graphqlErr
    },
  }
  const warnings = []
  const core = { info() {}, warning: (m) => warnings.push(m) }
  return { github, core, calls, warnings, context: { repo: { owner: 'o', repo: 'r' } } }
}

test('run() acts through the client', async () => {
  const env = fakeEnv()
  await run(env)
  const acts = env.calls.filter((c) => c[0] !== 'paginate')
  assert.deepEqual(acts, [
    ['createComment', 727, 'superseded by #731'],
    ['update', 727, 'closed'],
    ['deleteRef', 'heads/chore/post-release-package-lock-0.30.4'],
    ['updateBranch', 731, 'abc'],
    ['graphql', 'N731'],
  ])
})

test('run() tolerates deleteRef 422', async () => {
  const env = fakeEnv({ deleteErr: { status: 422 } })
  const plan = await run(env)
  assert.equal(plan.close.length, 1)
  assert.ok(env.calls.some((c) => c[0] === 'update'))
})

test('run() warns when auto-merge enable fails', async () => {
  const env = fakeEnv({ graphqlErr: new Error('not allowed') })
  await run(env)
  assert.equal(env.warnings.length, 1)
})
