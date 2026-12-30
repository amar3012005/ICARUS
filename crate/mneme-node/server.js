'use strict';
// The ICARUS server: lets someone who is not on the machine check a store. It speaks TLS 1.3 with
// the hybrid post-quantum key exchange X25519MLKEM768 and nothing else (OpenSSL's, not ours),
// answers only about the tenant of the caller's token, and never returns memory content.
//
// Every check runs in a short-lived process of its own: it reads what is on disk now, and the
// store is locked only while it runs, so writers on the same machine are not shut out.
const { spawn, spawnSync } = require('child_process');
const fs = require('fs');
const https = require('https');
const net = require('net');
const path = require('path');
const tls = require('tls');
const tokens = require('./server-tokens.js');
const keys = require('./keys.js');

const PQ_GROUP = 'X25519MLKEM768';
const DEFAULT_PORT = 8443;
const MAX_BODY = 4096;
const WINDOW_MS = 60 * 1000;
const LIMITS = {
  failures: 10, // refused tokens per address per minute
  perAddress: 240, // requests per address per minute
  perToken: 60, // requests per token per minute
  workers: 2, // checks running at once
  waiting: 16, // checks waiting for a place
  workerTimeoutMs: 60 * 1000,
};

/** The TLS settings, or an error where this Node cannot do the key exchange. */
function tlsSettings() {
  try {
    tls.createSecureContext({ ecdhCurve: PQ_GROUP });
  } catch (_) {
    throw new Error(`ICARUS_SERVER_NO_PQ_TLS: this Node has no ${PQ_GROUP} (it needs OpenSSL 3.5 or newer, this one is ${process.versions.openssl}). The server does not start without it.`);
  }
  return { minVersion: 'TLSv1.3', maxVersion: 'TLSv1.3', ecdhCurve: PQ_GROUP };
}

function algorithms() {
  return {
    transport: {
      protocol: 'TLSv1.3',
      keyExchange: [PQ_GROUP],
      otherKeyExchange: 'refused',
      certificates: 'classical X.509, not post-quantum',
    },
    signatures: {
      records: 'ML-DSA-65 (FIPS 204), ML-DSA-87 selectable per tenant',
      rootAndCheckpoints: 'SLH-DSA-SHA2-256s (FIPS 205)',
    },
    atRest: 'AES-256-GCM-SIV (RFC 8452), keys derived with HKDF-SHA-384',
    note: 'The algorithms are specified by NIST and the IETF. The modules are not FIPS validated and were not audited by a third party.',
  };
}

/** At most `limit` hits for a key in a window. The table is bounded: it cannot be filled up. */
function limiter(limit, windowMs = WINDOW_MS, maxKeys = 10000) {
  const seen = new Map();
  const current = (key) => {
    const entry = seen.get(key);
    return entry && Date.now() - entry.start < windowMs ? entry : null;
  };
  return {
    full: (key) => (current(key)?.count || 0) >= limit,
    hit(key) {
      let entry = current(key);
      if (!entry) {
        if (seen.size >= maxKeys) seen.delete(seen.keys().next().value);
        entry = { start: Date.now(), count: 0 };
        seen.delete(key);
        seen.set(key, entry);
      }
      entry.count += 1;
      return entry.count <= limit;
    },
  };
}

/** Error text for the server's log and for callers: no paths of this machine. */
function redact(text) {
  return String(text).replace(/(?:[A-Za-z]:)?(?:[\\/][^\\/\s:"']+){2,}[\\/]?/g, '<path>');
}

function log(message) { process.stderr.write(`${new Date().toISOString()} icarus server: ${message}\n`); }

class Refusal extends Error {
  constructor(status, code) { super(code); this.status = status; this.code = code; }
}

// --- the checks, each in a process of its own ------------------------------------------------

function workerCommand() {
  const { isCompiledIcarusBinary } = require('./daemon-client.js');
  const cli = path.join(__dirname, 'mneme-cli.js');
  return !isCompiledIcarusBinary() && fs.existsSync(cli) ? [cli, 'server', 'worker'] : ['server', 'worker'];
}

function runWorker(request, timeoutMs) {
  return new Promise((resolve, reject) => {
    const child = spawn(process.execPath, workerCommand(), { stdio: ['pipe', 'pipe', 'pipe'], env: process.env });
    let out = '';
    let noise = '';
    const timer = setTimeout(() => child.kill('SIGKILL'), timeoutMs);
    child.stdout.on('data', (d) => { if (out.length < 4e6) out += d; });
    child.stderr.on('data', (d) => { if (noise.length < 4000) noise += d; });
    child.on('error', reject);
    child.stdin.on('error', () => {});
    child.on('close', () => {
      clearTimeout(timer);
      try {
        resolve(JSON.parse(out.trim().split('\n').pop()));
      } catch (_) {
        log(`a check ended without an answer: ${redact(noise.trim()).slice(0, 500)}`);
        resolve({ error: 'check_failed', status: 500 });
      }
    });
    child.stdin.end(JSON.stringify(request));
  });
}

/** Run at most `workers` checks at once, hold a few more, refuse the rest. */
function queue(limits) {
  let running = 0;
  const waiting = [];
  return async (task) => {
    if (running >= limits.workers) {
      if (waiting.length >= limits.waiting) throw new Refusal(503, 'busy');
      await new Promise((resolve) => waiting.push(resolve));
    } else {
      running += 1;
    }
    try {
      return await task();
    } finally {
      const next = waiting.shift();
      if (next) next(); else running -= 1;
    }
  };
}

async function check(request) {
  const lib = require('./cli-lib.js');
  // As `icarus verify` does it: a process that has had the store open holds what it opened then,
  // so the local daemon is stopped (it starts again at the next use) and the files are read now.
  const { callOnDisk } = require('./daemon-client.js');
  const { org, op } = request;
  const cfg = { ...lib.loadCfg(), dataRoot: request.dataRoot, dim: request.dim };
  if (!tokens.TENANT.test(org)) return { error: 'not_found', status: 404 };
  // Opening a store makes it. A check must never make one.
  let there = false;
  try { there = fs.statSync(path.join(cfg.dataRoot, org)).isDirectory(); } catch (_) { there = false; }
  if (!there) return { error: 'not_found', status: 404 };
  if (op === 'verify_memory') {
    const result = await callOnDisk('verify_slot', { slot_id: request.slot_id, org }, cfg);
    return { value: { slot_id: request.slot_id, ...result, ...(result.reason ? { reason: redact(result.reason) } : {}) } };
  }
  if (op === 'audit_verify') {
    const r = await callOnDisk('verify_store', { org }, cfg);
    const rolledBack = r.rollback?.status === 'rolled_back';
    return {
      value: {
        ...r,
        ok: r.ok && !rolledBack,
        failures: (r.failures || []).map((f) => ({ ...f, reason: redact(f.reason) })),
        ...(r.storeError ? { storeError: redact(r.storeError) } : {}),
        ...(r.audit ? { audit: { ...r.audit, failures: r.audit.failures.map(redact) } } : {}),
        ...(r.rollback?.reason ? { rollback: { ...r.rollback, reason: redact(r.rollback.reason) } } : {}),
      },
    };
  }
  return { error: 'not_found', status: 404 };
}

/** The other end of runWorker: one request on standard input, one line of JSON as the answer. */
async function worker() {
  let request;
  let answer;
  try {
    request = JSON.parse(fs.readFileSync(0, 'utf8'));
    answer = await check(request);
  } catch (e) {
    const message = String(e?.message || e);
    const code = /\bICARUS_[A-Z_]+/.exec(message)?.[0];
    if (/locked by another process|still locked/i.test(message)) answer = { error: 'store_in_use', status: 503 };
    // A slot the store does not have is the caller's question, not a fault of the server (F11).
    else if (/no such slot/i.test(message)) answer = { error: 'slot_not_found', status: 404 };
    // A store that cannot be opened because it was altered is a result, not a server fault.
    else if (code && request?.op === 'audit_verify') answer = { value: { ok: false, storeError: redact(message).slice(0, 500) } };
    else if (code) answer = { error: code, status: 409 };
    else answer = { error: 'check_failed', status: 500 };
    process.stderr.write(`${redact(message).slice(0, 500)}\n`);
  }
  process.stdout.write(`${JSON.stringify(answer)}\n`);
}

// --- the witness: the newest anchor each tenant has shown ------------------------------------

const ANCHOR_DIR = path.join(tokens.SERVER_DIR, 'anchors');
const ANCHOR_FIELDS = ['format', 'tenant', 'store', 'epoch', 'head', 'root', 'vault_generation'];

function parseAnchor(body, org) {
  const text = (value) => typeof value === 'string' && value.length > 0 && value.length <= 200;
  const count = (value) => Number.isSafeInteger(value) && value >= 0;
  const whole = body && typeof body === 'object' && !Array.isArray(body)
    && Object.keys(body).length === ANCHOR_FIELDS.length && ANCHOR_FIELDS.every((k) => Object.hasOwn(body, k))
    && ['format', 'tenant', 'store', 'head', 'root'].every((k) => text(body[k]))
    && count(body.epoch) && count(body.vault_generation);
  if (!whole) throw new Refusal(400, 'not_an_anchor');
  if (body.tenant !== org) throw new Refusal(403, 'other_tenant');
  return Object.fromEntries(ANCHOR_FIELDS.map((k) => [k, body[k]]));
}

function anchorPath(org) {
  if (!tokens.TENANT.test(org)) throw new Refusal(404, 'not_found');
  return path.join(ANCHOR_DIR, `${org}.json`);
}

function storedAnchor(org) {
  try {
    return JSON.parse(fs.readFileSync(anchorPath(org), 'utf8'));
  } catch (e) {
    if (e.code === 'ENOENT') return null;
    throw e;
  }
}

/** Keep the anchor only when it follows on the one held: the witness never goes back. */
function witness(anchor, org) {
  const held = storedAnchor(org);
  if (held) {
    const why = (held.store !== anchor.store || held.root !== anchor.root) ? 'other_store'
      : anchor.vault_generation < held.vault_generation ? 'older_vault'
        : anchor.epoch < held.epoch ? 'older'
          : (anchor.epoch === held.epoch && anchor.head !== held.head) ? 'other_history' : null;
    if (why) {
      log(`anchor of "${org}" refused (${why}): held write ${held.epoch}, offered write ${anchor.epoch}`);
      throw new Refusal(409, why);
    }
  }
  tokens.writeAtomic(anchorPath(org), `${JSON.stringify(anchor)}\n`);
  return { accepted: true, epoch: anchor.epoch };
}

/** For a store that was restored or made anew on purpose: the next anchor shown is taken. */
function resetWitness(org) {
  if (!tokens.TENANT.test(org)) throw new Error('--org names no tenant');
  fs.rmSync(path.join(ANCHOR_DIR, `${org}.json`), { force: true });
}

// --- HTTP ------------------------------------------------------------------------------------

function send(res, status, body, headers = {}) {
  if (res.headersSent || res.destroyed) return;
  const text = JSON.stringify(body);
  res.writeHead(status, {
    'Content-Type': 'application/json',
    'Content-Length': Buffer.byteLength(text),
    'Cache-Control': 'no-store',
    'X-Content-Type-Options': 'nosniff',
    'Strict-Transport-Security': 'max-age=31536000',
    ...headers,
  });
  res.end(text);
}

async function readJson(req) {
  const chunks = [];
  let size = 0;
  for await (const chunk of req) {
    size += chunk.length;
    if (size > MAX_BODY) throw new Refusal(413, 'body_too_large');
    chunks.push(chunk);
  }
  try { return JSON.parse(Buffer.concat(chunks).toString('utf8')); } catch (_) { throw new Refusal(400, 'body_is_not_json'); }
}

function createServer({ cfg, cert, key, limits = {} }) {
  const settings = { ...LIMITS, ...limits };
  const failures = limiter(settings.failures);
  const addresses = limiter(settings.perAddress);
  const callers = limiter(settings.perToken);
  const enqueue = queue(settings);
  const where = { dataRoot: path.resolve(cfg.dataRoot), dim: cfg.dim };

  async function run(request) {
    const answer = await enqueue(() => runWorker({ ...where, ...request }, settings.workerTimeoutMs));
    if (answer.error) throw new Refusal(answer.status || 500, answer.error);
    return answer.value;
  }

  const verifyMemory = {
    POST: { role: 'verify', run: async (caller, req) => {
      const slot = (await readJson(req))?.slot_id;
      if (!Number.isInteger(slot) || slot < 0 || slot > 0xffffffff) throw new Refusal(400, 'slot_id_is_needed');
      const value = await run({ op: 'verify_memory', org: caller.org, slot_id: slot });
      if (value.signed && value.valid === false) log(`a signature of "${caller.org}" failed: slot ${slot}`);
      return value;
    } },
  };
  const auditVerify = {
    GET: { role: 'verify', run: async (caller) => {
      const value = await run({ op: 'audit_verify', org: caller.org });
      if (!value.ok) log(`the store of "${caller.org}" failed verification`);
      return value;
    } },
  };
  // Paths are compared as they arrive: nothing is decoded or normalised.
  const routes = new Map([
    ['/health', { GET: { run: () => ({ service: 'icarus-server', ok: true }) } }],
    ['/api/security/pqc', { GET: { run: algorithms } }],
    ['/api/security/verify-memory', verifyMemory],
    ['/verify-memory', verifyMemory],
    ['/api/security/audit-verify', auditVerify],
    ['/audit-verify', auditVerify],
    ['/api/security/anchor', {
      GET: { role: 'witness', run: (caller) => {
        const held = storedAnchor(caller.org);
        if (!held) throw new Refusal(404, 'no_anchor');
        return held;
      } },
      PUT: { role: 'witness', run: async (caller, req) => witness(parseAnchor(await readJson(req), caller.org), caller.org) },
    }],
  ]);

  async function handle(req, res) {
    const address = req.socket.remoteAddress || 'unknown';
    if (!addresses.hit(address)) throw new Refusal(429, 'too_many_requests');
    const methods = routes.get(String(req.url).split('?')[0]);
    if (!methods) throw new Refusal(404, 'not_found');
    if (!Object.hasOwn(methods, req.method)) throw new Refusal(405, 'method_not_allowed');
    const route = methods[req.method];
    let caller = null;
    if (route.role) {
      const bearer = /^Bearer (\S+)$/.exec(req.headers.authorization || '')?.[1];
      caller = bearer ? tokens.authenticate(bearer) : null;
      if (!caller) {
        // Refused tokens from an address stop only further refused tokens from it: its health
        // check and its good tokens are answered as before (F11).
        if (failures.full(address)) throw new Refusal(429, 'too_many_requests');
        failures.hit(address);
        log(`a request from ${address} without a valid token was refused`);
        throw new Refusal(401, 'token_refused');
      }
      if (caller.role !== route.role) throw new Refusal(403, 'role_does_not_allow_this');
      if (!callers.hit(caller.id)) throw new Refusal(429, 'too_many_requests');
    }
    send(res, 200, await route.run(caller, req));
  }

  const server = https.createServer({ ...tlsSettings(), cert, key }, (req, res) => {
    handle(req, res).catch((e) => {
      if (!(e instanceof Refusal)) log(`request failed: ${redact(e?.message || e).slice(0, 500)}`);
      const status = e instanceof Refusal ? e.status : 500;
      const headers = status === 401 ? { 'WWW-Authenticate': 'Bearer' } : status === 429 ? { 'Retry-After': String(WINDOW_MS / 1000) } : {};
      if (status === 413) headers.Connection = 'close';
      send(res, status, { error: e instanceof Refusal ? e.code : 'request_failed' }, headers);
    });
  });
  server.headersTimeout = 10 * 1000;
  server.requestTimeout = 30 * 1000;
  server.maxConnections = 256;
  return server;
}

/** Ask the listening port for a classical handshake, which it must refuse. This does not take the
 * runtime's word for the setting: one that ignored it would otherwise serve classical clients. */
async function refusesClassical(port, host) {
  const offers = (group) => new Promise((resolve) => {
    // A handshake and nothing else, to our own port: no certificate check, no data sent.
    const socket = tls.connect({ host, port, ecdhCurve: group, rejectUnauthorized: false });
    const done = (connected) => { socket.destroy(); resolve(connected); };
    socket.setTimeout(10 * 1000, () => done(true));
    socket.once('secureConnect', () => done(true));
    socket.once('error', () => done(false));
  });
  for (const group of ['X25519', 'prime256v1']) if (await offers(group)) return false;
  return true;
}

/** Foreground: a service manager or a container keeps it running. */
function start(cfg, { cert, key, host = '127.0.0.1', port = DEFAULT_PORT } = {}) {
  if (!cert || !key) throw new Error('icarus server start needs --cert <file> and --key <file>: there is no unencrypted mode');
  const vault = keys.status();
  if (!vault) throw new Error('ICARUS_VAULT_NOT_INITIALISED: no key vault yet. Run: icarus init');
  // Fail now, not at the first request, when the vault does not open.
  keys.unlock(cfg);
  keys.forget();
  // The root this server started with is the only one it accepts, for tokens and for checks.
  if (!process.env.ICARUS_ROOT_FINGERPRINT) process.env.ICARUS_ROOT_FINGERPRINT = vault.fingerprint;
  const server = createServer({ cfg, cert: fs.readFileSync(cert), key: fs.readFileSync(key) });
  return new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(Number(port), host, async () => {
      const at = server.address();
      const self = at.address === '0.0.0.0' ? '127.0.0.1' : at.address === '::' ? '::1' : at.address;
      if (!await refusesClassical(at.port, self)) {
        server.close();
        server.closeAllConnections();
        return reject(new Error('ICARUS_SERVER_NO_PQ_TLS: this runtime accepted a classical key exchange although told not to. The server does not start.'));
      }
      log(`listening on https://${at.address}:${at.port} (TLS 1.3, ${PQ_GROUP} only)`);
      const stop = () => { server.close(() => process.exit(0)); server.closeAllConnections(); };
      process.once('SIGTERM', stop);
      process.once('SIGINT', stop);
      resolve(server);
    });
  });
}

/** One request to a server's witness, with the same key exchange required on this side. */
function witnessRequest(serverUrl, { method = 'GET', token, anchor, ca } = {}) {
  const url = new URL('/api/security/anchor', serverUrl);
  if (url.protocol !== 'https:') throw new Error('--server must be an https:// address');
  if (!token) throw new Error('the witness needs a token: set ICARUS_SERVER_TOKEN, or pass --token-file <file>');
  const body = anchor === undefined ? null : Buffer.from(anchor, 'utf8');
  return new Promise((resolve, reject) => {
    const req = https.request(url, {
      method,
      ...tlsSettings(),
      ...(ca ? { ca } : {}),
      agent: false,
      timeout: 15 * 1000,
      headers: {
        authorization: `Bearer ${token}`,
        ...(body ? { 'content-type': 'application/json', 'content-length': body.length } : {}),
      },
    }, (res) => {
      let text = '';
      res.on('data', (d) => { text += d; if (text.length > 65536) req.destroy(new Error('the answer is too long')); });
      res.on('end', () => {
        try { resolve({ status: res.statusCode, body: JSON.parse(text) }); } catch (_) { reject(new Error('the server did not answer with JSON')); }
      });
    });
    req.on('timeout', () => req.destroy(new Error('the server did not answer in 15 seconds')));
    req.on('error', reject);
    req.end(body);
  });
}

/**
 * The TLS files `icarus server start` needs. Given --cert and --key, they are used as they are.
 * Given neither, a self-signed certificate is made once, for this host, in the server folder
 * (mode 0600 for the key). It is an identity for the server, not a memory key: a client that
 * should trust it must be given the certificate itself, or a real certificate must be used.
 */
function prepareTls({ cert, key, host = '127.0.0.1', days = 365 } = {}) {
  if (cert || key) {
    if (!cert || !key) throw new Error('give both --cert and --key, or neither to make a self-signed certificate');
    return { cert, key, generated: false };
  }
  const dir = path.join(tokens.SERVER_DIR, 'tls');
  const certPath = path.join(dir, 'cert.pem');
  const keyPath = path.join(dir, 'key.pem');
  if (fs.existsSync(certPath) && fs.existsSync(keyPath)) return { cert: certPath, key: keyPath, generated: false };
  fs.mkdirSync(dir, { recursive: true, mode: 0o700 });
  const sans = ['DNS:localhost', 'IP:127.0.0.1'];
  if (!['127.0.0.1', 'localhost', '0.0.0.0', '::', '::1'].includes(host)) {
    sans.push(net.isIP(host) ? `IP:${host}` : `DNS:${host}`);
  }
  const made = spawnSync('openssl', ['req', '-x509', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:prime256v1', '-nodes',
    '-keyout', keyPath, '-out', certPath, '-days', String(days), '-subj', '/CN=icarus-server',
    '-addext', `subjectAltName=${sans.join(',')}`], { encoding: 'utf8' });
  if (made.error && made.error.code === 'ENOENT') {
    throw new Error('openssl is not installed, so no certificate can be made: install it, or pass --cert <file> --key <file>');
  }
  if (made.status !== 0) throw new Error(`openssl could not make the certificate: ${String(made.stderr || '').trim().slice(0, 300)}`);
  fs.chmodSync(keyPath, 0o600);
  return { cert: certPath, key: keyPath, generated: true };
}

/**
 * `icarus server setup`: the one command that prepares a server on a machine that already has its
 * keys (`icarus init`). It makes the TLS files when none are given and one verify token for one
 * tenant, which is shown once. It does not start the server; the caller does that.
 */
function setup(cfg, { org, host = '127.0.0.1', cert, key, tokenDays = 90, name = 'server setup' } = {}) {
  if (!org) throw new Error('icarus server setup needs --org <name>: the one tenant the token opens');
  if (!keys.status()) throw new Error('ICARUS_VAULT_NOT_INITIALISED: no key vault yet. Run: icarus init');
  const tls = prepareTls({ cert, key, host });
  const token = tokens.create(cfg, { org, role: 'verify', days: tokenDays, name });
  return { ...tls, host, token };
}

module.exports = {
  PQ_GROUP, DEFAULT_PORT, LIMITS, tlsSettings, algorithms, createServer, start, worker,
  witness, resetWitness, witnessRequest, redact, parseAnchor, readJson, prepareTls, setup,
};
