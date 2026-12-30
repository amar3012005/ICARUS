// F10 through the command line: export a tenant, erase it, and see the erasure in the audit trail.
// Every folder is temporary: ICARUS_HOME, the data, the anchors and the key file. Nothing is
// written to ~/.icarus or to the machine's key store.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { spawnSync } from 'node:child_process';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const CLI = join(dirname(fileURLToPath(import.meta.url)), '..', '..', 'mneme-cli.js');
const MARK = 'Price is 40 per seat.';
const OTHER = 'The launch moved to Tuesday.';

function setup() {
  const base = mkdtempSync(join(tmpdir(), 'icarus-f10-'));
  const home = join(base, 'home');
  const keyFile = join(base, 'secret', 'vault.key');
  const env = { ...process.env, ICARUS_HOME: home, ICARUS_ANCHOR_DIR: join(base, 'anchors'), NO_COLOR: '1' };
  for (const name of ['MNEME_HOME', 'ICARUS_PASSPHRASE', 'ICARUS_KEY_FILE', 'ICARUS_ROOT_FINGERPRINT', 'ICARUS_DAEMON_PORT']) {
    delete env[name];
  }
  const run = (...args) => {
    const r = spawnSync(process.execPath, [CLI, ...args], { env, cwd: base, encoding: 'utf8', timeout: 120000 });
    return { code: r.status, out: `${r.stdout}${r.stderr}` };
  };
  const ok = (...args) => {
    const r = run(...args);
    assert.equal(r.code, 0, `icarus ${args.join(' ')}: ${r.out}`);
    return r.out;
  };
  ok('init', '--key-source', 'keyfile', '--key-file', keyFile);
  const dataRoot = join(home, 'data');
  const orgDir = (org) => join(dataRoot, org);
  const stop = () => run('daemon', 'stop');
  const done = () => { stop(); rmSync(base, { recursive: true, force: true }); };
  return { base, home, keyFile, env, run, ok, dataRoot, orgDir, stop, done, exports: join(base, 'exports') };
}

function allFiles(dir) {
  if (!existsSync(dir)) return [];
  return readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
    const path = join(dir, entry.name);
    return entry.isDirectory() ? allFiles(path) : [path];
  });
}

test('export: verified first, sealed by default, plaintext only on the flag, mode 0600, never over a file', (t) => {
  const s = setup();
  t.after(s.done);
  s.ok('save', MARK, '--org', 'acme');
  s.ok('save', OTHER, '--org', 'acme');
  s.stop();
  mkdirSync(s.exports, { recursive: true });

  const sealed = join(s.exports, 'acme.icbak');
  const out = s.ok('export', '--org', 'acme', '--out', sealed);
  assert.match(out, /sealed export of "acme": 2 memories verified/);
  assert.match(out, /holds no readable text/);
  const sealedBytes = readFileSync(sealed);
  assert.equal(sealedBytes.includes(MARK), false, 'the sealed export holds memory text');
  if (process.platform !== 'win32') assert.equal(statSync(sealed).mode & 0o777, 0o600);

  const plain = join(s.exports, 'acme.jsonl');
  const warned = s.ok('export', '--org', 'acme', '--out', plain, '--plaintext');
  assert.match(warned, /PLAINTEXT export: 2 memories/);
  assert.equal(readFileSync(plain, 'utf8').includes(MARK), true);
  if (process.platform !== 'win32') assert.equal(statSync(plain).mode & 0o777, 0o600);

  const again = s.run('export', '--org', 'acme', '--out', plain);
  assert.notEqual(again.code, 0, 'an export was written over a file');

  // A store that does not verify is refused, and no file is left behind.
  s.stop();
  const ledger = join(s.orgDir('acme'), 'shard.ledger');
  const bytes = readFileSync(ledger);
  bytes[bytes.length - 9] ^= 1;
  writeFileSync(ledger, bytes);
  const broken = join(s.exports, 'broken.icbak');
  const refused = s.run('export', '--org', 'acme', '--out', broken);
  assert.notEqual(refused.code, 0, refused.out);
  assert.equal(existsSync(broken), false);
  assert.equal(existsSync(`${broken}.part`), false);
});

test('erase: needs the name, destroys the key, logs a signed record without memory text, and nothing comes back', (t) => {
  const s = setup();
  t.after(s.done);
  s.ok('save', MARK, '--org', 'acme');
  s.ok('save', OTHER, '--org', 'globex');
  s.stop();
  mkdirSync(s.exports, { recursive: true });
  const sealed = join(s.exports, 'acme.icbak');
  s.ok('export', '--org', 'acme', '--out', sealed);

  // Not typed, not confirmed: nothing changes.
  const unconfirmed = s.run('erase', '--org', 'acme');
  assert.notEqual(unconfirmed.code, 0);
  assert.match(unconfirmed.out, /needs --confirm acme/);
  assert.equal(existsSync(s.orgDir('acme')), true);

  // Confirmed: the store is gone and the erasure is written down.
  const erased = s.ok('erase', '--org', 'acme', '--confirm', 'acme');
  assert.match(erased, /"acme" erased/);
  assert.equal(existsSync(s.orgDir('acme')), false, 'the store folder is still there');

  const log = s.ok('audit', 'erasures');
  assert.match(log, /erased "acme"/);
  assert.match(log, /signature verified/);
  assert.equal(log.includes(MARK), false);
  const keysDir = join(s.home, 'keys');
  const logFile = readFileSync(join(keysDir, 'erasures.jsonl'), 'utf8');
  assert.equal(logFile.includes(MARK), false, 'the erasure log holds memory text');
  assert.equal(logFile.includes('Price'), false);

  // The old encrypted export no longer opens: its key is gone.
  const back = s.run('export', 'restore', sealed, '--into', join(s.base, 'restored'));
  assert.notEqual(back.code, 0, back.out);
  assert.equal(existsSync(join(s.base, 'restored', 'acme')), false);

  // The tenant cannot be made again under the old key.
  const again = s.run('save', 'a new memory', '--org', 'acme');
  assert.notEqual(again.code, 0, again.out);
  assert.equal(existsSync(s.orgDir('acme')), false);

  // The other tenant is untouched.
  assert.match(s.ok('verify', '--org', 'globex'), /0 failed/);
  assert.match(s.ok('audit', 'verify', '--org', 'globex'), /matches the store/);
});

test('erase: a wrong key changes nothing', (t) => {
  const s = setup();
  t.after(s.done);
  s.ok('save', MARK, '--org', 'acme');
  s.stop();
  const vault = join(s.home, 'keys', 'vault.json');
  const before = readFileSync(vault);

  // Another vault's key file: it opens nothing here.
  const other = setup();
  t.after(other.done);
  const wrongKey = join(other.base, 'wrong.key');
  writeFileSync(wrongKey, readFileSync(other.keyFile));
  const attempt = spawnSync(process.execPath, [CLI, 'erase', '--org', 'acme', '--confirm', 'acme'], {
    env: { ...s.env, ICARUS_KEY_FILE: wrongKey }, cwd: s.base, encoding: 'utf8', timeout: 120000,
  });
  assert.notEqual(attempt.status, 0, `${attempt.stdout}${attempt.stderr}`);
  assert.equal(existsSync(s.orgDir('acme')), true, 'a wrong key removed the store');
  assert.deepEqual(readFileSync(vault), before, 'a wrong key changed the vault');
  assert.equal(allFiles(join(s.home, 'keys')).some((p) => p.endsWith('erasures.jsonl')), false);
  // The right key still opens it, and the erasure goes through.
  assert.match(s.ok('erase', '--org', 'acme', '--confirm', 'acme'), /"acme" erased/);
});
