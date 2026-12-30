'use strict';
// Keys. Everything secret happens in the native vault (crate/icarus-crypto): this file only says
// where the vault lives, keeps one opened handle per process, and decides whether it may ask for
// a passphrase. No key and no passphrase is ever held as a JavaScript string here.
const { AsyncLocalStorage } = require('async_hooks');
const crypto = require('crypto');
const fs = require('fs');
const os = require('os');
const path = require('path');

// Lazy, like the rest of the CLI: commands that never sign must not need the native addon.
function native() { return require('./native.js'); }

const HOME = process.env.ICARUS_HOME || process.env.MNEME_HOME || path.join(os.homedir(), '.icarus');
const KEYS_DIR = path.join(HOME, 'keys');
const VAULT_PATH = path.join(KEYS_DIR, 'vault.json');
const KEY_SOURCES = ['keychain', 'keyfile', 'passphrase'];

// Only a command a person typed in a terminal may ask for a passphrase. The MCP server, the
// daemon and hooks never do: they would sit there waiting for input nobody can see.
let mayPrompt = false;
function allowPrompt(value) { mayPrompt = !!value; }

let handle = null;
let handleProof = null;
let handleStamp = null;
function forget() { handle = null; handleProof = null; handleStamp = null; }
/** Changes when another process re-wraps or rotates: then an old passphrase must not be accepted. */
function vaultStamp() {
  try {
    const s = fs.statSync(VAULT_PATH);
    return `${s.ino}:${s.size}:${s.mtimeMs}`;
  } catch (_) { return null; }
}

// In a process that writes for others (the daemon) a passphrase vault signs only inside a call that
// presented the passphrase. An unlocked handle alone is not enough.
let servesCallers = false;
const provenCall = new AsyncLocalStorage();
function serveCallers() { servesCallers = true; }

/** Run `operation` for a caller. With a passphrase vault the caller's passphrase is checked by the
 * vault itself the first time, and against that one afterwards. It is not kept. */
function asCaller(cfg, passphrase, operation) {
  if (status()?.source !== 'passphrase') {
    // Open the vault again for this write: a key file that was taken away, or a keychain entry
    // that was removed, must stop the next write and not only the next restart.
    forget();
    return operation();
  }
  if (!passphrase) {
    throw new Error('ICARUS_VAULT_LOCKED: writing needs the passphrase with each request. Set ICARUS_PASSPHRASE, or run in a terminal to be asked.');
  }
  const proof = crypto.createHash('sha256').update(passphrase).digest();
  if (!handle || !handleProof || handleStamp !== vaultStamp() || !crypto.timingSafeEqual(proof, handleProof)) {
    const before = process.env.ICARUS_PASSPHRASE;
    process.env.ICARUS_PASSPHRASE = passphrase;
    try {
      const opened = native().KeyVault.open(KEYS_DIR, apartFrom(cfg), false);
      handle = opened;
      handleProof = proof;
      handleStamp = vaultStamp();
    } finally {
      if (before === undefined) delete process.env.ICARUS_PASSPHRASE;
      else process.env.ICARUS_PASSPHRASE = before;
    }
  }
  return provenCall.run(true, operation);
}

function exists() { return fs.existsSync(VAULT_PATH); }

/** Folders a key file must not live in: the key must not travel with the data it protects. */
function apartFrom(cfg) { return [HOME, cfg && cfg.dataRoot].filter(Boolean); }

function keychainSupported() { return native().vaultKeychainSupported(); }
function recommendedSource() { return keychainSupported() ? 'keychain' : 'keyfile'; }

/** A new key file path in the user's config folder, outside ICARUS_HOME. */
function defaultKeyFile() {
  const base = process.platform === 'win32'
    ? process.env.APPDATA || path.join(os.homedir(), 'AppData', 'Roaming')
    : process.env.XDG_CONFIG_HOME || path.join(os.homedir(), '.config');
  return path.join(base, 'icarus', `vault-${crypto.randomBytes(8).toString('hex')}.key`);
}

/** Create the vault. Never called implicitly: keys appear only when a person runs `icarus init`. */
function init(cfg, { source, keyFile } = {}) {
  const kind = source || (keyFile ? 'keyfile' : recommendedSource());
  if (!KEY_SOURCES.includes(kind)) throw new Error(`unknown key source "${kind}" (use ${KEY_SOURCES.join(', ')})`);
  const file = kind === 'keyfile' ? path.resolve(keyFile || process.env.ICARUS_KEY_FILE || defaultKeyFile()) : null;
  forget();
  return JSON.parse(native().vaultInit(KEYS_DIR, kind, file, apartFrom(cfg), mayPrompt));
}

/** The public half (fingerprint, source, tenants, key ids), or null before `icarus init`. */
function status() {
  if (!exists()) return null;
  return JSON.parse(native().vaultStatus(KEYS_DIR));
}

function unlock(cfg) {
  if (servesCallers && !provenCall.getStore() && status()?.source === 'passphrase') {
    throw new Error('ICARUS_VAULT_LOCKED: writing needs the passphrase with each request.');
  }
  if (!handle) handle = native().KeyVault.open(KEYS_DIR, apartFrom(cfg), mayPrompt);
  return handle;
}

/** Run `operation` on the open vault. A long-running process whose vault was re-wrapped by
 * another process opens it again once, with the new source. */
function withVault(cfg, operation) {
  const cached = !!handle;
  try {
    return operation(unlock(cfg));
  } catch (e) {
    if (!cached || !/^ICARUS_VAULT_(WRONG_SECRET|LOCKED)/.test(e.message || '')) throw e;
    forget();
    return operation(unlock(cfg));
  }
}

/** Call BEFORE a write: if the record could not be signed, nothing may be stored. */
function requireSigner(cfg, tenant) {
  withVault(cfg, (vault) => vault.ensureTenant(tenant));
}

function signRecord(cfg, tenant, payload) {
  return withVault(cfg, (vault) => vault.signRecord(tenant, payload));
}

/** `keyId` is absent on signatures written by ICARUS 0.1.x. */
function verifyRecord(tenant, keyId, payload, signature) {
  return native().vaultVerifyRecord(KEYS_DIR, tenant, keyId || null, payload, signature);
}

function verifyCheckpoint(keyId, payload, signature) {
  return native().vaultVerifyCheckpoint(KEYS_DIR, keyId || null, payload, signature);
}

function rotate(cfg, tenant, alg) {
  return withVault(cfg, (vault) => vault.rotateSigningKey(tenant, alg || null));
}

/** Change the key source, or the passphrase. */
function rewrap(cfg, { source, keyFile } = {}) {
  const current = status();
  if (!current) throw new Error('ICARUS_VAULT_NOT_INITIALISED: no key vault yet. Run: icarus init');
  const kind = source || (keyFile ? 'keyfile' : current.source);
  if (!KEY_SOURCES.includes(kind)) throw new Error(`unknown key source "${kind}" (use ${KEY_SOURCES.join(', ')})`);
  const file = kind === 'keyfile' ? path.resolve(keyFile || defaultKeyFile()) : null;
  const vault = unlock(cfg);
  const result = vault.rewrap(kind, file, mayPrompt);
  forget();
  return { source: result, keyFile: file };
}

/** Erase a tenant with the open vault: its data key and signing secrets are destroyed, the signed
 * erasure record goes to the erasure log beside the vault, and its store folder is removed. */
function eraseStore(cfg, tenant) {
  return withVault(cfg, (vault) => JSON.parse(native().eraseStore(cfg.dataRoot, tenant, cfg.dim, vault)));
}

/** Export a tenant's store to a new file: verified first, sealed under its key unless `plaintext`. */
function exportStore(cfg, tenant, out, plaintext) {
  return withVault(cfg, (vault) => JSON.parse(native().exportStore(cfg.dataRoot, tenant, cfg.dim, out, !!plaintext, vault)));
}

/** Put an export back as a new encrypted store folder `into/<tenant>`. Needs the same vault. */
function restoreExport(cfg, backup, into) {
  return withVault(cfg, (vault) => native().restoreBackup(backup, into, vault));
}

/** The erasure log beside the vault, each line verified against the tenant's own public key. */
function erasureLog() { return JSON.parse(native().erasureLog()); }

/** True when a passphrase vault has nowhere to get the passphrase from without a prompt. */
function needsPassphrase() {
  return !process.env.ICARUS_PASSPHRASE && status()?.source === 'passphrase';
}

module.exports = {
  HOME, KEYS_DIR, KEY_SOURCES, allowPrompt, exists, init, status, unlock, forget,
  keychainSupported, recommendedSource, defaultKeyFile, requireSigner, signRecord,
  verifyRecord, verifyCheckpoint, rotate, rewrap, needsPassphrase, serveCallers, asCaller,
  eraseStore, exportStore, restoreExport, erasureLog,
};
