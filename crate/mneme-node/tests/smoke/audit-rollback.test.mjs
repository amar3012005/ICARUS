// F4 through the command line: the signed audit log, the rollback anchor, and two things an
// independent check found in F3 (a partial config.json broke saving; a running daemon went on
// signing after its key file was moved away).
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { cpSync, existsSync, mkdtempSync, readFileSync, renameSync, rmSync, statSync, truncateSync, writeFileSync } from 'node:fs';
import { spawnSync } from 'node:child_process';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const CLI = join(dirname(fileURLToPath(import.meta.url)), '..', '..', 'mneme-cli.js');

function setup() {
  const base = mkdtempSync(join(tmpdir(), 'icarus-f4-'));
  const home = join(base, 'home');
  const keyFile = join(base, 'secret', 'vault.key');
  const env = {
    ...process.env, ICARUS_HOME: home, ICARUS_ANCHOR_DIR: join(base, 'anchors'), NO_COLOR: '1',
  };
  delete env.MNEME_HOME;
  delete env.ICARUS_PASSPHRASE;
  delete env.ICARUS_KEY_FILE;
  delete env.ICARUS_ROOT_FINGERPRINT;
  delete env.ICARUS_DAEMON_PORT;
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
  const orgDir = () => join(dataRoot, 'acme');
  const save = (text) => ok('save', text, '--org', 'acme');
  // Writes go through a daemon that keeps the store open: stop it before touching the files.
  const stop = () => run('daemon', 'stop');
  const done = () => { stop(); rmSync(base, { recursive: true, force: true }); };
  return { base, home, keyFile, env, run, ok, save, dataRoot, orgDir, stop, done };
}

test('the audit log verifies, lists writes, and a cut log is reported', (t) => {
  const s = setup();
  t.after(s.done);
  s.save('The launch moved to Tuesday.');
  s.save('Ada owns the launch checklist.');
  assert.match(s.ok('audit', 'verify', '--org', 'acme'), /complete and matches the store/);
  const log = s.ok('audit', 'log', '--org', 'acme');
  assert.match(log, /insert\s+cli/);
  assert.match(log, /ML-DSA-65/);
  assert.match(s.ok('audit', 'checkpoint', '--org', 'acme'), /checkpoint signed/);
  assert.match(s.ok('verify', '--org', 'acme'), /2 verified, 0 signed deletions, 0 unsigned, 0 failed\./);

  s.stop();
  const file = join(s.orgDir(), 'audit.log');
  const whole = readFileSync(file);
  truncateSync(file, statSync(file).size - 20);
  const cut = s.run('audit', 'verify', '--org', 'acme');
  assert.notEqual(cut.code, 0, cut.out);
  assert.equal(s.run('verify', '--org', 'acme').code, 2);

  const edited = Buffer.from(whole);
  edited[edited.length - 60] ^= 1;
  writeFileSync(file, edited);
  assert.equal(s.run('verify', '--org', 'acme').code, 2);
});

test('an older copy of the whole store is reported as rolled back and can be accepted', (t) => {
  const s = setup();
  t.after(s.done);
  s.save('Price is 40 per seat.');
  s.stop();
  const copy = join(s.base, 'older');
  cpSync(s.orgDir(), copy, { recursive: true });
  s.save('Price is 55 per seat.');
  const kept = join(s.base, 'kept-anchor.json');
  s.ok('anchor', 'export', '--org', 'acme', '--out', kept);
  assert.match(s.ok('verify', '--org', 'acme', '--anchor', kept), /not rolled back/);

  s.stop();
  rmSync(s.orgDir(), { recursive: true });
  cpSync(copy, s.orgDir(), { recursive: true });
  const back = s.run('verify', '--org', 'acme');
  assert.equal(back.code, 3, back.out);
  assert.match(back.out, /ROLLED BACK/);
  assert.equal(s.run('audit', 'verify', '--org', 'acme').code, 3);
  assert.notEqual(s.run('save', 'Price is 60 per seat.', '--org', 'acme').code, 0, 'writing is refused');

  // With the machine's anchors gone there is nothing to compare with, and it says so.
  renameSync(s.env.ICARUS_ANCHOR_DIR, join(s.base, 'anchors-away'));
  const unchecked = s.run('verify', '--org', 'acme');
  assert.equal(unchecked.code, 0, unchecked.out);
  assert.match(unchecked.out, /rollback not checked/);
  // The copy kept elsewhere still catches it.
  assert.equal(s.run('verify', '--org', 'acme', '--anchor', kept).code, 3);
  rmSync(s.env.ICARUS_ANCHOR_DIR, { recursive: true, force: true });
  renameSync(join(s.base, 'anchors-away'), s.env.ICARUS_ANCHOR_DIR);

  assert.notEqual(s.run('anchor', 'accept', '--org', 'acme').code, 0, 'no terminal, no --yes');
  assert.match(s.ok('anchor', 'accept', '--org', 'acme', '--yes'), /accepted as it is/);
  assert.match(s.ok('audit', 'log', '--org', 'acme'), /anchor/i);
  s.save('Price is 60 per seat.');
  s.ok('verify', '--org', 'acme');
});

test('a config.json with only some settings still saves', (t) => {
  const s = setup();
  t.after(s.done);
  writeFileSync(join(s.home, 'config.json'), JSON.stringify({ dataRoot: s.dataRoot }));
  s.save('A partial config is enough.');
  assert.match(s.ok('verify', '--org', 'acme'), /1 verified/);
});

test('a running daemon stops writing once the key file is moved away', (t) => {
  const s = setup();
  t.after(s.done);
  s.save('Written while the key was there.');
  assert.match(s.ok('daemon', 'status'), /running/i);
  const away = `${s.keyFile}.away`;
  renameSync(s.keyFile, away);
  const refused = s.run('save', 'Written without the key.', '--org', 'acme');
  assert.notEqual(refused.code, 0, refused.out);
  renameSync(away, s.keyFile);
  s.save('Written after the key came back.');
  assert.match(s.ok('verify', '--org', 'acme'), /2 verified/);
  assert.ok(existsSync(s.orgDir()));
});
