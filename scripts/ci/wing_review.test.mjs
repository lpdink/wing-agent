// make test-wing-review
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import test from 'node:test';

// 直接执行工作流中的 github-script，仅模拟 PR、评审和 Actions 上下文。
const workflow = JSON.parse(execFileSync('uv', ['run', '--no-sync', '--with', 'pyyaml==6.0.4', 'python', '-I', '-c', `
import json, yaml
with open('.github/workflows/wing-review.yml') as f:
    print(json.dumps(yaml.load(f, Loader=yaml.BaseLoader)))
`]));
const job = workflow.jobs['wing-review'];
const [resolve, checkout, wing, verify] = job.steps;
const repo = { owner: 'org', repo: 'project' };
const repository = { id: 1, default_branch: 'develop' };
const target = { ...repo, pull_number: 7 };
const pr = {
  number: 7, state: 'open', author_association: 'OWNER',
  base: { repo: repository, ref: 'develop-v2', sha: 'a'.repeat(40) },
  head: { repo: repository, sha: 'b'.repeat(40) },
};
const marker = '<!-- wing-review:42:2 -->';
const bot = { type: 'Bot', id: 304038511 };
const review = { id: 11, user: bot, state: 'COMMENTED', commit_id: pr.head.sha,
  submitted_at: '2026-01-01T00:00:00Z', body: `可以合并。\n\n${marker}` };

async function run({ pull = pr, number, ref = 'refs/heads/develop', current = pull, previous = [10], reviews = [review] } = {}) {
  const context = number === undefined
    ? { eventName: 'pull_request_target', payload: { repository, pull_request: pull } }
    : { eventName: 'workflow_dispatch', ref, payload: { repository, inputs: { pr_number: number } } };
  const outputs = {};
  const core = { setOutput(key, value) { outputs[key] = value; }, info() {} };
  const pulls = { listReviews() {}, get(params) { assert.deepEqual(params, target); return { data: current }; } };
  const github = { rest: { pulls }, paginate(method, params) {
    assert.equal(method, pulls.listReviews);
    assert.deepEqual(params, { ...target, per_page: 100 });
    return outputs.number ? reviews : previous.map(id => ({ ...review, id }));
  } };
  const render = text => text.replaceAll('${{ github.run_id }}', '42').replaceAll('${{ github.run_attempt }}', '2')
    .replaceAll(/\$\{\{ steps.pr-info.outputs\.(\w+) \}\}/g, (_, key) => outputs[key]);
  const AsyncFunction = (async () => {}).constructor;
  const execute = (step, env) => new AsyncFunction('context', 'github', 'core', 'process', render(step.with.script))(
    { ...context, repo }, github, core, { env });
  await execute(resolve);
  assert.equal(outputs.review_ids, JSON.stringify(previous));
  const prompt = render(wing.with.append_system_prompt);
  assert.ok(prompt.includes(`compare/${pr.base.sha}...${pr.head.sha}`));
  assert.ok(prompt.includes(`contents/<path>?ref=${pr.head.sha}`));
  assert.match(prompt, /正文末行必须原样保留下面示例中的本次运行标记（含重试）/);
  const example = JSON.parse(prompt.match(/<<'JSON'\n([\s\S]+?)\nJSON/)[1]);
  assert.equal(example.body.split('\n').at(-1), marker);
  assert.doesNotMatch(prompt, /baseRefOid|\.base\.sha/);
  await execute(verify, Object.fromEntries(Object.entries(verify.env).map(([k, v]) => [k, render(v)])));
}

test('both entry points keep the Wing App, fixed snapshot and read-only verification', async () => {
  assert.deepEqual(workflow.on.pull_request_target, { types: ['opened', 'reopened'], branches: ['develop', 'develop-v2'] });
  assert.deepEqual(job.permissions, { contents: 'read', 'pull-requests': 'read' });
  assert.equal(checkout.with.ref, '${{ steps.pr-info.outputs.base_sha }}');
  assert.equal(checkout.with['persist-credentials'], 'false');
  assert.equal(wing.uses, 'lpdink/wing-action@v1');
  for (const ref of workflow.on.pull_request_target.branches) {
    const pull = { ...pr, base: { ...pr.base, ref } };
    await run({ pull, current: { ...pull, base: { ...pull.base, sha: 'c'.repeat(40) } } });
    await run({ pull, number: '7', previous: [] });
  }
});

test('reject untrusted events and dispatches before Wing', async () => {
  for (const change of [
    { author_association: 'MEMBER' }, { state: 'closed' }, { head: { ...pr.head, repo: { id: 2 } } },
    { base: { ...pr.base, repo: { id: 2 } } }, { base: { ...pr.base, ref: 'other' } },
    { head: { ...pr.head, sha: 'short' } }, { base: { ...pr.base, sha: 'short' } },
  ]) for (const number of [undefined, '7']) await assert.rejects(run({ pull: { ...pr, ...change }, number }), /OWNER PR/);
  await assert.rejects(run({ number: '7', ref: 'refs/heads/other' }), /default branch/);
  await assert.rejects(run({ number: '7x' }), /Invalid PR number/);
});

test('fail on retarget, close or changed head even with a receipt', async () => {
  for (const change of [{ base: { ...pr.base, ref: 'develop' } }, { state: 'closed' }, { head: { sha: pr.base.sha } }]) {
    await assert.rejects(run({ current: { ...pr, ...change } }), /PR closed/);
  }
});

test('require a new submitted Wing COMMENT with visible text for this run, attempt and head', async () => {
  await assert.rejects(run({ reviews: [] }), /Missing Wing review/);
  for (const change of [
    { id: 10 }, { user: { ...bot, id: 2 } }, { user: { ...bot, type: 'User' } }, { state: 'APPROVED' },
    { submitted_at: null }, { commit_id: pr.base.sha }, { body: null }, { body: ` \n${marker}` },
    { body: '旧评审' }, { body: '其他运行 <!-- wing-review:43:2 -->' }, { body: '上次 <!-- wing-review:42:1 -->' },
  ]) await assert.rejects(run({ reviews: [{ ...review, ...change }] }), /Missing Wing review/);
});
