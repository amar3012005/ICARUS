// Structured writes must be signed by default (ML-DSA-65), same as raw saves.
// Real bug: saveStructuredMemory / updateStructuredMemory / skillSave inserted a slot and
// appended an audit event but never called signSlot(), so `icarus verify` reported them unsigned.
// Uses the REAL native addon with synthetic data in a throwaway ICARUS_HOME; skips when the
// addon is not built for this platform. skillSave needs an LLM, so it is not covered here.

import { test } from 'node:test';
import assert from 'node:assert/strict';
import { createRequire } from 'node:module';
import { mkdtempSync, readFileSync, existsSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { initTestKeys } from '../helpers/test-keys.mjs';

// cli-lib reads ICARUS_HOME at load time: set it before require.
const home = mkdtempSync(join(tmpdir(), 'icarus-sign-'));
process.env.ICARUS_HOME = home;
const require = createRequire(import.meta.url);
const lib = require('../../cli-lib.js');

let nativeOk = true;
try { require('../../index.js'); } catch (_) { nativeOk = false; }
const opts = { skip: nativeOk ? false : 'native addon not built for this platform' };
if (nativeOk) initTestKeys(home);

function cfgFor(sub) {
  const cfg = lib.loadCfg();
  return { ...cfg, dataRoot: join(home, sub), dim: cfg.dim || 8, signing: { disabled: false },
    embeddings: undefined, _singleRoot: true };
}
function sigLines(cfg, org) {
  const p = join(cfg.dataRoot, org, 'signatures.jsonl');
  return existsSync(p) ? readFileSync(p, 'utf8').split('\n').filter(Boolean).map((l) => JSON.parse(l)) : [];
}

test('saveStructuredMemory records a valid signature', opts, async () => {
  const cfg = cfgFor('a');
  await lib.saveStructuredMemory('synthetic structured fact', 'sig-org', cfg, { title: 't', _noScope: true });
  const sigs = sigLines(cfg, 'sig-org');
  assert.ok(sigs.length >= 1, 'a signature must be recorded for the structured save');
  const v = lib.verifySlot(sigs[sigs.length - 1].slot_id, cfg, 'sig-org');
  assert.deepEqual({ signed: v.signed, valid: v.valid }, { signed: true, valid: true });
});

test('updateStructuredMemory signs the new version', opts, async () => {
  const cfg = cfgFor('c');
  const saved = await lib.saveStructuredMemory('synthetic fact to update', 'sig-org', cfg, { title: 't', _noScope: true });
  const upd = await lib.updateStructuredMemory(saved.id, { content: 'synthetic updated fact' }, 'sig-org', cfg);
  const v = lib.verifySlot(upd.slot, cfg, 'sig-org');
  assert.deepEqual({ signed: v.signed, valid: v.valid }, { signed: true, valid: true });
});

test('signing disabled keeps structured save unsigned (explicit opt-out preserved)', opts, async () => {
  const cfg = { ...cfgFor('b'), signing: { disabled: true } };
  await lib.saveStructuredMemory('synthetic unsigned fact', 'sig-org', cfg, { title: 't' });
  assert.equal(sigLines(cfg, 'sig-org').length, 0);
});


test('enforce mode overrides disabled and fails closed', () => {
  const { signingEnabled: _se, signingEnforced: _sf, signSlot: _ss } = lib;
  const _assert = assert;
  const cfg = { dataRoot: '/nonexistent-icarus-root', signing: { disabled: true, enforce: true } };
  _assert.equal(_sf(cfg), true);
  _assert.equal(_se(cfg), true);
  _assert.throws(() => _ss('x', 'y', cfg, 'org'), /signing enforced/);
  const off = { dataRoot: '/nonexistent', signing: { disabled: true } };
  _assert.equal(_se(off), false);
});

test.after(() => { rmSync(home, { recursive: true, force: true }); });
