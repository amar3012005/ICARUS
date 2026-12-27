// The shared daemon writes for other processes. With a passphrase vault it must sign only for a
// caller that presents the passphrase, never keep it, and no client may hand it, or the daemon
// token, to a listener that has not proven it is this user's daemon.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { spawn } from 'node:child_process';
import http from 'node:http';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const CLI = join(dirname(fileURLToPath(import.meta.url)), '..', '..', 'mneme-cli.js');
const PASSPHRASE = 'synthetic daemon test passphrase 41';

// Not spawnSync: the impostor below is served by this process.
function cli(home, args, extra = {}) {
  const env = { ...process.env, ICARUS_HOME: home, NO_COLOR: '1', OPENROUTER_API_KEY: '', LITELLM_API_KEY: '',
    ANTHROPIC_API_KEY: '', HIVEMIND_API_KEY: '', ICARUS_KEY_FILE: '', ICARUS_PASSPHRASE: '', ...extra };
  for (const k of ['ICARUS_KEY_FILE', 'ICARUS_PASSPHRASE', 'ICARUS_DAEMON_PORT']) if (!env[k]) delete env[k];
  return new Promise((resolve) => {
    const child = spawn(process.execPath, [CLI, ...args], { cwd: home, env, stdio: ['ignore', 'pipe', 'pipe'] });
    let out = '';
    child.stdout.on('data', (d) => { out += d; });
    child.stderr.on('data', (d) => { out += d; });
    child.on('close', (status) => resolve({ status, out }));
  });
}
const verified = (out) => Number((out.match(/(\d+) verified/) || [])[1]);

async function setUp(name) {
  const home = mkdtempSync(join(tmpdir(), `icarus-${name}-`));
  writeFileSync(join(home, 'config.json'), JSON.stringify({ dataRoot: join(home, 'data'), dim: 8,
    embeddings: { disabled: true }, llm: { disabled: true }, telemetry: { enabled: false } }));
  const init = await cli(home, ['init', '--key-source', 'passphrase'], { ICARUS_PASSPHRASE: PASSPHRASE });
  assert.equal(init.status, 0, init.out);
  return home;
}
async function tearDown(home) {
  await cli(home, ['daemon', 'stop']);
  rmSync(home, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 });
}

test('a running daemon signs only for a caller that presents the passphrase', async () => {
  const home = await setUp('caller');
  try {
    const first = await cli(home, ['save', 'synthetic first memory', '--org', 'p'], { ICARUS_PASSPHRASE: PASSPHRASE });
    assert.equal(first.status, 0, first.out);
    assert.ok(existsSync(join(home, 'daemon.pid')), 'the write went through a daemon');
    const pid = Number(readFileSync(join(home, 'daemon.pid'), 'utf8'));
    if (process.platform === 'linux') {
      assert.ok(!readFileSync(`/proc/${pid}/environ`, 'utf8').includes(PASSPHRASE), 'the daemon never got it in its environment');
    }

    const without = await cli(home, ['save', 'synthetic memory without it', '--org', 'p']);
    assert.notEqual(without.status, 0, without.out);
    assert.match(without.out, /ICARUS_VAULT_LOCKED/);
    const wrong = await cli(home, ['save', 'synthetic memory with a wrong one', '--org', 'p'], { ICARUS_PASSPHRASE: 'not the passphrase at all' });
    assert.notEqual(wrong.status, 0, wrong.out);
    assert.match(wrong.out, /ICARUS_VAULT_WRONG_SECRET/);

    const again = await cli(home, ['save', 'synthetic second memory', '--org', 'p'], { ICARUS_PASSPHRASE: PASSPHRASE });
    assert.equal(again.status, 0, again.out);
    assert.equal(Number(readFileSync(join(home, 'daemon.pid'), 'utf8')), pid, 'same daemon throughout');

    // The store is encrypted, so reading needs the passphrase too: a daemon that has the store
    // open must not answer a caller that does not present it.
    const unread = await cli(home, ['recall', 'synthetic memory', '--org', 'p']);
    assert.notEqual(unread.status, 0, unread.out);
    assert.match(unread.out, /ICARUS_VAULT_LOCKED/);
    assert.doesNotMatch(unread.out, /synthetic first memory/);
    const guessed = await cli(home, ['recall', 'synthetic memory', '--org', 'p'], { ICARUS_PASSPHRASE: 'not the passphrase at all' });
    assert.notEqual(guessed.status, 0, guessed.out);
    assert.match(guessed.out, /ICARUS_VAULT_WRONG_SECRET/);
    assert.doesNotMatch(guessed.out, /synthetic first memory/);
    const read = await cli(home, ['recall', 'synthetic memory', '--org', 'p'], { ICARUS_PASSPHRASE: PASSPHRASE });
    assert.equal(read.status, 0, read.out);
    assert.match(read.out, /synthetic first memory/);
    assert.equal(Number(readFileSync(join(home, 'daemon.pid'), 'utf8')), pid, 'reading went through the same daemon');

    // A check reads what is on disk, so it stops the daemon first: ask for it only after the pid
    // has been compared.
    const blind = await cli(home, ['verify', '--org', 'p']);
    assert.notEqual(blind.status, 0, blind.out);
    assert.match(blind.out, /ICARUS_VAULT_LOCKED/);
    const check = await cli(home, ['verify', '--org', 'p'], { ICARUS_PASSPHRASE: PASSPHRASE });
    assert.equal(check.status, 0, check.out);
    assert.equal(verified(check.out), 2, check.out);

    assert.ok(!readFileSync(join(home, 'daemon.token'), 'utf8').includes(PASSPHRASE));
  } finally {
    await tearDown(home);
  }
});

test('a listener that cannot prove it is the daemon gets no passphrase and a token that is then replaced', async () => {
  const home = await setUp('impostor');
  mkdirSync(home, { recursive: true });
  const token = 'a'.repeat(64);
  writeFileSync(join(home, 'daemon.token'), token, { mode: 0o600 });
  const seen = [];
  // It claims to be the daemon, accepts anything and never goes away.
  const impostor = http.createServer((req, res) => {
    let body = '';
    req.on('data', (d) => { body += d; });
    req.on('end', () => {
      seen.push({ url: req.url, headers: JSON.stringify(req.headers), body });
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ service: 'icarus-daemon', protocol: 5, proof: '0'.repeat(64), value: {}, stopping: true }));
    });
  });
  await new Promise((resolve) => impostor.listen(0, '127.0.0.1', resolve));
  writeFileSync(join(home, 'daemon.port'), String(impostor.address().port));
  try {
    const saved = await cli(home, ['save', 'synthetic memory past an impostor', '--org', 'p'], {
      ICARUS_PASSPHRASE: PASSPHRASE, ICARUS_DAEMON_PORT: String(impostor.address().port),
    });
    assert.equal(saved.status, 0, saved.out); // done in the client's own process instead
    assert.ok(seen.length > 0, 'the impostor was asked');
    assert.ok(seen.every((r) => !r.body.includes(PASSPHRASE) && !r.headers.includes(PASSPHRASE) && !r.url.includes(PASSPHRASE)));
    assert.ok(seen.every((r) => !r.url.startsWith('/rpc')), 'no operation was sent to it');
    assert.notEqual(readFileSync(join(home, 'daemon.token'), 'utf8'), token, 'what it saw is worthless now');
  } finally {
    impostor.closeAllConnections();
    await new Promise((resolve) => impostor.close(resolve));
    await tearDown(home);
  }
});
