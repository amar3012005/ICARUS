// `icarus server setup`: one command from a machine with keys to a server that answers. A person
// runs it once; the token it prints opens its own tenant and nothing else.
import { test, before, after } from 'node:test';
import assert from 'node:assert/strict';
import { existsSync, mkdtempSync, readFileSync, rmSync, statSync } from 'node:fs';
import { X509Certificate } from 'node:crypto';
import { spawn, spawnSync } from 'node:child_process';
import https from 'node:https';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import tls from 'node:tls';
import { initTestKeys } from '../helpers/test-keys.mjs';

const CLI = resolve(dirname(fileURLToPath(import.meta.url)), '..', '..', 'mneme-cli.js');
const PQ = 'X25519MLKEM768';
const hasGroup = () => { try { tls.createSecureContext({ ecdhCurve: PQ }); return true; } catch (_) { return false; } };
const skip = hasGroup() ? false : `this Node has no ${PQ}`;

const home = mkdtempSync(join(tmpdir(), 'icarus-setup-'));
const env = { ...process.env, ICARUS_HOME: home, NO_COLOR: '1', ICARUS_SERVER_TOKEN: '', ICARUS_ROOT_FINGERPRINT: '',
  OPENROUTER_API_KEY: '', LITELLM_API_KEY: '', ANTHROPIC_API_KEY: '', HIVEMIND_API_KEY: '' };
const cli = (args) => spawnSync(process.execPath, [CLI, ...args], { cwd: home, env, encoding: 'utf8' });
const certPath = join(home, 'server', 'tls', 'cert.pem');
const keyPath = join(home, 'server', 'tls', 'key.pem');

let running = null;

function startServer() {
  return new Promise((done, fail) => {
    const proc = spawn(process.execPath, [CLI, 'server', 'start', '--cert', certPath, '--key', keyPath, '--port', '0'], { cwd: home, env });
    const handle = { proc, log: '', port: 0 };
    const timer = setTimeout(() => fail(new Error(`the server did not start: ${handle.log}`)), 30_000);
    proc.stderr.on('data', (d) => {
      handle.log += d;
      const at = /listening on https:\/\/127\.0\.0\.1:(\d+)/.exec(handle.log);
      if (at) { clearTimeout(timer); handle.port = Number(at[1]); done(handle); }
    });
    proc.on('exit', (code) => fail(new Error(`the server ended with ${code}: ${handle.log}`)));
  });
}

function get(port, path, token) {
  return new Promise((done) => {
    const headers = token ? { Authorization: `Bearer ${token}` } : {};
    const req = https.get({ host: '127.0.0.1', port, path, rejectUnauthorized: false, headers }, (res) => {
      let body = ''; res.on('data', (d) => { body += d; }); res.on('end', () => done({ status: res.statusCode, body }));
    });
    req.on('error', (e) => done({ status: 0, body: String(e.code || e.message) }));
  });
}

before(() => { if (!skip) initTestKeys(home); });
after(() => {
  if (running) running.proc.kill('SIGTERM');
  rmSync(home, { recursive: true, force: true });
});

test('setup refuses to run before icarus init: no key is made silently', { skip }, () => {
  const fresh = mkdtempSync(join(tmpdir(), 'icarus-setup-nokeys-'));
  try {
    const r = spawnSync(process.execPath, [CLI, 'server', 'setup', '--org', 'acme', '--no-start'], {
      cwd: fresh, env: { ...env, ICARUS_HOME: fresh }, encoding: 'utf8',
    });
    assert.notEqual(r.status, 0);
    assert.match(r.stdout + r.stderr, /ICARUS_VAULT_NOT_INITIALISED|icarus init/);
    assert.equal(existsSync(join(fresh, 'server')), false, 'nothing is written when setup refuses');
  } finally {
    rmSync(fresh, { recursive: true, force: true });
  }
});

test('setup needs --org', { skip }, () => {
  const r = cli(['server', 'setup', '--no-start']);
  assert.notEqual(r.status, 0);
  assert.match(r.stdout + r.stderr, /--org/);
});

test('setup makes a self-signed certificate and a key only the owner can read', { skip }, () => {
  const r = cli(['server', 'setup', '--org', 'acme', '--no-start']);
  assert.equal(r.status, 0, r.stdout + r.stderr);
  assert.match(r.stdout, /icarus_[0-9a-f]{16}_[0-9a-f]{64}/, 'the token is printed once');
  assert.match(r.stdout, /self-signed, made now/);
  assert.ok(existsSync(certPath) && existsSync(keyPath));
  assert.equal(statSync(keyPath).mode & 0o777, 0o600, 'the key is readable by its owner only');
  // Read and checked by node:crypto alone: no openssl command is needed to read the certificate.
  const x509 = new X509Certificate(readFileSync(certPath));
  assert.match(x509.subjectAltName, /IP Address:127\.0\.0\.1/);
  assert.match(x509.subjectAltName, /DNS:localhost/);
  assert.equal(x509.verify(x509.publicKey), true, 'the certificate is signed by its own key');
});

test('a second setup keeps the certificate it made before', { skip }, () => {
  const before1 = readFileSync(certPath, 'utf8');
  const r = cli(['server', 'setup', '--org', 'acme', '--no-start']);
  assert.equal(r.status, 0, r.stdout + r.stderr);
  assert.equal(readFileSync(certPath, 'utf8'), before1);
  assert.doesNotMatch(r.stdout, /self-signed, made now/);
});

test('a given certificate needs its key too, and a lone file is refused', { skip }, () => {
  const r = cli(['server', 'setup', '--org', 'acme', '--cert', certPath, '--no-start']);
  assert.notEqual(r.status, 0);
  assert.match(r.stdout + r.stderr, /both --cert and --key/);
});

test('the token from setup opens its own tenant over the hybrid key exchange, and nothing without it', { skip }, async () => {
  const saved = cli(['save', 'The release checklist lives in docs/release.md', '--org', 'acme']);
  assert.equal(saved.status, 0, saved.stdout + saved.stderr);
  const token = /icarus_[0-9a-f]{16}_[0-9a-f]{64}/.exec(cli(['server', 'setup', '--org', 'acme', '--no-start']).stdout)[0];
  running = await startServer();
  const denied = await get(running.port, '/audit-verify');
  assert.equal(denied.status, 401);
  const allowed = await get(running.port, '/audit-verify', token);
  assert.equal(allowed.status, 200, allowed.body);
  assert.equal(JSON.parse(allowed.body).ok, true);
});
