// Run with PyYAML available to python: node --test scripts/ci/publish.test.mjs
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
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
function enabled(job, github, version = '0.11.0') {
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
  assert.ok(jobs.verify.steps.some(step => step.run?.includes('--job verify')));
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

test('the actual resolve step rechecks the trigger paths when GitHub skips filtering', t => {
  assert.ok(paths.includes('.github/workflows/publish.yml'));
  assert.ok(paths.includes('scripts/build_wheels.py'));
  for (const path of paths) assert.match(path, /^[\w./-]+$/);
  const dir = mkdtempSync(join(tmpdir(), 'publish-pr-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  // Supply just the two git responses used by resolve. Never alter the checkout.
  writeFileSync(join(dir, 'git'), `#!/bin/bash
case "$1" in
  rev-parse) echo "$PR_HEAD" ;;
  diff) printf '%s\\0' "$CHANGED" ;;
  *) exit 2 ;;
esac
`, { mode: 0o755 });
  const { run } = jobs.resolve.steps.find(step => step.id === 'resolve');
  const output = join(dir, 'output');
  const unrelated = ['README.md', 'scripts/build_wheels.py.bak', 'scripts/ci/go_probe.py'];
  for (const file of unrelated) assert.ok(!paths.includes(file));
  for (const file of [...paths, ...unrelated]) {
    writeFileSync(output, '');
    execFileSync('bash', ['-eo', 'pipefail', '-c', run], { env: {
      HOME: dir, PATH: `${dir}:${process.env.PATH}`, LD_LIBRARY_PATH: process.env.LD_LIBRARY_PATH || '',
      GITHUB_EVENT_NAME: 'pull_request', PR_BASE: 'a'.repeat(40), PR_HEAD: 'b'.repeat(40),
      GITHUB_OUTPUT: output, CHANGED: file,
    } });
    const expected = paths.includes(file) ? 'version=0.11.0\n' : '';
    assert.equal(readFileSync(output, 'utf8'), expected, file);
  }
});
