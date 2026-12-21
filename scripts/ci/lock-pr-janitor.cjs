// Lock PR janitor: keeps the newest post-release package-lock PR and closes older ones.
// Used by release.yml (job sync-main-package-lock) and .github/workflows/lock-pr-janitor.yml.
// See scripts/RELEASE.md "Post-release PR (automation)" and
// development/node-webrtc-rust/plans/2026-12-21-lock-pr-app-token.md.
"use strict";

const LOCK_BRANCH_RE = /^chore\/post-release-package-lock-(\d+)\.(\d+)\.(\d+)$/;

function parseLockVersion(ref) {
  const m = LOCK_BRANCH_RE.exec(String(ref ?? ""));
  if (!m) return null;
  return [Number(m[1]), Number(m[2]), Number(m[3])];
}

function compareVersions(a, b) {
  for (let i = 0; i < 3; i += 1) {
    if (a[i] !== b[i]) return a[i] - b[i];
  }
  return 0;
}

function planLockPrActions(prs) {
  const parsed = [];
  for (const pr of prs || []) {
    const version = parseLockVersion(pr.headRef);
    if (version) parsed.push({ pr, version });
  }
  if (parsed.length === 0) {
    return { keep: null, close: [], updateBranch: false, enableAutoMerge: false };
  }
  parsed.sort((a, b) => compareVersions(b.version, a.version) || b.pr.number - a.pr.number);
  const keep = parsed[0].pr;
  const close = parsed
    .slice(1)
    .map((e) => e.pr)
    .sort((a, b) => a.number - b.number)
    .map((pr) => ({
      number: pr.number,
      headRef: pr.headRef,
      comment: `superseded by #${keep.number}`,
    }));
  return {
    keep,
    close,
    updateBranch: keep.mergeableState === "behind",
    enableAutoMerge: !keep.autoMerge,
  };
}

const ENABLE_AUTO_MERGE = `mutation($id: ID!) {
  enablePullRequestAutoMerge(input: { pullRequestId: $id, mergeMethod: SQUASH }) {
    pullRequest { number }
  }
}`;

async function run({ github, context, core }) {
  const { owner, repo } = context.repo;
  const list = await github.paginate(github.rest.pulls.list, {
    owner,
    repo,
    state: "open",
    base: "main",
    per_page: 100,
  });
  const candidates = list.filter(
    (p) =>
      p.head &&
      p.head.repo &&
      p.head.repo.full_name === `${owner}/${repo}` &&
      parseLockVersion(p.head.ref),
  );
  const prs = [];
  for (const c of candidates) {
    const { data } = await github.rest.pulls.get({ owner, repo, pull_number: c.number });
    prs.push({
      number: data.number,
      headRef: data.head.ref,
      headSha: data.head.sha,
      mergeableState: data.mergeable_state ?? null,
      autoMerge: data.auto_merge != null,
      nodeId: data.node_id,
    });
  }

  const plan = planLockPrActions(prs);
  if (!plan.keep) {
    core.info("lock-pr-janitor: no open lock PRs");
    return plan;
  }

  for (const c of plan.close) {
    await github.rest.issues.createComment({
      owner,
      repo,
      issue_number: c.number,
      body: c.comment,
    });
    await github.rest.pulls.update({ owner, repo, pull_number: c.number, state: "closed" });
    try {
      await github.rest.git.deleteRef({ owner, repo, ref: `heads/${c.headRef}` });
    } catch (err) {
      if (err && (err.status === 404 || err.status === 422)) {
        core.info(`lock-pr-janitor: branch ${c.headRef} already gone (${err.status})`);
      } else {
        throw err;
      }
    }
    core.info(`lock-pr-janitor: closed #${c.number} (${c.comment})`);
  }

  if (plan.updateBranch) {
    await github.rest.pulls.updateBranch({
      owner,
      repo,
      pull_number: plan.keep.number,
      expected_head_sha: plan.keep.headSha,
    });
    core.info(`lock-pr-janitor: update-branch #${plan.keep.number}`);
  }

  if (plan.enableAutoMerge) {
    try {
      await github.graphql(ENABLE_AUTO_MERGE, { id: plan.keep.nodeId });
      core.info(`lock-pr-janitor: auto-merge enabled for #${plan.keep.number}`);
    } catch (err) {
      // GitHub refuses auto-merge on a PR that is already mergeable; the next hourly run
      // or a person merges it.
      core.warning(
        `lock-pr-janitor: could not enable auto-merge for #${plan.keep.number}: ${err && err.message}`,
      );
    }
  }

  const v = parseLockVersion(plan.keep.headRef).join(".");
  core.info(
    `lock-pr-janitor: keep #${plan.keep.number} (${v}), closed [${plan.close
      .map((c) => `#${c.number}`)
      .join(", ")}], updateBranch=${plan.updateBranch}, autoMerge=${plan.enableAutoMerge}`,
  );
  return plan;
}

module.exports = { LOCK_BRANCH_RE, parseLockVersion, compareVersions, planLockPrActions, run };
