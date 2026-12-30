'use strict';
// Local RPC client used by MCP sessions. The daemon, not each stdio MCP process, owns the
// native shard handle. This removes cross-session flock contention without weakening the
// storage engine's single-writer safety boundary.
const crypto = require('crypto');
const fs = require('fs');
const http = require('http');
const path = require('path');
const { spawn } = require('child_process');
const { HOME, auditSource } = require('./cli-lib.js');
const keys = require('./keys.js');

// The daemon takes this from here. Bump it only when the daemon RPC contract changes
// incompatibly: a CLI must never reuse an older daemon simply because its /health endpoint
// answers, since an old one may ignore the repository-scoped cfg sent over RPC and silently
// route a save to a different shard.
const DAEMON_PROTOCOL = 7;

/** Operations that change a store. The daemon runs them one at a time per org, and with a
 * passphrase vault only for a caller that sends the passphrase along. */
const WRITE_OPERATIONS = new Set([
  'ingest', 'ingest_hivemind', 'save_raw', 'save_intelligent', 'save_structured', 'update_structured',
  'delete_structured', 'delete_org', 'erase_org', 'export_org', 'train_pq', 'compact', 'audit_checkpoint', 'anchor_accept', 'migrate_store',
]);

const TOKEN_FILE = 'daemon.token';
const PORT_FILE = 'daemon.port';
const PID_FILE = 'daemon.pid';
const DAEMON_ENTRY = path.join(__dirname, 'daemon.js');

/// How to spawn the memory daemon. A Bun-compiled `icarus` binary must NEVER pass a
/// source-tree `daemon.js` path (`__dirname` is the GitHub Actions checkout after compile).
/// Use the same executable plus `daemon --run <port>`. Node/source tests keep spawning
/// `node daemon.js --run`.
function isCompiledIcarusBinary() {
  const exe = path.basename(process.execPath).replace(/\.exe$/i, '');
  return exe === 'icarus' || exe.startsWith('icarus-');
}

function daemonCommand(port) {
  const portStr = String(port);
  if (!isCompiledIcarusBinary() && fs.existsSync(DAEMON_ENTRY)) {
    return [process.execPath, [DAEMON_ENTRY, '--run', portStr]];
  }
  return [process.execPath, ['daemon', '--run', portStr]];
}

function runtimeDir() { return HOME; }
function tokenPath() { return path.join(runtimeDir(), TOKEN_FILE); }
function portPath() { return path.join(runtimeDir(), PORT_FILE); }

function daemonToken() {
  fs.mkdirSync(runtimeDir(), { recursive: true, mode: 0o700 });
  try { return fs.readFileSync(tokenPath(), 'utf8').trim(); } catch (_) {}
  const token = crypto.randomBytes(32).toString('hex');
  fs.writeFileSync(tokenPath(), token, { mode: 0o600 });
  return token;
}

// Separate ICARUS homes must not contend for one TCP port in tests or multi-profile setups.
// The bearer token still ensures a coincidental collision is never mistaken for our daemon.
function defaultPort() {
  if (process.env.ICARUS_DAEMON_PORT) return Number(process.env.ICARUS_DAEMON_PORT);
  const n = crypto.createHash('sha256').update(runtimeDir()).digest().readUInt16BE(0);
  return 18000 + (n % 8000);
}

const HELLO_TIMEOUT = 1_500;
const RPC_TIMEOUT = 10 * 60_000; // an ingest or a passphrase derivation takes longer than a hello

/** What only someone who can read the token file can compute. It names the port, so a listener
 * cannot pass on the answer of a daemon that listens somewhere else. */
function daemonProof(token, port, nonce) {
  return crypto.createHmac('sha256', token).update(`icarus-daemon|${port}|${nonce}`).digest('hex');
}

/** One HTTP exchange. Nothing is written before the connection is known, and with `only` set
 * nothing is written to any other connection. */
function exchange(agent, port, method, pathname, body, headers, timeout, only) {
  return new Promise((resolve, reject) => {
    const payload = body == null ? null : Buffer.from(JSON.stringify(body));
    let sent = false;
    const fail = (error) => { error.icarusDaemonSent = sent; reject(error); };
    const req = http.request({
      agent, host: '127.0.0.1', port, method, path: pathname,
      headers: {
        ...(payload ? { 'content-type': 'application/json', 'content-length': payload.length } : {}),
        ...headers,
      },
    }, (res) => {
      const { socket } = res;
      const chunks = [];
      res.on('data', (chunk) => chunks.push(chunk));
      res.once('error', fail);
      res.on('end', () => {
        let parsed = {};
        try { parsed = JSON.parse(Buffer.concat(chunks).toString('utf8') || '{}') || {}; } catch (_) { /* not ours */ }
        resolve({ status: res.statusCode, parsed, socket });
      });
    });
    req.setTimeout(timeout, () => req.destroy(new Error('daemon request timed out')));
    req.once('error', fail);
    req.once('socket', (socket) => {
      if (only && socket !== only) return req.destroy(new Error('the connection to the ICARUS daemon changed'));
      sent = true;
      if (payload) req.write(payload);
      req.end();
    });
  });
}

/** Ask the listener to prove it is this user's daemon, without telling it anything. */
async function identify(agent, port, token) {
  const nonce = crypto.randomBytes(16).toString('hex');
  const { status, parsed, socket } = await exchange(agent, port, 'GET', `/hello?nonce=${nonce}`, null, {}, HELLO_TIMEOUT);
  const expected = Buffer.from(daemonProof(token, port, nonce));
  const given = Buffer.from(String(parsed.proof || ''));
  if (status !== 200 || given.length !== expected.length || !crypto.timingSafeEqual(given, expected)) {
    const error = new Error(`the service on 127.0.0.1:${port} did not prove it is this user's ICARUS daemon`);
    error.icarusUnproven = true;
    throw error;
  }
  return { hello: parsed, socket };
}

async function withConnection(operation) {
  const agent = new http.Agent({ keepAlive: true, maxSockets: 1 });
  try { return await operation(agent); } finally { agent.destroy(); }
}

/** A request to a proven daemon: the token and the body go over the connection that proved itself. */
function request(port, method, pathname, body, token, timeout = HELLO_TIMEOUT) {
  return withConnection(async (agent) => {
    const { socket } = await identify(agent, port, token);
    let answer;
    try {
      answer = await exchange(agent, port, method, pathname, body, { 'x-icarus-daemon-token': token }, timeout, socket);
    } catch (error) {
      error.icarusOutcomeUnknown = !!error.icarusDaemonSent;
      throw error;
    }
    if (answer.status >= 400) {
      const error = new Error(answer.parsed.error || `daemon returned HTTP ${answer.status}`);
      error.icarusDaemonResponse = true;
      throw error;
    }
    return answer.parsed;
  });
}

async function rawHealth(port, token) {
  return withConnection(async (agent) => (await identify(agent, port, token)).hello);
}

/** A daemon from before 0.2.0 cannot prove itself. Show it the token once to stop it, then
 * replace the token, so that whatever saw it has nothing. */
async function retireUnproven(port, token) {
  const headers = { 'x-icarus-daemon-token': token };
  let shown = false;
  await withConnection(async (agent) => {
    const health = await exchange(agent, port, 'GET', '/health', null, headers, HELLO_TIMEOUT);
    shown = true;
    if (health.parsed.service !== 'icarus-daemon') return;
    await exchange(agent, port, 'POST', '/shutdown', {}, headers, HELLO_TIMEOUT);
  }).catch(() => {});
  if (!shown) return daemonToken();
  const next = crypto.randomBytes(32).toString('hex');
  const tmp = `${tokenPath()}.${process.pid}.tmp`;
  fs.writeFileSync(tmp, next, { mode: 0o600 });
  fs.renameSync(tmp, tokenPath());
  for (let attempt = 0; attempt < 20; attempt++) {
    await sleep(50);
    try { await rawHealth(port, next); } catch (error) {
      if (!error.icarusUnproven) break; // nobody listens any more
    }
  }
  return next;
}

function compatibleHealth(result) {
  return result?.service === 'icarus-daemon' && result.protocol === DAEMON_PROTOCOL;
}

async function health(port, token) {
  const result = await rawHealth(port, token);
  if (result.service !== 'icarus-daemon') throw new Error('unexpected local service');
  if (!compatibleHealth(result)) {
    const error = new Error('incompatible ICARUS daemon protocol');
    error.icarusDaemonIncompatible = true;
    throw error;
  }
  return result;
}

function sleep(ms) { return new Promise((resolve) => setTimeout(resolve, ms)); }

async function stopIncompatibleDaemon(port, token) {
  try { await request(port, 'POST', '/shutdown', {}, token); } catch (_) {}
  for (let attempt = 0; attempt < 20; attempt++) {
    await sleep(50);
    try { await rawHealth(port, token); } catch (_) { return; }
  }
  const error = new Error('incompatible ICARUS daemon did not stop; run `icarus daemon stop` and retry');
  error.icarusDaemonIncompatible = true;
  throw error;
}

async function ensureDaemon() {
  let token = daemonToken();
  let port = Number(fs.existsSync(portPath()) ? fs.readFileSync(portPath(), 'utf8').trim() : 0) || defaultPort();
  let existing = null;
  try {
    existing = await rawHealth(port, token);
  } catch (error) {
    if (error.icarusUnproven) {
      token = daemonToken(); // another session may just have replaced it
      try {
        existing = await rawHealth(port, token);
      } catch (again) {
        if (again.icarusUnproven) token = await retireUnproven(port, token);
      }
    }
  }
  if (compatibleHealth(existing)) return { port, token };
  if (existing?.service === 'icarus-daemon') await stopIncompatibleDaemon(port, token);

  const env = { ...process.env, ICARUS_DAEMON_PORT: String(port) };
  delete env.ICARUS_PASSPHRASE; // the daemon outlives this command and never holds it
  const [cmd, args] = daemonCommand(port);
  const child = spawn(cmd, args, {
    detached: true, stdio: 'ignore', env,
  });
  child.unref();
  for (let attempt = 0; attempt < 30; attempt++) {
    await sleep(100);
    try {
      const fromFile = Number(fs.existsSync(portPath()) ? fs.readFileSync(portPath(), 'utf8').trim() : 0);
      if (fromFile) port = fromFile;
      const current = daemonToken();
      await health(port, current);
      return { port, token: current };
    } catch (_) { /* another session may still be starting the same daemon */ }
  }
  throw new Error('ICARUS local daemon did not become ready; inspect ~/.icarus/daemon.log or run `icarus daemon status`');
}

async function callMemory(operation, args, cfg, restarted = false) {
  // The daemon cannot ask for a passphrase. A write carries the caller's, over the loopback
  // connection, and the daemon does not keep it. When only this process can ask, do the work here.
  const unlockHere = () => process.stdin.isTTY && keys.needsPassphrase();
  try {
    const { port, token } = await ensureDaemon();
    const auth = process.env.ICARUS_PASSPHRASE || undefined;
    const result = await request(port, 'POST', '/rpc', { operation, args, cfg, auth, source: auditSource() }, token, RPC_TIMEOUT);
    return result.value;
  } catch (error) {
    // The daemon got the write and did not answer. Doing it again here could write it twice.
    if (error?.icarusOutcomeUnknown && WRITE_OPERATIONS.has(operation)) {
      throw new Error(`the ICARUS daemon did not answer (${error.message}). The ${operation} may or may not have happened: check before trying again.`);
    }
    if (error?.icarusDaemonResponse && /ICARUS_VAULT_(LOCKED|WRONG_SECRET)/.test(error.message)) {
      if (!restarted && process.env.ICARUS_KEY_FILE) {
        await stopDaemon();
        return callMemory(operation, args, cfg, true);
      }
      if (unlockHere()) {
        await stopDaemon(); // it holds the shard lock
        const { executeMemoryOperation } = require('./daemon.js');
        return executeMemoryOperation(operation, args, cfg);
      }
    }
    // A daemon that understood the request but rejected the operation must surface that error.
    // Falling back to direct native access in that case races the daemon's open shard handle and
    // turns a useful failure into a misleading `ShardLocked` error.
    if (error?.icarusDaemonResponse || error?.icarusDaemonIncompatible) throw error;
    // Daemon is an optimization for many MCP clients. A single agent session must still
    // read/write the .amr file if spawn/health fails (compiled-path bugs, port fights).
    const { executeMemoryOperation } = require('./daemon.js');
    return executeMemoryOperation(operation, args, cfg);
  }
}

async function stopDaemon() {
  const token = daemonToken();
  const port = Number(fs.existsSync(portPath()) ? fs.readFileSync(portPath(), 'utf8').trim() : 0) || defaultPort();
  try { await request(port, 'POST', '/shutdown', {}, token); } catch (_) { return; /* already stopped */ }
  // Wait until it is gone, so the next caller does not meet its shard lock or its old keys.
  for (let attempt = 0; attempt < 20; attempt++) {
    await sleep(50);
    try { await rawHealth(port, token); } catch (_) { return; }
  }
}

/** A check reads what is on disk now. A process that has had a store open since earlier holds the
 * files it opened then, even if they were since replaced, so stop the daemon and open them here. */
async function callOnDisk(operation, args, cfg) {
  await stopDaemon();
  const { executeMemoryOperation } = require('./daemon.js');
  return executeMemoryOperation(operation, args, cfg);
}

module.exports = {
  callOnDisk, callMemory, ensureDaemon, stopDaemon, defaultPort, daemonToken, daemonCommand,
  isCompiledIcarusBinary, compatibleHealth, DAEMON_PROTOCOL, WRITE_OPERATIONS, daemonProof, TOKEN_FILE, PORT_FILE, PID_FILE, DAEMON_ENTRY,
};
