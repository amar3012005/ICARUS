// `icarus migrate store` on a store that ICARUS 0.1.1 really wrote (tests/fixtures/store-0.1.1.json):
// only records whose old signature verifies are signed, the others are listed and held back.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { gunzipSync } from 'node:zlib';
import { initTestKeys } from '../helpers/test-keys.mjs';

const here = dirname(fileURLToPath(import.meta.url));
const CLI = join(here, '..', '..', 'mneme-cli.js');
const FIXTURE = JSON.parse(readFileSync(join(here, '..', 'fixtures', 'store-0.1.1.json'), 'utf8'));

const cli = (home, args) => spawnSync(process.execPath, [CLI, ...args], {
  cwd: home, encoding: 'utf8',
  env: { ...process.env, ICARUS_HOME: home, NO_COLOR: '1',
    OPENROUTER_API_KEY: '', LITELLM_API_KEY: '', ANTHROPIC_API_KEY: '', HIVEMIND_API_KEY: '' },
});

/** A home folder as 0.1.1 left it. `oldKey: false` is a store carried to another machine. */
function oldHome({ oldKey = true } = {}) {
  const home = mkdtempSync(join(tmpdir(), 'icarus-migrate-'));
  for (const [name, packed] of Object.entries(FIXTURE.files)) {
    if (name.startsWith('keys/') && !oldKey) continue;
    mkdirSync(dirname(join(home, name)), { recursive: true });
    writeFileSync(join(home, name), gunzipSync(Buffer.from(packed, 'base64')));
  }
  writeFileSync(join(home, 'config.json'), JSON.stringify({ dataRoot: join(home, 'data'), dim: FIXTURE.dim,
    embeddings: { disabled: true }, llm: { disabled: true }, telemetry: { enabled: false } }));
  initTestKeys(home);
  return home;
}

function done(home) {
  cli(home, ['daemon', 'stop']);
  rmSync(home, { recursive: true, force: true });
}

function storeHashes(home) {
  const dir = join(home, 'data', 'acme');
  return Object.fromEntries(readdirSync(dir).filter((name) => name !== 'shard.lock').sort()
    .map((name) => [name, createHash('sha256').update(readFileSync(join(dir, name))).digest('hex')]));
}

const ok = (result, status = 0) => {
  assert.equal(result.status, status, result.stdout + result.stderr);
  return result.stdout;
};

test('a 0.1.1 store: proven records are signed, the rest listed, held back and adopted by hand', () => {
  const home = oldHome();
  try {
    const before = ok(cli(home, ['verify', '--org', 'acme']), 2);
    assert.match(before, /icarus migrate store --org acme/);
    const refused = cli(home, ['save', 'a write before migrating', '--org', 'acme']);
    assert.notEqual(refused.status, 0);
    assert.match(refused.stdout + refused.stderr, /ICARUS_STORE_NEEDS_MIGRATION/);

    const files = storeHashes(home);
    const plan = ok(cli(home, ['migrate', 'store', '--org', 'acme', '--dry-run']));
    assert.match(plan, /nothing was written/);
    assert.match(plan, /10 records would be signed/);
    assert.deepEqual(storeHashes(home), files);

    const migrated = ok(cli(home, ['migrate', 'store', '--org', 'acme']));
    assert.match(migrated, /10 records signed/);
    assert.match(migrated, /3 records left unsigned/);
    assert.match(migrated, /slot 3 {2}0\.1\.x signed an earlier text/);
    assert.match(migrated, /slot 5 {2}its 0\.1\.x signature does not verify/);
    assert.match(migrated, /slot 10 {2}its 0\.1\.x signature does not verify/);
    assert.match(ok(cli(home, ['verify', '--org', 'acme']), 2), /10 verified, 0 signed deletions, 3 unsigned, 0 failed/);

    const recalled = ok(cli(home, ['recall', 'MARKER-UNSIGNED planted MARKER-10', '--org', 'acme']));
    assert.doesNotMatch(recalled, /MARKER-UNSIGNED planted memory|MARKER-10 old/);
    assert.match(recalled, /MARKER-/);
    assert.match(ok(cli(home, ['migrate', 'store', '--org', 'acme'])), /10 slots were signed before/);

    assert.match(ok(cli(home, ['migrate', 'store', '--org', 'acme', '--adopt', '10'])), /1 records adopted/);
    assert.match(ok(cli(home, ['verify', '10', '--org', 'acme'])), /Adopted at migration/);
    ok(cli(home, ['migrate', 'store', '--org', 'acme', '--adopt', 'all']));
    assert.match(ok(cli(home, ['verify', '--org', 'acme'])), /13 verified \(3 adopted at migration, not proven\)/);
  } finally {
    done(home);
  }
});

test('a store from another machine needs the old public key, given as a file', () => {
  const home = oldHome({ oldKey: false });
  try {
    assert.match(ok(cli(home, ['migrate', 'store', '--org', 'acme', '--dry-run'])), /0 records would be signed/);
    const key = join(home, 'their-ml-dsa-pk');
    writeFileSync(key, 'not a key');
    const bad = cli(home, ['migrate', 'store', '--org', 'acme', '--old-key', key]);
    assert.notEqual(bad.status, 0);
    assert.match(bad.stdout + bad.stderr, /not a 0\.1\.x public key/);
    writeFileSync(key, gunzipSync(Buffer.from(FIXTURE.files['keys/ml-dsa-pk'], 'base64')));
    assert.match(ok(cli(home, ['migrate', 'store', '--org', 'acme', '--old-key', key])), /10 records signed/);
  } finally {
    done(home);
  }
});

test('migrate keeps its two meanings apart', () => {
  const home = oldHome();
  try {
    const wrong = cli(home, ['migrate', 'stor', '--org', 'acme']);
    assert.notEqual(wrong.status, 0);
    assert.match(wrong.stdout + wrong.stderr, /usage: icarus migrate store/);
    const none = cli(home, ['migrate', 'store', '--org', 'acme', '--adopt']);
    assert.notEqual(none.status, 0);
  } finally {
    done(home);
  }
});
