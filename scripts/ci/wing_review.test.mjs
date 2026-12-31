// node --test scripts/ci/wing_review.test.mjs
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { createContext, runInContext } from 'node:vm';

// 直接执行工作流中的 github-script，仅模拟 PR、评审和 Actions 上下文。
const [workflow, ci, title, schema] = JSON.parse(execFileSync('uv', [
  'run', '--project', 'libs/wing-probe', '--no-sync', 'python', '-I', '-c', `
import json, yaml
from pathlib import Path
print(json.dumps([yaml.load(Path(f'.github/workflows/{name}.yml').read_text(), Loader=yaml.BaseLoader)
                  for name in ('wing-review', 'ci', 'pr-title', 'tool-schema')]))
`]));
const job = workflow.jobs['wing-review'];
const [resolve, checkout, snapshot, wing, verify] = job.steps;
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
  assert.ok(prompt.includes(`git --no-pager diff --no-ext-diff --no-textconv ${pr.base.sha}...${pr.head.sha} --`));
  assert.ok(prompt.includes(`git cat-file blob '${pr.head.sha}:<path>'`));
  assert.doesNotMatch(prompt, /compare\/|application\/vnd\.github\.diff|gh pr diff|git (?:checkout|switch)/);
  assert.match(prompt, /禁止检出或执行 PR head/);
  assert.ok(prompt.includes(`test "$current" = 'open ${pull.base.ref} ${pr.head.sha}'`));
  assert.match(prompt, /正文末行必须原样保留下面示例中的本次运行标记（含重试）/);
  const example = JSON.parse(prompt.match(/<<'JSON'\n([\s\S]+?)\nJSON/)[1]);
  assert.equal(example.commit_id, pr.head.sha);
  assert.equal(example.event, 'COMMENT');
  assert.equal(example.body.split('\n').at(-1), marker);
  assert.doesNotMatch(prompt, /baseRefOid|\.base\.sha/);
  await execute(verify, Object.fromEntries(Object.entries(verify.env).map(([k, v]) => [k, render(v)])));
}

test('both entry points keep the Wing App, fixed snapshot and read-only verification', async () => {
  assert.deepEqual(workflow.on.pull_request_target, { types: ['opened', 'reopened'], branches: ['develop', 'develop-v2'] });
  assert.deepEqual(job.permissions, { contents: 'read', 'pull-requests': 'read' });
  assert.equal(checkout.with.ref, '${{ steps.pr-info.outputs.base_sha }}');
  assert.equal(checkout.with['persist-credentials'], 'false');
  assert.equal(checkout.with['fetch-depth'], '0');
  assert.deepEqual(snapshot.env, {
    BASE_SHA: '${{ steps.pr-info.outputs.base_sha }}', HEAD_SHA: '${{ steps.pr-info.outputs.head_sha }}',
  });
  assert.equal(job.steps.length, 5);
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

test('read local PR objects without checking out the head and fail on missing or mismatched commits', t => {
  const cwd = mkdtempSync(join(tmpdir(), 'wing-review-'));
  t.after(() => rmSync(cwd, { recursive: true, force: true }));
  const git = (...args) => execFileSync('git', ['-c', 'user.name=test', '-c', 'user.email=test@invalid', ...args],
    { cwd, encoding: 'utf8' }).trim();
  git('init', '-q');
  const tree = git('write-tree');
  const base = git('commit-tree', tree, '-m', 'base');
  const head = git('commit-tree', tree, '-p', base, '-m', 'head');
  git('update-ref', 'HEAD', base);
  const check = (BASE_SHA, HEAD_SHA) => execFileSync('bash', ['-c', snapshot.run], {
    cwd, stdio: 'pipe', encoding: 'utf8', env: { ...process.env, BASE_SHA, HEAD_SHA },
  });
  assert.ok(check(base, head).includes(base));
  assert.equal(git('rev-parse', 'HEAD'), base);
  assert.throws(() => check(base, pr.head.sha));
  assert.throws(() => check(head, base));
});

// Execute the workflow's job predicates and interpolations with the Actions values used here.
function ciRun({ event = 'pull_request', action, changes, pull = pr, run = '42', cancelled = false, body = '123' }) {
  const github = { event_name: event, ref: 'refs/heads/develop', run_id: run, event: {
    action, repository, pull_request: event === 'pull_request' ? pull : {},
    changes: { ...changes, base: { ref: {}, ...changes?.base } },
  } };
  const context = createContext({
    github, needs: { 'coverage-report': { outputs: { body_id: body } } },
    always: () => true, cancelled: () => cancelled,
    format: (pattern, id) => pattern.replace('{0}', id),
  });
  const evaluate = expr => runInContext(expr.replaceAll('needs.coverage-report', "needs['coverage-report']"), context);
  const render = text => text.replaceAll(/\$\{\{(.*?)\}\}/gs, (_, expr) => evaluate(expr));
  const jobs = Object.values(ci.jobs);
  return {
    group: render(ci.concurrency.group),
    names: jobs.map(j => render(j.name)),
    enabled: jobs.filter(j => !j.if || evaluate(j.if)).map(j => render(j.name)),
  };
}

const gates = ['Python Check', 'Rust lint and doctests', 'Rust coverage', 'Rust Check',
  'Go Static', 'Go Race', 'Go Coverage', 'Go Check', 'Probe Check'];
const checks = [...gates, 'Coverage Report', 'Update Coverage Comment'];

test('ordinary PR edits skip all jobs without cancelling CI or replacing required checks', () => {
  for (const changes of [{ title: { from: 'old' } }, { body: { from: 'old' } }, {}, { base: { sha: { from: 'a' } } }]) {
    const edit = { action: 'edited', changes };
    const { group, names, enabled } = ciRun(edit);
    assert.deepEqual(enabled, []);
    assert.equal(group, 'ci-ignored-42');
    assert.equal(ciRun({ ...edit, run: '43' }).group, 'ci-ignored-43');
    for (const name of names) assert.ok(!checks.includes(name), `Skipped job reused ${name}`);
  }
});

test('CI retains check names and cancellation for PR revisions, retargets, pushes and dispatches', () => {
  const branches = ['develop', 'develop-v2'];
  const actions = ['opened', 'reopened', 'synchronize'];
  assert.deepEqual(ci.on.pull_request, { branches, types: [...actions, 'edited'] });
  assert.deepEqual(ci.on.push, { branches });
  assert.ok(ci.on.workflow_dispatch.inputs.ref);
  assert.equal(ci.concurrency['cancel-in-progress'], 'true');
  const retarget = { action: 'edited', changes: { base: { ref: { from: 'develop' } } } };
  const combined = { ...retarget, changes: { ...retarget.changes, title: { from: 'old' } } };
  for (const change of [...actions.map(action => ({ action })), retarget, combined]) {
    assert.deepEqual(ciRun(change), { group: 'ci-7', names: checks, enabled: checks });
  }
  for (const event of ['push', 'workflow_dispatch']) {
    assert.deepEqual(ciRun({ event }), { group: 'ci-refs/heads/develop', names: checks, enabled: gates });
  }
  const fork = { ...pr, head: { ...pr.head, repo: { id: 2 } } };
  assert.deepEqual(ciRun({ ...retarget, pull: fork }).enabled, [...gates, 'Coverage Report']);
  assert.deepEqual(ciRun({ ...retarget, body: '' }).enabled, [...gates, 'Coverage Report']);
  assert.deepEqual(ciRun({ ...retarget, cancelled: true }).enabled, gates);
});

test('CI runs one strict Go probe, SDK tests, race and both patch gates against the event commit', () => {
  const jobs = Object.values(ci.jobs);
  const steps = jobs.flatMap(j => j.steps);
  const commands = steps.map(s => s.run).filter(Boolean);
  assert.deepEqual(commands.filter(c => c.includes('make test-probe')), ['make test-probe GO_PROBE_STRICT=1']);
  assert.ok(commands.includes('make test-python'));
  assert.ok(commands.includes('make test-go-race GO_TEST_ARGS=-count=1'));
  assert.ok(commands.includes('make test-go-cov GO_TEST_ARGS=-count=1'));
  assert.ok(commands.includes('make test-rust-instrumented'));
  assert.ok(commands.includes('cargo test --workspace --doc'));
  assert.ok(commands.includes('python3 scripts/ci/patch_coverage_go_report_test.py'));
  assert.doesNotMatch(JSON.stringify(jobs), /coverage-python|patch-python|develop-v2|WING_TEST_PYTHON/);
  for (const [lang, id] of [['go', 'go-coverage'], ['rust', 'rust-coverage']]) {
    const gate = ci.jobs[id].steps.find(s => s.run?.includes(`make patch-cov-${lang}`));
    assert.equal(gate.env.PATCH_BASE, '${{ github.event.pull_request.base.sha }}');
    assert.equal(ci.jobs[id].steps[0].with.ref, '${{ inputs.ref || github.sha }}');
  }
  const upload = steps.find(s => s.with?.name === 'go-probe-execution');
  assert.equal(upload.with.path, 'target/go/probe-go-execution.json');
  assert.equal(upload.with['if-no-files-found'], 'error');
  assert.equal(upload.if, 'always()');
});

test('Go jobs run independently with separate build caches and mandatory checks', () => {
  for (const [id, commands] of Object.entries({
    'go-static': ['make check-go', 'CGO_ENABLED=0 GOOS=darwin GOARCH=arm64 go -C gateway build -mod=readonly ./...'],
    'go-race': ['make test-go-race GO_TEST_ARGS=-count=1'],
    'go-coverage': ['python3 scripts/ci/patch_coverage.py --selftest-go',
      'python3 scripts/ci/patch_coverage_go_report_test.py', 'make test-go-cov GO_TEST_ARGS=-count=1'],
  })) {
    const job = ci.jobs[id];
    assert.equal(job.needs, undefined);
    assert.equal(job.permissions, undefined);
    assert.equal(job['continue-on-error'], undefined);
    const [checkout, setup, cache, deps] = job.steps;
    assert.equal(checkout.id, 'checkout');
    assert.equal(job.outputs.sha, '${{ steps.checkout.outputs.commit }}');
    assert.deepEqual(checkout.with, {
      ref: '${{ inputs.ref || github.sha }}', 'fetch-depth': '0', 'persist-credentials': 'false',
    });
    assert.equal(setup.id, 'go');
    assert.equal(setup.with['go-version-file'], 'gateway/go.mod');
    assert.equal(setup.with.cache, 'false');
    assert.deepEqual(cache.with.path.trim().split('\n'), ['~/go/pkg/mod', '~/.cache/go-build']);
    assert.match(cache.with.key, /github\.job.*steps\.go\.outputs\.go-version.*gateway\/go\.mod.*gateway\/go\.sum/);
    assert.match(deps.run, /go -C gateway mod download\s+git diff --exit-code -- gateway\/go.mod gateway\/go.sum/);
    for (const step of [checkout, setup, deps, ...commands.map(cmd => job.steps.find(s => s.run === cmd))]) {
      assert.equal(step.if, undefined);
      assert.equal(step['continue-on-error'], undefined);
    }
  }
  const steps = ci.jobs['go-static'].steps;
  const bench = steps.find(s => s.id === 'go_bench');
  assert.equal(bench.if, "github.event_name == 'pull_request'");
  assert.equal(bench['continue-on-error'], undefined);
  assert.equal(bench.env.BASE_SHA, '${{ github.event.pull_request.base.sha }}');
  assert.ok(bench.run.includes(`git diff --name-only "$BASE_SHA"...HEAD -- 'gateway/*.go' ':!gateway/*_test.go'`));
  assert.match(bench.run, /-bench \. -benchmem -benchtime=1x -count=1 \.\/\.\.\./);
  const results = steps.find(s => s.with?.name === 'go-benchmark-${{ steps.go_bench.outputs.sha }}');
  assert.equal(results.if, "always() && steps.go_bench.outputs.sha != ''");
  assert.equal(results.with['retention-days'], '30');
  assert.equal(results.with['if-no-files-found'], 'error');
});

test('only default branch pushes save Go and Rust build caches', () => {
  const push = "github.event_name == 'push' && github.ref_name == github.event.repository.default_branch";
  for (const id of ['go-static', 'go-race', 'go-coverage']) {
    const steps = ci.jobs[id].steps;
    const restore = steps.find(s => s.uses === 'actions/cache/restore@v5');
    const save = steps.find(s => s.uses === 'actions/cache/save@v5');
    assert.equal(restore.id, 'go-cache');
    const miss = "steps.go-cache.outputs.cache-primary-key && steps.go-cache.outputs.cache-hit != 'true'";
    assert.equal(save.if.trim(), `${push} && ${miss}`);
    assert.equal(save.with.key, '${{ steps.go-cache.outputs.cache-primary-key }}');
    assert.equal(save.with.path, restore.with.path);
  }
  for (const id of ['rust-static', 'rust-coverage']) {
    const cache = ci.jobs[id].steps.find(s => s.uses === 'Swatinem/rust-cache@v2');
    assert.equal(cache.with['save-if'], '${{ ' + push + ' }}');
  }
});

test('Go Check runs after failures and requires three successful jobs on the same revision', () => {
  const check = ci.jobs['go-check'];
  assert.deepEqual(check.needs, ['go-static', 'go-race', 'go-coverage']);
  assert.match(check.if, /always\(\)/);
  assert.equal(check['continue-on-error'], undefined);
  assert.equal(check.permissions, undefined);
  const [gate] = check.steps;
  assert.equal(gate.if, undefined);
  assert.equal(gate['continue-on-error'], undefined);
  assert.deepEqual(gate.env, {
    STATIC: '${{ needs.go-static.result }}', RACE: '${{ needs.go-race.result }}', COVERAGE: '${{ needs.go-coverage.result }}',
    STATIC_SHA: '${{ needs.go-static.outputs.sha }}', RACE_SHA: '${{ needs.go-race.outputs.sha }}',
    COVERAGE_SHA: '${{ needs.go-coverage.outputs.sha }}',
  });
  const success = { STATIC: 'success', RACE: 'success', COVERAGE: 'success' };
  const revisions = { STATIC_SHA: 'abc', RACE_SHA: 'abc', COVERAGE_SHA: 'abc' };
  const run = env => execFileSync('bash', ['-e', '-c', gate.run], { env, stdio: 'pipe' });
  const valid = { ...success, ...revisions };
  run(valid);
  for (const key of Object.keys(success)) {
    for (const result of ['failure', 'skipped', 'cancelled', '']) {
      assert.throws(() => run({ ...valid, [key]: result }), { status: 1 });
    }
    for (const sha of ['def', '']) {
      assert.throws(() => run({ ...valid, [`${key}_SHA`]: sha }), { status: 1 });
    }
  }
  assert.throws(() => run({ ...success, STATIC_SHA: '', RACE_SHA: '', COVERAGE_SHA: '' }), { status: 1 });
});

test('Go Check forwards coverage evidence even when another Go job fails', () => {
  const coverage = ci.jobs['go-coverage'];
  const evidence = {
    unit_result: '${{ steps.go_unit.outcome }}', gate_result: '${{ steps.go_patch.outcome }}',
    merge_base: '${{ steps.go_revisions.outputs.merge_base }}',
    patch_artifact_id: '${{ steps.upload_go_patch.outputs.artifact-id }}',
    totals_artifact_id: '${{ steps.upload_go_totals.outputs.artifact-id }}',
  };
  assert.deepEqual(coverage.outputs, { sha: '${{ steps.checkout.outputs.commit }}', ...evidence });
  assert.deepEqual(ci.jobs['coverage-report'].needs, ['rust-check', 'go-check']);
  for (const key of Object.keys(evidence)) {
    assert.equal(ci.jobs['go-check'].outputs[key], '${{ needs.go-coverage.outputs.' + key + ' }}');
  }
  const step = id => coverage.steps.find(s => s.id === id);
  assert.equal(step('go_unit').run, 'make test-go-cov GO_TEST_ARGS=-count=1');
  assert.match(step('go_revisions').run, /patch_coverage_go_unit\.py resolve/);
  assert.match(step('go_unit_totals').run, /patch_coverage_go_unit\.py measure/);
  assert.equal(step('upload_go_patch').with.name, 'go-patch');
  assert.equal(step('upload_go_totals').with.name, 'coverage-go-unit');
  const patch = step('go_patch');
  assert.match(patch.run, /make patch-cov-go/);
  assert.equal(patch.if, "always() && github.event_name == 'pull_request' && steps.go_unit.outcome != 'skipped'");
  assert.equal(patch['continue-on-error'], undefined);
  for (const [name, path, missing] of [
    ['go-coverage', 'target/go/coverage-go.out', 'error'], ['go-patch', 'target/go/patch-go.json', 'error'],
    ['coverage-go-unit', 'coverage-go-unit.json', 'warn'],
  ]) {
    const upload = coverage.steps.find(s => s.with?.name === name);
    assert.match(upload.if, /always\(\)/);
    assert.equal(upload.with.path, path);
    assert.equal(upload.with['retention-days'], '14');
    assert.equal(upload.with['if-no-files-found'], missing);
    assert.equal(upload['continue-on-error'], missing === 'warn' ? 'true' : undefined);
  }
});

test('Rust Check requires both builds and forwards coverage even after failure', () => {
  const lint = ci.jobs['rust-static'];
  const coverage = ci.jobs['rust-coverage'];
  const gate = ci.jobs['rust-check'];
  for (const build of [lint, coverage]) {
    const [checkout] = build.steps;
    assert.equal(checkout.with.ref, '${{ inputs.ref || github.sha }}');
    assert.equal(checkout.with['persist-credentials'], 'false');
    assert.equal(build.outputs.sha, '${{ steps.checkout.outputs.commit }}');
    assert.equal(checkout.id, 'checkout');
    assert.ok(build.steps.every(step => !step['continue-on-error']));
  }
  assert.deepEqual(lint.steps.filter(s => s.run).map(s => s.run), ['make check-rust', 'cargo test --workspace --doc']);
  assert.equal(coverage.steps[0].with['fetch-depth'], '0');
  const [instrument, summary, patch, upload] = coverage.steps.slice(-4);
  assert.equal(instrument.run, 'make test-rust-instrumented');
  assert.equal(summary.if, 'always()');
  assert.equal(summary.run, 'cargo llvm-cov report --json --summary-only --output-path coverage-rust.json');
  assert.equal(patch.if, "always() && github.event_name == 'pull_request'");
  assert.equal(patch.run, 'make patch-cov-rust');
  assert.equal(upload.if, 'always()');
  assert.equal(upload.id, 'upload_rust');
  assert.equal(upload.with.path.trim(), 'coverage-rust.json\npatch-rust.json');
  assert.equal(coverage.outputs.artifact_id, '${{ steps.upload_rust.outputs.artifact-id }}');
  assert.equal(gate.outputs.artifact_id, '${{ needs.rust-coverage.outputs.artifact_id }}');
  assert.deepEqual(gate.needs, ['rust-static', 'rust-coverage']);
  assert.match(gate.if, /^always\(\) &&/);
  const [check] = gate.steps;
  assert.deepEqual(check.env, {
    STATIC_RESULT: '${{ needs.rust-static.result }}', COVERAGE_RESULT: '${{ needs.rust-coverage.result }}',
    STATIC_SHA: '${{ needs.rust-static.outputs.sha }}', COVERAGE_SHA: '${{ needs.rust-coverage.outputs.sha }}',
  });
  const run = overrides => execFileSync('bash', ['-e', '-c', check.run], { env: {
    STATIC_RESULT: 'success', COVERAGE_RESULT: 'success', STATIC_SHA: 'abc', COVERAGE_SHA: 'abc', ...overrides,
  } });
  run({});
  for (const status of ['failure', 'cancelled', 'skipped', '']) {
    assert.throws(() => run({ STATIC_RESULT: status }));
    assert.throws(() => run({ COVERAGE_RESULT: status }));
  }
  assert.throws(() => run({ STATIC_SHA: 'def' }));
  assert.throws(() => run({ STATIC_SHA: '', COVERAGE_SHA: '' }));
});

test('publish coverage from the trusted base client only for the same open PR revision', async () => {
  const publish = ci.jobs['publish-coverage'];
  const report = ci.jobs['coverage-report'];
  assert.deepEqual(ci.permissions, { contents: 'read' });
  assert.deepEqual(Object.values(ci.jobs).filter(j => j.permissions?.['pull-requests'] === 'write'), [publish]);
  for (const job of [report, publish]) assert.match(job.if, /always\(\)/);
  assert.match(publish.if, /head.repo.id == github.event.repository.id/);
  assert.equal(report.steps[0].with.ref, '${{ github.sha }}');
  assert.ok(report.steps.some(s => s.run?.includes('scripts/ci/coverage_report.py')));
  const [download, client, revision, post] = publish.steps;
  assert.equal(publish.steps.length, 4);
  assert.equal(download.with['artifact-ids'], '${{ needs.coverage-report.outputs.body_id }}');
  assert.equal(client.with['sparse-checkout'], 'scripts/ci/sticky_comment.py');
  for (const step of [client, title.jobs.check.steps[0]]) {
    assert.equal(step.with.ref, '${{ github.event.pull_request.base.sha }}');
    assert.equal(step.with['persist-credentials'], 'false');
  }
  assert.match(post.run, /python3 -I scripts\/ci\/sticky_comment.py/);
  assert.equal(post.if, "steps.revision.outputs.current == 'true'");
  const AsyncFunction = (async () => {}).constructor;
  const check = new AsyncFunction('context', 'github', 'core', revision.with.script);
  for (const change of [
    {},
    { state: 'closed' },
    { base: { ...pr.base, ref: 'other' } },
    { base: { ...pr.base, sha: 'c'.repeat(40) } },
    { head: { ...pr.head, repo: null } },
    { head: { ...pr.head, sha: pr.base.sha } },
  ]) {
    let output;
    const get = params => { assert.deepEqual(params, target); return { data: { ...pr, ...change } }; };
    await check({ repo, payload: { repository, pull_request: pr } }, { rest: { pulls: { get } } }, {
      notice() {}, setOutput(name, value) { assert.equal(name, 'current'); output = value; },
    });
    assert.equal(output, String(Object.keys(change).length === 0), JSON.stringify(change));
  }
});

const schemaPath = 'gateway/internal/tools/testdata/builtin-declarations.json';
async function toolNotice({ files = [{filename: schemaPath}], labeled = false, comments = [],
  changed = files.length, stale = false } = {}) {
  const calls = [];
  const [step] = schema.jobs.notify.steps;
  const current = { ...pr, changed_files: changed, labels: labeled ? [{name: 'tool-schema'}] : [] };
  let reads = 0;
  const pulls = { listFiles() {}, get() {
    return { data: reads++ && stale ? {...current, head: {sha: 'new'}} : current };
  } };
  const issues = { listComments() {},
    addLabels(args) { calls.push(args.labels); }, removeLabel(args) { calls.push(args.name); },
    createComment(args) { calls.push(args.body); },
  };
  const github = { rest: { pulls, issues }, paginate(method) {
    if (method === pulls.listFiles) return files;
    assert.equal(method, issues.listComments);
    return comments;
  } };
  const AsyncFunction = (async () => {}).constructor;
  await new AsyncFunction('context', 'github', step.with.script)({repo, payload: {pull_request: pr}}, github);
  return calls;
}

test('tool schema changes get a label and one trusted reminder, even on rename', async () => {
  assert.deepEqual(schema.on.pull_request_target, {
    branches: ['develop', 'develop-v2'], types: ['opened', 'reopened', 'synchronize', 'edited'],
  });
  assert.equal(schema.jobs.notify.if, "github.event.action != 'edited' || github.event.changes.base.ref.from");
  assert.deepEqual(schema.concurrency, {
    group: "tool-schema-${{ github.event.action == 'edited' && !github.event.changes.base.ref.from && github.run_id || github.event.pull_request.number }}",
  });
  assert.deepEqual(schema.permissions, {'pull-requests': 'write'});
  assert.deepEqual(schema.jobs.notify.steps.map(s => s.uses), ['actions/github-script@v8']);
  const [labels, body] = await toolNotice({files: [{filename: 'moved', previous_filename: schemaPath}]});
  assert.deepEqual(labels, ['tool-schema']);
  assert.match(body, /内置工具声明/);
  const comments = [{user: {login: 'github-actions[bot]'}, body}];
  assert.deepEqual(await toolNotice({labeled: true, comments}), []);
  assert.deepEqual(await toolNotice({comments}), [labels]);
  assert.deepEqual(await toolNotice({labeled: true, comments: [{user: {login: 'alice'}, body}]}), [body]);
  assert.deepEqual(await toolNotice({files: [{filename: 'unrelated'}]}), []);
  assert.deepEqual(await toolNotice({files: [], labeled: true}), ['tool-schema']);
  assert.deepEqual(await toolNotice({stale: true}), []);
  assert.deepEqual(await toolNotice({stale: true, files: [], changed: 2}), []);
  await assert.rejects(toolNotice({files: [], changed: 3001}), /Incomplete/);
});
