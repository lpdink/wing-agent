// uv run node --test scripts/ci/wing_review.test.mjs
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import test from 'node:test';

// 直接运行工作流的 github-script，网络和模型草稿均用合成数据。
const workflow = JSON.parse(execFileSync('python', ['-c', `
import json, yaml
with open('.github/workflows/wing-review.yml') as f:
    print(json.dumps(yaml.load(f, Loader=yaml.BaseLoader)))
`]));
const job = workflow.jobs['wing-review'];
const [resolve, checkout] = job.steps;
const wing = job.steps.find(step => step.id === 'wing');
const { publish: publisher } = workflow.jobs;
const [publish] = publisher.steps;
const AsyncFunction = (async () => {}).constructor;
const repo = { owner: 'org', repo: 'project' };
const repository = { id: 1, default_branch: 'develop' };
const target = { ...repo, pull_number: 7 };
const pr = {
  number: 7, state: 'open', author_association: 'OWNER',
  base: { repo: repository, ref: 'develop-v2', sha: 'a'.repeat(40) },
  head: { repo: repository, sha: 'b'.repeat(40) },
};

async function snapshot(pull = pr, number, ref = 'refs/heads/develop') {
  const context = number === undefined
    ? { eventName: 'pull_request_target', payload: { repository, pull_request: pull } }
    : { eventName: 'workflow_dispatch', ref, payload: { repository, inputs: { pr_number: number } } };
  const outputs = {};
  const get = params => { assert.deepEqual(params, target); return { data: pull }; };
  await new AsyncFunction('context', 'github', 'core', resolve.with.script)(
    { ...context, repo }, { rest: { pulls: { get } } }, { setOutput: (k, v) => outputs[k] = v });
  return outputs;
}

test('both branches use a pinned base and read head files by SHA', async () => {
  assert.deepEqual(workflow.on.pull_request_target, { types: ['opened', 'reopened'], branches: ['develop', 'develop-v2'] });
  assert.deepEqual(job.permissions, { contents: 'read', 'pull-requests': 'read' });
  assert.equal(wing.env.GH_TOKEN, '${{ github.token }}');
  assert.doesNotMatch(JSON.stringify(job), /WING_APP_PRIVATE_KEY|wing-action@/);
  assert.equal(publisher.needs, 'wing-review');
  assert.deepEqual(publisher.permissions, { 'pull-requests': 'write' });
  assert.deepEqual(publish.env, {
    PR_NUMBER: '${{ needs.wing-review.outputs.number }}', BASE_REF: '${{ needs.wing-review.outputs.base_ref }}',
    HEAD_SHA: '${{ needs.wing-review.outputs.head_sha }}', DRAFT: '${{ needs.wing-review.outputs.draft }}',
  });
  for (const key of ['number', 'base_ref', 'head_sha']) {
    assert.equal(job.outputs[key], '${{ steps.pr-info.outputs.' + key + ' }}');
  }
  assert.equal(job.outputs.draft, '${{ steps.wing.outputs.draft }}');
  assert.equal(checkout.with.ref, '${{ steps.pr-info.outputs.base_sha }}');
  assert.equal(checkout.with['persist-credentials'], 'false');
  assert.ok(wing.env.SYSTEM_PROMPT.includes('contents/<path>?ref=${{ steps.pr-info.outputs.head_sha }}'));
  assert.doesNotMatch(wing.env.SYSTEM_PROMPT, /baseRefOid/);
  for (const ref of workflow.on.pull_request_target.branches) {
    const pull = { ...pr, base: { ...pr.base, ref } };
    for (const number of [undefined, '7']) {
      assert.deepEqual(await snapshot(pull, number), {
        number: '7', base_ref: ref, base_sha: pr.base.sha, head_sha: pr.head.sha,
      });
    }
  }
});

test('reject untrusted events and dispatches before Wing', async () => {
  for (const change of [
    { author_association: 'MEMBER' }, { state: 'closed' }, { head: { ...pr.head, repo: { id: 2 } } },
    { base: { ...pr.base, repo: { id: 2 } } }, { base: { ...pr.base, ref: 'other' } },
    { head: { ...pr.head, sha: 'short' } }, { base: { ...pr.base, sha: 'short' } },
  ]) {
    for (const number of [undefined, '7']) {
      await assert.rejects(snapshot({ ...pr, ...change }, number), /OWNER PR/);
    }
  }
  await assert.rejects(snapshot(pr, '7', 'refs/heads/other'), /default branch/);
  for (const number of ['0', '-1', '7x', '9007199254740992']) {
    await assert.rejects(snapshot(pr, number), /Invalid PR number/);
  }
});

const outputs = await snapshot();
const run = new AsyncFunction('context', 'github', 'process', publish.with.script);
const draft = { body: '可以合并。', comments: [] };
const bot = { type: 'Bot', login: 'github-actions[bot]' };

function review({ current = pr, after = current, receipt = {}, input = draft, status } = {}) {
  const posts = [];
  const pulls = {
    get(params) { assert.deepEqual(params, target); return { data: posts.length ? after : current }; },
    createReview(params) {
      posts.push(params);
      if (status && posts.length === 1) throw Object.assign(new Error('POST failed'), { status });
      return { data: { id: 83 } };
    },
    getReview(params) {
      assert.deepEqual(params, { ...target, review_id: 83 });
      if (!receipt) throw new Error('GET failed');
      return { data: { id: 83, state: 'COMMENTED', user: bot, commit_id: pr.head.sha,
        submitted_at: '2026-01-01T00:00:00Z', body: posts.at(-1).body, ...receipt } };
    },
  };
  const env = { DRAFT: JSON.stringify(input), PR_NUMBER: outputs.number, BASE_REF: outputs.base_ref, HEAD_SHA: outputs.head_sha };
  return { posts, result: run({ repo }, { rest: { pulls } }, { env }) };
}

test('base tip may advance, only the workflow chooses the review target and event', async () => {
  const { result, posts } = review({ current: { ...pr, base: { ...pr.base, sha: 'c'.repeat(40) } },
    input: { ...draft, event: 'APPROVE', commit_id: 'other', pull_number: 9 } });
  await result;
  assert.deepEqual(posts, [{ ...target, ...draft, event: 'COMMENT', commit_id: pr.head.sha }]);
});

test('no POST after retarget, close, push or empty output', async () => {
  for (const options of [
    { current: { ...pr, base: { ...pr.base, ref: 'develop' } } }, { current: { ...pr, state: 'closed' } },
    { current: { ...pr, head: { sha: 'c'.repeat(40) } } }, { input: { ...draft, body: ' \n' } },
  ]) {
    const { result, posts } = review(options);
    await assert.rejects(result, /PR closed|summary/);
    assert.equal(posts.length, 0);
  }
});

test('reject stale, foreign, unsubmitted or empty reviews', async () => {
  for (const receipt of [
    { id: 82 }, { user: { ...bot, login: 'other[bot]' } }, { user: { ...bot, type: 'User' } },
    { state: 'APPROVED' }, { submitted_at: null }, { commit_id: pr.base.sha }, { body: ' ' },
  ]) await assert.rejects(review({ receipt }).result, /Unexpected review receipt/);
});

test('report the posted ID when verification fails or the PR changes during publication', async () => {
  for (const options of [{ after: { ...pr, state: 'closed' } }, { receipt: null }]) {
    const { result, posts } = review(options);
    await assert.rejects(result, new RegExp(`Posted review 83 on ${pr.head.sha}.*(PR closed|GET failed)`));
    assert.equal(posts.length, 1);
  }
});

test('reject malformed inline comments before POST', async () => {
  for (const body of [undefined, ' ', '🟡 [S] English', '无级别']) {
    const { result, posts } = review({ input: { ...draft, comments: [{ path: 'f', line: 4, body }] } });
    await assert.rejects(result, /Invalid inline/);
    assert.equal(posts.length, 0);
  }
});

test('fold rejected anchors into the summary, never retry an ambiguous POST', async () => {
  const input = { ...draft, comments: [{ path: 'f', line: 4, body: '🟡 [S] 建议修改' }] };
  const { result, posts } = review({ input, status: 422 });
  await result;
  assert.equal(posts.length, 2);
  assert.deepEqual(posts[0].comments, [{ ...input.comments[0], side: 'RIGHT' }]);
  assert.deepEqual(posts[1].comments, []);
  assert.match(posts[1].body, /f:4 — 🟡 \[S\] 建议修改/);
  const failed = review({ input, status: 500 });
  await assert.rejects(failed.result, /POST failed/);
  assert.equal(failed.posts.length, 1);
});
