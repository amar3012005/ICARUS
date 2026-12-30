// The server, run the way a person runs it, and asked the way a stranger would: only the hybrid
// post-quantum key exchange connects, a token opens its own tenant and nothing else, and a
// revoked, expired or forged token opens nothing.
//
// Rate limits are counted per server process and per address. Each test that counts refused
// tokens starts a server of its own, so the counts do not depend on loopback addresses other than
// 127.0.0.1: macOS has no 127.0.0.2 or 127.0.0.3 to bind to without an alias (F11).
import { test, before, after } from 'node:test';
import assert from 'node:assert/strict';
import { cpSync, existsSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { spawn, spawnSync } from 'node:child_process';
import https from 'node:https';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import tls from 'node:tls';
import { initTestKeys } from '../helpers/test-keys.mjs';

const CLI = resolve(dirname(fileURLToPath(import.meta.url)), '..', '..', 'mneme-cli.js');
const PQ = 'X25519MLKEM768';
// ICARUS_TEST_BIN runs the same checks against a compiled release binary.
const RUN = process.env.ICARUS_TEST_BIN ? [process.env.ICARUS_TEST_BIN] : [process.execPath, CLI];

// A certificate for 127.0.0.1, made for this run: no private key is kept in the repository.
const certDir = mkdtempSync(join(tmpdir(), 'icarus-tls-'));
const CERT = join(certDir, 'cert.pem');
const KEY = join(certDir, 'key.pem');
const made = spawnSync('openssl', ['req', '-x509', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:prime256v1', '-nodes',
  '-keyout', KEY, '-out', CERT, '-days', '1', '-subj', '/CN=localhost', '-addext', 'subjectAltName=IP:127.0.0.1,DNS:localhost'], { encoding: 'utf8' });
const hasGroup = () => { try { tls.createSecureContext({ ecdhCurve: PQ }); return true; } catch (_) { return false; } };
const skip = made.status !== 0 ? 'no openssl command to make a test certificate'
  : hasGroup() ? false : `this Node has no ${PQ}`;

const home = mkdtempSync(join(tmpdir(), 'icarus-server-'));
const env = { ...process.env, ICARUS_HOME: home, NO_COLOR: '1', ICARUS_SERVER_TOKEN: '', ICARUS_ROOT_FINGERPRINT: '',
  OPENROUTER_API_KEY: '', LITELLM_API_KEY: '', ANTHROPIC_API_KEY: '', HIVEMIND_API_KEY: '' };
const cli = (args, extra = {}) => spawnSync(RUN[0], [...RUN.slice(1), ...args], { cwd: home, env: { ...env, ...extra }, encoding: 'utf8' });
const ok = (args, extra) => { const r = cli(args, extra); assert.equal(r.status, 0, `${args.join(' ')}\n${r.stdout}${r.stderr}`); return r.stdout; };
const tokenFor = (org, ...more) => /icarus_[0-9a-f]{16}_[0-9a-f]{64}/.exec(ok(['server', 'token', 'create', '--org', org, ...more]))[0];

const tokens = {};
const started = [];
let port;

/** A server of its own: its own counters. Resolves with its port and its log so far. */
function startServer() {
  return new Promise((done, fail) => {
    const proc = spawn(RUN[0], [...RUN.slice(1), 'server', 'start', '--cert', CERT, '--key', KEY, '--port', '0'], { cwd: home, env });
    const handle = { proc, log: '', port: 0 };
    started.push(handle);
    const timer = setTimeout(() => fail(new Error(`the server did not start: ${handle.log}`)), 30_000);
    proc.stderr.on('data', (d) => {
      handle.log += d;
      const at = /listening on https:\/\/127\.0\.0\.1:(\d+)/.exec(handle.log);
      if (at) { clearTimeout(timer); handle.port = Number(at[1]); done(handle); }
    });
    proc.on('exit', (code) => fail(new Error(`the server ended with ${code}: ${handle.log}`)));
  });
}

before(async () => {
  if (skip) return;
  writeFileSync(join(home, 'config.json'), JSON.stringify({ dataRoot: join(home, 'data'), dim: 8,
    embeddings: { disabled: true }, llm: { disabled: true }, signing: { disabled: true }, telemetry: { enabled: false } }));
  initTestKeys(home);
  ok(['save', 'first memory of alpha MARKER-ALPHA', '--org', 'alpha']);
  ok(['save', 'second memory of alpha', '--org', 'alpha']);
  ok(['save', 'only memory of beta MARKER-BETA', '--org', 'beta']);
  tokens.alpha = tokenFor('alpha');
  tokens.beta = tokenFor('beta');
  tokens.witness = tokenFor('alpha', '--role', 'witness');
  const main = await startServer();
  port = main.port;
});

after(() => {
  for (const handle of started) handle.proc.kill();
  cli(['daemon', 'stop']); // the saves started one for this home
  rmSync(home, { recursive: true, force: true });
  rmSync(certDir, { recursive: true, force: true });
});

/** One request. `at` picks the server (its port), default the one the suite started. */
function request(path, { token, method = 'GET', body, group = PQ, maxVersion, at = port, headers = {} } = {}) {
  return new Promise((done, fail) => {
    const data = body === undefined ? null : Buffer.from(typeof body === 'string' ? body : JSON.stringify(body));
    const req = https.request({ host: '127.0.0.1', port: at, path, method, agent: false, ca: readFileSync(CERT),
      ecdhCurve: group, ...(maxVersion ? { maxVersion, minVersion: maxVersion } : {}),
      headers: { ...(token ? { authorization: `Bearer ${token}` } : {}), ...(data ? { 'content-length': data.length } : {}), ...headers },
    }, (res) => {
      let text = '';
      res.on('data', (d) => { text += d; });
      res.on('end', () => done({ status: res.statusCode, headers: res.headers, text, body: JSON.parse(text) }));
    });
    req.on('error', fail);
    req.end(data);
  });
}
const verify = (token, slot, more = {}) => request('/verify-memory', { token, method: 'POST', body: { slot_id: slot }, ...more });
const audit = (token, more = {}) => request('/audit-verify', { token, ...more });

test('only a client with the hybrid key exchange connects', { skip }, async () => {
  for (const group of ['X25519', 'prime256v1', 'secp384r1', 'X25519:prime256v1']) {
    await assert.rejects(request('/health', { group }), /alert|handshake|EPROTO/i, group);
  }
  await assert.rejects(request('/health', { maxVersion: 'TLSv1.2', group: 'X25519' }), /protocol|alert|EPROTO/i);
  const health = await request('/health');
  assert.deepEqual(health.body, { service: 'icarus-server', ok: true });
  const pqc = await request('/api/security/pqc');
  assert.equal(pqc.status, 200);
  assert.deepEqual(pqc.body.transport.keyExchange, [PQ]);
  assert.match(pqc.body.signatures.records, /ML-DSA-65/);
  assert.match(pqc.body.note, /not FIPS validated/);
  assert.equal(pqc.headers['cache-control'], 'no-store');
  assert.doesNotMatch(pqc.text, /alpha|beta|[0-9a-f]{64}/);
});

test('verify-memory and audit-verify answer with a token and refuse without one', { skip }, async () => {
  for (const path of ['/verify-memory', '/api/security/verify-memory']) {
    const answer = await request(path, { token: tokens.alpha, method: 'POST', body: { slot_id: 0 } });
    assert.equal(answer.status, 200, answer.text);
    assert.equal(answer.body.signed, true);
    assert.equal(answer.body.valid, true);
    assert.doesNotMatch(answer.text, /MARKER/);
    assert.equal((await request(path, { method: 'POST', body: { slot_id: 0 } })).status, 401);
  }
  for (const path of ['/audit-verify', '/api/security/audit-verify']) {
    const answer = await request(path, { token: tokens.alpha });
    assert.equal(answer.status, 200, answer.text);
    assert.equal(answer.body.ok, true);
    assert.equal(answer.body.verified, 2);
    assert.doesNotMatch(answer.text, /MARKER/);
    assert.ok(!answer.text.includes(home), 'no path of this machine in the answer');
    const refused = await request(path);
    assert.equal(refused.status, 401);
    assert.equal(refused.headers['www-authenticate'], 'Bearer');
  }
});

test('a token reads its own tenant and no other, whatever the request says', { skip }, async () => {
  const beta = await audit(tokens.beta);
  assert.equal(beta.body.verified, 1);
  // Slot 1 exists in alpha and not in beta: beta's token cannot reach it.
  assert.equal((await verify(tokens.alpha, 1)).body.valid, true);
  assert.notEqual((await verify(tokens.beta, 1)).body.signed, true);
  const up = ['..', 'alpha'].join('/');
  for (const path of [`/audit-verify/${up}`, '/audit-verify/%2e%2e%2falpha', `/api/security/${['..', 'security'].join('/')}/audit-verify`, '//audit-verify', '/alpha/audit-verify', '/audit-verify/']) {
    assert.equal((await request(path, { token: tokens.beta })).status, 404, path);
  }
  // A tenant named in the query, the body or a header is not read at all.
  assert.equal((await request('/audit-verify?org=alpha', { token: tokens.beta })).body.verified, 1);
  assert.equal((await audit(tokens.beta, { headers: { 'x-icarus-org': 'alpha' } })).body.verified, 1);
  const inBody = await request('/verify-memory', { token: tokens.beta, method: 'POST', body: { slot_id: 1, org: 'alpha' } });
  assert.notEqual(inBody.body.signed, true);
  // A tenant name cannot be a path.
  for (const org of [up, 'a/b', '.', 'alpha beta', '', 'x'.repeat(65)]) {
    assert.notEqual(cli(['server', 'token', 'create', '--org', org]).status, 0, org);
  }
  // A token for a tenant that has no store does not make one.
  const ghost = tokenFor('ghost');
  assert.equal((await audit(ghost)).status, 404);
  assert.ok(!existsSync(join(home, 'data', 'ghost')));
});

test('a slot past the end of the store answers 404', { skip }, async () => {
  // Alpha has two records, slots 0 and 1: slot 999 is past the end, and the answer is not a fault.
  for (const path of ['/verify-memory', '/api/security/verify-memory']) {
    const past = await request(path, { token: tokens.alpha, method: 'POST', body: { slot_id: 999 } });
    assert.equal(past.status, 404, past.text);
    assert.equal(past.body.error, 'slot_not_found');
    assert.doesNotMatch(past.text, /MARKER|no such slot|\/|\\/);
  }
  const edge = await verify(tokens.alpha, 0xffffffff);
  assert.equal(edge.status, 404, edge.text);
  // A slot that exists still answers.
  assert.equal((await verify(tokens.alpha, 1)).status, 200);
});

test('a revoked, expired, forged or altered token is refused', { skip }, async () => {
  // A server of its own, so that its refused tokens are counted apart from the other tests.
  const alt = await startServer();
  const at = alt.port;
  const revoked = tokenFor('alpha');
  assert.equal((await audit(revoked, { at })).status, 200);
  ok(['server', 'token', 'revoke', revoked.split('_')[1]]);
  assert.equal((await audit(revoked, { at })).status, 401, 'revoked, without a restart');

  const short = tokenFor('alpha', '--days', '0.0001'); // under nine seconds
  assert.equal((await audit(short, { at })).status, 200);
  await new Promise((r) => setTimeout(r, 9500));
  assert.equal((await audit(short, { at })).status, 401, 'expired');

  const wrongSecret = tokens.alpha.slice(0, -1) + (tokens.alpha.endsWith('0') ? '1' : '0');
  assert.equal((await audit(wrongSecret, { at })).status, 401);

  // Someone who can write the token file cannot make their token open another tenant.
  const file = join(home, 'server', 'tokens.json');
  const kept = readFileSync(file, 'utf8');
  const edited = JSON.parse(kept);
  edited.tokens.find((e) => e.id === tokens.beta.split('_')[1]).org = 'alpha';
  writeFileSync(file, JSON.stringify(edited));
  assert.equal((await audit(tokens.beta, { at })).status, 401, 'edited entry');
  writeFileSync(file, kept);
  assert.equal((await audit(tokens.beta, { at })).status, 200);
  assert.ok(!kept.includes(tokens.alpha.split('_')[2]), 'the file holds no token');

  // The roles do not stand in for each other.
  assert.equal((await audit(tokens.witness)).status, 403);
  assert.equal((await request('/api/security/anchor', { token: tokens.alpha })).status, 403);
});

test('bad requests are refused, and repeated refused tokens are rate limited', { skip }, async () => {
  assert.equal((await request('/verify-memory', { token: tokens.alpha, method: 'POST', body: 'not json' })).status, 400);
  assert.equal((await verify(tokens.alpha, -1)).status, 400);
  assert.equal((await verify(tokens.alpha, 'x')).status, 400);
  assert.equal((await request('/verify-memory', { token: tokens.alpha, method: 'POST', body: 'x'.repeat(5000) })).status, 413);
  assert.equal((await request('/verify-memory', { token: tokens.alpha })).status, 405);

  // Its own server: ten refused tokens from 127.0.0.1, then the eleventh waits.
  const alt = await startServer();
  const at = alt.port;
  const guess = `icarus_${'0'.repeat(16)}_${'0'.repeat(64)}`;
  for (let i = 0; i < 10; i += 1) assert.equal((await audit(guess, { at })).status, 401, `guess ${i}`);
  const limited = await audit(guess, { at });
  assert.equal(limited.status, 429);
  assert.equal(limited.headers['retry-after'], '60');
  assert.equal((await audit(guess, { at })).status, 429, 'the next refused token waits too');
  // Ten refused tokens do not lock out the health check or a good token from the same address (F11).
  assert.deepEqual((await request('/health', { at })).body, { service: 'icarus-server', ok: true });
  assert.equal((await audit(tokens.alpha, { at })).status, 200, 'a valid token is answered');
  assert.equal((await verify(tokens.alpha, 0, { at })).status, 200, 'verify with a valid token is answered');
  assert.ok(!alt.log.includes(tokens.alpha.split('_')[2]));
  assert.match(alt.log, /without a valid token/);
});

test('the witness keeps the newest anchor and the client sees a rollback', { skip }, async () => {
  const url = `https://127.0.0.1:${port}`;
  const access = { ICARUS_SERVER_TOKEN: tokens.witness };
  const push = (extra = access) => cli(['anchor', 'push', '--server', url, '--ca', CERT, '--org', 'alpha'], extra);
  const see = (extra = access) => cli(['anchor', 'witness', '--server', url, '--ca', CERT, '--org', 'alpha'], extra);
  assert.equal(see().status, 5, 'nothing held yet: not checked');
  const copy = mkdtempSync(join(tmpdir(), 'icarus-old-'));
  cpSync(join(home, 'data', 'alpha'), join(copy, 'alpha'), { recursive: true });
  ok(['save', 'third memory of alpha', '--org', 'alpha']);
  const sent = push();
  assert.equal(sent.status, 0, sent.stdout + sent.stderr);
  assert.equal(see().status, 0);
  assert.notEqual(push({ ICARUS_SERVER_TOKEN: tokens.alpha }).status, 0, 'a verify token cannot write it');

  // Put the older store back, local anchor and all: only the server still knows the newer one.
  rmSync(join(home, 'data', 'alpha'), { recursive: true });
  cpSync(join(copy, 'alpha'), join(home, 'data', 'alpha'), { recursive: true });
  const elsewhere = { ...access, ICARUS_ANCHOR_DIR: mkdtempSync(join(tmpdir(), 'icarus-new-anchors-')) };
  const rolled = see(elsewhere);
  assert.equal(rolled.status, 3, rolled.stdout + rolled.stderr);
  const older = push(elsewhere);
  assert.equal(older.status, 3, older.stdout + older.stderr);
  ok(['server', 'anchor', 'reset', '--org', 'alpha']);
  assert.equal(push(elsewhere).status, 0);
  // Beta cannot write alpha's anchor.
  const other = tokenFor('beta', '--role', 'witness');
  const held = (await request('/api/security/anchor', { token: tokens.witness })).body;
  assert.equal((await request('/api/security/anchor', { token: other, method: 'PUT', body: held })).status, 403);
  rmSync(copy, { recursive: true, force: true });
});

test('a changed byte in a store is reported through the server', { skip }, async () => {
  const walk = (d) => readdirSync(d, { withFileTypes: true }).flatMap((e) => (e.isDirectory() ? walk(join(d, e.name)) : [join(d, e.name)]));
  const all = walk(join(home, 'data', 'beta'));
  const file = all.find((f) => f.endsWith('shard.vec')) || all[0];
  const bytes = readFileSync(file);
  bytes[Math.floor(bytes.length / 2)] ^= 1;
  writeFileSync(file, bytes);
  const answer = await audit(tokens.beta);
  assert.equal(answer.status, 200, answer.text);
  assert.equal(answer.body.ok, false, answer.text);
  assert.ok(!answer.text.includes(home));
});

test('the server does not start without a certificate or a vault', { skip }, () => {
  const bare = cli(['server', 'start']);
  assert.notEqual(bare.status, 0);
  assert.match(bare.stdout + bare.stderr, /--cert/);
  const empty = mkdtempSync(join(tmpdir(), 'icarus-novault-'));
  const none = cli(['server', 'start', '--cert', CERT, '--key', KEY], { ICARUS_HOME: empty });
  assert.notEqual(none.status, 0);
  assert.match(none.stdout + none.stderr, /icarus init/);
  rmSync(empty, { recursive: true, force: true });
});
