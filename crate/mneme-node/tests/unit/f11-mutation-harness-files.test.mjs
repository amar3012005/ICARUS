// Seeded mutation fuzzing (F11) of the two structured file inputs of the harness CLI, run as real
// processes: `harness-skill save-capture --file <memory.json>` and `harness-skill propose --file
// <skill.json>`. Each process must end by its own exit code (0 or 1), never by a signal, a timeout or
// a JavaScript fault. The unmutated seed must reach the parser: it is read and judged by the harness,
// so its failure, if any, is the harness's own message and not a parse or usage refusal.
// 120 spawns per input (each process loads the native addon); ICARUS_FUZZ_ITERATIONS=n multiplies it.
import { test, after } from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, mkdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { spawnSync } from 'node:child_process';

const here = dirname(fileURLToPath(import.meta.url));
const CLI = join(here, '..', '..', 'mneme-cli.js');
const root = mkdtempSync(join(tmpdir(), 'icarus-f11-harness-files-'));
after(() => rmSync(root, { recursive: true, force: true }));

const SPAWNS = Math.max(1, Number(process.env.ICARUS_FUZZ_ITERATIONS) || 1) * 120;
const JS_FAULT = /TypeError|RangeError|ERR_INVALID_ARG|Cannot read prop|is not a function|is not iterable|of (null|undefined)/;
const TOKENS = ['"', '{', '}', '[', ']', ',', ':', 'null', '\\u0000', '\\', '\n', '0', '-1', '1e309', 'true', '"content":', '"tags":', '"title":', '"id":'];

function generator(seed) {
  let s = seed >>> 0 || 1;
  return () => {
    s ^= s << 13; s >>>= 0;
    s ^= s >>> 17;
    s ^= s << 5; s >>>= 0;
    return s;
  };
}

/** One to four seeded edits of the seed text: flips, token insertions, cuts and removals. */
function mutate(next, base) {
  let out = Buffer.from(base);
  const edits = 1 + (next() % 4);
  for (let e = 0; e < edits; e += 1) {
    const at = out.length ? next() % out.length : 0;
    switch (next() % 6) {
      case 0: if (out.length) out[at] ^= 1 << (next() % 8); break;
      case 1: out = Buffer.concat([out.subarray(0, at), Buffer.from(TOKENS[next() % TOKENS.length]), out.subarray(at)]); break;
      case 2: out = out.subarray(0, at); break;
      case 3: if (out.length) { const len = 1 + (next() % (out.length - at)); out = Buffer.concat([out.subarray(0, at), out.subarray(at + len)]); } break;
      case 4: out = Buffer.concat([out, Buffer.from([0x20 + (next() % 0x5f)])]); break;
      default: break;
    }
  }
  return out;
}

function env() {
  const e = { ...process.env, ICARUS_HOME: join(root, 'home'), NO_COLOR: '1' };
  for (const key of ['OPENROUTER_API_KEY', 'ANTHROPIC_API_KEY', 'LITELLM_API_KEY', 'LITELLM_BASE_URL', 'HIVEMIND_API_KEY']) delete e[key];
  return e;
}

function runCli(args) {
  const r = spawnSync(process.execPath, [CLI, ...args], { encoding: 'utf8', timeout: 30_000, env: env(), maxBuffer: 16 * 1024 * 1024 });
  assert.equal(r.error, undefined, `spawn failed or timed out for ${args.join(' ')}: ${r.error?.message}`);
  assert.equal(r.signal, null, `killed by ${r.signal} for ${args.join(' ')}`);
  assert.doesNotMatch(r.stderr, JS_FAULT, `JavaScript fault: ${r.stderr.slice(0, 300)}`);
  return r;
}

const repo = join(root, 'repo');
mkdirSync(join(repo, 'src'), { recursive: true });
const DIGEST = 'a'.repeat(64);
const SAVE_SEED = JSON.stringify({
  title: 'Deploy window', content: 'Deploys happen on Tuesdays.', tags: ['ops', 'release'],
  source_type: 'decision', project: 'icarus',
});
const SKILL_SEED = JSON.stringify({ id: 'review', state: 'proposed', instructions: 'Use receipts.', task_types: ['test'], file_patterns: ['src/**'] });

test('a save-capture memory file reaches the harness parser and is judged there, never by a fault', () => {
  const file = join(root, 'memory.json');
  // The unmutated seed is parsed and handed to the harness, which refuses it because no such capture exists.
  writeFileSync(file, SAVE_SEED);
  const seed = runCli(['harness-skill', 'save-capture', 'CAP-0001', '--digest', DIGEST, '--file', file, '--repo', repo]);
  assert.equal(seed.status, 1, 'the seed fails inside the harness, not earlier');
  assert.doesNotMatch(seed.stderr, /usage:|Unexpected token|is not valid JSON|SyntaxError/, seed.stderr.slice(0, 300));

  const next = generator(0xE7);
  for (let i = 0; i < SPAWNS; i += 1) {
    const input = i === 0 ? Buffer.from(SAVE_SEED) : mutate(next, SAVE_SEED);
    writeFileSync(file, input);
    const r = runCli(['harness-skill', 'save-capture', 'CAP-0001', '--digest', DIGEST, '--file', file, '--repo', repo]);
    assert.ok([0, 1].includes(r.status), `save-capture exit ${r.status} at ${i}`);
  }
  console.error(`[fuzz] harness save-capture file: ${SPAWNS} process runs, no fault`);
});

test('a skill proposal file reaches the harness parser and is judged there, never by a fault', () => {
  const file = join(root, 'skill.json');
  writeFileSync(file, SKILL_SEED);
  const seed = runCli(['harness-skill', 'propose', '--file', file, '--repo', repo]);
  assert.doesNotMatch(seed.stderr, /usage:|Unexpected token|is not valid JSON|SyntaxError/, seed.stderr.slice(0, 300));
  assert.ok([0, 1].includes(seed.status), `propose seed exit ${seed.status}`);

  const next = generator(0xE8);
  for (let i = 0; i < SPAWNS; i += 1) {
    const input = i === 0 ? Buffer.from(SKILL_SEED) : mutate(next, SKILL_SEED);
    writeFileSync(file, input);
    const r = runCli(['harness-skill', 'propose', '--file', file, '--repo', repo]);
    assert.ok([0, 1].includes(r.status), `propose exit ${r.status} at ${i}`);
  }
  console.error(`[fuzz] harness propose file: ${SPAWNS} process runs, no fault`);
});
