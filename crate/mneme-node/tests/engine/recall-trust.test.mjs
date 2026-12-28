// A store that cannot be opened or trusted is never an empty answer, and never an answer that
// looks like any other.
import { test, after } from 'node:test';
import assert from 'node:assert/strict';
import { cpSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { spawnSync } from 'node:child_process';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { initTestKeys } from '../helpers/test-keys.mjs';

const CLI = resolve(dirname(fileURLToPath(import.meta.url)), '..', '..', 'mneme-cli.js');
const root = mkdtempSync(join(tmpdir(), 'icarus-trust-'));
const home = join(root, 'home');
const anchors = join(root, 'anchors');
process.env.ICARUS_ANCHOR_DIR = anchors;
const env = { ...process.env, ICARUS_HOME: home, NO_COLOR: '1', ICARUS_ROOT_FINGERPRINT: '',
  OPENROUTER_API_KEY: '', LITELLM_API_KEY: '', ANTHROPIC_API_KEY: '', HIVEMIND_API_KEY: '' };

function cli(args, extra = {}) {
  const r = spawnSync(process.execPath, [CLI, ...args], { cwd: root, env: { ...env, ...extra }, encoding: 'utf8', timeout: 60000 });
  return { status: r.status, out: `${r.stdout}${r.stderr}` };
}
// The daemon holds stores open: what was altered on disk is seen by the next one.
const restart = () => cli(['daemon', 'stop']);
after(() => { restart(); rmSync(root, { recursive: true, force: true }); });

initTestKeys(home);
writeFileSync(join(home, 'config.json'), JSON.stringify({ dataRoot: join(home, 'data'), dim: 8,
  embeddings: { disabled: true }, telemetry: { enabled: false } }));

const store = join(home, 'data', 'alpha');
const WARNING = /do not rely on these results: ICARUS_STORE_/;

test('recall says when the store cannot be opened or trusted', () => {
  const saved = cli(['save', 'the indexer restarts after a failed build', '--org', 'alpha']);
  assert.equal(saved.status, 0, saved.out);
  const fine = cli(['recall', 'indexer', '--org', 'alpha']);
  assert.equal(fine.status, 0, fine.out);
  assert.match(fine.out, /indexer restarts/);
  assert.doesNotMatch(fine.out, /do not rely/);

  // Without the key there is no answer, rather than an empty one.
  restart();
  const locked = cli(['recall', 'indexer', '--org', 'alpha'], { ICARUS_KEY_FILE: join(root, 'no-such.key') });
  assert.notEqual(locked.status, 0, locked.out);
  assert.doesNotMatch(locked.out, /top 0|indexer restarts/);
  assert.match(locked.out, /ICARUS_VAULT_/);
  restart();

  // A changed anchor is reported as damaged, stops writes and is left as it is.
  const [name] = readdirSync(anchors);
  const anchor = join(anchors, name);
  const good = readFileSync(anchor);
  const flipped = Buffer.from(good);
  flipped[0] ^= 1;
  writeFileSync(anchor, flipped);
  const warned = cli(['recall', 'indexer', '--org', 'alpha']);
  assert.equal(warned.status, 0, warned.out);
  assert.match(warned.out, /indexer restarts/);
  assert.match(warned.out, WARNING);
  const judged = cli(['verify', '--org', 'alpha']);
  assert.equal(judged.status, 2, judged.out);
  assert.match(judged.out, /anchor kept for this store is damaged/);
  const refused = cli(['save', 'another memory', '--org', 'alpha']);
  assert.notEqual(refused.status, 0, refused.out);
  assert.deepEqual(readFileSync(anchor), flipped);
  const accepted = cli(['anchor', 'accept', '--yes', '--org', 'alpha']);
  assert.equal(accepted.status, 0, accepted.out);
  restart();
  const again = cli(['verify', '--org', 'alpha']);
  assert.equal(again.status, 0, again.out);

  // Without its signature ledger the store still answers, saying so, and an answer with
  // nothing in it is an error.
  restart();
  cpSync(store, join(root, 'kept'), { recursive: true });
  rmSync(join(store, 'shard.ledger'));
  rmSync(join(store, 'shard.wal'));
  const doubted = cli(['recall', 'indexer', '--org', 'alpha']);
  assert.equal(doubted.status, 0, doubted.out);
  assert.match(doubted.out, WARNING);
  const nothing = cli(['recall', 'zebra', '--org', 'alpha']);
  assert.notEqual(nothing.status, 0, nothing.out);
  assert.match(nothing.out, /ICARUS_STORE_TAMPERED/);
});
