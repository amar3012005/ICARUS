// Seeded mutation fuzzing of the F11 input readers that sit outside the server: the daemon's request
// body, the OpenRouter stream, the Claude transcript, the config file and a structured save call.
// Every mutation is seeded (xorshift32), so a run repeats exactly. Each reader must return a value
// or refuse the input with its own refusal; anything else thrown, or a call over two seconds, fails.
// ICARUS_FUZZ_ITERATIONS=n multiplies every count. Counts: 2,000 per reader, as the F11 target asks.
import { test, after } from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, mkdirSync, rmSync, truncateSync, writeFileSync, appendFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { Readable } from 'node:stream';
import { createRequire } from 'node:module';

// The config file lives under ICARUS_HOME, read when cli-lib loads: set it first.
const home = mkdtempSync(join(tmpdir(), 'icarus-f11-readers-'));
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

/** A small seeded generator (xorshift32). */
function generator(seed) {
  let s = seed >>> 0 || 1;
  return () => {
    s ^= s << 13; s >>>= 0;
    s ^= s >>> 17;
    s ^= s << 5; s >>>= 0;
    return s;
  };
}

const TOKENS = ['"', '{', '}', '[', ']', ',', ':', 'null', '\\u0000', '\\', '\n', '\r\n', '0', '-1', '1e309', 'true', 'data:', '"id":"', '\u2028', '\ud800'];

/** One to four edits of `base`: bit flips, byte changes, insertions, cuts and removals. */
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

/** Runs `check` on the seed and on its mutations; counts what was accepted, refused and faulted. */
async function fuzz(name, seed, iterations, rngSeed, check) {
  const next = generator(rngSeed);
  const stats = { iterations, accepted: 0, refused: 0 };
  for (let i = 0; i < iterations; i += 1) {
    const input = i === 0 ? Buffer.from(seed) : mutate(next, seed);
    const started = Date.now();
    const outcome = await check(input, next);
    assert.ok(['accepted', 'refused'].includes(outcome), `${name}: iteration ${i} gave ${outcome}`);
    stats[outcome] += 1;
    assert.ok(Date.now() - started < 2000, `${name}: iteration ${i} took too long`);
  }
  console.error(`[fuzz] ${name}: ${stats.iterations} iterations, ${stats.accepted} accepted, ${stats.refused} refused, no fault`);
  return stats;
}

/** Only a refusal of the reader's own kind is acceptable: a status with a code, or a status 400/413. */
function isBodyRefusal(error) {
  return [400, 413].includes(error?.status) && typeof error?.message === 'string';
}

const cli = require(join(PKG, 'cli-lib.js'));
const daemon = require(join(PKG, 'daemon.js'));

// ── daemon.js readJsonBody ──────────────────────────────────────────────────────────────────

test('a daemon request body is a JSON object, or refused with 400 or 413, and nothing else', async () => {
  const seed = Buffer.from('{"operation":"recall","args":{"query":"x","topK":3},"auth":null,"source":"cli"}');
  await fuzz('daemon request body', seed, COUNT, 0xF1, async (input, next) => {
    // Some bodies arrive in pieces: the same bytes split at a seeded point, as a socket delivers them.
    const cut = input.length ? next() % input.length : 0;
    const pieces = [input.subarray(0, cut), input.subarray(cut)].filter((piece) => piece.length);
    try {
      const body = await daemon.readJsonBody(Readable.from(pieces));
      assert.ok(body && typeof body === 'object' && !Array.isArray(body), 'a body is a plain JSON object');
      return 'accepted';
    } catch (error) {
      assert.ok(isBodyRefusal(error), `daemon body threw ${error?.name}: ${error?.message}`);
      return 'refused';
    }
  });
});

test('a daemon request body over the cap is refused with 413 before it is buffered', async () => {
  const big = Buffer.concat([Buffer.from('{"operation":"x","pad":"'), Buffer.alloc(daemon.DAEMON_BODY_MAX, 0x61), Buffer.from('"}')]);
  await assert.rejects(daemon.readJsonBody(Readable.from([big])), (error) => error.status === 413);
  const empty = await daemon.readJsonBody(Readable.from([]));
  assert.deepEqual(empty, {}, 'an empty body is an empty object');
  for (const text of ['null', '[]', '5', '"s"', 'true']) {
    await assert.rejects(daemon.readJsonBody(Readable.from([Buffer.from(text)])), (error) => error.status === 400, text);
  }
});

// ── cli-lib.js consumeOpenRouterSse ─────────────────────────────────────────────────────────

const SSE_SEED = [
  'data: {"choices":[{"delta":{"content":"Hel"}}]}',
  '',
  'data: {"choices":[{"delta":{"content":[{"text":"lo"},"!"]}}]}',
  'data: {"error":{"message":"provider rate limit"}}',
  'data: [DONE]',
  '',
].join('\n');

test('an OpenRouter stream buffer yields tokens and a remainder, or a refused line, and nothing else', async () => {
  await fuzz('openrouter sse buffer', Buffer.from(SSE_SEED), COUNT, 0xF2, async (input) => {
    const tokens = [];
    const errors = [];
    const remainder = cli.consumeOpenRouterSse(input.toString('utf8'), (t) => tokens.push(t), (m) => errors.push(m));
    assert.equal(typeof remainder, 'string');
    assert.ok(remainder.length <= 4 * 1024 * 1024, 'a remainder is at most 4 MiB');
    assert.ok(!/\n/.test(remainder), 'the remainder is one unfinished line');
    for (const t of tokens) assert.equal(typeof t, 'string');
    for (const m of errors) assert.equal(typeof m, 'string');
    return remainder.length || tokens.length ? 'accepted' : 'refused';
  });
});

test('an OpenRouter stream line over 4 MiB is refused with an error, not buffered; non-text is ignored', () => {
  const huge = 'data: ' + 'a'.repeat(4 * 1024 * 1024 + 16);
  const errors = [];
  assert.equal(cli.consumeOpenRouterSse(huge, () => {}, (m) => errors.push(m)), '');
  assert.equal(errors.length, 1);
  assert.equal(cli.consumeOpenRouterSse(undefined, () => {}), '');
  assert.equal(cli.consumeOpenRouterSse(12345, () => {}), '');
});

// ── cli-lib.js parseClaudeTranscript ────────────────────────────────────────────────────────

const TRANSCRIPT_SEED = [
  JSON.stringify({ type: 'user', message: { content: 'please restore the store' } }),
  JSON.stringify({ type: 'assistant', message: { content: [{ type: 'text', text: 'Running the restore now.' }, { type: 'tool_use', name: 'Bash', input: { command: 'icarus verify' } }] } }),
  JSON.stringify({ type: 'user', message: { content: [{ type: 'tool_result', content: [{ type: 'text', text: 'verified 42 slots' }] }] } }),
  JSON.stringify({ type: 'system', message: { content: 'ignored' } }),
].join('\n') + '\n';

test('a Claude transcript parses to bounded text, or to nothing, whatever a line holds', async () => {
  const dir = mkdtempSync(join(home, 'transcript-'));
  const file = join(dir, 'transcript.jsonl');
  await fuzz('claude transcript', Buffer.from(TRANSCRIPT_SEED), COUNT, 0xF3, async (input) => {
    writeFileSync(file, input);
    const text = cli.parseClaudeTranscript(file);
    assert.equal(typeof text, 'string');
    assert.ok(text.length <= 60_000, 'the transcript text is capped at 60,000 characters');
    return text.trim() ? 'accepted' : 'refused';
  });
  // Values that are valid JSON but not objects, and a tool result with a null part, must not fault.
  writeFileSync(file, 'null\n5\n"x"\n[]\n{"type":"user","message":{"content":[null,{"type":"tool_result","content":[null,{"text":"kept"}]}]}}\n{"type":"assistant","message":{"content":[null,{"type":"text","text":7}]}}\n');
  assert.equal(cli.parseClaudeTranscript(file), '  -> kept');
  assert.equal(cli.parseClaudeTranscript(join(dir, 'missing.jsonl')), '');
});

test('a transcript over 64 MiB is read from its newest 64 MiB only', () => {
  const dir = mkdtempSync(join(home, 'tail-'));
  const file = join(dir, 'big.jsonl');
  writeFileSync(file, '');
  truncateSync(file, 65 * 1024 * 1024); // sparse zeros: lines that are not JSON, skipped
  appendFileSync(file, '\n' + JSON.stringify({ type: 'user', message: { content: 'the newest request' } }) + '\n');
  assert.equal(cli.parseClaudeTranscript(file), 'User: the newest request');
});

// ── cli-lib.js loadCfg ──────────────────────────────────────────────────────────────────────

const CFG_SEED = JSON.stringify({
  dataRoot: '/var/icarus/data', dim: 1024,
  embeddings: { model: 'baai/bge-m3', apiKey: null }, llm: { provider: 'openrouter', model: 'anthropic/claude-3.5-haiku' },
  hivemind: { connected: false },
});

test('a config file is read as an object with usable defaults, or the defaults are kept', async () => {
  const cfgPath = cli.CFG_PATH;
  mkdirSync(home, { recursive: true });
  await fuzz('config file', Buffer.from(CFG_SEED), COUNT, 0xF4, async (input) => {
    writeFileSync(cfgPath, input);
    const cfg = cli.loadCfg();
    assert.equal(typeof cfg, 'object');
    assert.ok(cfg !== null && !Array.isArray(cfg));
    assert.equal(typeof cfg.dataRoot, 'string');
    assert.ok(cfg.dataRoot.length > 0, 'a data root is a non-empty path');
    assert.ok(Number.isInteger(cfg.dim) && cfg.dim > 0 && cfg.dim <= 65536, 'the dimension is a sane integer');
    assert.equal(typeof cfg.embeddings, 'object');
    assert.equal(typeof cfg.llm, 'object');
    return 'accepted';
  });
  for (const text of ['null', '[1]', '"str"', '7', '{"dim":1e9}', '{"dim":-3,"dataRoot":5}']) {
    writeFileSync(cfgPath, text);
    const cfg = cli.loadCfg();
    assert.ok(cfg.dim > 0 && cfg.dim <= 65536 && typeof cfg.dataRoot === 'string', text);
  }
  writeFileSync(cfgPath, 'x'.repeat(1024 * 1024 + 1));
  assert.equal(cli.loadCfg().dim, 1024, 'a config over 1 MiB is refused');
  rmSync(cfgPath, { force: true });
});

// ── cli-lib.js normalizeStructuredSaveToolCall ──────────────────────────────────────────────

const SAVE_SEED = JSON.stringify({
  title: 'Deploy window', content: 'Deploys happen on Tuesdays.', tags: ['ops', 'ops', 'release'],
  memory_type: 'decision', entities: ['Ceyda', 'Ceyda', 'Staging'], relationship: 'update', related_to: 'mem-1',
});
const KNOWN = new Set(['mem-1', 'mem-2']);
const RELATIONS = ['update', 'extend', 'derive', 'contradict', 'partof', 'mentions'];
const TYPES = ['fact', 'preference', 'decision', 'goal', 'event', 'lesson'];

test('a save tool call is normalized to a bounded memory, or refused with null', async () => {
  await fuzz('structured save arguments', Buffer.from(SAVE_SEED), COUNT, 0xF5, async (input) => {
    const draft = cli.normalizeStructuredSaveToolCall(input.toString('utf8'), KNOWN);
    if (draft === null) return 'refused';
    assert.equal(typeof draft.title, 'string');
    assert.ok(draft.title.length > 0 && draft.title.length <= 160);
    assert.ok(draft.content.trim().length > 0);
    assert.ok(draft.tags.length <= 8 && new Set(draft.tags).size === draft.tags.length);
    assert.ok(draft.entities.length <= 12 && new Set(draft.entities).size === draft.entities.length);
    assert.ok(TYPES.includes(draft.memoryType));
    if (draft.relationship !== null) {
      assert.ok(RELATIONS.includes(draft.relationship), `relationship ${draft.relationship}`);
      assert.ok(KNOWN.has(draft.relatedTo));
    }
    return 'accepted';
  });
});

test('a save call names only the six relationships, and an oversize one is refused', () => {
  // Prototype names and near-misses are not relationships; a case-only change of a real one is.
  for (const word of ['constructor', '__proto__', 'toString', 'hasOwnProperty', 'valueOf', 'Update ', 'updates']) {
    const draft = cli.normalizeStructuredSaveToolCall(JSON.stringify({ title: 't', content: 'c', tags: [], relationship: word, related_to: 'mem-1' }), KNOWN);
    assert.equal(draft.relationship, null, word);
  }
  assert.equal(cli.normalizeStructuredSaveToolCall(JSON.stringify({ title: 't', content: 'c', tags: [], relationship: 'UPDATE', related_to: 'mem-1' }), KNOWN).relationship, 'update');
  assert.equal(cli.normalizeStructuredSaveToolCall(JSON.stringify({ title: 't', content: 'c' + 'x'.repeat(300 * 1024), tags: [] }), KNOWN), null);
  assert.equal(cli.normalizeStructuredSaveToolCall(undefined, KNOWN), null);
  assert.equal(cli.normalizeStructuredSaveToolCall(42, KNOWN), null);
});
