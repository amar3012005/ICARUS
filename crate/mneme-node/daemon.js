'use strict';
// icarus daemon — a persistent local HTTP service, the foundation for everything past the CLI:
// a shared process multiple tools (editors, scripts, a future local web panel, a future LLM-call
// proxy) can all talk to instead of each spawning their own short-lived `icarus` process. Plain
// Node `http`, zero new dependencies — same "zero npm deps beyond the native addon" philosophy
// as the rest of this CLI. Calls straight into cli-lib.js, the SAME module the CLI and the MCP
// server use — one implementation, not a third copy that can drift.
//
// This is deliberately NOT the MCP server: `icarus mcp serve` is a stdio process an AGENT
// launches itself, one per agent session — meaningless to run detached in the background (stdio
// isn't there to talk to). This daemon is the opposite shape: one long-running process, reached
// over a local HTTP port, that anything can call. They can run side by side; neither replaces
// the other.
const fs = require('fs');
const http = require('http');
const path = require('path');
const { spawn } = require('child_process');
const {
  HOME, ICARUS_VERSION, loadCfg, ingestDir, recallQuery, statusReport, openStore, saveLocalMemory,
  saveStructuredMemory, getStructuredMemory, listStructuredMemories, updateStructuredMemory,
  deleteStructuredMemory, traverseStructuredGraph, recallByTags, saveIntelligentMemory,
  hivemindIngestDir,
  richOrgStats,
  deleteOrgShard,
  eraseOrgShard,
  verifySlot,
  verifyStore,
  setAuditSource,
  withAuditSource,
  auditVerify,
  auditList,
  auditCheckpoint,
  anchorExport,
  anchorCheck,
  anchorAccept,
  migrateStore,
} = require('./cli-lib.js');
const keys = require('./keys.js');
const { DAEMON_PROTOCOL, WRITE_OPERATIONS, daemonProof, daemonToken } = require('./daemon-client.js');


const DEFAULT_PORT = Number(process.env.ICARUS_DAEMON_PORT || 8137);

function paths(cfg) {
  const dir = HOME;
  return {
    pidFile: path.join(dir, 'daemon.pid'),
    logFile: path.join(dir, 'daemon.log'),
    portFile: path.join(dir, 'daemon.port'),
  };
}

// What a client may name itself as in the audit log.
const CLIENT_SOURCES = new Set(['cli', 'mcp', 'tui', 'node']);

const writeTails = new Map();
function serializeWrite(org, operation) {
  const prior = writeTails.get(org) || Promise.resolve();
  const next = prior.then(operation);
  // The queue only waits for the write to end. Its failure belongs to the caller of `next`.
  const tail = next.catch(() => {}).then(() => {
    if (writeTails.get(org) === tail) writeTails.delete(org);
  });
  writeTails.set(org, tail);
  return next;
}

function opOrg(args) { return args.org || 'default'; }
async function executeMemoryOperation(operation, args = {}, cfg) {
  const org = opOrg(args);
  switch (operation) {
    case 'status': return statusReport(cfg);
    case 'verify_slot': return verifySlot(args.slot_id, cfg, org);
    case 'verify_store': return verifyStore(cfg, org);
    case 'audit_verify': return auditVerify(cfg, org);
    case 'audit_list': return auditList(cfg, org, args.from, args.limit);
    case 'audit_checkpoint': return auditCheckpoint(cfg, org);
    case 'anchor_export': return anchorExport(cfg, org);
    case 'anchor_check': return anchorCheck(cfg, org, args.anchor);
    case 'anchor_accept': return anchorAccept(cfg, org);
    // Run in the calling process (callOnDisk), where a passphrase can be asked for.
    case 'migrate_store': return migrateStore(cfg, org, args.options || {});
    case 'rich_org_stats': return richOrgStats(org, cfg);
    case 'delete_org': return deleteOrgShard(cfg, org);
    case 'erase_org': return eraseOrgShard(cfg, org);
    case 'export_org': return require('./keys.js').exportStore(cfg, org, args.out, args.plaintext);
    case 'ingest': return ingestDir(args.dir, org, cfg);
    case 'ingest_hivemind': return hivemindIngestDir(args.dir, org, cfg, undefined, args.options || {});
    case 'recall': {
      const filtered = args.tags?.length || args.project || args.source_type;
      const hits = await recallQuery(args.query, org, cfg, filtered ? Math.min(200, (args.topK || 5) * 6) : (args.topK || 5), !!args.usePq, args.scope || 'all');
      return hits.filter(hit => (!args.tags?.length || args.tags.every(tag => (hit.tags || []).includes(tag)))
        && (!args.project || hit.project === args.project || (hit.tags || []).includes(`project:${args.project}`))
        && (!args.source_type || hit.source_type === args.source_type)).slice(0, args.topK || 5);
    }
    case 'save_raw': return saveLocalMemory(args.text, org, cfg, args.options || {});
    case 'save_intelligent': return saveIntelligentMemory(args.text, org, cfg, args.options || {});
    case 'save_structured': return saveStructuredMemory(args.content, org, cfg, args.options || {});
    case 'get_structured': return getStructuredMemory(args.memory_id, org, cfg);
    case 'list_structured': return listStructuredMemories(org, cfg, args.options || {});
    case 'history': return require('./memory-history.js').queryHistory(openStore(cfg, org), args.action, args);
    case 'update_structured': return updateStructuredMemory(args.memory_id, args.patch || {}, org, cfg);
    case 'delete_structured': return deleteStructuredMemory(args.memory_id, org, cfg);
    case 'traverse_structured': return traverseStructuredGraph(args.memory_id, org, cfg, args.options || {});
    case 'recall_by_tags': return recallByTags(args.query, org, cfg, args.options || {});
    case 'train_pq': {
      const store = openStore(cfg, org);
      const live = store.liveCount();
      if (!live) throw new Error(`org "${org}" has no memories yet — nothing to train on`);
      const t0 = Date.now();
      store.trainPq(args.seed ?? 42);
      return { org, liveVectors: live, trainedInSeconds: (Date.now() - t0) / 1000 };
    }
    case 'compact': {
      const store = openStore(cfg, org);
      return { org, reclaimedBytes: Number(store.compact()) || 0 };
    }
    default: throw new Error(`unsupported ICARUS daemon operation: ${operation}`);
  }
}

function readPid(pidFile) {
  try { return Number(fs.readFileSync(pidFile, 'utf8').trim()) || null; } catch (_) { return null; }
}

/** True if `pid` names a live process we can signal (not just "the file has a number in it"). */
function isAlive(pid) {
  if (!pid) return false;
  try { process.kill(pid, 0); return true; } catch (_) { return false; }
}

// A request body is read whole, so it is capped: a larger one is refused with 413 and never buffered.
const DAEMON_BODY_MAX = 8 * 1024 * 1024;

/** The request's JSON object. An empty body is {}; a body that is not a JSON object is refused with 400
 * and a body over DAEMON_BODY_MAX with 413. Anything else thrown here is a fault, not a refusal. */
async function readJsonBody(req) {
  const chunks = [];
  let size = 0;
  for await (const c of req) {
    size += c.length;
    if (size > DAEMON_BODY_MAX) throw Object.assign(new Error('request body is too large'), { status: 413 });
    chunks.push(c);
  }
  const raw = Buffer.concat(chunks).toString('utf8');
  if (!raw) return {};
  let body;
  try { body = JSON.parse(raw); } catch (_) { throw Object.assign(new Error('request body is not JSON'), { status: 400 }); }
  if (!body || typeof body !== 'object' || Array.isArray(body)) {
    throw Object.assign(new Error('request body must be a JSON object'), { status: 400 });
  }
  return body;
}

function send(res, status, obj) {
  const body = JSON.stringify(obj);
  res.writeHead(status, { 'Content-Type': 'application/json', 'Content-Length': Buffer.byteLength(body) });
  res.end(body);
}

/** The actual server — routes mirror the MCP tool set 1:1 (icarus_status -> GET /status, etc.)
 * on purpose: an agent talking HTTP and one talking MCP get the identical operation set. */
function createServer(cfg) {
  return http.createServer(async (req, res) => {
    try {
      const url = new URL(req.url, 'http://localhost');
      const expectedToken = daemonToken(); // read each time; made if it is not there
      // Open to anyone on this machine, and tells them nothing: it shows a client that this
      // process can read the token, before the client sends it anything.
      if (req.method === 'GET' && url.pathname === '/hello') {
        const nonce = url.searchParams.get('nonce') || '';
        if (!/^[0-9a-f]{32}$/.test(nonce)) return send(res, 400, { error: 'nonce is required' });
        return send(res, 200, {
          service: 'icarus-daemon', pid: process.pid, protocol: DAEMON_PROTOCOL, version: ICARUS_VERSION,
          proof: daemonProof(expectedToken, req.socket.localPort, nonce),
        });
      }
      if (req.headers['x-icarus-daemon-token'] !== expectedToken) {
        return send(res, 401, { error: 'unauthorized local ICARUS daemon client' });
      }
      if (req.method === 'GET' && url.pathname === '/health') {
        return send(res, 200, {
          service: 'icarus-daemon', pid: process.pid, protocol: DAEMON_PROTOCOL, version: ICARUS_VERSION,
        });
      }
      if (req.method === 'POST' && url.pathname === '/shutdown') {
        send(res, 200, { stopping: true });
        setImmediate(() => process.kill(process.pid, 'SIGTERM'));
        return;
      }
      if (req.method === 'POST' && url.pathname === '/rpc') {
        const { operation, args, cfg: requestCfg, auth, source } = await readJsonBody(req);
        if (!operation || typeof operation !== 'string') return send(res, 400, { error: 'operation is required' });
        const activeCfg = requestCfg && typeof requestCfg === 'object' ? requestCfg : cfg;
        const run = () => withAuditSource(CLIENT_SOURCES.has(source) ? source : 'daemon',
          () => executeMemoryOperation(operation, args || {}, activeCfg));
        // Stores are encrypted: reading one needs the caller's passphrase as writing does.
        const value = WRITE_OPERATIONS.has(operation)
          ? await serializeWrite(opOrg(args || {}), () => keys.asCaller(activeCfg, auth, run))
          : operation === 'status' ? await run() : await keys.asCaller(activeCfg, auth, run);
        return send(res, 200, { value });
      }
      if (req.method === 'GET' && url.pathname === '/status') {
        return send(res, 200, statusReport(cfg));
      }
      if (req.method === 'POST' && url.pathname === '/ingest') {
        const { dir, org, auth } = await readJsonBody(req);
        if (!dir) return send(res, 400, { error: 'dir is required' });
        return send(res, 200, await serializeWrite(org || 'default',
          () => keys.asCaller(cfg, auth, () => ingestDir(dir, org || 'default', cfg))));
      }
      if (req.method === 'POST' && url.pathname === '/recall') {
        const { query, org, topK, usePq, auth } = await readJsonBody(req);
        if (!query) return send(res, 400, { error: 'query is required' });
        return send(res, 200, await keys.asCaller(cfg, auth,
          () => recallQuery(query, org || 'default', cfg, topK || 5, !!usePq)));
      }
      if (req.method === 'POST' && url.pathname === '/train-pq') {
        const { org, seed, auth } = await readJsonBody(req);
        return keys.asCaller(cfg, auth, () => {
          const store = openStore(cfg, org || 'default');
          const live = store.liveCount();
          if (!live) return send(res, 400, { error: `org "${org || 'default'}" has no memories yet` });
          store.trainPq(seed ?? 42);
          return send(res, 200, { org: org || 'default', liveVectors: live });
        });
      }
      if (req.method === 'POST' && url.pathname === '/compact') {
        const { org, auth } = await readJsonBody(req);
        return keys.asCaller(cfg, auth, () => {
          const store = openStore(cfg, org || 'default');
          return send(res, 200, { org: org || 'default', reclaimedBytes: Number(store.compact()) || 0 });
        });
      }
      send(res, 404, { error: 'not found' });
    } catch (e) {
      const refused = Number.isInteger(e?.status) && e.status >= 400 && e.status < 500;
      send(res, refused ? e.status : 500, { error: e.message || String(e) });
    }
  });
}

/** Foreground: what `start` actually spawns detached. Never call this directly if you want a
 * background daemon — use start(). */
function run(port) {
  // This process writes for others: it keeps no passphrase and asks each writer for theirs.
  delete process.env.ICARUS_PASSPHRASE;
  keys.serveCallers();
  setAuditSource('daemon');
  const cfg = loadCfg();
  const server = createServer(cfg);
  const p = paths(cfg);
  // A real, demonstrated collision on a real machine: port 8125 (the first default tried,
  // chosen to mirror TencentDB's own convention) turned out ambiguous with Docker's IPv6
  // wildcard listener on this box — curl to 127.0.0.1:8125 kept getting a 200 even after this
  // daemon's own process had exited. Moved the default to 8137, confirmed clean; --port still
  // overrides either way. Without an 'error' handler here, a real EADDRINUSE would throw an
  // uncaught 'error' event and crash the child silently — start() would still print "✓
  // started" (it never checked), leaving a dead daemon nobody knows is dead. Fail loud instead.
  server.on('error', (err) => {
    console.error(`icarus daemon: failed to bind 127.0.0.1:${port} — ${err.message}`);
    if (err.code === 'EADDRINUSE') console.error(`  port already in use — try: icarus daemon start --port <other>`);
    process.exit(1);
  });
  server.listen(port, '127.0.0.1', () => {
    console.log(`icarus daemon listening on http://127.0.0.1:${port}`);
    fs.writeFileSync(p.portFile, String(port)); // only written on a CONFIRMED successful bind
    fs.writeFileSync(p.pidFile, String(process.pid));
  });
  const shutdown = () => {
    try { fs.unlinkSync(p.portFile); } catch (_) {}
    try { fs.unlinkSync(p.pidFile); } catch (_) {}
    server.close(() => process.exit(0));
  };
  process.on('SIGTERM', shutdown);
  process.on('SIGINT', shutdown);
}

function sleep(ms) { return new Promise((r) => setTimeout(r, ms)); }

async function start(flags) {
  const cfg = loadCfg();
  const p = paths(cfg);
  const existing = readPid(p.pidFile);
  if (isAlive(existing)) {
    console.log(`already running (pid ${existing}) — try: icarus daemon status`);
    return;
  }
  const port = Number(flags.port || DEFAULT_PORT);
  fs.mkdirSync(path.dirname(p.pidFile), { recursive: true });
  try { fs.unlinkSync(p.portFile); } catch (_) {} // stale from a previous crashed run, if any
  const log = fs.openSync(p.logFile, 'a');
  const { daemonCommand } = require('./daemon-client.js');
  const [cmd, args] = daemonCommand(port);
  const env = { ...process.env };
  delete env.ICARUS_PASSPHRASE; // a background process never holds the passphrase
  const child = spawn(cmd, args, {
    detached: true,
    stdio: ['ignore', log, log],
    env,
  });
  child.unref();
  fs.writeFileSync(p.pidFile, String(child.pid));
  // Wait for the CHILD to confirm a real, successful bind (writes daemon.port only on
  // server.listen's callback) rather than declaring success the instant spawn() returns —
  // spawn() succeeding only means "a process started", not "it bound the port".
  for (let i = 0; i < 20; i++) {
    if (fs.existsSync(p.portFile)) {
      console.log(`✓ icarus daemon started (pid ${child.pid}), http://127.0.0.1:${port}`);
      console.log(`  logs: ${p.logFile}`);
      return;
    }
    if (!isAlive(child.pid)) break; // child already died — e.g. EADDRINUSE
    await sleep(100);
  }
  try { fs.unlinkSync(p.pidFile); } catch (_) {}
  console.error(`✗ daemon failed to start — check the log: ${p.logFile}`);
  try { console.error('  ' + fs.readFileSync(p.logFile, 'utf8').trim().split('\n').slice(-3).join('\n  ')); } catch (_) {}
}

function stop() {
  const cfg = loadCfg();
  const p = paths(cfg);
  const pid = readPid(p.pidFile);
  if (!isAlive(pid)) {
    console.log('not running.');
    try { fs.unlinkSync(p.pidFile); } catch (_) {}
    return;
  }
  process.kill(pid, 'SIGTERM');
  try { fs.unlinkSync(p.pidFile); } catch (_) {}
  console.log(`✓ stopped (pid ${pid})`);
}

function status() {
  const cfg = loadCfg();
  const p = paths(cfg);
  const pid = readPid(p.pidFile);
  if (!isAlive(pid)) {
    console.log('icarus daemon: not running');
    return;
  }
  let port = null;
  try { port = fs.readFileSync(p.portFile, 'utf8').trim(); } catch (_) {}
  console.log(`icarus daemon: running (pid ${pid})${port ? `, http://127.0.0.1:${port}` : ''}`);
  console.log(`  logs: ${p.logFile}`);
}

// Invoked directly (as the detached child) with `--run <port>`, not through the normal CLI
// dispatch — this is the ONE place a bare `require('./daemon.js')` also has to work standalone.
if (require.main === module) {
  const args = process.argv.slice(2);
  const runIdx = args.indexOf('--run');
  if (runIdx >= 0) run(Number(args[runIdx + 1]) || DEFAULT_PORT);
}

module.exports = { start, stop, status, run, executeMemoryOperation, DAEMON_PROTOCOL, readJsonBody, DAEMON_BODY_MAX };
