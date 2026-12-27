// Every write is signed by the engine before it is committed: structured saves and updates, raw
// saves, ingest, skill saves, deletions and direct Node API inserts. Nothing in the config turns
// that off, and without the key nothing is written.
// Uses the real native addon with synthetic data in a throwaway ICARUS_HOME; skips when the
// addon is not built for this platform. The model behind skillSave is a stand-in.

import { test } from 'node:test';
import assert from 'node:assert/strict';
import { createRequire } from 'node:module';
import { createHash } from 'node:crypto';
import { mkdtempSync, mkdirSync, readFileSync, readdirSync, writeFileSync, renameSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { initTestKeys } from '../helpers/test-keys.mjs';

// cli-lib reads ICARUS_HOME at load time: set it before require.
const home = mkdtempSync(join(tmpdir(), 'icarus-sign-'));
process.env.ICARUS_HOME = home;
const require = createRequire(import.meta.url);
const lib = require('../../cli-lib.js');
const keys = require('../../keys.js');

let nativeOk = true;
try { require('../../index.js'); } catch (_) { nativeOk = false; }
const opts = { skip: nativeOk ? false : 'native addon not built for this platform' };
if (nativeOk) initTestKeys(home);

function cfgFor(sub, extra = {}) {
  const cfg = lib.loadCfg();
  return { ...cfg, dataRoot: join(home, sub), dim: cfg.dim || 8,
    embeddings: undefined, llm: { disabled: true }, _singleRoot: true, ...extra };
}
const good = (v) => ({ signed: v.signed, valid: v.valid });
const SIGNED = { signed: true, valid: true };

test('a structured save, its update and its deletion are signed', opts, async () => {
  const cfg = cfgFor('a');
  const saved = await lib.saveStructuredMemory('synthetic structured fact', 'sig-org', cfg, { title: 't', _noScope: true });
  assert.deepEqual(good(lib.verifySlot(saved.slot, cfg, 'sig-org')), SIGNED);
  const updated = await lib.updateStructuredMemory(saved.id, { content: 'synthetic updated fact' }, 'sig-org', cfg);
  assert.deepEqual(good(lib.verifySlot(updated.slot, cfg, 'sig-org')), SIGNED);
  lib.deleteStructuredMemory(saved.id, 'sig-org', cfg);
  const gone = lib.verifySlot(updated.slot, cfg, 'sig-org');
  assert.deepEqual({ ...good(gone), deleted: gone.deleted }, { ...SIGNED, deleted: true });
  const all = lib.verifyStore(cfg, 'sig-org');
  assert.equal(all.ok, true, JSON.stringify(all));
  assert.deepEqual(all.unsigned, []);
});

test('raw saves and ingest are signed', opts, async () => {
  const cfg = cfgFor('raw');
  await lib.saveLocalMemory('synthetic raw memory', 'sig-org', cfg, {});
  const docs = join(home, 'docs');
  mkdirSync(docs, { recursive: true });
  writeFileSync(join(docs, 'note.md'), 'A synthetic note that is ingested into the store.');
  const ingested = await lib.ingestDir(docs, 'sig-org', cfg);
  assert.ok(ingested.chunks >= 1);
  assert.equal(ingested.signed, ingested.chunks);
  const all = lib.verifyStore(cfg, 'sig-org');
  assert.equal(all.ok, true, JSON.stringify(all));
  assert.ok(all.verified >= 2 && all.unsigned.length === 0, JSON.stringify(all));
});

test('a skill save is signed', opts, async () => {
  const cfg = cfgFor('skill', { llm: { provider: 'openrouter', endpoint: 'https://llm.invalid', model: 'stand-in', apiKey: 'stand-in' } });
  const realFetch = global.fetch;
  const skill = '---\nname: synthetic-skill\ndescription: a stand-in skill\n---\n\n## Steps\n1. Do the synthetic thing.\n';
  global.fetch = async () => ({ ok: true, status: 200, json: async () => ({ choices: [{ message: { content: skill } }] }), text: async () => '' });
  try {
    const file = await lib.skillSave('user: do the synthetic thing\nassistant: done', 'skill-org', cfg);
    assert.ok(file, 'the stand-in model produced a skill');
  } finally {
    global.fetch = realFetch;
  }
  const all = lib.verifyStore(cfg, 'skill-org');
  assert.equal(all.ok, true, JSON.stringify(all));
  assert.equal(all.verified, 1);
  assert.deepEqual(all.unsigned, []);
});

test('a direct Node API insert is signed', opts, () => {
  const { MnemeStore } = require('../../index.js');
  const dir = join(home, 'node-api');
  mkdirSync(dir, { recursive: true });
  const store = MnemeStore.open(dir, 'api-org', 8);
  const slot = store.insert('synthetic api memory', new Float32Array(8), Date.now());
  store.flush();
  const check = store.verifySlot(slot);
  assert.equal(check.status, 'verified', JSON.stringify(check));
  assert.equal(store.verifyAll().ok, true);
});

test('signing.disabled in the config is ignored: the write is still signed', opts, async () => {
  const cfg = cfgFor('b', { signing: { disabled: true } });
  const saved = await lib.saveStructuredMemory('synthetic fact with signing disabled', 'sig-org', cfg, { title: 't', _noScope: true });
  assert.deepEqual(good(lib.verifySlot(saved.slot, cfg, 'sig-org')), SIGNED);
});

test('without the signing keys a save fails and no record appears', opts, async () => {
  const cfg = cfgFor('c');
  await lib.saveStructuredMemory('synthetic fact before the keys go', 'sig-org', cfg, { title: 't', _noScope: true });
  const before = lib.openStore(cfg, 'sig-org').liveCount();
  lib.openStore(cfg, 'sig-org').flush();
  const files = () => readdirSync(join(cfg.dataRoot, 'sig-org'), { recursive: true, withFileTypes: true })
    .filter((entry) => entry.isFile())
    .map((entry) => join(entry.parentPath ?? entry.path, entry.name))
    .sort()
    .map((file) => [file, createHash('sha256').update(readFileSync(file)).digest('hex')]);
  const was = files();
  renameSync(join(home, 'keys'), join(home, 'keys-away'));
  keys.forget();
  try {
    for (const write of [
      () => lib.saveStructuredMemory('must not appear', 'sig-org', cfg, { title: 't', _noScope: true }),
      () => lib.saveLocalMemory('must not appear', 'sig-org', cfg, {}),
    ]) await assert.rejects(async () => write(), /ICARUS_VAULT_NOT_INITIALISED/);
    assert.equal(lib.openStore(cfg, 'sig-org').liveCount(), before);
    assert.deepEqual(files(), was, 'not a byte of the store was written');
  } finally {
    renameSync(join(home, 'keys-away'), join(home, 'keys'));
    keys.forget();
  }
});

test.after(() => { rmSync(home, { recursive: true, force: true }); });
