// Text changed on disk after it was signed must be reported, for one record and for the store.
// Synthetic data in a throwaway ICARUS_HOME. The text is plaintext on disk until stores are
// encrypted, so the marker can be found and changed without knowing any format offsets.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { createRequire } from 'node:module';
import { mkdtempSync, readFileSync, writeFileSync, rmSync, readdirSync, statSync } from 'node:fs';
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

test('a stored shard text changed in place is reported invalid', opts, async () => {
  const cfg = cfgFor('t');
  const saved = await lib.saveStructuredMemory(`synthetic fact ${MARKER}`, 'tamper-org', cfg, { title: 't', _noScope: true });
  const { slot } = saved;
  assert.equal(lib.verifySlot(slot, cfg, 'tamper-org').valid, true, 'precondition: untouched slot verifies');
  assert.equal(lib.verifyStore(cfg, 'tamper-org').ok, true, 'precondition: untouched store verifies');

  // Change one byte of the marker in the plaintext shard (same length, so offsets do not move).
  // Stored text lives in shard.txt (probe 2026-12-23: marker found there, not in shard.amr).
  const shard = findFiles(join(cfg.dataRoot, 'tamper-org')).find((p) => p.endsWith('shard.txt') && readFileSync(p).includes(MARKER));
  assert.ok(shard, 'the marker must be found in the plaintext shard text (precondition for this test)');
  const buf = readFileSync(shard);
  const at = buf.indexOf(MARKER);
  buf[at] = buf[at] === 0x58 ? 0x59 : 0x58; // 'X' <-> 'Y'
  writeFileSync(shard, buf);

  const v = lib.verifySlot(slot, cfg, 'tamper-org');
  assert.equal(v.signed, true);
  assert.equal(v.valid, false, 'changed stored text must not verify');
  const all = lib.verifyStore(cfg, 'tamper-org');
  assert.equal(all.ok, false);
  assert.ok(all.failures.some((f) => f.slotId === slot), JSON.stringify(all));
});

test.after(() => { rmSync(home, { recursive: true, force: true }); });
