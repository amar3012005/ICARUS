// Seeded mutation fuzzing (F11) of the readers that the earlier batches did not reach: the 0.1.x
// legacy verification readers (signatures.jsonl, audit.jsonl), the stored-memory JSON readers
// (CLI tryParseMemoryRecord, the history reader and the AMR memory backend), the telemetry queue
// and the MCP installer's settings reader. Every mutation is seeded (xorshift32), so a run repeats.
// In-process readers run 2,000 iterations; ICARUS_FUZZ_ITERATIONS=n multiplies every count.
// Each reader must return a value or refuse with its own result, never fault with a JavaScript
// error. The unmutated seed is asserted to reach the parser (its intended result, not a refusal).
import { test, after } from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, mkdirSync, rmSync, writeFileSync, readFileSync, existsSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { createRequire } from 'node:module';
import crypto from 'node:crypto';

const home = mkdtempSync(join(tmpdir(), 'icarus-f11-legacy-'));
process.env.ICARUS_HOME = home;
process.env.NO_COLOR = '1';
delete process.env.OPENROUTER_API_KEY;
delete process.env.LITELLM_BASE_URL;

const here = dirname(fileURLToPath(import.meta.url));
const PKG = resolve(here, '..', '..');
const require = createRequire(import.meta.url);

after(() => rmSync(home, { recursive: true, force: true }));

const scale = (n) => n * Math.max(1, Number(process.env.ICARUS_FUZZ_ITERATIONS) || 1);
const COUNT = scale(2_000);

function generator(seed) {
  let s = seed >>> 0 || 1;
  return () => {
    s ^= s << 13; s >>>= 0;
    s ^= s >>> 17;
    s ^= s << 5; s >>>= 0;
    return s;
  };
}

const TOKENS = ['"', '{', '}', '[', ']', ',', ':', 'null', '\\u0000', '\\', '\n', '0', '-1', '1e309', 'true', '"seq":', '"hash":', '"id":"', '"text":', '"slot_id":', '\u2028', '\ud800'];

/** One to four seeded edits of `base`: bit flips, byte changes, token insertions, cuts and removals. */
function mutate(next, base) {
  let out = Buffer.from(base);
  const edits = 1 + (next() % 4);
  for (let e = 0; e < edits; e += 1) {
    const at = out.length ? next() % out.length : 0;
    switch (next() % 7) {
      case 0: if (out.length) out[at] ^= 1 << (next() % 8); break;
      case 1: if (out.length) out[at] = next() & 0xff; break;
      case 2: out = Buffer.concat([out.subarray(0, at), Buffer.from(TOKENS[next() % TOKENS.length]), out.subarray(at)]); break;
      case 3: out = out.subarray(0, at); break;
      case 4: out = Buffer.concat([out, Buffer.from([next() & 0xff, 0x20 + (next() % 0x5f)])]); break;
      case 5: if (out.length) { const len = 1 + (next() % (out.length - at)); out = Buffer.concat([out.subarray(0, at), out.subarray(at + len)]); } break;
      default: break;
    }
  }
  return out;
}

/** Runs `check` on the seed and on `count` mutations of it; each iteration is timed. */
function fuzz(name, seed, count, rngSeed, check) {
  const next = generator(rngSeed);
  let refused = 0;
  for (let i = 0; i < count; i += 1) {
    const input = i === 0 ? Buffer.from(seed) : mutate(next, seed);
    const started = Date.now();
    const outcome = check(input, i);
    assert.ok(['accepted', 'refused'].includes(outcome), `${name}: iteration ${i} gave ${outcome}`);
    if (outcome === 'refused') refused += 1;
    assert.ok(Date.now() - started < 2000, `${name}: iteration ${i} took too long`);
  }
  console.error(`[fuzz] ${name}: ${count} iterations, ${count - refused} accepted, ${refused} refused, no fault`);
}

/** Only the reader's own refusal is allowed to escape: a thrown TypeError or RangeError is a fault. */
function noFault(name, i, error) {
  // A failed check inside the try block is an assertion, never a refusal: it is rethrown here.
  if (error?.code === 'ERR_ASSERTION') throw error;
  assert.ok(!(error instanceof TypeError) && !(error instanceof RangeError), `${name}: iteration ${i} faulted: ${error?.name}: ${error?.message}`);
}

const cli = require(join(PKG, 'cli-lib.js'));
const mcpInstall = require(join(PKG, 'mcp-install.js'));
const telemetry = require(join(PKG, 'telemetry.js'));
const { readHistory } = require(join(PKG, 'memory-history.js'));
const { MnemeMemoryBackend } = await import('../../amr-store-backend.mjs');

// ── cli-lib.js verifyLegacySlot (0.1.x signatures.jsonl) ───────────────────────────────────

const ORG = 'legacy-org';
const legacyRoot = join(home, 'legacy-data');
mkdirSync(join(legacyRoot, ORG), { recursive: true });
const SLOT_TEXT = 'Deploys happen on Tuesdays.';
const SIG_SEED = JSON.stringify({
  slot_id: 3, key_id: 'legacy-key', signed_at: '2026-06-01T00:00:00Z',
  signature: Buffer.alloc(64, 7).toString('base64'),
}) + '\n' + JSON.stringify({ slot_id: 4, key_id: 'legacy-key', signature: 'AAAA' }) + '\n';

test('a 0.1.x signature line is read for its slot, or the slot is reported unsigned, and nothing else', () => {
  const store = { slotText: () => SLOT_TEXT };
  const cfg = { dataRoot: legacyRoot };
  const sigFile = join(legacyRoot, ORG, 'signatures.jsonl');
  // The unmutated seed reaches the parser: slot 3 is found, read as legacy, and verified against its key.
  writeFileSync(sigFile, SIG_SEED);
  const seedResult = cli.verifyLegacySlot(store, 3, cfg, ORG);
  assert.equal(seedResult.legacy, true);
  assert.equal(seedResult.signed, true);
  assert.equal(seedResult.signedAt, '2026-06-01T00:00:00Z');
  assert.equal(seedResult.keyId, 'legacy-key');
  assert.equal(typeof seedResult.valid, 'boolean');
  assert.deepEqual(cli.verifyLegacySlot(store, 99, cfg, ORG), { signed: false, legacy: true });

  fuzz('legacy signature file', Buffer.from(SIG_SEED), COUNT, 0xF21, (input, i) => {
    writeFileSync(sigFile, input);
    try {
      const r = cli.verifyLegacySlot(store, 3, cfg, ORG);
      assert.equal(typeof r, 'object', `iteration ${i}`);
      assert.equal(r.legacy, true, `iteration ${i}`);
      assert.equal(typeof r.signed, 'boolean', `iteration ${i}`);
      return r.signed ? 'accepted' : 'refused';
    } catch (error) {
      noFault('legacy signature file', i, error);
      return 'refused';
    }
  });
  rmSync(sigFile, { force: true });
});

// ── cli-lib.js readJsonl and verifyLegacyChain (0.1.x audit.jsonl and checkpoints.jsonl) ────

function chainLine(seq, event, slotId, at, prev) {
  const hash = crypto.createHash('sha256').update(`${prev}|${seq}|${event}|${slotId}|${at}`).digest('hex');
  return { seq, event, slot_id: slotId, at, prev_hash: prev, hash };
}
const GENESIS = '0'.repeat(64);
const first = chainLine(0, 'insert', 1, '2026-06-01T00:00:00Z', GENESIS);
const second = chainLine(1, 'update', 1, '2026-06-01T00:01:00Z', first.hash);
const third = chainLine(2, 'delete', 1, '2026-06-01T00:02:00Z', second.hash);
const AUDIT_SEED = [first, second, third].map((e) => JSON.stringify(e)).join('\n') + '\n';

test('a 0.1.x audit log is read line by line, each line a value or null, and the chain is judged', () => {
  const auditFile = join(legacyRoot, ORG, 'audit.jsonl');
  const cpFile = join(legacyRoot, ORG, 'checkpoints.jsonl');
  rmSync(cpFile, { force: true });
  writeFileSync(auditFile, AUDIT_SEED);
  const cfg = { dataRoot: legacyRoot };
  const seedChain = cli.verifyLegacyChain(cfg, ORG);
  assert.equal(seedChain.entries, 3);
  assert.equal(seedChain.chainValid, true, 'the seed chain is intact');
  assert.equal(seedChain.brokenAt, null);
  assert.equal(seedChain.checkpoint, null);
  assert.deepEqual(cli.readJsonl(auditFile).map((e) => e.seq), [0, 1, 2]);

  fuzz('legacy audit log', Buffer.from(AUDIT_SEED), COUNT, 0xF22, (input, i) => {
    writeFileSync(auditFile, input);
    try {
      const rows = cli.readJsonl(auditFile);
      assert.ok(Array.isArray(rows), `iteration ${i}`);
      for (const row of rows) assert.ok(row === null || typeof row === 'object' || typeof row === 'number' || typeof row === 'string' || typeof row === 'boolean', `iteration ${i}`);
      const r = cli.verifyLegacyChain(cfg, ORG);
      assert.equal(typeof r.entries, 'number', `iteration ${i}`);
      assert.equal(typeof r.chainValid, 'boolean', `iteration ${i}`);
      assert.ok(r.brokenAt === null || Number.isInteger(r.brokenAt), `iteration ${i}`);
      if (r.chainValid) assert.equal(r.brokenAt, null, `iteration ${i}`);
      return r.chainValid ? 'accepted' : 'refused';
    } catch (error) {
      noFault('legacy audit log', i, error);
      return 'refused';
    }
  });
  rmSync(auditFile, { force: true });
});

// ── cli-lib.js tryParseMemoryRecord (stored-memory JSON envelope) ─────────────────────────

const MEMORY_SEED = JSON.stringify({ id: 'mem-1', title: 'Deploy window', content: 'Deploys happen on Tuesdays.', tags: ['ops'], is_latest: true });

test('a stored memory text parses to a record with a string id, or to null, and never throws', () => {
  assert.deepEqual(cli.tryParseMemoryRecord(MEMORY_SEED), JSON.parse(MEMORY_SEED), 'the seed reaches the parser');
  fuzz('stored memory record', Buffer.from(MEMORY_SEED), COUNT, 0xF23, (input, i) => {
    const text = input.toString('utf8');
    try {
      const rec = cli.tryParseMemoryRecord(text);
      if (rec === null) return 'refused';
      assert.equal(typeof rec, 'object', `iteration ${i}`);
      assert.equal(typeof rec.id, 'string', `iteration ${i}`);
      return 'accepted';
    } catch (error) {
      noFault('stored memory record', i, error);
      return 'refused';
    }
  });
  for (const text of [null, undefined, 5, '', 'plain prose', '[{"id":"x"}]', '{"id":5}', '{"id":"x"} trailing']) {
    assert.equal(cli.tryParseMemoryRecord(text), null, String(text));
  }
});

// ── memory-history.js readHistory ─────────────────────────────────────────────────────────────

/** A store with one page of rows and no edges: the shape readHistory reads through recordsPage/slotEdges. */
function pageStore(rows, edges = {}) {
  return {
    recordsPage: () => ({ rows, nextSlot: 0xffffffff }),
    slotEdges: (slot) => edges[slot] || [],
  };
}

const HISTORY_SEED = [
  { slotId: 1, text: JSON.stringify({ id: 'mem-1', title: 'first', content: 'a', created_at: '2026-06-01T00:00:00Z', transaction_time: '2026-06-01T00:00:00Z', is_latest: false }) },
  { slotId: 2, text: JSON.stringify({ id: 'mem-1', title: 'second', content: 'b', created_at: '2026-06-02T00:00:00Z', transaction_time: '2026-06-02T00:00:00Z' }) },
  { slotId: 3, text: 'plain prose from /save' },
];

test('a history page yields the live lineage of structured records, and a refusal beyond the record cap', () => {
  const seed = readHistory(pageStore(HISTORY_SEED));
  assert.equal(seed.records.length, 2, 'the two revisions of mem-1 are one lineage: its head is kept');
  assert.equal(seed.records[0].id, 'mem-1');
  assert.equal(seed.history_complete, true);
  const big = Array.from({ length: 6 }, (_, k) => ({ slotId: k + 1, text: JSON.stringify({ id: `m${k}` }) }));
  assert.throws(() => readHistory(pageStore(big), 5), /History scan exceeds 5 records/);

  const seedText = HISTORY_SEED[1].text;
  fuzz('stored memory history', Buffer.from(seedText), COUNT, 0xF24, (input, i) => {
    const rows = [HISTORY_SEED[0], { slotId: 2, text: input.toString('utf8') }, HISTORY_SEED[2]];
    try {
      const r = readHistory(pageStore(rows, { 2: [{ edgeType: 2, target: 1 }] }));
      assert.ok(Array.isArray(r.records), `iteration ${i}`);
      assert.equal(typeof r.history_complete, 'boolean', `iteration ${i}`);
      for (const rec of r.records) {
        assert.equal(typeof rec.id, 'string', `iteration ${i}`);
        assert.equal(typeof rec.lineage, 'string', `iteration ${i}`);
      }
      return r.records.length ? 'accepted' : 'refused';
    } catch (error) {
      noFault('stored memory history', i, error);
      return 'refused';
    }
  });
});

// ── amr-store-backend.mjs MnemeMemoryBackend.loadAll ──────────────────────────────────────────

test('the AMR memory backend loads each slot that holds a record, and skips every other slot', () => {
  const seedRows = HISTORY_SEED.map((r) => ({ slotId: r.slotId, text: r.text }));
  const backend = new MnemeMemoryBackend({ allRecords: () => seedRows, flush() {} }, 8);
  const loaded = backend.loadAll();
  assert.deepEqual(loaded.map((r) => r.id), ['mem-1', 'mem-1']);
  assert.equal(backend.idToSlot.get('mem-1'), 2, 'the later slot is the one the id points at');

  fuzz('AMR memory backend records', Buffer.from(HISTORY_SEED[1].text), COUNT, 0xF25, (input, i) => {
    const rows = [{ slotId: 1, text: input.toString('utf8') }, HISTORY_SEED[2]];
    const b = new MnemeMemoryBackend({ allRecords: () => rows, flush() {} }, 8);
    try {
      const recs = b.loadAll();
      assert.ok(Array.isArray(recs), `iteration ${i}`);
      for (const rec of recs) assert.equal(typeof rec.id, 'string', `iteration ${i}`);
      assert.equal(b.idToSlot.size, recs.length, `iteration ${i}`);
      return recs.length ? 'accepted' : 'refused';
    } catch (error) {
      noFault('AMR memory backend records', i, error);
      return 'refused';
    }
  });
});

// ── telemetry.js flush (the local JSONL queue) ────────────────────────────────────────────────

const QUEUE_SEED = [
  { schema: 'icarus.telemetry.v1', installation_id: 'i-1', event: 'installed', occurred_at: '2026-06-01T00:00:00Z' },
  { schema: 'icarus.telemetry.v1', installation_id: 'i-1', event: 'memory_saved', occurred_at: '2026-06-01T00:01:00Z' },
  { schema: 'icarus.telemetry.v1', installation_id: 'i-1', event: 'memory_recalled', occurred_at: '2026-06-01T00:02:00Z' },
].map((e) => JSON.stringify(e)).join('\n') + '\n';

test('the telemetry queue sends its first batch of events, or keeps the queue whole, and never faults', async () => {
  const queue = telemetry.queuePath(home);
  const cfg = { telemetry: { enabled: true, endpoint: 'https://telemetry.invalid/v1/events', installationId: 'i-1' } };
  const realFetch = globalThis.fetch;
  let posted = [];
  globalThis.fetch = async (url, options) => {
    posted.push(JSON.parse(options.body));
    return { ok: true, status: 200 };
  };
  try {
    writeFileSync(queue, QUEUE_SEED);
    const seed = await telemetry.flush(home, cfg);
    assert.equal(seed.sent, 3, 'the seed batch reaches the sender');
    assert.equal(posted.length, 1);
    assert.equal(posted[0].schema, 'icarus.telemetry.v1');
    assert.equal(posted[0].events.length, 3);
    assert.equal(readFileSync(queue, 'utf8'), '', 'a sent queue is emptied');

    posted = [];
    const next = generator(0xF26);
    for (let i = 0; i < COUNT; i += 1) {
      const input = i === 0 ? Buffer.from(QUEUE_SEED) : mutate(next, QUEUE_SEED);
      writeFileSync(queue, input);
      const started = Date.now();
      const r = await telemetry.flush(home, cfg);
      assert.ok(Number.isInteger(r.sent) && r.sent >= 0 && r.sent <= 20, `iteration ${i}: sent ${r.sent}`);
      assert.ok(Date.now() - started < 2000, `telemetry iteration ${i} took too long`);
      if (r.sent === 0) {
        assert.equal(posted.length, 0, `iteration ${i}: nothing is posted when nothing is sent`);
        assert.equal(readFileSync(queue, 'utf8'), input.toString('utf8'), `iteration ${i}: an unsent queue is kept whole`);
      } else {
        assert.equal(posted.at(-1).events.length, r.sent, `iteration ${i}`);
        assert.ok(posted.at(-1).events.every((e) => e !== null && typeof e === 'object'), `iteration ${i}: every posted event is an object`);
      }
      posted = [];
    }
    console.error(`[fuzz] telemetry queue: ${COUNT} iterations, no fault`);
  } finally {
    globalThis.fetch = realFetch;
    rmSync(queue, { force: true });
  }
});

// ── mcp-install.js readJsonSafe (existing MCP and hook configuration files) ───────────────────

const SETTINGS_SEED = JSON.stringify({ mcpServers: { icarus: { command: 'icarus', args: ['mcp', 'serve'] } }, hooks: {} });

test('an existing MCP or hook settings file is read as its JSON value, or as null, and never throws', () => {
  const file = join(home, 'settings.json');
  writeFileSync(file, SETTINGS_SEED);
  assert.deepEqual(mcpInstall.readJsonSafe(file), JSON.parse(SETTINGS_SEED), 'the seed reaches the parser');
  assert.equal(mcpInstall.readJsonSafe(join(home, 'absent.json')), null);
  fuzz('MCP and hook settings file', Buffer.from(SETTINGS_SEED), COUNT, 0xF27, (input, i) => {
    writeFileSync(file, input);
    try {
      const value = mcpInstall.readJsonSafe(file);
      if (value === null) return 'refused';
      assert.ok(typeof value === 'object' || typeof value === 'number' || typeof value === 'string' || typeof value === 'boolean', `iteration ${i}`);
      return 'accepted';
    } catch (error) {
      noFault('MCP and hook settings file', i, error);
      return 'refused';
    }
  });
  rmSync(file, { force: true });
  assert.ok(!existsSync(file));
});
