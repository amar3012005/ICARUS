// Seeded mutation fuzzing of the server's parsers (F11): the JSON body of a request, the anchor a
// witness sends, the bearer token a caller presents, and the token file the server reads. A parser
// may refuse an input: with a Refusal (a status and a code) or with an ICARUS_* error for a damaged
// store file. Anything else thrown, or a call that takes over two seconds, fails the run. Every
// mutation is seeded, so a run is repeatable. ICARUS_FUZZ_ITERATIONS=n multiplies the counts.
import { test, after } from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { Readable } from 'node:stream';
import { createRequire } from 'node:module';
import { initTestKeys } from '../helpers/test-keys.mjs';

// The keys and the token file live under ICARUS_HOME, read when the modules load: set it first.
const home = mkdtempSync(join(tmpdir(), 'icarus-fuzz-server-'));
process.env.ICARUS_HOME = home;
process.env.NO_COLOR = '1';
process.env.ICARUS_ANCHOR_DIR ||= mkdtempSync(join(tmpdir(), 'icarus-fuzz-anchors-'));
const here = dirname(fileURLToPath(import.meta.url));
const SERVER_DIR = resolve(here, '..', '..');
const require = createRequire(import.meta.url);

after(() => rmSync(home, { recursive: true, force: true }));

const scale = (n) => n * Math.max(1, Number(process.env.ICARUS_FUZZ_ITERATIONS) || 1);

/** A small seeded generator (xorshift32): the same mutations on every run. */
function generator(seed) {
  let s = seed >>> 0 || 1;
  return () => {
    s ^= s << 13; s >>>= 0;
    s ^= s >>> 17;
    s ^= s << 5; s >>>= 0;
    return s;
  };
}

const TOKENS_OF_JSON = ['"', '{', '}', '[', ']', ',', ':', 'null', '\\u0000', '\\', '\n', '0', '-1', '1e309', 'true'];

/** One to four edits of `base`: bit flips, byte changes, insertions, cuts and removals. */
function mutate(next, base) {
  let out = Buffer.from(base);
  const edits = 1 + (next() % 4);
  for (let e = 0; e < edits; e += 1) {
    const at = out.length ? next() % out.length : 0;
    switch (next() % 7) {
      case 0: if (out.length) out[at] ^= 1 << (next() % 8); break;
      case 1: if (out.length) out[at] = next() & 0xff; break;
      case 2: out = Buffer.concat([out.subarray(0, at), Buffer.from(TOKENS_OF_JSON[next() % TOKENS_OF_JSON.length]), out.subarray(at)]); break;
      case 3: out = out.subarray(0, at); break;
      case 4: out = Buffer.concat([out, Buffer.from([next() & 0xff, 0x20 + (next() % 0x5f)])]); break;
      case 5: if (out.length) { const len = 1 + (next() % (out.length - at)); out = Buffer.concat([out.subarray(0, at), out.subarray(at + len)]); } break;
      default: break;
    }
  }
  return out;
}

/** Whether an error is the parser's refusal, not a fault of the parser. */
function isRefusal(error) {
  return (typeof error?.status === 'number' && typeof error?.code === 'string')
    || /^ICARUS_[A-Z_]+:/.test(String(error?.message || ''));
}

/** Run `check` on the seed and on mutations of it. `check` returns true when the input was
 * accepted, false when it was refused as a value, and throws a refusal otherwise. */
async function fuzz(name, seed, iterations, rngSeed, check) {
  const next = generator(rngSeed);
  const stats = { iterations, accepted: 0, refused: 0 };
  for (let i = 0; i < iterations; i += 1) {
    const input = i === 0 ? Buffer.from(seed) : mutate(next, seed);
    const started = Date.now();
    try {
      if (await check(input)) stats.accepted += 1; else stats.refused += 1;
    } catch (error) {
      if (!isRefusal(error)) {
        assert.fail(`${name}: iteration ${i} threw ${error?.name}: ${error?.message}; input ${input.toString('hex').slice(0, 160)}`);
      }
      stats.refused += 1;
    }
    assert.ok(Date.now() - started < 2000, `${name}: iteration ${i} took too long`);
  }
  console.error(`[fuzz] ${name}: ${stats.iterations} iterations, ${stats.accepted} accepted, ${stats.refused} refused, no fault`);
  return stats;
}

initTestKeys(home);
const server = require(join(SERVER_DIR, 'server.js'));
const tokens = require(join(SERVER_DIR, 'server-tokens.js'));
const ANCHOR_SEED = Buffer.from(JSON.stringify({
  format: 'icarus.anchor.v1', tenant: 'alpha', store: 'ab'.repeat(8), epoch: 3,
  head: 'cd'.repeat(24), root: 'ef'.repeat(24), vault_generation: 1,
}));
const ANCHOR_FIELDS = ['format', 'tenant', 'store', 'epoch', 'head', 'root', 'vault_generation'];

test('a witness anchor is read as the seven anchor fields or refused', async () => {
  await fuzz('server anchor body', ANCHOR_SEED, scale(20_000), 0xD1, (input) => {
    let body;
    try { body = JSON.parse(input.toString('utf8')); } catch (_) { return false; }
    const anchor = server.parseAnchor(body, 'alpha');
    assert.deepEqual(Object.keys(anchor).sort(), [...ANCHOR_FIELDS].sort(), 'only the anchor fields come back');
    return true;
  });
});

test('a request body is parsed as JSON or refused with 400 or 413, and nothing else', async () => {
  const seed = Buffer.from('{"slot_id":1}');
  await fuzz('server request body', seed, scale(20_000), 0xD2, async (input) => {
    const body = await server.readJson(Readable.from([input]));
    assert.ok(body !== undefined);
    return true;
  });
});

test('a bearer token is authenticated or refused, and a damaged token file is refused', async () => {
  initTestKeys(home);
  const made = tokens.create({ dataRoot: join(home, 'data'), dim: 8 }, { org: 'alpha' });
  const good = made.token;
  const file = tokens.TOKENS_PATH;
  const kept = readFileSync(file, 'utf8');
  // Mutated tokens: a valid one, changed a little, and random strings of the token's shape.
  await fuzz('server bearer token', Buffer.from(good), scale(20_000), 0xD3, (input) => {
    const who = tokens.authenticate(input.toString('utf8'));
    if (who) assert.equal(who.org, 'alpha', 'a token opens its own tenant only');
    return who !== null;
  });
  const next = generator(0xD4);
  const shaped = scale(5_000);
  for (let i = 0; i < shaped; i += 1) {
    const hex = (n) => Array.from({ length: n }, () => (next() % 16).toString(16)).join('');
    assert.equal(tokens.authenticate(`icarus_${hex(16)}_${hex(64)}`), null, 'a random token opens nothing');
  }
  // The token file, damaged: the token must be refused, or the file refused with its own error.
  const entries = JSON.parse(kept);
  assert.ok(Array.isArray(entries.tokens) && entries.tokens.length >= 1, 'the file holds the token');
  await fuzz('server token file', Buffer.from(kept), scale(3_000), 0xD5, (input) => {
    writeFileSync(file, input);
    try {
      const who = tokens.authenticate(good);
      if (who) assert.equal(who.org, 'alpha');
      return who !== null;
    } finally {
      writeFileSync(file, kept);
    }
  });
  writeFileSync(file, kept);
  assert.equal(tokens.authenticate(good).org, 'alpha', 'the file restored: the token works again');
});
