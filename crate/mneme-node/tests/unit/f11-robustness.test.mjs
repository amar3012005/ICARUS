// Regression tests for the F11 findings: a refusal is never saved as a skill, an explicit
// ICARUS_HOME is not overridden by a .icarus folder above the current folder, and asking for
// `migrate --help` runs no migration.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);
const here = path.dirname(fileURLToPath(import.meta.url));
const pkg = path.resolve(here, '..', '..');
const { isSkillDocument, findRepoIcarusDataRoot } = require(path.join(pkg, 'cli-lib.js'));

const VALID_SKILL = `---
name: restore-the-store
description: Use when a store refuses writes after a restore.
---

# Restore the store

1. Run \`icarus verify\`.
`;

test('a skill in the shape the prompt asks for is accepted', () => {
  assert.equal(isSkillDocument(VALID_SKILL), true);
  assert.equal(isSkillDocument('---\nname: no-heading-needed\ndescription: x\n---\n\n1. Do the thing.\n'), true);
});

test('a model refusal or chat reply is never a skill', () => {
  const refusals = [
    "I'm sorry, but I can't help with that request.",
    'I cannot create a skill from this transcript because it contains credentials.',
    '# A heading without frontmatter\n\nSome text.',
    '---\nname: no-description\n---\n\n# Title\n',
    '---\nname: Not Kebab Case\ndescription: x\n---\n\n# Title\n',
    '---\nname: empty-body\ndescription: x\n---\n\n   \n',
    '',
    null,
    undefined,
  ];
  for (const text of refusals) {
    assert.equal(isSkillDocument(text), false, `accepted: ${String(text).slice(0, 60)}`);
  }
});

test('an explicit ICARUS_HOME is not overridden by a .icarus folder above the working folder', () => {
  const saved = { ICARUS_HOME: process.env.ICARUS_HOME, MNEME_HOME: process.env.MNEME_HOME };
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'icarus-f11-home-'));
  try {
    const project = path.join(root, 'project');
    const nested = path.join(project, 'src', 'deep');
    fs.mkdirSync(path.join(project, '.icarus', 'data'), { recursive: true });
    fs.mkdirSync(nested, { recursive: true });

    delete process.env.MNEME_HOME;
    process.env.ICARUS_HOME = path.join(root, 'home');
    assert.equal(findRepoIcarusDataRoot(nested), null, 'explicit home wins over the walk');

    delete process.env.ICARUS_HOME;
    const found = findRepoIcarusDataRoot(nested);
    assert.equal(found, path.join(project, '.icarus', 'data'), 'the walk still runs without an explicit home');
  } finally {
    for (const [key, value] of Object.entries(saved)) {
      if (value === undefined) delete process.env[key];
      else process.env[key] = value;
    }
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test('migrate --help prints the usage and runs no migration', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'icarus-f11-help-'));
  try {
    const repo = path.join(root, 'repo');
    fs.mkdirSync(repo, { recursive: true });
    const run = spawnSync(process.execPath, [path.join(pkg, 'mneme-cli.js'), 'migrate', '--help'], {
      cwd: repo,
      env: { ...process.env, ICARUS_HOME: path.join(root, 'home') },
      encoding: 'utf8',
      timeout: 60_000,
    });
    assert.equal(run.status, 0, run.stderr);
    assert.match(run.stdout, /usage: icarus migrate store/);
    assert.doesNotMatch(run.stdout, /ICARUS Harness migration/);
    assert.equal(fs.existsSync(path.join(repo, '.icarus')), false, 'nothing was written in the repository');
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});
