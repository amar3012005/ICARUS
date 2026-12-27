'use strict';
// Access tokens of the ICARUS server. A token holds 256 random bits and only its SHA-384 is
// kept. Every entry is signed with the vault's root key, so editing the file gives nobody access.
// (Putting back an older copy of the file brings revoked tokens back: see SECURITY.md.)
const crypto = require('crypto');
const fs = require('fs');
const path = require('path');
const keys = require('./keys.js');

const SERVER_DIR = path.join(keys.HOME, 'server');
const TOKENS_PATH = path.join(SERVER_DIR, 'tokens.json');
const TENANT = /^[A-Za-z0-9_-]{1,64}$/;
const ROLES = ['verify', 'witness'];
const TOKEN = /^icarus_([0-9a-f]{16})_([0-9a-f]{64})$/;
const MAX_DAYS = 365;
const DAY_MS = 24 * 60 * 60 * 1000;

const digest = (text) => crypto.createHash('sha384').update(text, 'utf8').digest();

function payload(e) {
  const fields = [e.id, e.org, e.role, e.name, e.created, e.expires, e.hash];
  return Buffer.from(`icarus.server.token.v1\n${JSON.stringify(fields)}`, 'utf8');
}

/** Write a file whole: readers see the old content or the new, never a part of either. */
function writeAtomic(file, text) {
  fs.mkdirSync(path.dirname(file), { recursive: true, mode: 0o700 });
  const tmp = `${file}.${crypto.randomBytes(8).toString('hex')}.tmp`;
  const fd = fs.openSync(tmp, 'wx', 0o600);
  try {
    fs.writeFileSync(fd, text);
    fs.fsyncSync(fd);
  } finally {
    fs.closeSync(fd);
  }
  fs.renameSync(tmp, file);
}

function read() {
  let text;
  try {
    text = fs.readFileSync(TOKENS_PATH, 'utf8');
  } catch (e) {
    if (e.code === 'ENOENT') return [];
    throw new Error('ICARUS_SERVER_TOKENS: the token file cannot be read');
  }
  let tokens;
  try { ({ tokens } = JSON.parse(text)); } catch (_) { tokens = null; }
  if (!Array.isArray(tokens)) throw new Error('ICARUS_SERVER_TOKENS: the token file is damaged');
  return tokens;
}

function write(tokens) { writeAtomic(TOKENS_PATH, `${JSON.stringify({ tokens }, null, 2)}\n`); }

function create(cfg, { org, role = 'verify', days = 90, name = '' } = {}) {
  if (typeof org !== 'string' || !TENANT.test(org)) throw new Error('a token needs --org: 1 to 64 letters, digits, "-" or "_"');
  if (!ROLES.includes(role)) throw new Error(`unknown role "${role}" (use ${ROLES.join(' or ')})`);
  const lifetime = Number(days);
  if (!(lifetime > 0 && lifetime <= MAX_DAYS)) throw new Error(`--days must be more than 0 and at most ${MAX_DAYS}`);
  const id = crypto.randomBytes(8).toString('hex');
  const secret = crypto.randomBytes(32).toString('hex');
  const created = Date.now();
  const entry = {
    id, org, role, name: String(name || '').slice(0, 100),
    created, expires: created + Math.round(lifetime * DAY_MS), hash: digest(secret).toString('hex'),
  };
  const tokens = read(); // before signing: a damaged file is reported, not replaced
  const signed = keys.unlock(cfg).signCheckpoint(payload(entry));
  entry.key_id = signed.keyId;
  entry.signature = signed.signature.toString('base64');
  write([...tokens, entry]);
  return { token: `icarus_${id}_${secret}`, id, org, role, expires: new Date(entry.expires).toISOString() };
}

function list() {
  return read().map((e) => ({
    id: e.id, org: e.org, role: e.role, name: e.name,
    created: new Date(e.created).toISOString(), expires: new Date(e.expires).toISOString(),
    expired: !(e.expires > Date.now()),
  }));
}

function revoke(id) {
  const tokens = read();
  const rest = tokens.filter((e) => e.id !== id);
  if (rest.length === tokens.length) throw new Error(`no token with id ${id}`);
  write(rest);
}

/** Who a token stands for, or null. The tenant comes from here and from nowhere else. */
function authenticate(text) {
  const match = TOKEN.exec(text || '');
  if (!match) return null;
  const entry = read().find((e) => e && e.id === match[1]);
  const given = digest(match[2]);
  const stored = Buffer.from(String(entry?.hash || ''), 'hex');
  const same = stored.length === given.length && crypto.timingSafeEqual(given, stored);
  if (!entry || !same) return null;
  if (!(entry.expires > Date.now())) return null;
  if (!TENANT.test(entry.org) || !ROLES.includes(entry.role)) return null;
  const signature = Buffer.from(String(entry.signature || ''), 'base64');
  if (!keys.verifyCheckpoint(entry.key_id, payload(entry), signature)) return null;
  return { id: entry.id, org: entry.org, role: entry.role };
}

module.exports = { SERVER_DIR, TOKENS_PATH, TENANT, ROLES, create, list, revoke, authenticate, writeAtomic };
