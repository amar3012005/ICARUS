// Seeded mutation fuzzing of the CLI's stdin and file inputs, run as real processes (F11): the Claude
// hook payload read by `icarus harness hook`, the SessionEnd payload read by `icarus hook session-end`,
// and the task contract and checkpoint files read by `icarus task`. Each process must end by its own
// exit code (0, 1 or 2), never by a signal, never by a timeout, and never with a JavaScript fault
// printed (a TypeError leaking out of a payload field). Every spawn is hard-capped at 30 seconds.
// Counts: 120 spawns per input (each process loads the native addon, so the count is lower than the
// 2,000 of the in-process readers); ICARUS_FUZZ_ITERATIONS=n multiplies it.
import { test, after } from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, mkdirSync, rmSync, writeFileSync, truncateSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { spawnSync } from 'node:child_process';

const here = dirname(fileURLToPath(import.meta.url));
const CLI = join(here, '..', '..', 'mneme-cli.js');
const root = mkdtempSync(join(tmpdir(), 'icarus-f11-cli-'));
after(() => rmSync(root, { recursive: true, force: true }));

const SPAWNS = Math.max(1, Number(process.env.ICARUS_FUZZ_ITERATIONS) || 1) * 120;
const JS_FAULT = /TypeError|RangeError|ERR_INVALID_ARG|Cannot read prop|is not a function|is not iterable|of (null|undefined)/;
const TOKENS = ['"', '{', '}', '[', ']', ',', ':', 'null', '\\u0000', '\\', '\n', '0', '-1', '1e309', 'true', '"hook_event_name":', '"tool_input":', '"file_path":'];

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

/** The CLI in a clean environment: no provider key, so nothing calls out over the network. */
function env() {
  const e = { ...process.env, ICARUS_HOME: join(root, 'home'), NO_COLOR: '1' };
  for (const key of ['OPENROUTER_API_KEY', 'ANTHROPIC_API_KEY', 'LITELLM_API_KEY', 'LITELLM_BASE_URL', 'HIVEMIND_API_KEY']) delete e[key];
  return e;
}

function runCli(args, { input = '' } = {}) {
  const r = spawnSync(process.execPath, [CLI, ...args], { input, encoding: 'utf8', timeout: 30_000, env: env(), maxBuffer: 16 * 1024 * 1024 });
  assert.equal(r.error, undefined, `spawn failed or timed out for ${args.join(' ')}: ${r.error?.message}`);
  assert.equal(r.signal, null, `killed by ${r.signal} for ${args.join(' ')}`);
  assert.doesNotMatch(r.stderr, JS_FAULT, `JavaScript fault: ${r.stderr.slice(0, 300)}`);
  return r;
}

/** Runs `spawns` mutated inputs of `seed` through `check(input, status)`. */
function fuzzSpawns(name, seed, rngSeed, check) {
  const next = generator(rngSeed);
  for (let i = 0; i < SPAWNS; i += 1) {
    const input = i === 0 ? Buffer.from(seed) : mutate(next, seed);
    check(input, i);
  }
  console.error(`[fuzz] ${name}: ${SPAWNS} process runs, no fault`);
}

const repo = join(root, 'repo');
mkdirSync(join(repo, 'src'), { recursive: true });
const PRE = JSON.stringify({ hook_event_name: 'PreToolUse', tool_name: 'Edit', tool_input: { file_path: 'src/a.js' } });
const POST = JSON.stringify({ hook_event_name: 'PostToolUse', tool_name: 'Write', tool_input: { file_path: 'src/b.js' } });
const STOP = JSON.stringify({ hook_event_name: 'Stop', session_id: 's1' });

test('a Claude hook payload on stdin is judged by its exit code, never by a fault', () => {
  // The unmutated payloads reach the hook parser: none is refused as invalid JSON before the hook decides.
  for (const [event, seed] of [['pre-tool', PRE], ['post-tool', POST], ['stop', STOP]]) {
    const seedRun = runCli(['harness', 'hook', '--task', 'TASK-1', '--event', event, '--repo', repo], { input: seed });
    assert.doesNotMatch(seedRun.stderr, /invalid Claude hook JSON/, `${event} seed was refused before the parser`);
  }
  fuzzSpawns('harness hook pre-tool stdin', PRE, 0xE1, (input) => {
    const r = runCli(['harness', 'hook', '--task', 'TASK-1', '--event', 'pre-tool', '--repo', repo], { input });
    assert.ok([0, 2].includes(r.status), `pre-tool exit ${r.status}`);
  });
  fuzzSpawns('harness hook post-tool stdin', POST, 0xE2, (input) => {
    const r = runCli(['harness', 'hook', '--task', 'TASK-1', '--event', 'post-tool', '--repo', repo], { input });
    assert.ok([0, 1].includes(r.status), `post-tool exit ${r.status}`);
  });
  fuzzSpawns('harness hook stop stdin', STOP, 0xE3, (input) => {
    const r = runCli(['harness', 'hook', '--task', 'TASK-1', '--event', 'stop', '--repo', repo], { input });
    assert.ok([0, 1].includes(r.status), `stop exit ${r.status}`);
  });
});

test('a SessionEnd payload on stdin always exits 0, as the hook promises', () => {
  const transcript = join(root, 'transcript.jsonl');
  writeFileSync(transcript, '{"type":"user","message":{"content":"hi"}}\n');
  const seed = JSON.stringify({ session_id: 's1', transcript_path: transcript, cwd: join(root, 'proj'), hook_event_name: 'SessionEnd' });
  // The unmutated payload reaches the SessionEnd parser: it is not refused as having no valid JSON.
  assert.doesNotMatch(runCli(['hook', 'session-end'], { input: seed }).stderr, /no valid JSON/, 'the seed was refused before the parser');
  fuzzSpawns('hook session-end stdin', seed, 0xE4, (input) => {
    const r = runCli(['hook', 'session-end'], { input });
    assert.equal(r.status, 0, `session-end exited ${r.status}: ${r.stderr.slice(0, 200)}`);
  });
});

test('a task contract or checkpoint file is read as a JSON object, or refused with its reason', () => {
  const contract = JSON.stringify({
    allowed_paths: ['src/**'], forbidden_paths: [], acceptance_criteria: [], risk: 'low', budgets: {},
    authority: 'fuzz', external_write_policy: 'approval_required',
  });
  const file = join(root, 'contract.json');
  // The unmutated contract reaches the task parser: it is not refused for its size or as unreadable.
  writeFileSync(file, contract);
  // The harness of the repository is initialised once, as a user does before a task starts.
  runCli(['harness', 'init', '--agent', 'claude', '--repo', repo]);
  const seedRun = runCli(['task', 'start', '--objective', 'fuzz', '--contract', file, '--repo', repo]);
  assert.doesNotMatch(seedRun.stderr, /larger than|not valid JSON|is not a JSON object/, 'the contract seed was refused before the parser');
  // The task the seed started: a checkpoint needs its ID (TASK- and twelve uppercase letters or digits).
  const taskId = /TASK-[A-Z0-9]{12}/.exec(`${seedRun.stdout}\n${seedRun.stderr}`)?.[0];
  assert.ok(taskId, `the contract seed started a task: exit ${seedRun.status}: ${seedRun.stderr.slice(0, 200)}`);
  fuzzSpawns('task start contract file', contract, 0xE5, (input) => {
    writeFileSync(file, input);
    const r = runCli(['task', 'start', '--objective', 'fuzz', '--contract', file, '--repo', repo]);
    assert.ok([0, 1].includes(r.status), `task start exit ${r.status}`);
  });
  const checkpoint = JSON.stringify({ open_risks: ['none'], next_valid_action: 'continue' });
  const cpFile = join(root, 'checkpoint.json');
  // The unmutated checkpoint reaches the parser: it is not refused as unreadable, oversize or not JSON.
  writeFileSync(cpFile, checkpoint);
  const seedCheckpoint = runCli(['task', 'checkpoint', taskId, '--phase', 'executing', '--input', cpFile, '--repo', repo]);
  assert.doesNotMatch(seedCheckpoint.stderr, /cannot read checkpoint input|is larger than|not valid JSON|not a JSON object/, 'the checkpoint seed was refused before the parser');
  assert.equal(seedCheckpoint.status, 0, `the checkpoint seed is accepted: exit ${seedCheckpoint.status}: ${seedCheckpoint.stderr.slice(0, 200)}`);
  fuzzSpawns('task checkpoint input file', checkpoint, 0xE6, (input) => {
    writeFileSync(cpFile, input);
    const r = runCli(['task', 'checkpoint', taskId, '--phase', 'executing', '--input', cpFile, '--repo', repo]);
    assert.ok([0, 1].includes(r.status), `task checkpoint exit ${r.status}`);
  });
});

test('stdin and files over 4 MiB are refused before they are read into memory', () => {
  const huge = Buffer.concat([Buffer.from('{"hook_event_name":"PreToolUse","pad":"'), Buffer.alloc(4 * 1024 * 1024, 0x61), Buffer.from('"}')]);
  const pre = runCli(['harness', 'hook', '--task', 'TASK-1', '--event', 'pre-tool', '--repo', repo], { input: huge });
  assert.equal(pre.status, 2);
  assert.match(pre.stderr, /invalid Claude hook JSON \(stdin is larger than/);
  const end = runCli(['hook', 'session-end'], { input: huge });
  assert.equal(end.status, 0);
  const file = join(root, 'big-contract.json');
  writeFileSync(file, '');
  truncateSync(file, 5 * 1024 * 1024);
  const started = runCli(['task', 'start', '--objective', 'big', '--contract', file, '--repo', repo]);
  assert.equal(started.status, 1);
  assert.match(started.stderr, /task contract is larger than/);
});

test('a hook payload that is valid JSON but not an object is refused, not dereferenced', () => {
  for (const text of ['null', '5', '"Stop"', '[]', 'true']) {
    const pre = runCli(['harness', 'hook', '--task', 'TASK-1', '--event', 'pre-tool', '--repo', repo], { input: text });
    assert.equal(pre.status, 2, text);
    assert.match(pre.stderr, /invalid Claude hook JSON/, text);
    const end = runCli(['hook', 'session-end'], { input: text });
    assert.equal(end.status, 0, text);
    assert.match(end.stderr, /no valid JSON/, text);
  }
});
