// BACKLOG item 7 (pending, not run): content tamper against stored shard text.
// Scratch test, kept OUTSIDE the repo. To run: copy into crate/mneme-node/tests/unit/ on a
// checkout at a56e3bb with the native addon built (needs a C linker: cc), then
//   node --test tests/unit/content-tamper.test.mjs
// Synthetic data only, throwaway ICARUS_HOME. The shard is plaintext (SECURITY.md), so the
// marker can be found and changed in the .amr file itself without any format offsets.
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
  return { ...cfg, dataRoot: join(home, sub), dim: cfg.dim || 8, signing: { disabled: false }, embeddings: undefined, _singleRoot: true };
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
  await lib.saveStructuredMemory(`synthetic fact ${MARKER}`, 'tamper-org', cfg, { title: 't', _noScope: true });
  const sigPath = join(cfg.dataRoot, 'tamper-org', 'signatures.jsonl');
  const sig = readFileSync(sigPath, 'utf8').split('\n').filter(Boolean).map((l) => JSON.parse(l));
  const slot = sig[sig.length - 1].slot_id;
  assert.deepEqual(lib.verifySlot(slot, cfg, 'tamper-org').valid, true, 'precondition: untouched slot verifies');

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
});

test.after(() => { rmSync(home, { recursive: true, force: true }); });
