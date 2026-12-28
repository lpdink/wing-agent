// Run with PyYAML available to python: node --test scripts/ci/publish.test.mjs
import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { runInNewContext } from 'node:vm';

const workflow = JSON.parse(execFileSync('python', ['-I', '-c', `
import json, yaml
from pathlib import Path
print(json.dumps(yaml.load(Path('.github/workflows/publish.yml').read_text(), Loader=yaml.BaseLoader)))
`]));
const { jobs } = workflow;
const { branches, paths } = workflow.on.pull_request;
const repository = 'org/wing';
const tag = 'refs/tags/v0.11.0';
const pr = {
  repository, event_name: 'pull_request', base_ref: 'develop', ref: 'refs/pull/23/merge',
  event: { pull_request: { head: { repo: { full_name: repository } } } },
};

// Exercise the workflow's boolean conditions and group expressions with fixed event fixtures.
function enabled(job, github, version = '1.0.0.dev1') {
  return runInNewContext(jobs[job].if, {
    github, needs: { resolve: { outputs: { version } } },
    startsWith: (s, prefix) => s.startsWith(prefix),
  });
}

test('PR jobs are read-only, pinned to the same head and isolated from publication', () => {
  assert.deepEqual(Object.keys(workflow.on).sort(), ['pull_request', 'push', 'workflow_dispatch']);
  assert.deepEqual(branches, ['develop']);
  assert.deepEqual(workflow.permissions, { contents: 'read' });
  assert.equal(workflow.env.PR_HEAD, '${{ github.event.pull_request.head.sha }}');
  for (const name of ['resolve', 'build', 'verify']) {
    const job = jobs[name];
    assert.equal(job.permissions, undefined);
    assert.doesNotMatch(JSON.stringify([workflow.env, job]), /secrets\.|github\.token|GH_TOKEN|GITHUB_TOKEN|TWINE_/i);
    const checkout = job.steps.find(step => step.uses?.startsWith('actions/checkout@'));
    assert.equal(checkout.with.ref, '${{ env.PR_HEAD }}');
    assert.equal(checkout.with['persist-credentials'], 'false');
  }
  assert.equal(enabled('resolve', pr), true);
  assert.equal(enabled('resolve', { ...pr, base_ref: 'other' }), false);
  assert.equal(enabled('resolve', { ...pr, repository: 'fork/wing' }), false);
  assert.equal(jobs.build.needs, 'resolve');
  assert.equal(enabled('build', pr, ''), false);
  assert.equal(enabled('build', pr), true);
  assert.equal(enabled('verify', pr), true);
  assert.deepEqual(jobs.verify.needs, ['resolve', 'build']);
  for (const ref of [pr.ref, tag]) {
    for (const job of ['publish', 'release']) assert.equal(enabled(job, { ...pr, ref }), false);
  }
});

test('PR, dispatch and tag runs have separate groups even for matching input and ref', () => {
  const groups = new Set();
  for (const event_name of ['pull_request', 'workflow_dispatch', 'push']) {
    const github = { ...pr, event_name, ref: tag };
    const group = workflow.concurrency.group.replace(/\$\{\{(.*?)\}\}/g, (_, expr) =>
      runInNewContext(expr, { github, inputs: { version: tag } }));
    groups.add(group.toLowerCase());
    assert.equal(enabled('publish', github), event_name !== 'pull_request');
    assert.equal(enabled('release', github), event_name === 'push');
  }
  assert.equal(groups.size, 3);
});

function resolveStep(t) {
  const dir = mkdtempSync(join(tmpdir(), 'publish-pr-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  // The checkout stays fixed even when the event carries a different PR head.
  writeFileSync(join(dir, 'git'), `#!/bin/bash
case "$1" in
  rev-parse) echo "${'b'.repeat(40)}" ;;
  diff) printf '%s\\0' "$CHANGED" ;;
  *) exit 2 ;;
esac
`, { mode: 0o755 });
  const { run } = jobs.resolve.steps.find(step => step.id === 'resolve');
  const output = join(dir, 'output');
  return overrides => {
    writeFileSync(output, '');
    const result = spawnSync('bash', ['-eo', 'pipefail', '-c', run], { encoding: 'utf8', env: {
      HOME: dir, PATH: `${dir}:${process.env.PATH}`, LD_LIBRARY_PATH: process.env.LD_LIBRARY_PATH || '',
      GITHUB_EVENT_NAME: 'pull_request', PR_BASE: 'a'.repeat(40), PR_HEAD: 'b'.repeat(40),
      GITHUB_OUTPUT: output, CHANGED: 'scripts/ci/resolve_preview.py', ...overrides,
    } });
    return { ...result, output: readFileSync(output, 'utf8') };
  };
}

test('the actual resolve step rechecks the trigger paths when GitHub skips filtering', t => {
  const resolve = resolveStep(t);
  for (const file of ['.github/workflows/publish.yml', 'scripts/build_wheels.py',
    'scripts/ci/resolve_preview.py', 'scripts/ci/smoke_wheels.py']) assert.ok(paths.includes(file));
  for (const path of paths) assert.match(path, /^[\w./-]+$/);
  const unrelated = ['README.md', 'scripts/build_wheels.py.bak', 'scripts/ci/go_probe.py'];
  for (const file of unrelated) assert.ok(!paths.includes(file));
  for (const file of [...paths, ...unrelated]) {
    const result = resolve({ CHANGED: file, GITHUB_RUN_ID: '31415926535' });
    assert.equal(result.status, 0, result.stderr);
    assert.equal(result.output, paths.includes(file) ? 'version=1.0.0.dev31415926535\n' : '', file);
  }
});

test('PR previews use the full run ID across retries and reject invalid IDs before writing', t => {
  const resolve = resolveStep(t);
  for (const id of ['1', '9007199254740993', '18446744073709551615']) {
    for (const attempt of ['1', '2']) {
      const result = resolve({ GITHUB_RUN_ID: id, GITHUB_RUN_ATTEMPT: attempt, INPUT_VERSION: '0.12.0' });
      assert.equal(result.status, 0, result.stderr);
      assert.equal(result.output, `version=1.0.0.dev${id}\n`);
    }
  }
  for (const id of [undefined, '', '0', '01', '-1', '+2', ' 3', '１', '1.2', '1\n',
    '1\nversion=0.10.0', '18446744073709551616']) {
    const result = resolve({ GITHUB_RUN_ID: id });
    assert.equal(result.status, 1, String(id));
    assert.equal(result.output, '');
  }
});

test('resolve rejects a stale checkout or invalid base and keeps dispatch independent of the run ID', t => {
  const resolve = resolveStep(t);
  for (const override of [{ PR_HEAD: 'c'.repeat(40) }, { PR_BASE: 'develop' }]) {
    const result = resolve({ GITHUB_RUN_ID: '23', ...override });
    assert.equal(result.status, 1);
    assert.equal(result.output, '');
  }
  const manual = resolve({ GITHUB_EVENT_NAME: 'workflow_dispatch', GITHUB_REF: tag, INPUT_VERSION: '0.12.0rc1' });
  assert.equal(manual.status, 0, manual.stderr);
  assert.equal(manual.output, 'version=0.12.0rc1\n');
});

test('both native builds, upgrades and five-wheel verification share the resolved version', () => {
  assert.equal(jobs.resolve.outputs.version, '${{ steps.resolve.outputs.version }}');
  for (const job of [jobs.build, jobs.verify]) {
    assert.equal(job.env.VERSION, '${{ needs.resolve.outputs.version }}');
  }
  assert.deepEqual(jobs.build.strategy.matrix.include.map(row => row.platform).sort(), ['linux', 'macos']);
  const native = jobs.build.steps.filter(step => !step.if).map(step => step.run).join('\n');
  assert.ok(native.includes('sync_version.py "$VERSION"'));
  assert.ok(native.includes('build_wheels.py "$VERSION" --platform "$PLATFORM"'));
  assert.ok(native.includes('pip download -d old wing-agent==0.10.0'));
  assert.ok(native.includes('smoke_wheels.py dist --version "$VERSION" --old-dir old'));
  assert.ok(native.includes('assert_wheel_commit.py dist --version "$VERSION" --job "$PLATFORM"'));
  assert.ok(jobs.verify.steps.some(step => !step.if &&
    step.run?.includes('assert_wheel_commit.py dist --version "$VERSION" --job verify')));
});
