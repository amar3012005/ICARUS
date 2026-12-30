// Seeded mutation fuzzing of every native binding that takes JSON text (F11, src/lib.rs): each is
// called with mutated JSON and must either return its JSON result or throw an ordinary error. A panic
// (a message naming one), a TypeError or RangeError from the binding, a hang, or a process fault fails
// the run. Input over the 8 MiB cap is refused with its size reason, and deep nesting is refused, never
// crashes. Counts: 2,000 for validate_agent_arguments (no repository, pure); 300 for each binding that
// reads or writes a repository (a temporary git repository per run); start_task is 150 because it may
// spawn git. ICARUS_FUZZ_ITERATIONS=n multiplies every count.
import { test, after } from 'node:test';
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdtempSync, mkdirSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { createRequire } from 'node:module';

const here = dirname(fileURLToPath(import.meta.url));
const require = createRequire(import.meta.url);
const native = require(join(here, '..', '..', 'native.js'));
const root = mkdtempSync(join(tmpdir(), 'icarus-f11-native-'));
after(() => rmSync(root, { recursive: true, force: true }));

const mult = Math.max(1, Number(process.env.ICARUS_FUZZ_ITERATIONS) || 1);
const MAX = 8 * 1024 * 1024;
const TOKENS = ['"', '{', '}', '[', ']', ',', ':', 'null', '\\u0000', '\\', '0', '-1', '1e309', 'true', '""', '{}', '[]', '\u0000'];
const FAULT = /panicked|TypeError|RangeError|stack|unreachable|overflow/i;

function generator(seed) {
  let s = seed >>> 0 || 1;
  return () => {
    s ^= s << 13; s >>>= 0;
    s ^= s >>> 17;
    s ^= s << 5; s >>>= 0;
    return s;
  };
}

/** One to four seeded edits of the seed text. */
function mutate(next, base) {
  let text = base;
  const edits = 1 + (next() % 4);
  for (let e = 0; e < edits; e += 1) {
    const at = text.length ? next() % text.length : 0;
    switch (next() % 5) {
      case 0: if (text.length) text = text.slice(0, at) + String.fromCharCode(next() % 0x7f) + text.slice(at + 1); break;
      case 1: text = text.slice(0, at) + TOKENS[next() % TOKENS.length] + text.slice(at); break;
      case 2: text = text.slice(0, at); break;
      case 3: if (text.length) { const len = 1 + (next() % (text.length - at)); text = text.slice(0, at) + text.slice(at + len); } break;
      default: text += TOKENS[next() % TOKENS.length]; break;
    }
  }
  return text;
}

/** Calls `fn` with one input and classifies the outcome: 'accepted' (a JSON result) or 'refused' (an
 * ordinary error). Anything that names a fault fails the run. */
function classify(name, fn, reasons) {
  try {
    const out = fn();
    if (out !== undefined) {
      assert.equal(typeof out, 'string', `${name} returned ${typeof out}`);
      JSON.parse(out);
    }
    return 'accepted';
  } catch (error) {
    assert.ok(error instanceof Error, `${name} threw a non-Error`);
    assert.doesNotMatch(error.message, FAULT, `${name} faulted: ${error.message.slice(0, 200)}`);
    // A refusal from the JSON reader itself is counted apart from one the harness gives after reading.
    const kind = /JSON|larger than/.test(error.message) ? 'json' : 'harness';
    reasons[kind] = (reasons[kind] || 0) + 1;
    return 'refused';
  }
}

// A git repository with the harness initialized and committed, an authority snapshot installed and a
// task started, as a managed task needs them. Returns the repository and the task id.
function repository() {
  const repo = join(root, `repo-${Math.random().toString(36).slice(2)}`);
  mkdirSync(join(repo, 'src'), { recursive: true });
  execFileSync('git', ['init', '--quiet'], { cwd: repo });
  execFileSync('git', ['-c', 'user.name=fuzz', '-c', 'user.email=fuzz@example.invalid', 'commit', '--quiet', '--allow-empty', '-m', 'init'], { cwd: repo });
  native.harnessInit(repo, []);
  execFileSync('git', ['add', '.icarus'], { cwd: repo });
  execFileSync('git', ['-c', 'user.name=fuzz', '-c', 'user.email=fuzz@example.invalid', 'commit', '--quiet', '-m', 'harness'], { cwd: repo });
  // The snapshot must name this repository's identity to install; a refused one is no failure of the fuzz.
  const identity = JSON.parse(native.harnessRepositoryIdentity(repo));
  try {
    native.harnessInstallAuthoritySnapshot(repo, JSON.stringify({ ...JSON.parse(SNAPSHOT), repo_id: identity.repo_id }));
  } catch (_) { /* the scope check refused it: the snapshot bindings are fuzzed without a cached snapshot */ }
  const task = JSON.parse(native.harnessStartTask(repo, 'fuzz objective', CONTRACT, undefined, undefined));
  return { repo, taskId: task.task_id };
}

const CONTRACT = JSON.stringify({
  allowed_paths: ['src/**'], forbidden_paths: ['secrets/**'], acceptance_criteria: [],
  risk: 'low', budgets: {}, authority: 'fuzz', external_write_policy: 'approval_required',
});
const SKILL = JSON.stringify({
  schema_version: 1, id: 'restore-the-store', state: 'proposed', triggers: ['restore'], instructions: 'Run verify.',
  allowed_tools: ['shell'], policy_requirements: [], verification_steps: ['verify'], source_tasks: ['TASK-1'],
  decision_references: [], task_types: ['ops'], file_patterns: ['src/**'], risk: 'low', owner: 'fuzz',
  version: 1, confidence: 0.5,
});
const SNAPSHOT = JSON.stringify({
  schema_version: 1, scope: { user_id: 'u', org_id: 'o', project_id: 'p' }, repo_id: 'r', revision: '1',
  issued_at: '2026-01-01T00:00:00Z', expires_at: '2027-01-01T00:00:00Z', decisions: [], approvals: [], team_skills: [], digest: 'd',
});
const DRAFT = JSON.stringify({ title: 'Restore order', content: 'Verify before restore.', tags: ['ops'], source_type: 'fact' });
const EVENT = JSON.stringify({ threadId: 'thread-1', turnId: 'turn-1' });

/** Each binding: how to call it with a JSON text, its seed, and how many inputs it gets. */
function bindings(repo, taskId) {
  return [
    { name: 'harnessValidateAgentArguments', seed: '["--model","sonnet","--print"]', n: 2_000, call: (json) => native.harnessValidateAgentArguments('claude', json) },
    { name: 'harnessBuildAuthoritySyncRequest', seed: JSON.stringify({ user_id: 'u', org_id: 'o', project_id: 'p' }), n: 300, call: (json) => native.harnessBuildAuthoritySyncRequest(repo, taskId, json) },
    { name: 'harnessInstallAuthoritySnapshot', seed: SNAPSHOT, n: 300, call: (json) => native.harnessInstallAuthoritySnapshot(repo, json) },
    { name: 'harnessInstallAuthoritySnapshotWithReplacement', seed: SNAPSHOT, n: 300, call: (json) => native.harnessInstallAuthoritySnapshotWithReplacement(repo, json, false) },
    { name: 'harnessProposeSkill', seed: SKILL, n: 300, call: (json) => native.harnessProposeSkill(repo, json) },
    { name: 'harnessStartTask', seed: CONTRACT, n: 150, call: (json) => native.harnessStartTask(repo, 'fuzz objective', json, undefined, undefined) },
    { name: 'harnessAmendTaskContract', seed: CONTRACT, n: 300, call: (json) => native.harnessAmendTaskContract(repo, taskId, json, 'fuzz', undefined) },
    { name: 'harnessCheckpointTask', seed: '{"open_risks":["none"],"next_valid_action":"continue"}', n: 300, call: (json) => native.harnessCheckpointTask(repo, taskId, 'executing', json) },
    { name: 'harnessApproveLearningCapture', seed: DRAFT, n: 300, call: (json) => native.harnessApproveLearningCapture(repo, 'CAPTURE-1', '0'.repeat(64), json) },
    { name: 'harnessRecordCodexAppServerEvent', seed: EVENT, n: 300, call: (json) => native.harnessRecordCodexAppServerEvent(repo, taskId, 'thread/started', json) },
    { name: 'harnessDecideCodexAppServerApproval', seed: EVENT, n: 300, call: (json) => native.harnessDecideCodexAppServerApproval(repo, taskId, 'item/commandExecution/requestApproval', json) },
  ];
}

test('every native binding that takes JSON text returns a result or an ordinary error, for seeded mutations', () => {
  const { repo, taskId } = repository();
  for (const binding of bindings(repo, taskId)) {
    assert.equal(typeof native[binding.name], 'function', `${binding.name} is exported`);
    const next = generator(0xF7 + binding.name.length);
    const count = binding.n * mult;
    const stats = { accepted: 0, refused: 0 };
    const reasons = {};
    // The unmutated seed reaches the binding's parser: it is never refused by the JSON reader itself.
    const seedReasons = {};
    classify(binding.name, () => binding.call(binding.seed), seedReasons);
    assert.equal(seedReasons.json ?? 0, 0, `${binding.name}: the seed was refused by the JSON reader before the binding ran`);
    for (let i = 0; i < count; i += 1) {
      const input = i === 0 ? binding.seed : mutate(next, binding.seed);
      stats[classify(binding.name, () => binding.call(input), reasons)] += 1;
    }
    console.error(`[fuzz] ${binding.name}: ${count} iterations, ${stats.accepted} accepted, ${stats.refused} refused (${JSON.stringify(reasons)}), no fault`);
  }
});

test('every native JSON binding refuses an input over 8 MiB with its size reason, before parsing it', () => {
  const { repo, taskId } = repository();
  const huge = `{"pad":"${'a'.repeat(MAX)}"}`;
  for (const binding of bindings(repo, taskId)) {
    assert.throws(() => binding.call(huge), (error) => /is larger than 8388608 bytes/.test(error.message), binding.name);
  }
});

test('deeply nested JSON is refused as an ordinary error by every native JSON binding', () => {
  const { repo, taskId } = repository();
  const deep = '['.repeat(200_000) + ']'.repeat(200_000);
  for (const binding of bindings(repo, taskId)) {
    assert.throws(() => binding.call(deep), (error) => error instanceof Error && !FAULT.test(error.message), binding.name);
  }
});
