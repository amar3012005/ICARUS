// A store's files hold nothing in the clear, and a change to any of them must be reported.
// Synthetic data in a throwaway ICARUS_HOME.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { createRequire } from 'node:module';
import { mkdtempSync, readFileSync, writeFileSync, rmSync, readdirSync, statSync, cpSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { initTestKeys } from '../helpers/test-keys.mjs';

const home = mkdtempSync(join(tmpdir(), 'icarus-tamper-'));
process.env.ICARUS_HOME = home;
const require = createRequire(import.meta.url);
const lib = require('../../cli-lib.js');

let nativeOk = true;
try { require('../../index.js'); } catch (_) { nativeOk = false; }
const opts = { skip: nativeOk ? false : 'native addon not built for this platform' };
if (nativeOk) initTestKeys(home);

const MARKER = 'SYNTHETIC-TAMPER-MARKER-7f3a';
function cfgFor(sub) {
  const cfg = lib.loadCfg();
  return { ...cfg, dataRoot: join(home, sub), dim: cfg.dim || 8, embeddings: undefined, _singleRoot: true };
}
function findFiles(dir, out = []) {
  for (const n of readdirSync(dir)) {
    const p = join(dir, n);
    if (statSync(p).isDirectory()) findFiles(p, out); else out.push(p);
  }
  return out;
}

test('no file of a store holds its text, and a change to any of them is reported', opts, async () => {
  const cfg = cfgFor('t');
  const saved = await lib.saveStructuredMemory(`synthetic fact ${MARKER}`, 'tamper-org', cfg, { title: 't', _noScope: true });
  const { slot } = saved;
  lib.openStore(cfg, 'tamper-org').flush();
  assert.equal(lib.verifySlot(slot, cfg, 'tamper-org').valid, true, 'precondition: untouched slot verifies');
  assert.equal(lib.verifyStore(cfg, 'tamper-org').ok, true, 'precondition: untouched store verifies');

  const dir = join(cfg.dataRoot, 'tamper-org');
  const files = findFiles(dir);
  for (const file of files) {
    assert.equal(readFileSync(file).includes(MARKER), false, `${file} holds the text in the clear`);
  }

  // What the store holds in memory says nothing about its files, so verify reads them again.
  const sealed = files.filter((p) => p.startsWith(join(dir, 'sealed')));
  assert.ok(sealed.length >= 3, `an index and chunks were expected, found ${sealed}`);
  const { MnemeStore } = require('../../index.js');
  for (const [n, file] of sealed.entries()) {
    const before = readFileSync(file);
    const changed = Buffer.from(before);
    changed[changed.length >> 1] ^= 1;
    writeFileSync(file, changed);
    try {
      assert.equal(lib.verifyStore(cfg, 'tamper-org').ok, false, `a change to ${file} must be reported`);
      const copy = join(home, `copy-${n}`);
      cpSync(cfg.dataRoot, copy, { recursive: true });
      assert.throws(() => MnemeStore.open(copy, 'tamper-org', cfg.dim), `a change to ${file} must stop the open`);
    } finally {
      writeFileSync(file, before);
    }
  }
  assert.equal(lib.verifyStore(cfg, 'tamper-org').ok, true, 'the restored files verify again');
});

test.after(() => { rmSync(home, { recursive: true, force: true }); });
