#!/usr/bin/env node
'use strict';
// icarus CLI — ingest folders, recall, compact, status, connect HIVEMIND, MCP server.
// (Filename/dir stay "mneme" — the internal engine/crate name — but every string a user sees
// says "icarus", matching the CLI binary install.sh actually installs.)
// Zero npm deps beyond the native addon (and @modelcontextprotocol/sdk for `mcp-serve` only);
// embeddings via OpenRouter's baai/bge-m3 by default (any OpenAI-compatible /embeddings endpoint works).
//
// Shared config/embed/ingest/recall logic lives in cli-lib.js — mcp-serve.js requires the SAME
// module, so the CLI and the MCP server can never silently drift onto two different behaviors.
const fs = require('fs');
const os = require('os');
const path = require('path');
const readline = require('readline');
const { spawn, spawnSync } = require('child_process');
// Lazy: `mcp install`/`status`/`connect` never touch a shard, so they must not be forced to
// load the native addon just because this file was required.
function getMnemeStore() { return require('./index.js').MnemeStore; }
const {
  HOME, CFG_PATH, loadCfg, saveCfg, statusReport, ingestDir, recallQuery, embeddingsConfigured,
  llmConfigured, skillSave, skillList, parseClaudeTranscript,
  setAuditSource,
  hivemindConfigured, hivemindIngestDir, formatHivemindProgress, attemptHivemindOAuth,
  DEFAULT_HIVEMIND_AUTH_URL, DEFAULT_HIVEMIND_API_URL,
  ICARUS_VERSION, checkForUpdate, performSelfUpdate, noIngestableFilesReason, HIVEMIND_INGESTABLE_EXTS, pickFolderNative,
  hivemindSaveMemory, saveLocalMemory, saveIntelligentMemory, saveStructuredMemory,
} = require('./cli-lib.js');
const keys = require('./keys.js');
const { callMemory, callOnDisk } = require('./daemon-client.js');
const telemetry = require('./telemetry.js');
const { c, glyphs, heading, ok, err, bullet, rule, spinnerFrame, colorizeHelp } = require('./theme.js');

const warn = (text) => `${c.command('!')} ${text}`;

// Flags that are pure on/off switches (no value token follows) — everything else keeps the
// original "consume the next token as this flag's value" behavior unchanged, so `--k 5`,
// `--org acme`, `--seed 7` etc. are byte-identical to before this set existed. A heuristic
// ("no value follows -> must be boolean") was tried and rejected: it would silently turn a
// user mistyping `--k` with no value into `Number(true) === 1` instead of the intended
// fallback default — a worse failure than the boolean-flag bug it would have fixed.
const BOOLEAN_FLAGS = new Set(['pq', 'disable', 'yes', 'local', 'force', 'oauth-only', 'logout', 'no-mirror', 'keep-cloud', 'full', 'dry-run', 'check', 'acknowledge-dirty-current', 'codex-app-server', 'redact', 'plaintext', 'remote', 'accept-revision', 'harness', 'global', 'no-start']);

function parseFlags(args) {
  const out = { _: [] };
  for (let i = 0; i < args.length; i++) {
    if (args[i] === '--') {
      out.agentArgs = args.slice(i + 1);
      break;
    }
    if (args[i].startsWith('--')) {
      const name = args[i].slice(2);
      if (BOOLEAN_FLAGS.has(name)) {
        out[name] = true;
      } else {
        out[name] = args[++i];
      }
    } else {
      out._.push(args[i]);
    }
  }
  return out;
}

// "ICARUS v3" routing: a HIVEMIND-connected workspace (icarus connect) sends ingest through
// HIVEMIND's real hosted API instead of the local v2 engine — automatic, no separate command,
// per the explicit design choice for this feature. `--local` is the escape hatch for anyone who
// wants the local engine even with HIVEMIND connected (e.g. testing, or content that should
// stay off a shared server). `--force` matches the real FE's own `force` field (bypass the
// same-checksum dedup gate). Connected ingest defaults to `ingestMode=evidence`; pass --full to
// request the server's more expensive evidence + memory/entity generation mode.
//
// Default behavior when HIVEMIND-routed: the server does the chunking/OCR/extraction (real work
// ICARUS's local engine can't do for pdf/docx/images), then the resulting segment TEXT is pulled
// back and re-embedded + stored in the LOCAL .amr shard too (see mirrorHivemindDocumentLocally's
// doc comment in cli-lib.js for the one real limitation: the server never exposes its own
// embedding vectors over HTTP, so this is cloud-chunking + local-embedding, not cloud-embedding —
// confirmed by reading the real server code, not assumed). `--no-mirror` skips this and leaves
// the data purely server-side, matching the old behavior.
async function cmdIngest(flags, cfg) {
  let dir = flags._[0];
  const org = flags.org || 'default';
  if (!dir) {
    console.log(c.dim('no path given — opening the native folder picker...'));
    dir = await pickFolderNative(`icarus: select a folder to ingest into org "${org}"`);
    if (!dir) throw new Error('no file or folder selected — usage: icarus ingest <dir|file> --org <name> [--local] [--force] [--no-mirror]');
    console.log(ok(`selected ${c.path(dir)}`));
  }
  const viaHivemind = hivemindConfigured(cfg) && !flags.local;
  const skipReason = noIngestableFilesReason(dir, viaHivemind ? HIVEMIND_INGESTABLE_EXTS : undefined);
  if (skipReason) return console.log(err(skipReason));
  if (viaHivemind) {
    const ingestMode = flags.full ? 'both' : 'evidence';
    console.log(bullet(c.system(`ingesting into HIVEMIND workspace, org tag "${c.path(`icarus-org:${org}`)}"${flags['no-mirror'] ? '' : c.dim(' (mirroring segments into the local shard too)')}`)));
    console.log(c.dim(`  mode: ${ingestMode === 'evidence' ? 'evidence only (fast)' : 'both (memory/entity generation)'}`));
    let tick = 0;
    const result = await callMemory('ingest_hivemind', { dir, org, options: { force: !!flags.force, mirrorLocal: !flags['no-mirror'], purgeCloud: !flags['keep-cloud'], ingestMode } }, cfg);
    const notes = [];
    if (result.duplicates) notes.push(`${result.duplicates} already in your knowledge base`);
    if (result.unavailableDuplicates) notes.push(`${result.unavailableDuplicates} duplicate document(s) unavailable to mirror — server repair required`);
    if (result.pending) notes.push(`${result.pending} still processing (check icarus status/HIVEMIND later)`);
    if (result.failed) notes.push(`${result.failed} failed — see the errors printed above`);
    if (result.mirrored) notes.push(`${result.mirrored} segments mirrored into ${c.path(org)}'s local shard`);
    if (result.remoteSegments) notes.push(`${result.remoteSegments} new server segments`);
    if (result.purged) notes.push(`${result.purged} cloud document(s) deleted after mirroring — HIVEMIND used as extraction pipeline only`);
    if (result.skippedImages) notes.push(`${result.skippedImages} image(s) skipped — HIVEMIND doesn't create a fetchable document for images`);
    const outcome = ingestMode === 'evidence' ? `${result.chunks} local evidence segments` : `${result.live} memories, ${result.chunks} segments`;
    const action = result.unavailableDuplicates ? `HIVEMIND ingest incomplete: ${result.files} files checked` : result.duplicates === result.files ? `checked ${result.files} existing files` : `HIVEMIND ingested ${result.files} files`;
    console.log(`\n${ok(`${action} → ${outcome} (mode=${result.mode})`)}${notes.length ? c.dim(` — ${notes.join(', ')}`) : ''}`);
    return;
  }
  if (!embeddingsConfigured(cfg)) {
    console.log(c.dim('no embedding provider configured — ingesting lexical-only (BM25, no semantic recall).'));
    console.log(c.dim(`run ${c.command('icarus connect-embeddings')} to add one, then re-ingest for vector recall.\n`));
  }
  console.log(bullet(c.system(`ingesting into org "${c.path(org)}"`)));
  let tick = 0;
  const result = await callMemory('ingest', { dir, org }, cfg);
  console.log(`\n${ok(`ingested ${c.bold(result.chunks)} chunks from ${result.files} files into ${c.path(org)} (${result.live} live, mode=${result.mode})`)}`);
}

function normalizeClaudeHookPath(repo, rawPath) {
  const root = fs.realpathSync(repo);
  let candidate = path.resolve(root, String(rawPath || ''));
  // Resolve the nearest existing ancestor. This catches both a target symlink and a symlinked
  // parent before Claude's Write/Edit tool can follow it outside the workspace.
  let existing = candidate;
  const missing = [];
  while (!fs.existsSync(existing)) {
    const parent = path.dirname(existing);
    if (parent === existing) throw new Error('file path has no existing workspace ancestor');
    missing.unshift(path.basename(existing));
    existing = parent;
  }
  const resolvedExisting = fs.realpathSync(existing);
  if (resolvedExisting !== root && !resolvedExisting.startsWith(`${root}${path.sep}`)) throw new Error('file path resolves outside the managed workspace');
  // macOS commonly exposes the same filesystem as both /tmp and /private/tmp. Rebuild the
  // candidate from the canonical ancestor before comparing paths, while retaining the symlink
  // rejection above for existing targets and parent directories.
  candidate = path.join(resolvedExisting, ...missing);
  const relative = path.relative(root, candidate);
  if (!relative || relative === '..' || relative.startsWith(`..${path.sep}`) || path.isAbsolute(relative)) throw new Error('file path escapes the managed workspace');
  return relative.split(path.sep).join('/');
}

// A JSON file or stdin the CLI reads (a task contract, a checkpoint, a hook payload) is capped at 4 MiB:
// a larger one is refused before it is read into memory.
const JSON_INPUT_MAX = 4 * 1024 * 1024;

/** Stdin read up to JSON_INPUT_MAX bytes; a longer stream is refused. */
function readStdinBounded() {
  const chunks = [];
  const chunk = Buffer.alloc(64 * 1024);
  let size = 0;
  for (;;) {
    let read;
    try {
      read = fs.readSync(0, chunk, 0, chunk.length, null);
    } catch (error) {
      if (error.code === 'EAGAIN') { Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 5); continue; }
      if (error.code === 'EOF') break;
      throw error;
    }
    if (read === 0) break;
    size += read;
    if (size > JSON_INPUT_MAX) throw new Error(`stdin is larger than ${JSON_INPUT_MAX} bytes`);
    chunks.push(Buffer.from(chunk.subarray(0, read)));
  }
  return Buffer.concat(chunks).toString('utf8');
}

/** A JSON object read from a file of at most JSON_INPUT_MAX bytes; anything else throws with its reason. */
function readJsonFile(file, label) {
  if (fs.statSync(file).size > JSON_INPUT_MAX) throw new Error(`${label} is larger than ${JSON_INPUT_MAX} bytes`);
  return JSON.parse(fs.readFileSync(file, 'utf8'));
}

/** The JSON object of a hook payload: anything else (null, a number, an array) is refused. */
function parseHookPayload(text) {
  const value = JSON.parse(text);
  if (!value || typeof value !== 'object' || Array.isArray(value)) throw new Error('hook payload must be a JSON object');
  return value;
}

async function cmdHarness(flags, cfg) {
  const subcommand = flags._[0];
  if (subcommand === 'hook') {
    const taskId = flags.task;
    const event = flags.event;
    if (!taskId || !['pre-tool', 'post-tool', 'stop'].includes(event)) throw new Error('usage: icarus harness hook --task <TASK-ID> --event <pre-tool|post-tool|stop> [--repo <dir>]');
    let input;
    try { input = parseHookPayload(readStdinBounded()); } catch (error) {
      console.error(`ICARUS hook error: invalid Claude hook JSON (${error.message})`);
      process.exitCode = event === 'pre-tool' ? 2 : 1;
      return;
    }
    const repo = flags.repo || process.cwd();
    const harness = require('./harness.js');
    if (event === 'stop') {
      if (!['Stop', 'stop'].includes(input.hook_event_name)) {
        // Claude Code treats ordinary non-zero hook exits as non-blocking for many events.
        // Return the documented Stop decision instead, so malformed hook input fails closed.
        process.stdout.write(`${JSON.stringify({ decision: 'block', reason: 'ICARUS rejected an invalid Claude Stop hook payload.' })}\n`);
        return;
      }
      try {
        harness.recordAdapterLifecycle(repo, taskId, 'adapter_stop_observed');
        const task = harness.taskStatus(repo, taskId);
        if (task.status !== 'verifying') {
          process.stdout.write(`${JSON.stringify({
            decision: 'block',
            reason: `ICARUS task ${taskId} is still ${task.status}. Call icarus_task_handoff after checkpointing; verification and seal remain separate.`,
          })}\n`);
        }
      } catch (error) {
        process.stdout.write(`${JSON.stringify({ decision: 'block', reason: `ICARUS could not record this Stop boundary: ${error.message}` })}\n`);
      }
      return;
    }
    const expectedEvent = event === 'pre-tool' ? ['PreToolUse', 'pre_tool'] : ['PostToolUse', 'post_tool'];
    // Claude Code's documented tool hook payload uses an absolute `file_path` for Edit/Write.
    // Treat malformed, unknown, or symlink-escaping paths as a pre-action denial; after a tool
    // has already run, report capture failure without pretending it can undo the operation.
    if (!expectedEvent.includes(input.hook_event_name) || !['Edit', 'Write'].includes(input.tool_name)) {
      console.error(`ICARUS ${event === 'pre-tool' ? 'denied' : 'hook error'}: only Claude Edit/Write ${event === 'pre-tool' ? 'PreToolUse' : 'PostToolUse'} events are supported`);
      process.exitCode = event === 'pre-tool' ? 2 : 1;
      return;
    }
    try {
      const relative = normalizeClaudeHookPath(repo, input.tool_input && input.tool_input.file_path);
      if (event === 'pre-tool') {
        const decision = harness.authorizeAdapterWrite(repo, taskId, 'claude', input.tool_name, relative);
        if (!decision.allowed) throw new Error(decision.reason);
      } else {
        harness.recordAdapterPostAction(repo, taskId, 'claude', input.tool_name, relative);
      }
    } catch (error) {
      console.error(`ICARUS ${event === 'pre-tool' ? 'denied' : 'hook error'}: ${error.message}`);
      process.exitCode = event === 'pre-tool' ? 2 : 1;
    }
    return;
  }
  if (subcommand !== 'init') throw new Error('usage: icarus harness init [--agent claude|codex|cursor|grok|all] [--repo <dir>]');
  const requested = flags.agent === 'all'
    ? ['claude', 'codex', 'cursor', 'grok']
    : (flags.agent ? flags.agent.split(',').map((agent) => agent.trim()).filter(Boolean) : []);
  const result = require('./harness.js').initHarness(flags.repo || process.cwd(), { agents: requested });
  if (result.created) {
    console.log(ok(`initialized ICARUS Harness (${result.manifest.repo_id})`));
    console.log(c.dim(`  tracked contract: .icarus/manifest.yaml  ·  runtime: .icarus/runtime/`));
    if (result.graph_migrated) console.log(c.dim('  copied existing .icarus-graph/graph.db into the runtime graph store (legacy graph retained)'));
  } else {
    console.log(ok(`ICARUS Harness already initialized (${result.manifest.repo_id})`));
  }
  // Count successful opt-in Harness use even when init is idempotent. The collector deduplicates
  // installations for adoption metrics while retaining the aggregate number of init attempts.
  telemetry.record(HOME, cfg, 'harness_initialized', { agent: flags.agent || 'other', version: ICARUS_VERSION });
}

const MIGRATE_USAGE = 'usage: icarus migrate store --org <name> [--dry-run] [--adopt <all|superseded|slot,slot,…>] [--old-key <ml-dsa-pk file>]\n       icarus migrate restore <backup file> --into <empty folder>';

function parseAdopt(value) {
  if (value === undefined) return {};
  if (value === 'all') return { all: true };
  if (value === 'superseded') return { superseded: true };
  const parts = String(value).split(',').map((part) => part.trim()).filter(Boolean);
  if (!parts.length || !parts.every((part) => /^\d+$/.test(part))) throw new Error(MIGRATE_USAGE);
  return { slots: parts.map(Number) };
}

function slotList(slots) {
  return slots.length > 20 ? `${slots.slice(0, 20).join(', ')}, … (${slots.length})` : slots.join(', ');
}

/** `icarus migrate restore`: the plain store a migration's backup holds, written back. */
function cmdMigrateRestore(flags, cfg) {
  const backup = flags._[1];
  if (!backup || !flags.into) throw new Error(MIGRATE_USAGE);
  const { tenant, into } = require('./cli-lib.js').restoreStore(cfg, path.resolve(backup), path.resolve(flags.into));
  console.log(ok(`restored store "${tenant}" into ${c.path(path.join(into, tenant))}`));
  console.log(c.dim('  It is not encrypted. To use it, migrate it again.'));
}

/** `icarus migrate store`: encrypt a store and sign what it holds. Only a record whose signature
 * verifies is signed; the others are listed and stay held back until a person adopts them. */
async function cmdMigrateStore(flags, cfg) {
  const org = flags.org || 'default';
  if ('adopt' in flags && flags.adopt === undefined) throw new Error(MIGRATE_USAGE);
  if ('old-key' in flags && flags['old-key'] === undefined) throw new Error(MIGRATE_USAGE);
  const dryRun = !!flags['dry-run'];
  const { pending, legacy, report, heldBack } = await callOnDisk('migrate_store', {
    org,
    options: {
      dryRun,
      adopt: parseAdopt(flags.adopt),
      oldKeyFiles: flags['old-key'] ? [path.resolve(flags['old-key'])] : [],
    },
  }, cfg);
  const will = dryRun ? 'would be ' : '';
  console.log(`\n${heading(dryRun ? 'Migration plan (nothing was written)' : 'Migration')} ${c.dim(`store "${org}"${pending ? '' : ', already encrypted'}`)}\n`);
  console.log(`  ${report.verified} records ${will}signed: their signature verified.`);
  if (report.deleted) console.log(`  ${report.deleted} deletions ${will}signed.`);
  if (report.already) console.log(`  ${report.already} slots were signed before.`);
  if (report.adopted.length) console.log(`  ${report.adopted.length} records ${will}adopted and marked as adopted: slots ${slotList(report.adopted)}.`);
  const left = report.unsigned.length + report.invalid.length + report.superseded.length;
  for (const failure of report.unreadable) console.log(err(`slot ${failure.slotId} cannot be read: ${failure.reason}`));
  if (left) {
    console.log(`\n  ${c.bold(left)} records ${will}left unsigned and held back from recall and reading:`);
    // Quoted, so that text from the store cannot drive the terminal.
    // Old signatures count only during the migration, so afterwards there is no reason to give.
    for (const row of heldBack) console.log(`    slot ${row.slot}  ${pending ? row.reason : 'not signed'}  ${c.dim(JSON.stringify(row.text))}`);
    if (left > heldBack.length) console.log(c.dim(`    … and ${left - heldBack.length} more.`));
    console.log(c.dim(`\n  0.1.x signed a record's text only, never its vector, layer or links. Adopt a record when you know it is yours:`));
    console.log(c.dim(`    icarus migrate store --org ${org} --adopt <slot,slot|superseded|all>`));
  } else if (!report.unreadable.length) {
    console.log(ok(dryRun ? 'every record can be signed.' : 'every record is signed.'));
  }
  if (report.backup) console.log(`\n  Encrypted. The store as it was is kept, encrypted, in:\n    ${c.path(report.backup)}`);
  if (report.gitRepository) {
    console.log(warn(`this store lies in the git repository ${report.gitRepository}. Whatever of it was committed while it was not encrypted stays readable in the history.`));
  }
  if (dryRun) console.log(c.dim(`\n  Run again without --dry-run to ${pending ? 'encrypt and sign' : 'sign'}.`));
  else if (pending) console.log(c.dim(`\n  Check it with: icarus verify --org ${org}`));
}

function cmdMigrate(flags) {
  const requested = flags.agent === 'all'
    ? ['claude', 'codex', 'cursor', 'grok']
    : (flags.agent ? flags.agent.split(',').map((agent) => agent.trim()).filter(Boolean) : []);
  const result = require('./harness.js').migrateHarness(flags.repo || process.cwd(), {
    dryRun: !!flags['dry-run'], agents: requested,
  });
  console.log(`\n${heading('ICARUS Harness migration')}\n`);
  if (!result.needed) {
    console.log(ok('no harness migration is required.'));
    return;
  }
  for (const action of result.actions) console.log(`  ${c.command(result.dry_run ? '•' : '✓')} ${action}`);
  if (result.dry_run) {
    console.log(c.dim('\n  dry run only — no files were created, moved, or rewritten. Re-run without --dry-run to apply.'));
  } else {
    console.log(ok('\n  migration applied. Legacy graph data was retained; .amr shards were not touched.'));
  }
}

function cmdDoctor(flags) {
  const report = require('./harness.js').doctor(flags.repo || process.cwd());
  console.log(`\n${heading('ICARUS Harness doctor')}\n`);
  for (const check of report.checks) {
    const marker = check.status === 'pass' ? c.success('✓') : check.status === 'warn' ? c.command('!') : c.error('✗');
    console.log(`  ${marker} ${c.bold(check.id.padEnd(18))} ${check.detail}`);
  }
  if (!report.healthy) throw new Error(`harness doctor found ${report.issues.length} blocking issue(s)`);
}

function cmdPolicy(flags) {
  const subcommand = flags._[0];
  if (!['check', 'explain'].includes(subcommand)) throw new Error('usage: icarus policy <check|explain> [<DENIAL-ID>] [--repo <dir>]');
  if (subcommand === 'explain') {
    const denialId = flags._[1];
    if (!denialId) throw new Error('usage: icarus policy explain <DENIAL-ID> [--repo <dir>]');
    const denial = require('./harness.js').policyExplain(flags.repo || process.cwd(), denialId);
    console.log(`\n${heading(`ICARUS policy denial · ${denial.denial_id}`)}\n`);
    console.log(`  ${c.error('✗')} ${c.bold('denied'.padEnd(18))}${denial.reason}`);
    console.log(`  ${c.dim('task'.padEnd(20))}${denial.task_id} · ${denial.execution_id}`);
    console.log(`  ${c.dim('boundary'.padEnd(20))}${denial.agent} ${denial.tool_name} ${denial.path}`);
    console.log(`  ${c.dim('audit event'.padEnd(20))}${denial.event_sequence}`);
    return;
  }
  const policy = require('./harness.js').policyCheck(flags.repo || process.cwd());
  console.log(`\n${heading('ICARUS Harness policy')}\n`);
  console.log(`  ${c.success('✓')} ${c.bold('validated'.padEnd(18))} policy v${policy.policy_version}`);
  console.log(`  ${c.dim('external writes'.padEnd(20))}${policy.external_writes}`);
  console.log(`  ${c.dim('network'.padEnd(20))}${policy.network}`);
  console.log(`  ${c.dim('learning'.padEnd(20))}${policy.learning}`);
}

// Task lifecycle is deliberately a presentation layer over the native Rust harness. Contracts
// are explicit files, never ad-hoc model output hidden in a command invocation.
function cmdTask(flags) {
  const [subcommand, taskId, target] = flags._;
  const repo = flags.repo || process.cwd();
  const harness = require('./harness.js');
  if (subcommand === 'start') {
    const objective = flags.objective || taskId;
    if (!objective || !flags.contract) throw new Error('usage: icarus task start --objective <text> --contract <contract.json> [--worktree <path> --branch <name>] [--repo <dir>]');
    let contract;
    try { contract = readJsonFile(flags.contract, 'task contract'); } catch (error) { throw new Error(`cannot read task contract ${flags.contract}: ${error.message}`); }
    const task = harness.startTask(repo, { objective, contract, worktree: flags.worktree, branch: flags.branch });
    console.log(ok(`started ${c.path(task.task_id)} · ${task.status} · contract v${task.contract_version}${task.workspace ? ` · ${task.workspace.worktree_id}` : ''}`));
    return;
  }
  if (subcommand === 'dogfood') {
    const action = taskId || 'status';
    if (!['start', 'status', 'attest'].includes(action)) {
      throw new Error('usage: icarus task dogfood <start|status|attest> [--release <version>] [--approval <id> --approver <name>] [--repo <dir>]');
    }
    if (action === 'start') {
      if (!flags.release) throw new Error('usage: icarus task dogfood start --release <version> [--repo <dir>]');
      const window = harness.startReleaseCandidateDogfood(repo, flags.release);
      console.log(ok(`release-candidate dogfood started for ${c.path(window.release_id)} at ${window.started_at}`));
      console.log(c.dim('  ICARUS will require 30 full days, 100 managed task starts, a valid event chain, and an owner incident attestation.'));
      return;
    }
    if (action === 'attest') {
      if (!flags.approval || !flags.approver) throw new Error('usage: icarus task dogfood attest --approval <id> --approver <name> [--repo <dir>]');
      const window = harness.attestReleaseCandidateDogfood(repo, flags.approval, flags.approver);
      console.log(ok(`dogfood completion attested by ${window.completion_attestation.approver} (${window.completion_attestation.approval_id})`));
      return;
    }
    const report = harness.releaseCandidateDogfoodReport(repo);
    console.log(`\n${heading(`release-candidate dogfood · ${report.release_id}`)}\n`);
    console.log(`  ${c.dim('window'.padEnd(20))}${report.started_at} · ${report.elapsed_days}/30 full days`);
    console.log(`  ${c.dim('managed tasks'.padEnd(20))}${report.managed_task_count}/100 · sealed ${report.sealed_task_count}`);
    console.log(`  ${c.dim('task outcomes'.padEnd(20))}blocked ${report.blocked_task_ids.length} · failed ${report.failed_task_ids.length}`);
    console.log(`  ${c.dim('incident attestation'.padEnd(20))}${report.completion_attestation ? `${report.completion_attestation.approver} · ${report.completion_attestation.approval_id}` : 'pending'}`);
    if (report.ready) console.log(`\n  ${ok('Phase 9 dogfood evidence gate is complete.')}`);
    else {
      console.log(`\n  ${c.command('not ready')}`);
      for (const blocker of report.blockers) console.log(c.dim(`  · ${blocker}`));
    }
    return;
  }
  // The documented harness interface accepts `--task <id>` for task-scoped operations. Keep
  // the original positional spelling too, because scripts and earlier previews already use it.
  // Resolve it here, after `dogfood` consumes its own positional action, so a flag can never be
  // mistaken for a dogfood subcommand or an objective fallback for `task start`.
  const resolvedTaskId = taskId || flags.task;
  if (!resolvedTaskId) throw new Error('usage: icarus task <status|resume|transition|doctor|reconcile|authorize> <TASK-ID> [state] [--task <TASK-ID>] [--repo <dir>]');
  if (subcommand === 'doctor') {
    const report = harness.doctorTask(repo, resolvedTaskId, flags.worktree, flags.branch);
    console.log(`\n${heading(`ICARUS task doctor · ${report.task_id}`)}\n`);
    console.log(c.dim(`  status ${report.status}${report.workspace ? ` · ${report.workspace.path}` : ''}\n`));
    for (const check of report.checks) {
      const marker = check.status === 'pass' ? c.success('✓') : check.status === 'warn' ? c.command('!') : c.error('✗');
      console.log(`  ${marker} ${c.bold(check.id.padEnd(18))} ${check.detail}`);
    }
    if (report.repairs && report.repairs.length) {
      console.log(`\n  ${c.command('safe repairs')}`);
      for (const repair of report.repairs) console.log(c.dim(`  · ${repair}`));
    }
    if (!report.healthy) throw new Error(`task doctor found ${report.issues.length} blocking issue(s)`);
    return;
  }
  if (subcommand === 'status') {
    const task = harness.taskStatus(repo, resolvedTaskId);
    console.log(`${c.bold(task.task_id)}  ${c.system(task.status)}  contract v${task.contract_version}`);
    console.log(c.dim(`  execution: ${task.execution_id}${task.previous_execution_id ? `  resumed from: ${task.previous_execution_id}` : ''}`));
    console.log(c.dim(`  objective: ${task.objective}`));
    return;
  }
  if (subcommand === 'resume') {
    const task = harness.resumeTask(repo, resolvedTaskId);
    console.log(ok(`resumed ${c.path(task.task_id)} as ${task.execution_id} · ${task.status}`));
    return;
  }
  if (subcommand === 'transition') {
    if (!target) throw new Error('usage: icarus task transition <TASK-ID> <state> [--repo <dir>]');
    const task = harness.transitionTask(repo, resolvedTaskId, target);
    console.log(ok(`${c.path(task.task_id)} → ${task.status}`));
    return;
  }
  if (subcommand === 'reconcile') {
    const result = harness.reconcileRun(repo, resolvedTaskId);
    if (result.reconciled) console.log(ok(`${c.path(resolvedTaskId)} reconciled ${result.changed_files.length} file(s) from the isolated worktree`));
    else if (result.workspace_mode === 'current') {
      const detail = result.changed_files.length
        ? `observed ${result.changed_files.length} contract-scoped post-launch file change(s)`
        : 'found no post-launch file delta';
      console.log(ok(`${c.path(resolvedTaskId)} current-workspace scope check ${detail}.`));
    } else console.log(c.dim(`${c.path(resolvedTaskId)} has no isolated worktree delta to reconcile`));
    return;
  }
  if (subcommand === 'handoff') {
    const receipt = harness.handoffManagedTask(repo, resolvedTaskId);
    console.log(ok(`${c.path(receipt.task_id)} handed off to verification; ICARUS receipts are required before sealing.`));
    return;
  }
  if (subcommand === 'amend') {
    if (!flags.contract || !flags.reason) throw new Error('usage: icarus task amend <TASK-ID> --contract <contract.json> --reason <text> [--approval <id>] [--repo <dir>]');
    let contract;
    try { contract = readJsonFile(flags.contract, 'task contract'); } catch (error) { throw new Error(`cannot read task contract ${flags.contract}: ${error.message}`); }
    const task = harness.amendTaskContract(repo, resolvedTaskId, contract, flags.reason, flags.approval);
    console.log(ok(`${c.path(task.task_id)} contract amended to v${task.contract_version}`));
    return;
  }
  if (subcommand === 'checkpoint') {
    if (!flags.phase) throw new Error('usage: icarus task checkpoint <TASK-ID> --phase <name> [--input <json-file>] [--repo <dir>]');
    let input = {};
    if (flags.input) {
      try { input = readJsonFile(flags.input, 'checkpoint input'); } catch (error) { throw new Error(`cannot read checkpoint input ${flags.input}: ${error.message}`); }
    }
    const checkpoint = harness.checkpointTask(repo, resolvedTaskId, flags.phase, input);
    console.log(ok(`checkpoint ${checkpoint.sequence} · ${checkpoint.phase} · ${checkpoint.git_sha || 'no git HEAD'}`));
    return;
  }
  if (subcommand === 'block') {
    if (!flags.reason) throw new Error('usage: icarus task block <TASK-ID> --reason <text> [--repo <dir>]');
    const task = harness.transitionTask(repo, resolvedTaskId, 'blocked');
    harness.checkpointTask(repo, resolvedTaskId, 'blocked', { open_risks: [flags.reason], next_valid_action: 'resolve blocking condition' });
    console.log(ok(`${c.path(task.task_id)} blocked with an attributable checkpoint`));
    return;
  }
  if (subcommand === 'authorize') {
    if (!flags.kind) throw new Error('usage: icarus task authorize <TASK-ID> --kind write --path <repo-relative-path> [--repo <dir>]');
    const decision = harness.authorizeAction(repo, resolvedTaskId, { kind: flags.kind, path: flags.path });
    console.log(decision.allowed ? ok(`authorized — ${decision.reason}`) : err(`denied — ${decision.reason}`));
    if (!decision.allowed) process.exitCode = 3;
    return;
  }
  if (subcommand === 'verify') {
    const criterion = flags.criterion || target;
    if (!criterion) throw new Error('usage: icarus task verify <TASK-ID> --criterion <id> [--repo <dir>]');
    const receipt = harness.verifyTaskCriterion(repo, resolvedTaskId, criterion);
    console.log(receipt.status === 'pass' ? ok(`${c.path(receipt.criterion_id)} passed`) : receipt.status === 'pending' ? c.command(`pending ${receipt.criterion_id}`) : err(`${c.path(receipt.criterion_id)} failed`));
    console.log(c.dim(`  receipt: ${receipt.output_path} · ${receipt.output_digest.slice(0, 12)}`));
    if (receipt.status === 'fail') process.exitCode = 3;
    return;
  }
  if (subcommand === 'attest') {
    if (!flags.criterion || !flags.approval || !flags.approver) throw new Error('usage: icarus task attest <TASK-ID> --criterion <id> --approval <id> --approver <name> [--expires-at <rfc3339>] [--repo <dir>]');
    const receipt = harness.attestTaskCriterion(repo, resolvedTaskId, flags.criterion, flags.approval, flags.approver, flags['expires-at']);
    console.log(ok(`${c.path(resolvedTaskId)} · ${receipt.criterion_id} attested`));
    return;
  }
  if (subcommand === 'seal') {
    const result = harness.sealTask(repo, resolvedTaskId);
    if (!result.sealed) {
      console.log(err(`${c.path(resolvedTaskId)} cannot seal`));
      for (const issue of [...result.unmet_criteria, ...result.issues]) console.log(c.dim(`  · ${issue}`));
      process.exitCode = 3;
      return;
    }
    console.log(ok(`${c.path(resolvedTaskId)} sealed · ${result.final_receipt_path}`));
    return;
  }
  if (subcommand === 'export') {
    const receipt = harness.exportTask(repo, resolvedTaskId, !!flags.redact);
    console.log(JSON.stringify(receipt, null, 2));
    return;
  }
  throw new Error('usage: icarus task <start|dogfood|status|resume|transition|reconcile|handoff|amend|checkpoint|block|authorize|verify|seal|export>');
}

function cmdContext(flags) {
  const subcommand = flags._[0];
  if (!['build', 'inspect'].includes(subcommand)) throw new Error('usage: icarus context <build|inspect> --task <TASK-ID> [--budget <tokens>] [--since-checkpoint <n>] [--format json|markdown] [--repo <dir>]');
  if (!flags.task) throw new Error('context build requires --task <TASK-ID>');
  const budget = Number(flags.budget || 12_000);
  if (!Number.isInteger(budget) || budget <= 0) throw new Error('--budget must be a positive integer');
  const checkpoint = flags['since-checkpoint'] == null ? undefined : Number(flags['since-checkpoint']);
  if (checkpoint != null && (!Number.isInteger(checkpoint) || checkpoint <= 0)) throw new Error('--since-checkpoint must be a positive checkpoint sequence');
  const result = require('./harness.js').buildContext(flags.repo || process.cwd(), flags.task, budget, checkpoint);
  if (flags.format && !['json', 'markdown'].includes(flags.format)) throw new Error('--format must be json or markdown');
  if (flags.format === 'json') {
    console.log(JSON.stringify(result.pack, null, 2));
    return;
  }
  if (subcommand === 'build') {
    console.log(result.markdown);
    return;
  }
  const pack = result.pack;
  console.log(c.bold(`context inspection · ${pack.task_id}`));
  console.log(c.dim(`  execution: ${pack.execution_id} · status: ${pack.status} · budget upper bound: ${pack.upper_bound_tokens}/${pack.budget_tokens}`));
  console.log(c.dim(`  ${pack.items.length} Rust-selected item(s); inspect uses the same deterministic compiler as context build.`));
  for (const [index, item] of pack.items.entries()) {
    console.log(`\n  ${index + 1}. ${c.bold(item.kind)}${item.mandatory ? c.command(' · mandatory') : ''}`);
    console.log(c.dim(`     source: ${item.source}`));
    console.log(c.dim(`     authority: ${item.authority} · freshness: ${item.freshness}`));
    console.log(c.dim(`     reason: ${item.retrieval_reason} · digest: ${item.digest}`));
  }
}

// Optional authority synchronization. v1 has no ambient/background client: file bundles are
// fully offline, while `pull --remote` is a named, user-invoked read using the configured
// HIVE-MIND account. A cache never authorizes an external action.
async function cmdSync(flags, cfg) {
  const [subcommand] = flags._;
  const repo = flags.repo || process.cwd();
  const harness = require('./harness.js');
  if (subcommand === 'inspect') {
    const inspection = harness.inspectAuthoritySync(repo);
    console.log(c.bold('authority sync'));
    console.log(`  cache: ${inspection.configured ? c.success('configured') : c.dim('not configured')}`);
    console.log(`  local context: ${inspection.usable_for_local_tasks ? c.success('usable') : c.error('blocked')}`);
    console.log(`  external actions: ${c.error('always require live remote approval')}`);
    if (inspection.scope) console.log(`  scope: ${c.path(`${inspection.scope.user_id} / ${inspection.scope.org_id} / ${inspection.scope.project_id}`)}`);
    if (inspection.revision) console.log(`  revision: ${inspection.revision}  expires: ${inspection.expires_at}`);
    if (inspection.configured) console.log(`  approved decisions: ${inspection.decision_count}  team skills: ${inspection.team_skill_count}`);
    if (inspection.conflict) console.log(c.error(`  conflict: cached ${inspection.conflict.existing_revision} vs incoming ${inspection.conflict.incoming_revision} — re-run pull with --accept-revision only after review.`));
    console.log(c.dim(`  ${inspection.reason}`));
    return;
  }
  if (subcommand === 'pull') {
    if (!!flags.file === !!flags.remote) throw new Error('usage: icarus sync pull (--file <authority-snapshot.json> | --remote --project <project-id>) [--repo <dir>]');
    let snapshot;
    if (flags.remote) {
      if (!flags.project) throw new Error('remote authority pull requires --project <project-id>');
      if (!hivemindConfigured(cfg) || !cfg.hivemind?.token) throw new Error('no HIVEMIND connection is configured; run `icarus connect` first or use --file');
      const identity = harness.repositoryIdentity(repo);
      const base = String(flags['api-url'] || process.env.HIVEMIND_API_URL || cfg.hivemind.apiUrl || DEFAULT_HIVEMIND_API_URL).replace(/\/$/, '');
      const endpoint = `${base}/api/icarus/authority/snapshot?repo_id=${encodeURIComponent(identity.repo_id)}&project_id=${encodeURIComponent(flags.project)}`;
      const response = await fetch(endpoint, {
        headers: { Authorization: `Bearer ${cfg.hivemind.token}`, Accept: 'application/json' },
        signal: AbortSignal.timeout(20_000),
      });
      const text = await response.text();
      if (!response.ok) throw new Error(`HIVEMIND authority pull ${response.status}: ${text.slice(0, 500)}`);
      snapshot = text;
    } else {
      snapshot = fs.readFileSync(path.resolve(flags.file), 'utf8');
    }
    const installed = harness.installAuthoritySnapshotWithReplacement(repo, snapshot, !!flags['accept-revision']);
    return console.log(ok(`installed authority snapshot ${installed.revision} for ${installed.scope.org_id}/${installed.scope.project_id} (expires ${installed.expires_at}).`));
  }
  if (subcommand === 'push') {
    if (!flags.task || !flags.file || !flags.user || !flags.org || !flags.project) {
      throw new Error('usage: icarus sync push --task <TASK-ID> --user <user-id> --org <org-id> --project <project-id> --file <request.json> [--repo <dir>]');
    }
    const request = harness.buildAuthoritySyncRequest(repo, flags.task, {
      user_id: flags.user,
      org_id: flags.org,
      project_id: flags.project,
    });
    const output = path.resolve(flags.file);
    if (fs.existsSync(output) && !flags.force) throw new Error(`refusing to overwrite ${output}; choose a new --file or pass --force`);
    fs.writeFileSync(output, `${JSON.stringify(request, null, 2)}\n`, { mode: 0o600 });
    return console.log(ok(`wrote redacted sealed authority request to ${c.path(output)}.`));
  }
  throw new Error('usage: icarus sync <inspect|pull|push> [--repo <dir>]');
}

function commandOnPath(command) {
  const locator = process.platform === 'win32' ? 'where' : 'command';
  const args = process.platform === 'win32' ? [command] : ['-v', command];
  const result = spawnSync(locator, args, {
    encoding: 'utf8',
    shell: process.platform !== 'win32',
  });
  if (result.status !== 0) return null;
  // On Windows `where` applies PATHEXT and can return `claude.cmd` / `codex.cmd`.
  // `spawn("claude")` does not consistently repeat that resolution, so hand the
  // exact discovered executable to the managed launch. This is transport only;
  // Rust still owns the task, approval, lifecycle, and sealing authority.
  if (process.platform === 'win32') {
    const candidates = String(result.stdout || '').split(/\r?\n/).map((value) => value.trim()).filter(Boolean);
    // `where` can also list an extensionless POSIX fixture before its `.cmd` bridge. Only hand
    // Node a path Windows can actually launch, rather than depending on shell/PATHEXT magic.
    return candidates.find((value) => /\.(?:exe|cmd|bat|com)$/i.test(value)) || null;
  }
  return command;
}

// The launcher does not configure, proxy, or pay for a model. It prepares a Rust-governed
// workspace, then starts the user's already-installed coding CLI in that directory. If the
// immutable Rust contract configured a wall-time budget, Node is only the local process-control
// transport: it receives the already-derived deadline and cannot extend it.
function observeManagedAdapter(command, args, cwd, harness, repo, taskId, wallTimeDeadline, spawnProcess = spawn) {
  return new Promise((resolve, reject) => {
    let spawned = false;
    let lifecycleError = null;
    let timedOut = false;
    let deadlineTimer = null;
    let forceKillTimer = null;
    let child;
    try {
      // npm commonly installs Windows CLIs as `.cmd` shims. Node can launch a native `.exe`
      // directly but delegates a batch file through cmd.exe. The command path came from `where`
      // above, never from the model or a free-form CLI flag.
      const batchShim = process.platform === 'win32' && /\.(?:cmd|bat)$/i.test(command);
      // Rust deliberately uses extended-length paths for filesystem authority. cmd.exe and
      // batch shims are legacy transports that do not accept the `\\?\` form, so strip only
      // that presentation prefix at this final process boundary. The underlying Rust checks
      // continue to use the canonical extended path.
      const batchPath = (value) => process.platform === 'win32'
        ? String(value).replace(/^\\\\\?\\/, '')
        : value;
      const launchCommand = batchShim ? batchPath(command) : command;
      const launchArgs = batchShim ? args.map(batchPath) : args;
      const launchCwd = batchShim ? batchPath(cwd) : cwd;
      if (batchShim && [launchCommand, ...launchArgs].some((value) => /[\r\n"&|<>^%!]/.test(String(value)))) {
        throw new Error('refusing Windows batch adapter launch with cmd.exe metacharacters; use a native .exe adapter or remove the unsafe argument');
      }
      child = spawnProcess(launchCommand, launchArgs, { cwd: launchCwd, stdio: 'inherit', shell: batchShim });
    } catch (error) {
      reject(error);
      return;
    }
    child.once('spawn', () => {
      spawned = true;
      try {
        harness.recordAdapterLifecycle(repo, taskId, 'adapter_session_started');
        if (wallTimeDeadline) {
          const deadlineMs = Date.parse(wallTimeDeadline);
          if (!Number.isFinite(deadlineMs)) throw new Error('Rust returned an invalid managed wall-time deadline');
          const delay = Math.max(0, deadlineMs - Date.now());
          deadlineTimer = setTimeout(() => {
            timedOut = true;
            child.kill('SIGTERM');
            // An interactive client can leave a child process alive after SIGTERM. This bounded
            // escalation is still driven by Rust's deadline, never by an agent or a user flag.
            forceKillTimer = setTimeout(() => child.kill('SIGKILL'), 5_000);
          }, delay);
        }
      } catch (error) {
        // Do not permit an unobserved managed session to continue. The task remains durable and
        // will be blocked by the caller after the child has terminated.
        lifecycleError = error;
        child.kill('SIGTERM');
      }
    });
    child.once('error', (error) => {
      if (!spawned) reject(error);
    });
    child.once('close', (code, signal) => {
      if (deadlineTimer) clearTimeout(deadlineTimer);
      if (forceKillTimer) clearTimeout(forceKillTimer);
      if (!spawned) {
        reject(new Error(`${command} exited before ICARUS observed a process start${signal ? ` (${signal})` : ''}`));
        return;
      }
      if (lifecycleError) {
        reject(lifecycleError);
        return;
      }
      try {
        harness.recordAdapterLifecycle(
          repo,
          taskId,
          'adapter_session_ended',
          Number.isInteger(code) ? code : undefined,
        );
      } catch (error) {
        reject(error);
        return;
      }
      resolve({ status: code, signal, timedOut });
    });
  });
}

async function cmdRun(flags) {
  const taskId = flags.task || flags._[0];
  const agent = flags.agent;
  if (!taskId || !agent) throw new Error('usage: icarus run --task <TASK-ID> --agent <claude|codex|cursor|grok> [--workspace isolated|current] [--acknowledge-dirty-current] [--codex-app-server] [--dry-run] [--repo <dir>]');
  const commands = { claude: 'claude', codex: 'codex', cursor: 'cursor', grok: 'grok' };
  const command = commands[agent];
  if (!command) throw new Error(`unsupported agent adapter \`${agent}\``);
  const resolvedCommand = commandOnPath(command);
  if (!resolvedCommand) throw new Error(`${agent} adapter is not available on PATH (${command})`);
  const harness = require('./harness.js');
  const userArgs = flags.agentArgs || [];
  harness.validateAgentArguments(agent, userArgs);
  const repo = flags.repo || process.cwd();
  const preparation = harness.prepareRun(
    repo, taskId, agent, flags.workspace || 'isolated', !!flags['acknowledge-dirty-current'],
  );
  const label = preparation.compatibility_mode
    ? `compatibility mode: ${preparation.workspace_mode} workspace and lifecycle records are active; hard interception is not yet proven`
    : 'certified managed mode: enforcement contract passed';
  console.log(ok(`prepared ${c.path(preparation.task_id)} in ${c.path(preparation.workspace_path)}`));
  console.log(c.dim(`  ${agent} · ${label}`));
  console.log(c.dim(`  launch context: ${preparation.context_pack_path}`));
  console.log(c.dim(`  task ${preparation.task_id} remains the governing contract; refresh via icarus_context_get after material changes.`));
  if (flags['dry-run']) return;
  const task = harness.transitionTask(repo, taskId, 'executing');
  let result;
  try {
    if (agent === 'codex' && flags['codex-app-server']) {
      // The experimental app-server protocol is owned end-to-end by Rust. This call blocks only
      // while the managed turn runs; Node receives no transcript, approval payload, or policy
      // decision to interpret. Keep commandOnPath above: it gives users an actionable error
      // before entering a persisted execution state when Codex is not installed.
      if (userArgs.length) throw new Error('Codex app-server managed runs do not accept pass-through agent arguments yet');
      harness.runCodexAppServer(repo, task.task_id);
      result = { status: 0, signal: null, timedOut: false };
    } else {
      result = await observeManagedAdapter(
        resolvedCommand,
        [...(preparation.launch_arguments || []), ...userArgs],
        preparation.workspace_path,
        harness,
        repo,
        task.task_id,
        preparation.wall_time_deadline,
      );
    }
  } catch (error) {
    harness.transitionTask(repo, task.task_id, 'blocked');
    throw new Error(`managed ${agent} launch blocked: ${error.message}`);
  }
  if (result.timedOut) {
    harness.transitionTask(repo, task.task_id, 'blocked');
    harness.checkpointTask(repo, task.task_id, 'wall-time-budget-exhausted', {
      open_risks: ['Rust-owned managed wall-time budget expired; adapter process was terminated.'],
      next_valid_action: 'resume with an approved task contract amendment or a new managed execution',
    });
    console.log(err(`${c.path(task.task_id)} blocked: its Rust-owned wall-time budget expired; the ${agent} process was terminated.`));
    process.exitCode = 124;
  } else if (result.status === 0) {
    try {
      const reconciliation = harness.reconcileRun(repo, task.task_id);
      if (reconciliation.reconciled) console.log(ok(`reconciled ${reconciliation.changed_files.length} contract-scoped file(s) from the isolated worktree.`));
      else if (reconciliation.workspace_mode === 'current') {
        const detail = reconciliation.changed_files.length
          ? `observed ${reconciliation.changed_files.length} contract-scoped post-launch file change(s)`
          : 'found no post-launch file delta';
        console.log(ok(`current-workspace scope check ${detail}.`));
      }
    } catch (error) {
      harness.transitionTask(repo, task.task_id, 'blocked');
      console.log(err(`${c.path(task.task_id)} blocked: managed workspace scope check failed — ${error.message}`));
      process.exitCode = 3;
      return;
    }
    const current = harness.taskStatus(repo, task.task_id);
    if (current.status === 'executing') harness.transitionTask(repo, task.task_id, 'verifying');
    else if (current.status !== 'verifying') throw new Error(`managed ${agent} exit left task in unexpected ${current.status} state`);
    console.log(ok(`${c.path(task.task_id)} → verifying; run icarus task verify before sealing.`));
  } else {
    harness.transitionTask(repo, task.task_id, 'blocked');
    console.log(err(`${c.path(task.task_id)} blocked after ${agent} exited ${result.status ?? 'by signal'}`));
    process.exitCode = result.status || 1;
  }
}

async function cmdHarnessSkill(flags, command = 'harness-skill') {
  const [subcommand, skillId] = flags._;
  const repo = flags.repo || process.cwd();
  const harness = require('./harness.js');
  if (subcommand === 'brief') {
    const taskId = flags.task || skillId;
    if (!taskId) throw new Error(`usage: icarus ${command} brief --task <sealed-task-id> [--repo <dir>]`);
    console.log(JSON.stringify(harness.skillAuthoringBrief(repo, taskId), null, 2));
    return;
  }
  if (subcommand === 'capture') {
    const taskId = flags.task || skillId;
    if (!taskId) throw new Error(`usage: icarus ${command} capture --task <sealed-task-id> [--repo <dir>]`);
    console.log(JSON.stringify(harness.createLearningCapture(repo, taskId), null, 2));
    return;
  }
  if (subcommand === 'save-capture') {
    const captureId = flags.capture || skillId;
    if (!captureId || !flags.digest || !flags.file) throw new Error(`usage: icarus ${command} save-capture <CAPTURE-ID> --digest <capture-digest> --file <memory.json> [--org <name>] [--repo <dir>]`);
    const draft = JSON.parse(fs.readFileSync(flags.file, 'utf8'));
    const approval = harness.approveLearningCapture(repo, captureId, flags.digest, draft);
    const tags = [...new Set([...(Array.isArray(draft.tags) ? draft.tags : []), ...approval.provenance_tags])];
    const memory = await saveStructuredMemory(draft.content, flags.org || 'default', loadCfg(), {
      title: draft.title,
      tags,
      sourceType: draft.source_type,
      project: draft.project,
    });
    const receipt = harness.recordLearningCaptureSaved(repo, captureId, memory.id, approval.draft_digest);
    console.log(ok(`saved approved learning capture ${c.path(captureId)} as local AMR memory ${c.path(memory.id)}`));
    console.log(c.dim(`  task ${receipt.source_task_id} · provenance tags attached`));
    return;
  }
  if (subcommand === 'propose') {
    if (!flags.file) throw new Error(`usage: icarus ${command} propose --file <skill.json> [--repo <dir>]`);
    const skill = JSON.parse(fs.readFileSync(flags.file, 'utf8'));
    console.log(ok(`proposed harness skill ${harness.proposeSkill(repo, skill).id}`));
    return;
  }
  if (subcommand === 'promote') {
    if (!skillId) throw new Error(`usage: icarus ${command} promote <skill-id> [--approval <id>] [--repo <dir>]`);
    console.log(ok(`activated harness skill ${harness.promoteSkill(repo, skillId, flags.approval).id}`));
    return;
  }
  if (subcommand === 'evaluate') {
    if (!skillId || !flags['replay-task'] || !flags['baseline-task']) throw new Error(`usage: icarus ${command} evaluate <skill-id> --replay-task <TASK-ID> --baseline-task <TASK-ID> [--repo <dir>]`);
    const evaluation = harness.evaluateSkill(repo, skillId, flags['replay-task'], flags['baseline-task']);
    console.log(evaluation.status === 'pass' ? ok(`recorded native replay evaluation for ${c.path(skillId)}`) : err(`replay evaluation failed for ${c.path(skillId)}`));
    if (evaluation.status === 'pass') {
      const improvement = evaluation.measurable_improvement
        ? c.success('measurable improvement recorded')
        : c.command('no measurable improvement over baseline');
      console.log(c.dim(`  · ${improvement}`));
    }
    for (const issue of evaluation.issues || []) console.log(c.dim(`  · ${issue}`));
    if (evaluation.status !== 'pass') process.exitCode = 3;
    return;
  }
  if (subcommand === 'outcome') {
    if (!skillId || !flags.task) throw new Error(`usage: icarus ${command} outcome <skill-id> --task <TASK-ID> [--repo <dir>]`);
    const outcome = harness.recordActiveSkillOutcome(repo, skillId, flags.task);
    console.log(outcome.status === 'pass' ? ok(`recorded native skill outcome for ${c.path(skillId)}`) : err(`recorded failed native skill outcome for ${c.path(skillId)}`));
    for (const issue of outcome.issues || []) console.log(c.dim(`  · ${issue}`));
    if (outcome.status !== 'pass') process.exitCode = 3;
    return;
  }
  if (subcommand === 'review') {
    const review = harness.reviewActiveSkills(repo);
    if (review.demoted_skill_ids.length) console.log(err(`demoted ${review.demoted_skill_ids.length} unsafe or stale harness skill(s): ${review.demoted_skill_ids.join(', ')}`));
    else console.log(ok(`reviewed ${review.scanned_skill_ids.length} active harness skill(s); no demotions`));
    for (const issue of review.issues || []) console.log(c.dim(`  · ${issue}`));
    return;
  }
  if (subcommand === 'retire') {
    if (!skillId || !flags.reason) throw new Error(`usage: icarus ${command} retire <skill-id> --reason <reason> --approval <id> [--repo <dir>]`);
    console.log(ok(`retired harness skill ${harness.retireSkill(repo, skillId, flags.reason, flags.approval).id}`));
    return;
  }
  throw new Error(`usage: icarus ${command} <capture|save-capture|brief|propose|evaluate|outcome|review|promote|retire>`);
}

// Recall is LOCAL-ONLY, always — never routes to HIVEMIND's shared /api/recall regardless of
// connection state. Real reason, not a style choice: an actual test session against a real
// HIVEMIND org saw completely unrelated OTHER users'/orgs' private content come back for this
// org's own queries — a live cross-tenant leak on the server's shared recall index, not a
// hypothetical. The local .amr shard is the only surface that can't leak another tenant's data
// by construction. HIVEMIND is still used for ingest/save PROCESSING and as free embed+rerank
// helper services (see recallQuery()'s own use of them) — just never as the actual search index.
async function cmdRecall(flags, cfg) {
  const q = flags._[0];
  const org = flags.org || 'default';
  const k = Number(flags.k || 5);
  const usePq = flags.pq !== undefined;
  if (!q) throw new Error('usage: icarus recall "<query>" --org <name> [--k 5] [--pq]');
  const hits = await callMemory('recall', { query: q, org, topK: k, usePq }, cfg);
  const modeLabel = usePq && hits[0]?.mode === 'vector' ? c.dim(' (PQ/ADC recall)')
    : hits[0]?.mode === 'hybrid-reranked' ? c.dim(' (parallel hybrid, reranked — bge-reranker-v2-m3)')
    : hits[0]?.mode === 'lexical' ? c.dim(' (lexical/BM25 local fallback)')
    : hits[0]?.mode === 'hybrid' ? c.dim(' (parallel hybrid: dense + lexical, RRF-merged — too few candidates to rerank)')
    : '';
  console.log(`\n${heading(`top ${hits.length}`)} for "${c.fg(q)}"${modeLabel}:\n`);
  for (const warning of new Set(hits.map((h) => h.warning).filter(Boolean))) {
    console.error(err(`do not rely on these results: ${warning}. Check with: icarus verify --org ${org}`));
  }
  hits.forEach((h, i) => {
    const txt = h.text.replace(/\s+/g, ' ').slice(0, 160);
    console.log(`  ${c.dim(String(i + 1).padStart(2))} ${c.assistant(glyphs.promptArrow)} ${c.model(`[${h.score.toFixed(4)}]`)} ${txt}`);
  });
}

// /save — real, deliberate memory creation (full embedding + smart-router when HIVEMIND-routed;
// real local embedding otherwise), NOT evidence-only. Recallable via /recall alongside anything
// /ingest already stored — see hivemindSaveMemory()/saveLocalMemory()'s own doc comments.
//
// Real gap caught testing this before shipping: /recall is LOCAL ONLY (this session's own fix
// for the cross-tenant leak), so a cloud-only save via hivemindSaveMemory() was completely
// unrecallable — `icarus save "..."` then `icarus recall` on the exact same text returned ZERO
// hits. The HIVEMIND-routed branch now ALSO writes the same text into the local shard
// (saveLocalMemory — cheap, no extra network round-trip since the text is already in hand,
// unlike ingest's document mirror which has to fetch server-extracted segments back).
async function cmdSave(flags, cfg) {
  const text = flags._.join(' ');
  const org = flags.org || 'default';
  if (!text.trim()) throw new Error('usage: icarus save "<text>" --org <name> [--cloud]');
  // LOCAL ONLY BY DEFAULT — real user directive: icarus's own calls must never create a
  // permanent memory in HIVEMIND's cloud box on their own. --cloud opts back in explicitly when
  // a real, permanent, smart-routed HIVEMIND memory is actually wanted (still mirrored locally
  // too, same as before, so /recall keeps working either way).
  const saved = await callMemory('save_intelligent', { text, org, options: { cloud: !!flags.cloud } }, cfg);
  if (saved.mode === 'structured') {
    console.log(ok(`saved with save_memory schema (id ${c.path(saved.id)}) in ${c.path(org)} — ${saved.draft.entities.length} entities, ${saved.draft.tags.length} tags${saved.edge ? `, ${saved.edge.type} relationship` : ''}${saved.remote ? ', cloud canonical save' : ''}.`));
    return;
  }
  console.log(ok(`saved as a local memory in ${c.path(org)}'s shard${embeddingsConfigured(cfg) ? '' : c.dim(' (lexical-only — no LLM metadata available)')}.`));
}

async function cmdStatus(_flags, cfg) {
  const s = await callMemory('status', {}, cfg);
  console.log(`${heading('icarus')} ${c.dim(`v${ICARUS_VERSION}`)}  data: ${c.path(s.dataRoot)}  dim: ${s.dim}`);
  console.log(rule());
  console.log(`${c.dim(glyphs.accentBar)} Developer  ${cfg.developer?.signedIn ? c.success('credential stored') : c.dim('not signed in (optional)')}`);
  console.log(`${c.dim(glyphs.accentBar)} HIVEMIND   ${s.hivemindConnected ? c.success('connected') : c.dim('not connected')}`);
  const ignored = cfg.signing?.disabled ? c.dim(' (signing.disabled in config is ignored since 0.2.0)') : '';
  console.log(`${c.dim(glyphs.accentBar)} Signing    ${keys.exists() ? c.success('ML-DSA (FIPS 204), every write is signed') + ignored : c.dim('no keys yet, so nothing can be saved. Run: icarus init')}`);
  console.log(`${c.dim(glyphs.accentBar)} Audit      ${c.success('every write is logged and signed, SLH-DSA (FIPS 205) checkpoints')} ${c.dim('— icarus audit verify')}`);
  if (!s.shards.length) return console.log(c.dim(`\nno shards yet — run: ${c.command('icarus ingest <dir> --org <name>')}`));
  console.log(`\n${c.system(glyphs.diamond)} ${heading('shards')}`);
  for (const sh of s.shards) {
    console.log(`  ${c.dim(glyphs.accentBar)} ${c.path(sh.org.padEnd(24))} ${c.dim((sh.bytesOnDisk / 1e6).toFixed(2) + ' MB on disk')}`);
  }
}

async function cmdUpdate(flags, _cfg) {
  console.log(c.dim(`  checking latest version (current: v${ICARUS_VERSION})...`));
  const { current, latest, upToDate } = await checkForUpdate();
  if (flags.check) {
    if (upToDate === null) {
      console.log(c.dim('  could not check the latest version.'));
      process.exitCode = 2;
    } else if (upToDate) {
      console.log(ok(`already up to date (${current}).`));
    } else {
      console.log(c.system(`  update available: ${c.dim(current)} → ${c.bold(latest)}`));
      process.exitCode = 1;
    }
    return;
  }
  if (upToDate === null) {
    // Network hiccup or GitHub API rate-limit -- try the update anyway rather than block on a
    // check that couldn't complete; performSelfUpdate's own sanity-check (run the download once
    // before committing) is the real safety net, not this version comparison.
    console.log(c.dim('  couldn\'t check the latest version — trying the update anyway.'));
  } else if (upToDate) {
    return console.log(ok(`already up to date (${current}).`));
  } else {
    console.log(c.system(`  updating ${c.dim(current)} → ${c.bold(latest)}...`));
  }
  console.log(bullet(c.system('downloading and verifying the new binary...')));
  let progressTick = 0;
  let renderedProgress = false;
  const update = await performSelfUpdate((progress) => {
    if (!process.stdout.isTTY) return;
    renderedProgress = true;
    process.stdout.write(`\r${renderUpdateProgress(progress, progressTick++)}`);
  });
  if (renderedProgress) process.stdout.write('\n');
  const suffix = update.restartRequired
    ? ' Exit this command now; the verified Windows replacement will complete immediately after it exits, then restart icarus.'
    : ` Run ${c.command('icarus status')} to confirm.`;
  console.log(ok(`updated to ${c.bold(latest || 'the latest release')} (${(update.bytes / 1e6).toFixed(1)} MB).${suffix}`));
}

function formatUpdateBytes(bytes) {
  if (!Number.isFinite(bytes) || bytes < 0) return '?';
  if (bytes < 1_000) return `${bytes} B`;
  if (bytes < 1_000_000) return `${(bytes / 1_000).toFixed(1)} KB`;
  return `${(bytes / 1_000_000).toFixed(1)} MB`;
}

function renderUpdateProgress({ received = 0, total = null, phase = 'downloading' }, tick = 0) {
  const width = 24;
  const knownTotal = Number.isFinite(total) && total > 0;
  const ratio = knownTotal ? Math.max(0, Math.min(1, received / total)) : 0;
  const filled = phase === 'verifying' ? width : Math.floor(ratio * width);
  const bar = `${c.success('█'.repeat(filled))}${c.dim('░'.repeat(width - filled))}`;
  const amount = knownTotal ? `${formatUpdateBytes(received)}/${formatUpdateBytes(total)}` : formatUpdateBytes(received);
  const label = phase === 'verifying' ? 'verifying SHA-256' : `downloading${knownTotal ? ` ${Math.floor(ratio * 100)}%` : ''}`;
  return `  ${c.running(spinnerFrame(tick))} [${bar}] ${c.fg(amount)}  ${c.system(label)}`;
}

async function cmdCompact(flags, cfg) {
  const org = flags.org || 'default';
  const { reclaimedBytes } = await callMemory('compact', { org }, cfg);
  console.log(ok(`compacted ${c.path(org)}: reclaimed ${c.bold((reclaimedBytes / 1e3).toFixed(1))} KB`));
}

// PQ (Product Quantization) is a real alternative to HNSW, not a universal upgrade — see
// trainPq()'s doc comment in amr-store.mjs for the measured tradeoff (fast build always, fast
// QUERY only at small/medium shard sizes). This command is what makes it reachable without
// writing code — before this, train_pq/recall_pq only existed in the Rust crate.
async function cmdTrainPq(flags, cfg) {
  const org = flags.org || 'default';
  const seed = Number(flags.seed || 42);
  // PQ trains a codebook on the shard's raw vectors — in lexical-only mode those are zero
  // placeholders (no embedding provider to produce real ones), so training now would silently
  // produce a degenerate, meaningless codebook rather than erroring. Refuse loudly instead.
  if (!embeddingsConfigured(cfg)) {
    throw new Error('train-pq needs real vectors — no embedding provider configured. Run `icarus connect-embeddings` first, then re-ingest and train.');
  }
  console.log(bullet(c.system(`training PQ codebook for "${c.path(org)}" ${c.dim(`(seed=${seed})`)}...`)));
  const result = await callMemory('train_pq', { org, seed }, cfg);
  console.log(ok(`trained ${c.bold(result.liveVectors + ' vectors')} in ${c.bold(result.trainedInSeconds.toFixed(1) + 's')} — try: ${c.command(`icarus recall "..." --org ${org} --pq`)}`));
}

// Two real, separate bugs were caught building this:
//   1. A fresh readline.Interface PER question loses whatever was buffered past the first
//      question when the interface is closed and reopened on the same non-tty pipe.
//   2. Fixed to one shared interface, multi-question flows STILL silently dropped answers 2+ on
//      piped (non-tty) input: Node's readline.Interface on a non-tty stream processes buffered
//      lines eagerly in the background — `rl.question()` only attaches a ONE-TIME listener for
//      the very next 'line' event, so if a later question is asked after any event-loop tick
//      (even just an `await`), lines already fired-and-discarded before that listener existed
//      are gone. No error, no hang past the first question — just missing input. Reproduced in
//      a 3-line isolated repro before trusting this diagnosis.
// Fix: a real interactive TTY paces itself, so classic sequential question() is fine there.
// Piped/non-interactive input is read up front, split into lines, and each ask() call just
// pops the next one — no readline race possible because there's no readline involved.
function makePrompter() {
  if (process.stdin.isTTY) {
    const rl = readline.createInterface({ input: process.stdin, output: process.stdout });
    const ask = (q) => new Promise((res) => rl.question(q, (a) => res(a.trim())));
    ask.close = () => rl.close();
    return ask;
  }
  let buffered = null;
  let idx = 0;
  const readAll = () => {
    try { buffered = fs.readFileSync(0, 'utf8').split('\n'); } catch (_) { buffered = []; }
  };
  const ask = async (q) => {
    if (buffered === null) readAll();
    process.stdout.write(q);
    const line = idx < buffered.length ? buffered[idx++] : '';
    process.stdout.write(line + '\n');
    return line.trim();
  };
  ask.close = () => {};
  return ask;
}

// DEFAULT_HIVEMIND_AUTH_URL/DEFAULT_HIVEMIND_API_URL are defined ONCE in cli-lib.js (imported
// above) and reused here and by tui.js's /connect — see cli-lib.js's own comment on them for the
// full "two different services" story (a real duplication bug was caught by the publish scanner
// flagging a second hardcoded copy in tui.js; fixed by centralizing instead of allowlisting both).

async function cmdConnect(flags, cfg, sharedAsk) {
  if (flags.logout) { delete cfg.developer; saveCfg(cfg); return console.log(ok('Developer credential removed from this computer.')); }
  const authUrl = process.env.HIVEMIND_URL || cfg.developer?.url || cfg.hivemind?.url || DEFAULT_HIVEMIND_AUTH_URL;
  const restUrl = flags['api-url'] || process.env.HIVEMIND_API_URL || cfg.hivemind?.apiUrl || DEFAULT_HIVEMIND_API_URL;
  // --token makes this fully non-interactive — install.sh's guided section uses this instead of
  // spawning a second interactive read inside a curl|bash pipeline's child process. A real bug
  // was caught running the actual `curl | bash` install: a long-lived Node process doing several
  // sequential /dev/tty reads (icarus setup's own wizard, invoked as install.sh's child) died
  // silently after its first question — most likely a controlling-terminal/process-group issue
  // specific to being spawned from within a shell pipeline (`curl url | bash`), not reproducible
  // in a plain interactive shell. install.sh now does ALL prompting itself (the single-read `read
  // ... < /dev/tty` pattern already proven reliable), then calls each icarus subcommand with the
  // answer already in hand via flags — never handing tty control to a child process for more than
  // one read at a time.
  if (flags.token !== undefined) {
    if (!flags.token) return console.log(c.dim('  skipped.'));
    cfg.hivemind = { connected: true, url: authUrl, token: flags.token, apiUrl: restUrl, connectedAt: new Date().toISOString() };
    saveCfg(cfg);
    console.log(`  ${ok('HIVEMIND connected.')} Token stored in ${c.path(CFG_PATH)}`);
    return;
  }
  console.log(`\n${heading('Sign in to your ICARUS developer account')}`);
  console.log(c.dim(`  Signing in via ${c.path(authUrl)} ${authUrl === DEFAULT_HIVEMIND_AUTH_URL ? '(default — override with HIVEMIND_URL)' : ''}`));
  console.log(c.running('  Opening your browser...'));
  const oauth = await attemptHivemindOAuth(authUrl);
  if (oauth) {
    cfg.developer = { signedIn: true, url: authUrl, token: oauth.token, userId: oauth.userId, userEmail: oauth.userEmail, scope: oauth.scope, connectedAt: new Date().toISOString() };
    saveCfg(cfg);
    return console.log(`  ${ok(`Developer account signed in${oauth.userEmail ? ` as ${c.path(oauth.userEmail)}` : ''}.`)} Local memory remains offline. Credential stored in ${c.path(CFG_PATH)}.`);
  }
  console.log(c.dim('  Developer sign-in did not complete. Run `icarus connect` to retry. Local memory is still available.'));
  process.exitCode = 1;
  return;

}

// Embeddings are OPT-IN, not required — ingest/recall work lexical-only (BM25) with zero
// embedding provider configured. `export OPENROUTER_API_KEY=...` alone is enough (.env-style,
// no interactive step needed — the same pattern TencentDB Agent Memory's own setup uses); this
// command is for when you'd rather be prompted, or want the key saved to config instead of
// exported every session, or want to force lexical-only even with an env var present. Default
// provider is OpenRouter's real baai/bge-m3 (openrouter.ai/baai/bge-m3, verified live: native
// 1024-dim output, matches the shard's fixed dim exactly). LITELLM_API_KEY/LITELLM_BASE_URL
// still work as an override for anyone pointing at their own LiteLLM/blaiq gateway instead.
async function cmdConnectEmbeddings(flags, cfg, sharedAsk) {
  if (flags.disable) {
    cfg.embeddings = { ...cfg.embeddings, disabled: true, apiKey: null };
    saveCfg(cfg);
    return console.log(ok('embeddings disabled — ingest/recall will use lexical-only (BM25) search, even with OPENROUTER_API_KEY set.'));
  }
  // --key (even '' to mean "use env var / skip") makes this fully non-interactive — see
  // cmdConnect's comment for why install.sh's guided section needs this shape.
  if (flags.key !== undefined) {
    const endpoint = flags.endpoint || cfg.embeddings?.endpoint || 'https://openrouter.ai/api/v1';
    const model = flags.model || cfg.embeddings?.model || 'baai/bge-m3';
    if (!flags.key && !process.env.OPENROUTER_API_KEY && !process.env.LITELLM_API_KEY) {
      return console.log(c.dim('  no key given and OPENROUTER_API_KEY not set — skipped. Staying lexical-only.'));
    }
    cfg.embeddings = { disabled: false, endpoint, model, apiKey: flags.key || null };
    saveCfg(cfg);
    console.log(`  ${ok(`embedding provider configured (${c.model(model)} @ ${c.path(endpoint)})`)}. Config → ${c.path(CFG_PATH)}`);
    return;
  }
  console.log(`\n${heading('Connect an embedding provider')} ${c.dim('(OpenAI-compatible /embeddings endpoint)')}`);
  console.log(c.dim('Skip this entirely and ICARUS still works — BM25 lexical search needs no vector.'));
  console.log(c.dim('(Already have OPENROUTER_API_KEY exported? You don\'t need this command at all — it just works.)\n'));
  const ask = sharedAsk || makePrompter();
  const endpoint = await ask(`  Endpoint [${cfg.embeddings?.endpoint || 'https://openrouter.ai/api/v1'}]: `)
    || cfg.embeddings?.endpoint || 'https://openrouter.ai/api/v1';
  const model = await ask(`  Model [${cfg.embeddings?.model || 'baai/bge-m3'}]: `) || cfg.embeddings?.model || 'baai/bge-m3';
  const apiKey = await ask('  API key (or blank to use OPENROUTER_API_KEY env var instead): ');
  if (!sharedAsk) ask.close();
  if (!apiKey && !process.env.OPENROUTER_API_KEY && !process.env.LITELLM_API_KEY) {
    return console.log(c.dim('  no key given and OPENROUTER_API_KEY not set — skipped. Staying lexical-only.'));
  }
  cfg.embeddings = { disabled: false, endpoint, model, apiKey: apiKey || null };
  saveCfg(cfg);
  console.log(`  ${ok(`embedding provider configured (${c.model(model)} @ ${c.path(endpoint)})`)}. Config → ${c.path(CFG_PATH)}`);
  console.log(c.dim(`  Re-run ${c.command('icarus ingest')} for existing orgs to get vector recall on their content.`));
}

// Memory generation (distillation, TencentDB Agent Memory's own L0->L1 term) is OPT-IN, same
// shape as connect-embeddings — but a SEPARATE knob: this is a chat-completion call, not an
// embeddings one, and neither Claude's native API nor OpenRouter offer embeddings at all. Two
// real providers, not a fake "connect your Claude subscription": Anthropic prohibits third-party
// products from routing calls through a user's Claude.ai Free/Pro/Max login — the only supported
// path is a standalone Anthropic API key from console.anthropic.com, or OpenRouter (which can
// also reach Claude models, by model name, through its own separate key). ICARUS never asks for
// or stores a Claude.ai/Codex login session.
async function cmdConnectLlm(flags, cfg, sharedAsk) {
  if (flags.disable) {
    cfg.llm = { ...cfg.llm, disabled: true, apiKey: null };
    saveCfg(cfg);
    return console.log(ok('memory generation disabled — ingest will store raw text, even with an API key env var set.'));
  }
  // --provider (openrouter|anthropic|skip) + --key make this fully non-interactive — see
  // cmdConnect's comment for why install.sh's guided section needs this shape.
  if (flags.provider !== undefined) {
    if (flags.provider === 'skip') return console.log(c.dim('  skipped. Staying raw-text mode.'));
    const provider = flags.provider === 'anthropic' ? 'anthropic' : 'openrouter';
    const defaults = provider === 'anthropic'
      ? { endpoint: 'https://api.anthropic.com', model: 'claude-3-5-haiku-20241022' }
      : { endpoint: 'https://openrouter.ai/api/v1', model: 'anthropic/claude-3.5-haiku' };
    const endpoint = flags.endpoint || cfg.llm?.endpoint || defaults.endpoint;
    const model = flags.model || cfg.llm?.model || defaults.model;
    const envVar = provider === 'anthropic' ? 'ANTHROPIC_API_KEY' : 'OPENROUTER_API_KEY';
    if (!flags.key && !process.env[envVar]) {
      return console.log(c.dim(`  no key given and ${envVar} not set — skipped. Staying raw-text mode.`));
    }
    cfg.llm = { disabled: false, provider, endpoint, model, apiKey: flags.key || null };
    saveCfg(cfg);
    console.log(`  ${ok(`memory generation configured (${c.model(provider)}: ${model} @ ${c.path(endpoint)})`)}. Config → ${c.path(CFG_PATH)}`);
    return;
  }
  console.log(`\n${heading('Connect a memory-generation provider')} ${c.dim('(distills raw text into key facts before storing)')}`);
  console.log(c.dim('Skip this entirely and ICARUS still works — raw text is stored and searchable as-is.\n'));
  console.log(`  ${c.command('1)')} OpenRouter   — one key, routes to Claude/GPT/etc by model name`);
  console.log(`  ${c.command('2)')} Anthropic API key — console.anthropic.com (NOT your Claude.ai subscription login)`);
  console.log(`  ${c.command('3)')} Skip\n`);
  const ask = sharedAsk || makePrompter();
  const choice = (await ask('  Choice [1/2/3]: ')).trim() || '3';
  if (choice === '3') { if (!sharedAsk) ask.close(); return console.log(c.dim('  skipped. Staying raw-text mode.')); }
  const provider = choice === '2' ? 'anthropic' : 'openrouter';
  const defaults = provider === 'anthropic'
    ? { endpoint: 'https://api.anthropic.com', model: 'claude-3-5-haiku-20241022' }
    : { endpoint: 'https://openrouter.ai/api/v1', model: 'anthropic/claude-3.5-haiku' };
  const endpoint = await ask(`  Endpoint [${cfg.llm?.endpoint || defaults.endpoint}]: `) || cfg.llm?.endpoint || defaults.endpoint;
  const model = await ask(`  Model [${cfg.llm?.model || defaults.model}]: `) || cfg.llm?.model || defaults.model;
  const envVar = provider === 'anthropic' ? 'ANTHROPIC_API_KEY' : 'OPENROUTER_API_KEY';
  const apiKey = await ask(`  API key (or blank to use ${envVar} env var instead): `);
  if (!sharedAsk) ask.close();
  if (!apiKey && !process.env[envVar]) {
    return console.log(c.dim(`  no key given and ${envVar} not set — skipped. Staying raw-text mode.`));
  }
  cfg.llm = { disabled: false, provider, endpoint, model, apiKey: apiKey || null };
  saveCfg(cfg);
  console.log(`  ${ok(`memory generation configured (${c.model(provider)}: ${model} @ ${c.path(endpoint)})`)}. Config → ${c.path(CFG_PATH)}`);
  console.log(c.dim(`  Re-run ${c.command('icarus ingest')} for existing orgs to distill their content going forward.`));
}

// The guided, one-by-one flow: detect agents, ask per agent, then walk through memory-generation
// / embeddings / HIVEMIND as sequential explained steps — never a silent "run these 3 commands
// later" wall. Piped/non-interactive input works identically (makePrompter's non-TTY branch),
// just answered from stdin/env instead of a live terminal.
async function cmdSetup(_flags, cfg) {
  const { detectAgents, installClaudeCode, installCodex, installCursor, resolveIcarusCommand } = require('./mcp-install.js');
  console.log(`\n${heading('icarus setup')} ${c.dim('— guided, step by step. Answer or press enter to skip any step.')}\n`);
  // ONE prompter for the whole wizard: on piped/non-TTY input, makePrompter() does a single
  // fs.readFileSync(0) — a second instance mid-wizard would find the pipe already drained and
  // silently read nothing for every remaining question (a real bug, caught running this live).
  const ask = makePrompter();
  console.log(`${c.system(glyphs.diamond)} ${c.bold('Step 1/4')} ${c.dim('— coding agents on this machine')}\n`);
  const found = detectAgents().filter((a) => a.found);
  if (!found.length) {
    console.log(c.dim('  none detected (no ~/.claude.json, ~/.codex, or ~/.cursor found). Skipping.\n'));
  } else {
    const command = resolveIcarusCommand();
    const installers = { 'claude-code': installClaudeCode, codex: installCodex, cursor: installCursor };
    for (const { agent } of found) {
      const yn = (await ask(`  Register ICARUS as an MCP server for ${agent}? [Y/n]: `)).trim().toLowerCase();
      if (yn === 'n' || yn === 'no') { console.log(c.dim(`  · ${agent}: skipped`)); continue; }
      const r = installers[agent](command);
      console.log(r.installed ? `  ${ok(`${agent}: registered in ${c.path(r.path)}`)}` : c.dim(`  · ${agent}: ${r.reason}`));
    }
    if (found.some((a) => a.agent === 'codex')) {
      console.log(c.dim('  (Codex ChatGPT-subscription login via its app-server is a separate, not-yet-built'));
      console.log(c.dim('   integration — this only registered icarus as a plain MCP tool for it.)'));
    }
    console.log('');
  }

  console.log(`${c.system(glyphs.diamond)} ${c.bold('Step 2/4')} ${c.dim('— memory generation (distill ingested text into key facts)')}\n`);
  if (llmConfigured(cfg)) {
    console.log(c.dim(`  already configured (${cfg.llm.provider} @ ${cfg.llm.endpoint}) — skipping.\n`));
  } else {
    await cmdConnectLlm({ _: [] }, cfg, ask);
    console.log('');
  }

  console.log(`${c.system(glyphs.diamond)} ${c.bold('Step 3/4')} ${c.dim('— vector recall (semantic search on top of lexical/BM25)')}\n`);
  if (embeddingsConfigured(cfg)) {
    console.log(c.dim(`  already configured (${cfg.embeddings.model} @ ${cfg.embeddings.endpoint}) — skipping.\n`));
  } else {
    await cmdConnectEmbeddings({ _: [] }, cfg, ask);
    console.log('');
  }

  console.log(`${c.system(glyphs.diamond)} ${c.bold('Step 4/4')} ${c.dim('— ICARUS developer account (optional)')}\n`);
  if (cfg.developer?.signedIn) {
    console.log(c.dim('  developer credential already stored — skipping.\n'));
  } else if (/^y(es)?$/i.test(await ask('  Sign in with email or Google? Local memory needs no account. [y/N]: '))) {
    await cmdConnect({ _: [] }, cfg, ask);
    console.log('');
  }
  ask.close();

  const fresh = loadCfg();
  console.log(rule());
  console.log(heading('Setup summary'));
  console.log(`  ${c.dim('agents registered :')} ${found.filter((a) => a.found).length ? c.success('see above') : c.dim('none found')}`);
  console.log(`  ${c.dim('memory generation :')} ${llmConfigured(fresh) ? c.success(`on (${fresh.llm.provider})`) : c.dim('off (raw text)')}`);
  console.log(`  ${c.dim('vector recall     :')} ${embeddingsConfigured(fresh) ? c.success(`on (${fresh.embeddings.model})`) : c.dim('off (lexical/BM25)')}`);
  console.log(`  ${c.dim('HIVEMIND          :')} ${fresh.hivemind?.connected ? c.success('connected') : c.dim('not connected')}`);
  console.log(`\n${ok('All set.')} Try: ${c.command('icarus ingest <dir> --org <name>')}`);
}

// "Automatically enables skill generation" (as requested) has a real limit: ICARUS has no
// visibility into a coding-agent session on its own — no agent broadcasts its transcript to
// arbitrary local tools. What's actually automatable is the LAST step: given a transcript
// (stdin, a file, or a piped `--session-end` hook payload), distill it into a skill with zero
// interactive prompts. The "automatic" part is wiring THIS into an agent's own hook (e.g.
// Claude Code's SessionEnd hook piping its transcript here) — that's a one-line hook config on
// the agent's side, not something ICARUS can install into another tool's session lifecycle
// itself (same reasoning as never touching a Claude Code/Codex login session).
async function cmdSkill(flags, cfg) {
  const sub = flags._[0];
  const org = flags.org || 'default';
  if (sub === 'list') {
    const skills = skillList(org);
    if (!skills.length) return console.log(`no skills saved yet for org "${org}". Run: icarus skill save <file> --org ${org}`);
    console.log(`skills for "${org}":\n`);
    for (const s of skills) console.log(`  ${s.slug.padEnd(28)} ${s.description}`);
    return;
  }
  if (sub === 'save') {
    if (!llmConfigured(cfg)) {
      throw new Error('skill extraction needs a memory-generation provider — run `icarus connect-llm` first');
    }
    const file = flags._[1];
    const transcript = file ? fs.readFileSync(file, 'utf8') : fs.readFileSync(0, 'utf8');
    console.log('extracting skill...');
    const saved = await skillSave(transcript, org, cfg);
    if (!saved) throw new Error('extraction failed (bad key, provider error, or empty transcript) — no skill written');
    return console.log(`✓ skill saved: ${saved}`);
  }
  throw new Error('usage: icarus skill <save [file] --org <name> | list --org <name>>');
}

const SOURCE_NOTES = {
  keychain: 'the key store of this computer',
  keyfile: 'a key file kept apart from your data',
  passphrase: 'a passphrase you type, or set in ICARUS_PASSPHRASE',
};

/** `icarus init` asks for the key source; a script names it with --key-source. */
async function chooseKeySource(flags) {
  if (flags['key-source']) return flags['key-source'];
  if (flags['key-file']) return 'keyfile';
  const offered = keys.KEY_SOURCES.filter((s) => s !== 'keychain' || keys.keychainSupported());
  if (!process.stdin.isTTY) {
    throw new Error(`choose a key source: icarus init --key-source <${offered.join('|')}>`);
  }
  console.log(`${c.bold('Where should the key that protects your signing keys come from?')}`);
  offered.forEach((s, i) => console.log(`  ${i + 1}. ${s}  ${c.dim(SOURCE_NOTES[s])}${i === 0 ? c.dim(' (recommended)') : ''}`));
  const rl = readline.createInterface({ input: process.stdin, output: process.stdout });
  const answer = await new Promise((resolve) => rl.question(`choose 1-${offered.length} [1]: `, resolve));
  rl.close();
  const picked = offered[(answer.trim() ? Number(answer) : 1) - 1];
  if (!picked) throw new Error('no key source chosen; nothing was created');
  return picked;
}

async function cmdInit(flags, cfg) {
  if (keys.exists()) {
    throw new Error(`keys already exist (${c.path(keys.KEYS_DIR)}). See them with: icarus key show`);
  }
  const report = keys.init(cfg, { source: await chooseKeySource(flags), keyFile: flags['key-file'] });
  console.log(ok(`keys created, protected by ${SOURCE_NOTES[report.source]}.`));
  console.log(`  root fingerprint: ${report.fingerprint}`);
  if (report.keyFile) console.log(`  key file: ${report.keyFile}`);
  if (report.removedLegacySecrets.length) {
    console.log(`  removed the unprotected secret keys of the old version: ${report.removedLegacySecrets.join(', ')} (old signatures still verify)`);
  }
  console.log(c.dim('  Write the fingerprint down somewhere else. Set ICARUS_ROOT_FINGERPRINT to it, and a replaced key vault is refused.'));
  if (report.source === 'keyfile') console.log(c.dim('  Keep a copy of the key file apart from your data. Without it no new record can be signed.'));
}

function cmdKey(flags, cfg) {
  const sub = flags._[0];
  if (sub === 'show') {
    const s = keys.status();
    if (!s) return console.log(c.dim(`no keys yet. Run: ${c.command('icarus init')}`));
    console.log(`root fingerprint: ${s.fingerprint}${s.pinned ? c.dim('  (pinned)') : ''}`);
    console.log(`protected by:     ${SOURCE_NOTES[s.source]}${s.keyFile ? `  ${s.keyFile}` : ''}`);
    for (const [tenant, list] of Object.entries(s.tenants)) {
      for (const k of list) console.log(`  ${tenant.padEnd(24)} ${k.alg}  ${k.keyId}  ${k.active ? c.success('active') : c.dim('retired, still verifies')}`);
    }
    return;
  }
  if (sub === 'rotate') {
    if (!flags.org) throw new Error('usage: icarus key rotate --org <name> [--alg ML-DSA-87]');
    const id = keys.rotate(cfg, flags.org, flags.alg);
    return console.log(ok(`new signing key ${id} for "${c.path(flags.org)}". Earlier signatures still verify with the retired key.`));
  }
  if (sub === 'rewrap') {
    const result = keys.rewrap(cfg, { source: flags['key-source'], keyFile: flags['key-file'] });
    console.log(ok(`keys are now protected by ${SOURCE_NOTES[result.source]}. The signing keys themselves did not change.`));
    if (result.keyFile) console.log(`  key file: ${result.keyFile}`);
    return;
  }
  throw new Error('usage: icarus key <show|rotate --org <name>|rewrap [--key-source <source>]>');
}

// `icarus verify`: proof that records are what was signed. Each signature covers the record's
// text, vector, time, edges, its place in the store and how often it was rewritten; deletions are
// signed too. With a slot id one record is checked, without one the whole store, its audit log and
// the rollback anchor.
// Exit code: 0 nothing wrong, 2 tampering or damage, 3 rolled back to an earlier state.
async function cmdVerify(flags, cfg) {
  const org = flags.org || 'default';
  if (flags._[0] === undefined) return verifyWholeStore(org, cfg, flags.anchor);
  if (flags.anchor) throw new Error('--anchor checks the whole store: leave out the slot id');
  const slotId = Number(flags._[0]);
  if (!Number.isInteger(slotId) || slotId < 0) throw new Error('usage: icarus verify [<slot_id>] --org <name>');
  const r = await callOnDisk('verify_slot', { slot_id: slotId, org }, cfg);
  const where = `slot ${c.path(slotId)} in "${c.path(org)}"`;
  if (!r.signed) return console.log(c.dim(`slot ${slotId} in "${org}": no signature recorded.`));
  const older = r.legacy ? ' (0.1.x signature: covers the text only)' : '';
  if (r.valid) {
    const by = r.keyId ? ` ${r.alg || ''} key ${r.keyId}`.replace('  ', ' ') : '';
    const adopted = r.adopted ? ' Adopted at migration: unchanged since then, its origin is not proven.' : '';
    return console.log(ok(`${where}: signature valid${r.deleted ? ', signed deletion' : ''}.${by ? c.dim(` Signed with${by}.`) : ''}${adopted}${older}`));
  }
  console.log(err(`${where}: signature ${c.bold('INVALID')}: ${r.reason || 'the content does not match what was signed'}.${older}`));
  process.exitCode = 2;
}

/** One line on what the rollback anchor says. Returns 3 when the store is older than it, and 2
 * when the anchor kept for it was altered or damaged. */
function printRollback(org, rollback) {
  if (rollback.status === 'rolled_back') {
    console.log(err(`store "${c.path(org)}" was ${c.bold('ROLLED BACK')}: ${rollback.reason}.`));
    console.log(c.dim(`  Writing is refused. If this copy was put back on purpose: icarus anchor accept --org ${org}`));
    return 3;
  }
  if (rollback.status === 'damaged') {
    console.log(err(`store "${c.path(org)}": ${rollback.reason}, so a rollback cannot be ruled out.`));
    console.log(c.dim(`  Writing is refused. If this copy of the store is right: icarus anchor accept --org ${org}`));
    return 2;
  }
  if (rollback.status === 'matches') console.log(c.dim(`  not rolled back: at or after write ${rollback.write}, the last one its anchor saw.`));
  else console.log(c.dim(`  rollback not checked: ${rollback.reason}.`));
  return 0;
}

function printAudit(org, audit) {
  for (const f of audit.failures) console.log(err(`audit log of "${c.path(org)}": ${f}`));
  console.log(c.dim(`  audit log: ${audit.entries} writes, ${audit.checkpointed} under a signed checkpoint, ${audit.failures.length} failures.`));
  return audit.failures.length ? 2 : 0;
}

function readAnchorFile(file) {
  try { return fs.readFileSync(file, 'utf8'); } catch (e) { throw new Error(`cannot read the anchor file: ${e.message}`); }
}

async function verifyWholeStore(org, cfg, anchorFile) {
  const anchor = anchorFile ? readAnchorFile(anchorFile) : null;
  const r = await callOnDisk('verify_store', { org }, cfg);
  if (r.storeError) console.log(err(`store "${c.path(org)}": ${r.storeError}`));
  for (const f of r.failures) console.log(err(`slot ${c.path(f.slotId)}: ${f.reason}`));
  const adopted = r.adopted ? ` (${r.adopted} adopted at migration, not proven)` : '';
  console.log(`${r.verified} verified${adopted}, ${r.deleted} signed deletions, ${r.unsigned.length} unsigned, ${r.failures.length} failed.`);
  if (r.legacy) console.log(c.dim(`This store was written by 0.1.x: it can be read, not written, until it is migrated: icarus migrate store --org ${org}`));
  else if (!r.encrypted) console.log(c.dim(`This store is not encrypted: it can be read, not written, until it is migrated: icarus migrate store --org ${org}`));
  else if (r.unsigned.length) console.log(c.dim(`Unsigned records are held back from recall. See them with: icarus migrate store --org ${org} --dry-run`));
  if (r.audit) printAudit(org, r.audit);
  let rolledBack = 0;
  if (!r.legacy) {
    rolledBack = printRollback(org, r.rollback);
    // A store that cannot be read cannot be held against an anchor; the verdict stays "altered".
    if (anchor && !r.storeError) {
      const given = await callOnDisk('anchor_check', { org, anchor }, cfg);
      console.log(c.dim(`  against ${anchorFile}:`));
      rolledBack = printRollback(org, given) || rolledBack;
    }
  }
  const tampered = !!r.storeError || r.failures.length > 0 || r.unsigned.length > 0
    || r.legacy || (r.audit?.failures.length > 0) || rolledBack === 2;
  if (tampered) {
    console.log(err(`store "${c.path(org)}" did ${c.bold('NOT')} verify.`));
    process.exitCode = 2;
  } else if (rolledBack) {
    console.log(err(`store "${c.path(org)}" did ${c.bold('NOT')} verify.`));
    process.exitCode = 3;
  } else {
    console.log(ok(`store "${c.path(org)}": every record and the audit log verify.`));
  }
}

// `icarus audit`: the signed log of writes. Every write is one entry, chained to the one before and
// signed; checkpoints sign the chain with a second algorithm (SLH-DSA, FIPS 205). `icarus verify`
// checks records against what was signed; this shows and checks the sequence of writes.
async function cmdAudit(flags, cfg) {
  const sub = flags._[0];
  const org = flags.org || 'default';
  if (sub === 'checkpoint') {
    const { write } = await callMemory('audit_checkpoint', { org }, cfg);
    return console.log(ok(`checkpoint signed for "${c.path(org)}" at write ${c.bold(write)}.`));
  }
  if (sub === 'log') {
    const from = flags.from === undefined ? 1 : Number(flags.from);
    const limit = flags.limit === undefined ? 100 : Number(flags.limit);
    if (!Number.isInteger(from) || from < 1 || !Number.isInteger(limit) || limit < 1) {
      throw new Error('usage: icarus audit log [--from <write>] [--limit <n>] --org <name>');
    }
    const rows = await callOnDisk('audit_list', { org, from, limit }, cfg);
    for (const row of rows) {
      const slots = row.slots.length > 8 ? `${row.slots.slice(0, 8).join(',')},… (${row.slots.length})` : row.slots.join(',');
      console.log(`${String(row.write).padStart(6)}  ${new Date(row.timeMs).toISOString()}  ${row.op.padEnd(12)} ${row.source.padEnd(9)} slots ${slots || '-'}  ${c.dim(`${row.alg} ${row.keyId}`)}`);
    }
    if (!rows.length) console.log(c.dim(`org "${org}": no writes from number ${from} on.`));
    return;
  }
  if (sub === 'erasures') {
    // Not per org: the log sits beside the key vault and holds every erasure made here.
    const rows = require('./keys.js').erasureLog();
    if (!rows.length) return console.log(c.dim('no erasures recorded here.'));
    for (const r of rows) {
      const when = new Date(r.at * 1000).toISOString();
      const check = r.verified ? 'signature verified' : 'NOT VERIFIED';
      console.log(`${when}  erased "${c.path(r.tenant)}"  last write ${r.epoch}  store ${r.store.slice(0, 12)}  key ${r.keyId}  ${check}`);
    }
    if (rows.some((r) => !r.verified)) process.exitCode = 2;
    return;
  }
  if (sub === 'verify') {
    const r = await callOnDisk('audit_verify', { org }, cfg);
    if (r.legacy) return printLegacyChain(org, r.chain);
    if (r.storeError) console.log(err(`store "${c.path(org)}": ${r.storeError}`));
    let code = r.audit ? printAudit(org, r.audit) : 0;
    if (r.storeError) code = 2;
    const rolledBack = printRollback(org, r.rollback);
    code = code || rolledBack;
    if (code) process.exitCode = code;
    else console.log(ok(r.audit ? 'the audit log is complete and matches the store.' : `org "${org}": no writes yet.`));
    return;
  }
  throw new Error('usage: icarus audit <verify|log|checkpoint> --org <name>, or icarus audit erasures');
}

/** `icarus erase --org <name>`: the erasure. The org's data key and signing secrets are destroyed,
 * a signed erasure record (no memory text) is logged beside the key vault, and the store is
 * removed. Needs the name typed, or given again with --confirm <name>; a piped answer is not
 * enough. */
async function cmdErase(flags, cfg) {
  const org = flags.org;
  if (!org) throw new Error('usage: icarus erase --org <name> [--confirm <name>]');
  if (flags.confirm !== org) {
    if (!process.stdin.isTTY) throw new Error(`erasing "${org}" needs --confirm ${org}: the name is typed, never piped`);
    console.log(warn(`Erasing "${org}" destroys its key for good. Its memories cannot be read again, not even from backups made with that key.`));
    const ask = makePrompter();
    const typed = await ask(`Type "${org}" to erase it: `);
    if (ask.close) ask.close();
    if (typed !== org) throw new Error('not erased: the name did not match. Nothing was changed.');
  }
  const r = await callOnDisk('erase_org', { org }, cfg);
  console.log(ok(`"${c.path(org)}" erased${r.resumed ? ' (an earlier run had started it; this run finished it)' : ''}.`));
  console.log(`  erasure record: ${c.path(r.log)} (signed ${new Date(r.at * 1000).toISOString()}, last write ${r.epoch})`);
  console.log(c.dim('  The key is destroyed. A copy of vault.json or a backup made before this still holds the key: see SECURITY.md.'));
}

/** `icarus export --org <name> --out <file> [--plaintext]` writes the store to a new file, after
 * checking it. Sealed under the org's key unless --plaintext is given. `icarus export restore <file>
 * --into <folder>` puts a sealed export back as an encrypted store folder. */
async function cmdExport(flags, cfg) {
  if (flags._[0] === 'restore') {
    const backup = flags._[1];
    if (!backup || !flags.into) throw new Error('usage: icarus export restore <file> --into <folder>');
    const tenant = require('./keys.js').restoreExport(cfg, path.resolve(backup), path.resolve(flags.into));
    console.log(ok(`restored the encrypted store "${tenant}" into ${c.path(path.join(path.resolve(flags.into), tenant))}`));
    console.log(c.dim('  It stays encrypted under the same key. Point ICARUS_HOME data at that folder to use it.'));
    return;
  }
  const org = flags.org;
  const out = flags.out;
  if (!org || !out) throw new Error('usage: icarus export --org <name> --out <file> [--plaintext]\n       icarus export restore <file> --into <folder>');
  const plaintext = !!flags.plaintext;
  const r = await callOnDisk('export_org', { org, out: path.resolve(out), plaintext }, cfg);
  if (r.plaintext) {
    console.log(warn(`PLAINTEXT export: ${r.verified} memories of "${org}", their text readable, written to ${c.path(r.path)} (mode 0600). Anyone who reads that file reads the memories.`));
  } else {
    console.log(ok(`sealed export of "${org}": ${r.verified} memories verified and written to ${c.path(r.path)} (${r.bytes} bytes). Encrypted under the org's key; it holds no readable text.`));
  }
}

/** The hash chain 0.1.x kept, for a store that is not migrated yet. */
function printLegacyChain(org, r) {
  if (!r.entries) return console.log(c.dim(`org "${org}": no audit entries from 0.1.x.`));
  console.log(`${c.bold(r.entries)} audit entries written by 0.1.x for "${c.path(org)}".`);
  if (!r.chainValid) {
    console.log(err(`${c.bold('CHAIN BROKEN')} at entry ${r.brokenAt}: an entry was edited, reordered or deleted.`));
    process.exitCode = 2;
    return;
  }
  console.log(ok('hash chain unbroken. 0.1.x signed only its checkpoints, not each entry.'));
  if (r.checkpoint) {
    console.log(`  ${c.dim('latest checkpoint:')} entry ${r.checkpoint.seq}, signature ${r.checkpoint.valid ? c.success('valid') : c.error('INVALID')} (${r.checkpoint.signedAt})`);
    if (!r.checkpoint.valid) process.exitCode = 2;
  }
}

// `icarus anchor`: the rollback anchor is the last write seen of a store, kept outside the store.
// A copy kept somewhere else (`anchor export`) catches a restore of everything on this machine.
async function cmdAnchor(flags, cfg) {
  const sub = flags._[0];
  const org = flags.org || 'default';
  if (sub === 'export') {
    const anchor = await callOnDisk('anchor_export', { org }, cfg);
    if (!flags.out) return console.log(anchor);
    fs.writeFileSync(flags.out, `${anchor}\n`, { flag: 'wx', mode: 0o600 });
    return console.log(ok(`anchor of "${c.path(org)}" written to ${c.path(flags.out)}. Keep it away from this machine.`));
  }
  if (sub === 'accept') {
    if (!flags.yes) {
      if (!process.stdin.isTTY) throw new Error('accepting a rolled back store needs --yes');
      const rl = readline.createInterface({ input: process.stdin, output: process.stdout });
      const answer = await new Promise((resolve) => rl.question(
        `Accept "${org}" as it is now? Writes made after this copy are gone for good. Type yes: `, resolve));
      rl.close();
      if (answer.trim().toLowerCase() !== 'yes') return console.log(c.dim('nothing changed.'));
    }
    const { write } = await callMemory('anchor_accept', { org }, cfg);
    return console.log(ok(`"${c.path(org)}" accepted as it is. The audit log records it as write ${write}.`));
  }
  if (sub === 'push') {
    const server = require('./server.js');
    const anchor = await callOnDisk('anchor_export', { org }, cfg);
    const answer = await server.witnessRequest(flags.server, { method: 'PUT', anchor, ...witnessAccess(flags) });
    if (answer.status === 200) return console.log(ok(`the witness holds "${c.path(org)}" at write ${answer.body.epoch}.`));
    console.log(err(`the witness refused this anchor: ${answer.body.error}.`));
    process.exitCode = answer.status === 409 ? 3 : 1;
    return;
  }
  if (sub === 'witness') {
    const server = require('./server.js');
    const answer = await server.witnessRequest(flags.server, witnessAccess(flags));
    if (answer.status !== 200) {
      console.log(err(`rollback not checked: the witness answered ${answer.body.error}.`));
      process.exitCode = answer.status === 404 ? 5 : 1;
      return;
    }
    const rollback = await callOnDisk('anchor_check', { org, anchor: JSON.stringify(answer.body) }, cfg);
    process.exitCode = printRollback(org, rollback) || (rollback.status === 'matches' ? 0 : 5);
    return;
  }
  throw new Error('usage: icarus anchor <export [--out <file>]|accept [--yes]|push --server <url>|witness --server <url>> --org <name>');
}

/** The token is read from the environment or a file, never from the command line, which other
 * users of the machine can see. */
function witnessAccess(flags) {
  const token = flags['token-file'] ? fs.readFileSync(flags['token-file'], 'utf8').trim() : process.env.ICARUS_SERVER_TOKEN;
  return { token, ca: flags.ca ? fs.readFileSync(flags.ca) : undefined };
}

const SERVER_USAGE = `usage: icarus server setup --org <name> [--host 127.0.0.1] [--port 8443] [--cert <file> --key <file>] [--days 90] [--no-start]
       icarus server start --cert <file> --key <file> [--host 127.0.0.1] [--port 8443]
       icarus server token create --org <name> [--role verify|witness] [--days 90] [--name <label>]
       icarus server token list
       icarus server token revoke <id>
       icarus server anchor reset --org <name>`;

async function cmdServer(flags, cfg) {
  const server = require('./server.js');
  const tokens = require('./server-tokens.js');
  const [sub, action, id] = flags._;
  if (sub === 'worker') return server.worker(); // started by the server itself
  if (sub === 'start') {
    await server.start(cfg, { cert: flags.cert, key: flags.key, host: flags.host, port: flags.port });
    return;
  }
  if (sub === 'setup') {
    const host = flags.host || '127.0.0.1';
    const port = flags.port || server.DEFAULT_PORT;
    const ready = server.setup(cfg, { org: flags.org, host, cert: flags.cert, key: flags.key, tokenDays: flags.days, name: flags.name });
    console.log(ok(`server ready for "${c.path(flags.org)}" at https://${host}:${port}`));
    console.log(`  certificate: ${ready.cert}${ready.generated ? c.dim('  (self-signed, made now)') : ''}`);
    console.log(`  key:         ${ready.key}`);
    console.log(`  token ${ready.token.id} (verify, valid until ${ready.token.expires}). It is shown once:`);
    console.log(ready.token.token);
    console.log(c.dim(`  check it: curl --cacert ${ready.cert} https://${host}:${port}/health  (curl needs OpenSSL 3.5 or newer for the hybrid key exchange)`));
    if (flags['no-start']) return console.log(c.dim('  not started (--no-start): run the start command below when you are ready.'));
    console.log(c.dim(`  start: icarus server start --cert ${ready.cert} --key ${ready.key} --host ${host} --port ${port}`));
    await server.start(cfg, { cert: ready.cert, key: ready.key, host, port });
    return;
  }
  if (sub === 'token' && action === 'create') {
    const made = tokens.create(cfg, { org: flags.org, role: flags.role, days: flags.days, name: flags.name });
    console.log(ok(`token ${made.id} for "${c.path(made.org)}" (${made.role}), valid until ${made.expires}. It is shown once:`));
    return console.log(made.token);
  }
  if (sub === 'token' && action === 'list') {
    const all = tokens.list();
    if (!all.length) return console.log(c.dim('no tokens.'));
    for (const t of all) console.log(`${t.id}  ${t.org}  ${t.role}  ${t.expired ? 'expired' : 'until'} ${t.expires}${t.name ? `  ${t.name}` : ''}`);
    return;
  }
  if (sub === 'token' && action === 'revoke' && id) {
    tokens.revoke(id);
    return console.log(ok(`token ${id} revoked.`));
  }
  if (sub === 'anchor' && action === 'reset' && flags.org) {
    server.resetWitness(flags.org);
    return console.log(ok(`the witness forgot "${c.path(flags.org)}": it takes the next anchor shown.`));
  }
  throw new Error(SERVER_USAGE);
}

// `icarus hook session-end` — the automatic-skill-generation counterpart to `icarus skill save`,
// wired as a real Claude Code SessionEnd hook (verified against actual Claude Code hook docs,
// not guessed): Claude Code writes {session_id, transcript_path, cwd, hook_event_name} as JSON on
// stdin when a session ends. transcript_path is Claude Code's own real transcript.jsonl for that
// session; parseClaudeTranscript() turns it into readable text for extractSkill(). Org defaults
// to the basename of `cwd` (the project directory) so skills naturally group by project, not by
// a single catch-all "default" bucket, unless overridden.
//
// Real, documented caveat this has to account for: the transcript file is written
// ASYNCHRONOUSLY and may still be lagging behind the actual last turn at the moment SessionEnd
// fires — so this polls for the file's size to stabilize (unchanged across two checks) for a few
// seconds before parsing, rather than reading whatever partial content exists the instant the
// hook starts. Never throws past that: a hook that fails must not block or error out a user's
// session close, so every failure path here just logs and exits 0.
function sleep(ms) { return new Promise((r) => setTimeout(r, ms)); }
async function waitForStableFile(p, attempts = 6, intervalMs = 500) {
  let lastSize = -1;
  for (let i = 0; i < attempts; i++) {
    let size;
    try { size = fs.statSync(p).size; } catch (_) { size = -1; }
    if (size !== -1 && size === lastSize) return true;
    lastSize = size;
    await sleep(intervalMs);
  }
  return fs.existsSync(p);
}
async function cmdHookSessionEnd(_flags, cfg) {
  let hookData;
  try { hookData = parseHookPayload(readStdinBounded()); } catch (_) { console.error('icarus hook session-end: no valid JSON on stdin, skipping.'); return; }
  // Both are paths or names from the payload: anything that is not a string is ignored, never passed on.
  const transcriptPath = typeof hookData.transcript_path === 'string' ? hookData.transcript_path : '';
  const cwd = typeof hookData.cwd === 'string' ? hookData.cwd : '';
  if (!transcriptPath) { console.error('icarus hook session-end: no transcript_path in hook payload, skipping.'); return; }
  if (!llmConfigured(cfg)) return; // silent — this only fires automatically; no key configured means nothing to do, not an error
  await waitForStableFile(transcriptPath);
  const transcript = parseClaudeTranscript(transcriptPath);
  if (!transcript.trim()) { console.error('icarus hook session-end: empty transcript after parsing, skipping.'); return; }
  const org = process.env.ICARUS_HOOK_ORG || (cwd ? path.basename(cwd) : 'default');
  try {
    const saved = await skillSave(transcript, org, cfg);
    if (saved) console.error(`icarus: skill auto-saved from session → ${saved}`); // stderr: SessionEnd's stdout isn't shown to the user
  } catch (e) {
    console.error('icarus hook session-end: extraction failed —', e.message);
  }
}

// The PATH line install.sh's ensure_path() appends — same literal string, so removal matches
// exactly what was added, never a fuzzy/regex guess at "any icarus-looking PATH export" that
// could delete something a user wrote themselves.
function pathLine() {
  return `export PATH="${path.join(HOME, 'bin')}:$PATH"`;
}
const PATH_MARKER_START = '# >>> ICARUS PATH >>>';
const PATH_MARKER_END = '# <<< ICARUS PATH <<<';
function shellRcFiles() {
  const h = os.homedir();
  return [
    path.join(h, '.zshrc'), path.join(h, '.bashrc'), path.join(h, '.profile'),
    path.join(h, '.bash_profile'), path.join(h, '.bash_login'),
  ].filter((p) => fs.existsSync(p));
}
function removeIcarusPathBlock(content, line) {
  const lines = content.split('\n');
  const kept = [];
  let inside = false;
  for (const current of lines) {
    if (current === PATH_MARKER_START) { inside = true; continue; }
    if (inside && current === PATH_MARKER_END) { inside = false; continue; }
    if (!inside && current.trim() !== line) kept.push(current);
  }
  return kept.join('\n');
}

function dirSizeMb(dir) {
  let bytes = 0;
  try {
    (function rec(d) {
      for (const e of fs.readdirSync(d, { withFileTypes: true })) {
        const p = path.join(d, e.name);
        if (e.isDirectory()) rec(p);
        else { try { bytes += fs.statSync(p).size; } catch (_) { /* race */ } }
      }
    })(dir);
  } catch (_) { /* dir vanished mid-walk, or never existed */ }
  return (bytes / 1e6).toFixed(1);
}

// Real uninstall — everything install.sh/setup ever wrote, and nothing else. Detect-then-confirm-
// then-remove, same shape as the rest of this CLI's destructive-adjacent commands: show exactly
// what will happen before doing it, `--yes` skips the prompt for scripted use.
async function cmdPrune(flags, _cfg) {
  const { detectRemovable, removeAll } = require('./mcp-install.js');
  const icarusExists = fs.existsSync(HOME);
  const line = pathLine();
  const rcHits = shellRcFiles().filter((rc) => {
    const content = fs.readFileSync(rc, 'utf8');
    return content.includes(line) || content.includes(PATH_MARKER_START);
  });
  const mcpHits = detectRemovable().filter((r) => r.found);

  console.log(`${heading('icarus prune')} — this will remove:\n`);
  if (icarusExists) console.log(`  ${c.error(glyphs.ballotX)} ${c.path(HOME)} (${dirSizeMb(HOME)} MB — bin, config, data, src)`);
  else console.log(c.dim(`  · ${HOME} — not found, nothing to remove`));
  for (const rc of rcHits) console.log(`  ${c.error(glyphs.ballotX)} PATH line in ${c.path(rc)}`);
  for (const r of mcpHits) console.log(`  ${c.error(glyphs.ballotX)} MCP entr${r.entries.length > 1 ? 'ies' : 'y'} (${r.entries.join(', ')}) in ${c.path(r.path)}`);
  if (!icarusExists && !rcHits.length && !mcpHits.length) {
    return console.log(c.dim('\nNothing found — icarus is already fully removed.'));
  }
  console.log(c.bold(c.error('\nData in ~/.icarus/data (ingested memories) and any HIVEMIND connection token go with it — this is not reversible.')));

  if (!flags.yes) {
    const ask = makePrompter();
    const ans = (await ask('\nProceed? [y/N] ')).trim().toLowerCase();
    ask.close();
    if (ans !== 'y' && ans !== 'yes') return console.log(c.dim('Aborted — nothing removed.'));
  }

  const removed = removeAll();
  for (const r of removed) if (r.removed) console.log(ok(`removed icarus MCP registration from ${c.path(r.path)}`));
  for (const rc of rcHits) {
    const content = fs.readFileSync(rc, 'utf8');
    fs.writeFileSync(rc, removeIcarusPathBlock(content, line));
    console.log(ok(`removed PATH line from ${c.path(rc)}`));
  }
  if (icarusExists) {
    fs.rmSync(HOME, { recursive: true, force: true });
    console.log(ok(`removed ${c.path(HOME)}`));
  }
  console.log(c.dim('\nicarus fully removed from this machine. Restart any open Claude Code/Cursor/Codex session to drop the MCP registration.'));
}

async function cmdMcpServe(_flags, _cfg) {
  // Lazy require: @modelcontextprotocol/sdk is only needed for this one subcommand, so every
  // other command (ingest/recall/status/...) stays dependency-free at require-time.
  await require('./mcp-serve.js').run();
}

async function cmdMcpInstall(flags, cfg) {
  // flags._[0] is still "install" here (mneme-cli's own `mcp` case reads it as `sub` but never
  // consumes it from the array) -- run()'s own agent-name arg needs it shifted off, or
  // `icarus mcp install claude` would read "install" itself as the agent name, not "claude".
  await require('./mcp-install.js').run({ ...flags, _: flags._.slice(1) }, cfg);
}

async function cmdTelemetry(flags, cfg) {
  const sub = flags._[0] || 'status';
  if (sub === 'status') return console.log(JSON.stringify(telemetry.status(HOME, cfg), null, 2));
  if (sub === 'enable') {
    const state = telemetry.enable(cfg, saveCfg, flags.endpoint);
    console.log(ok('anonymous telemetry enabled — only aggregate lifecycle metadata is queued.'));
    console.log(c.dim(`  endpoint: ${state.endpoint}`));
    console.log(c.dim('  never sent: memories, prompts, repository paths, source code, credentials, or IP-derived identity.'));
    telemetry.record(HOME, cfg, 'installed', { version: ICARUS_VERSION, profile: cfg.installation?.profile || 'memory' });
    return;
  }
  if (sub === 'disable') {
    telemetry.disable(cfg, saveCfg);
    return console.log(ok('anonymous telemetry disabled. Queued events remain local and will not be sent.'));
  }
  if (sub === 'flush') {
    const result = await telemetry.flush(HOME, cfg);
    return console.log(ok(`telemetry flush complete (${result.sent} event(s) sent).`));
  }
  throw new Error('usage: icarus telemetry <enable|disable|status|flush> [--endpoint https://…]');
}

async function cmdDaemon(flags, _cfg) {
  // Lazy require: daemon.js's own deps (http, child_process) are core Node, but keep the
  // require lazy anyway for consistency — the daemon subcommands are the only callers.
  const daemon = require('./daemon.js');
  const sub = flags._[0];
  // Compiled binary spawn: `icarus daemon --run <port>`. launchd may omit the port.
  if (Object.prototype.hasOwnProperty.call(flags, 'run') || sub === 'run' || sub === '--run') {
    const { defaultPort } = require('./daemon-client.js');
    const port = Number(flags.run) || Number(sub === 'run' || sub === '--run' ? flags._[1] : 0) || Number(process.env.ICARUS_DAEMON_PORT) || defaultPort();
    return daemon.run(port);
  }
  if (sub === 'start') return daemon.start(flags);
  if (sub === 'stop') return daemon.stop();
  if (sub === 'status') return daemon.status();
  throw new Error('usage: icarus daemon <start|stop|status|--run> [--port 8137]');
}

async function main() {
  const [cmd, ...rest] = process.argv.slice(2);
  const flags = parseFlags(rest);

  // `--version` before anything else: release automation has to be able to ask a freshly
  // built binary what it is, and prove it matches the tag it was published under. That check
  // must not depend on config being loadable, a shard existing, or the addon being present —
  // so it is answered here, ahead of loadCfg(), and prints ONLY the bare version so callers
  // can compare it directly instead of parsing a banner.
  if (cmd === '--version' || cmd === '-v' || cmd === 'version') {
    console.log(ICARUS_VERSION);
    return;
  }

  setAuditSource('cli');
  const cfg = loadCfg();
  try {
    // Bare `icarus` (no subcommand) on a real TTY launches the interactive shell instead of the
    // help text — matches the "grok-build-style boxed banner + /slash-command REPL" request.
    // Piped/non-TTY invocations (scripts, CI) keep falling through to the plain-text help below —
    // a slash-command shell has no meaning without a terminal to type into.
    if (cmd === undefined && process.stdout.isTTY && process.stdin.isTTY) {
      await require('./tui.js').run();
      return;
    }
    // Only a command a person typed may ask for a passphrase.
    keys.allowPrompt(process.stdin.isTTY && process.stderr.isTTY && !['mcp-serve', 'daemon', 'hook', 'mcp'].includes(cmd) && !(cmd === 'server' && ['worker', 'start'].includes(rest[0])));
    switch (cmd) {
      case 'init': await cmdInit(flags, cfg); break;
      case 'key': cmdKey(flags, cfg); break;
      case 'ingest': await cmdIngest(flags, cfg); break;
      case 'recall': await cmdRecall(flags, cfg); break;
      case 'save': await cmdSave(flags, cfg); break;
      case 'status': await cmdStatus(flags, cfg); break;
      case 'compact': await cmdCompact(flags, cfg); break;
      case 'train-pq': await cmdTrainPq(flags, cfg); break;
      case 'connect': await cmdConnect(flags, cfg); break;
      case 'connect-embeddings': await cmdConnectEmbeddings(flags, cfg); break;
      case 'connect-llm': await cmdConnectLlm(flags, cfg); break;
      case 'setup': await cmdSetup(flags, cfg); break;
      case 'telemetry': await cmdTelemetry(flags, cfg); break;
      case 'mcp-serve': await cmdMcpServe(flags, cfg); break;
      case 'mcp': {
        const sub = flags._[0];
        if (sub === 'install') await cmdMcpInstall(flags, cfg);
        else if (sub === 'serve') await cmdMcpServe(flags, cfg);
        else throw new Error('usage: icarus mcp <install|serve>');
        break;
      }
      case 'daemon': await cmdDaemon(flags, cfg); break;
      case 'server': await cmdServer(flags, cfg); break;
      case 'backup': {
        const report = require('./cli-lib.js').backupMemoryShards(cfg);
        console.log(ok(`backed up ${report.copies.length} shard tree(s) → ${c.path(report.dest)}`));
        for (const dir of report.plain) console.log(warn(`${dir} is not encrypted: migrate the store it is a copy of, then remove this copy.`));
        break;
      }
      case 'prune': await cmdPrune(flags, cfg); break;
      case 'erase': await cmdErase(flags, cfg); break;
      case 'export': await cmdExport(flags, cfg); break;
      case 'hook': {
        const sub = flags._[0];
        if (sub === 'session-end') await cmdHookSessionEnd(flags, cfg);
        else throw new Error('usage: icarus hook session-end   (reads Claude Code\'s SessionEnd JSON payload from stdin)');
        break;
      }
      case 'harness': await cmdHarness(flags, cfg); break;
      case 'migrate':
        // Asking for help must never run a migration (F11 finding: `migrate --help` migrated).
        if ('help' in flags || 'h' in flags || flags._[0] === 'help') console.log(MIGRATE_USAGE);
        else if (flags._[0] === 'store') await cmdMigrateStore(flags, cfg);
        else if (flags._[0] === 'restore') cmdMigrateRestore(flags, cfg);
        else if (flags._[0] === undefined && !flags.org) cmdMigrate(flags);
        else throw new Error(`${MIGRATE_USAGE}\n       icarus migrate [--dry-run] [--agent <name>] [--repo <dir>]   (harness files)`);
        break;
      case 'doctor': cmdDoctor(flags); break;
      case 'policy': cmdPolicy(flags); break;
      case 'task': cmdTask(flags); break;
      case 'context': cmdContext(flags); break;
      case 'sync': await cmdSync(flags, cfg); break;
      case 'run': await cmdRun(flags); break;
      case 'harness-skill': await cmdHarnessSkill(flags); break;
      case 'learn': await cmdHarnessSkill(flags, 'learn'); break;
      case 'graph': await require('./graph.js').run(flags); break;
      case 'skill': await cmdSkill(flags, cfg); break;
      case 'verify': await cmdVerify(flags, cfg); break;
      case 'audit': await cmdAudit(flags, cfg); break;
      case 'anchor': await cmdAnchor(flags, cfg); break;
      case 'update': await cmdUpdate(flags, cfg); break;
      default:
        console.log(colorizeHelp(`icarus — memory filesystem CLI (the .amr engine)

  Run "icarus" with no arguments on a real terminal for an interactive shell (/ingest, /recall,
  /status, /connect as slash commands) instead of one-shot subcommands below.

  icarus ingest <dir> --org <name> [--full]
                                        extract + embed + store a folder. If icarus connect has a
                                        HIVEMIND token, routes through HIVEMIND's real API
                                        instead of the local engine — accepts everything the
                                        server itself supports (pdf/docx/xlsx/pptx/images/audio),
                                        a broader set than the local engine's text-only formats.
                                        By default the server's chunked segment TEXT is pulled
                                        back and re-embedded + stored in the LOCAL shard too
                                        (--no-mirror to skip and stay purely server-side) — the
                                        server never exposes its own embedding vectors over HTTP
                                        (confirmed absent), so this is cloud chunking + local
                                        re-embedding, not cloud embedding. HIVEMIND is used as a
                                        stateless extraction PIPELINE only: once mirrored locally,
                                        icarus deletes the document it just created server-side
                                        (--keep-cloud to skip that and leave it there) -- a
                                        pre-existing duplicate found server-side is never deleted,
                                        only what this run itself created.
                                        --local forces the local .amr engine even if connected.
                                        Connected ingest is evidence-only by default (fast; no
                                        memory/entity generation). Pass --full for both.
                                        --force matches the real FE's own force field (bypass
                                        dedup) -- not yet read server-side, sent to match the
                                        real contract exactly.
  icarus recall "<query>" --org <name> [--k 5] [--pq]
                                        LOCAL ONLY, always -- never routes to HIVEMIND's shared
                                        recall (a real cross-tenant leak was found there: other
                                        orgs' private content came back for this org's queries).
                                        Dense (HNSW, when a bounded auxiliary embedding is
                                        available) and lexical (BM25) results merge via Reciprocal
                                        Rank Fusion. A connected bge-reranker-v2-m3 may refine
                                        that local result. Provider timeout/failure silently keeps
                                        lexical/RRF retrieval; vectors and reranking never block
                                        ingest or recall.
  icarus save "<text>" --org <name> [--cloud]
                                        LOCAL ONLY by default -- real embedding, stored in the
                                        local .amr shard, never touches HIVEMIND's cloud memory
                                        box on its own. --cloud opts back in explicitly: a real,
                                        permanent HIVEMIND memory too (mode:'atomic', full
                                        smart-router + contradiction-check, same primitive MCP
                                        save_memory uses) -- still mirrored locally either way, so
                                        icarus recall keeps working regardless.
  icarus compact --org <name>          reclaim deleted memories' bytes
  icarus train-pq --org <name> [--seed 42]
                                        train PQ codebook -> enables --pq recall (see below)
  icarus status                        shards + disk usage
  icarus learn propose --file <skill.json> [--repo <dir>]
                                        submit a reusable, untrusted coding procedure backed by
                                        sealed governed tasks; it cannot enter agent context yet.
  icarus learn brief --task <TASK-ID> [--repo <dir>]
                                        derive a bounded skill-authoring brief from a sealed task;
                                        give it to a coding agent to draft an untrusted proposal.
  icarus learn capture --task <TASK-ID> [--repo <dir>]
                                        derive receipt-bound facts for an explicitly reviewed
                                        local learning memory; never writes model prose itself.
  icarus learn save-capture <CAPTURE-ID> --digest <digest> --file <memory.json> [--org <name>]
                                        validate the reviewed draft, persist it locally with
                                        immutable provenance tags, and record its AMR memory id.
  icarus learn evaluate <id> --replay-task <TASK-ID> --baseline-task <TASK-ID> [--repo <dir>]
                                        compare an independently sealed replay against a distinct
                                        same-type baseline; qualifying low-risk evidence auto-promotes.
  icarus learn outcome <id> --task <TASK-ID> [--repo <dir>]
                                        record the native terminal outcome of a task that
                                        checkpointed an active skill; outcome is never agent prose.
  icarus learn review [--repo <dir>]
                                        demote active skills with 3 native failures, a safety
                                        violation, incompatible policy/schema, or stale proof.
  icarus learn promote <id> [--approval <id>] [--repo <dir>]
                                        activate a replay-verified procedure. High-risk skills
                                        require an attributable owner approval.
  icarus learn retire <id> --reason <text> --approval <id> [--repo <dir>]
                                        remove a stale or unsafe procedure from future governed
                                        context while preserving its approval-backed audit trail.
                                        harness-skill remains a compatibility alias.
  icarus setup                         guided, one-by-one wizard: detect coding agents, connect
                                        memory generation, embeddings, optional developer identity
  icarus connect [--oauth-only] [--logout]
                                        optional SINGULANCE developer sign-in via email or Google.
                                        Returns to this terminal; no purchase or workspace needed.
                                        HIVEMIND_URL overrides the sign-in issuer.
                                        --logout removes the local developer credential.
  icarus connect --token <key> [--api-url <url>]
                                        explicit existing customer API connection, separate from
                                        developer identity. Hosted capabilities require permission.
  icarus telemetry <enable|disable|status|flush>
                                        opt-in anonymous lifecycle metrics. Never sends source,
                                        prompts, memory content, repository paths, or credentials.
  icarus connect-embeddings [--disable]
                                        configure an embedding provider for vector recall — OPT
                                        IN, not required: with none configured, ingest/recall
                                        run lexical-only (BM25), not an error
  icarus connect-llm [--disable]       configure a memory-generation (distillation) provider —
                                        OpenRouter or your own Anthropic API key. OPT IN; with
                                        none configured, ingest stores raw text unchanged.
                                        NEVER a Claude.ai/Codex subscription login — Anthropic's
                                        own terms prohibit third-party tools from doing that.
  icarus skill save [file] --org <name>  distill a session transcript (file, or piped stdin) into
                                        a Claude-Code-shaped skill .md, saved to ~/.icarus/skills
  icarus skill list --org <name>       list skills saved for an org
                                        needs connect-llm configured (memory generation)
  icarus hook session-end              automatic skill generation, wired as a Claude Code
                                        SessionEnd hook (icarus setup offers to install it) —
                                        reads Claude Code's own hook JSON from stdin, no manual
                                        transcript handling needed. Not meant to be run by hand.
  icarus graph build --repo <dir>      native symbol/call-graph index (Tree-sitter via WASM,
                                        SQLite storage) — JS/TS + Rust for now, no Python/uvx dep
  icarus graph status --repo <dir>     node/edge/file counts for the built graph
  icarus graph query --kind <callers_of|callees_of|imports_of|find> --name <symbol> [--repo <dir>]
  icarus harness init [--agent claude|codex|cursor|grok|all] [--repo <dir>]
                                        initialize the deterministic repository harness: tracked
                                        manifest/policy/schemas plus ignored runtime state. No LLM
                                        calls are made; existing graph data is copied safely.
  icarus migrate [--dry-run] [--agent claude|codex|cursor|grok|all] [--repo <dir>]
  icarus migrate store --org <name> [--dry-run] [--adopt <all|superseded|slots>] [--old-key <file>]
  icarus migrate restore <backup file> --into <empty folder>
                                        sign a store written by 0.1.x (see also: icarus verify)
                                        inspect or explicitly migrate v0.3 harness metadata and
                                        legacy graph placement. Never rewrites .amr shards.
  icarus doctor [--repo <dir>]          verify the harness manifest, runtime, event integrity,
                                        graph migration state, and available agent adapters.
  icarus policy check [--repo <dir>]    validate the tracked repository policy in the Rust
                                        authority; malformed policy blocks managed runs.
  icarus run --task <TASK-ID> --agent <claude|codex|cursor|grok> [--workspace isolated|current]
                                        launch a governed adapter. Codex defaults to its stable
                                        CLI compatibility path; --codex-app-server enables the
                                        Rust-owned experimental protocol bridge, which fails
                                        closed on approvals until its path-evidence gate lands.
  icarus task start --objective <text> --contract <contract.json> [--repo <dir>]
                                        create a Rust-governed task with an immutable v1 contract.
  icarus task <status|resume> <TASK-ID> [--repo <dir>]
  icarus task transition <TASK-ID> <state> [--repo <dir>]
  icarus task reconcile <TASK-ID> [--repo <dir>]
  icarus task handoff <TASK-ID> [--repo <dir>]
                                        move a prepared managed execution into verification;
                                        this is not a verification receipt or a seal.
  icarus task amend <TASK-ID> --contract <contract.json> --reason <text> [--approval <id>]
  icarus task checkpoint <TASK-ID> --phase <name> [--input <json-file>]
  icarus task block <TASK-ID> --reason <text> [--repo <dir>]
  icarus task attest <TASK-ID> --criterion <id> --approval <id> --approver <name> [--expires-at <rfc3339>]
  icarus task export <TASK-ID> [--redact] [--repo <dir>]
                                        print a sealed task's deterministic final receipt; --redact
                                        removes objective, paths, output excerpts, and attestations.
                                        record a manual/external approval receipt. External
                                        approvals expire and must remain valid when sealing.
  icarus context build --task <TASK-ID> [--budget <tokens>] [--since-checkpoint <n>] [--format json|markdown] [--repo <dir>]
                                        compile a deterministic, source-traceable context pack
                                        without making an LLM or network call.
  icarus context inspect --task <TASK-ID> [--budget <tokens>] [--format json] [--repo <dir>]
                                        inspect the Rust-selected context sources, authority,
                                        freshness, reasons, and digests without printing content.
  icarus sync inspect [--repo <dir>]    inspect the opt-in cached authority boundary. It never
                                        contacts a remote service or authorizes external actions.
  icarus sync pull (--file <snapshot.json> | --remote --project <project-id>) [--accept-revision] [--repo <dir>]
                                        validate and cache a scoped authority snapshot. --remote
                                        uses the configured HIVE-MIND account; a competing valid
                                        revision must be inspected and explicitly accepted.
  icarus sync push --task <TASK-ID> --user <id> --org <id> --project <id> --file <request.json>
                                        export only a sealed task's redacted receipt for an
                                        explicit remote transport; no network call is made.
  icarus policy explain <DENIAL-ID> [--repo <dir>]
                                        read the exact Rust-recorded reason for an actual adapter
                                        write denial; it never reconstructs a decision from prose.
  icarus task authorize <TASK-ID> --kind write --path <repo-relative-path> [--repo <dir>]
                                        inspect, resume, transition, or ask the Rust authority
                                        whether a scoped action is allowed. No LLM is invoked.
  icarus mcp install                   register icarus as an MCP server in every coding agent
                                        found on this machine (Claude Code, Codex, Cursor) —
                                        exposes icarus_graph_build/status/query natively too
  icarus mcp install [auto|codex|claude|cursor] --global
                                        user-wide setup; Auto detects supported client configs.
                                        Never creates project files or enables Harness.
  icarus mcp install <claude|codex|cursor> [--harness]
                                        run from a project's own folder: registers just that
                                        agent, writes its project instruction file (CLAUDE.md/
                                        AGENTS.md/.cursor rule) with THIS repo's own derived org
                                        name, and physically creates a real .icarus/data/<org>
                                        shard right there in the repo (added to .gitignore) --
                                        every agent working in this repo shares that one org, so
                                        Claude Code/Codex/Cursor all read/write the same memory.
                                        Add --harness only to opt this repository into governed
                                        high-risk task instructions and a harness manifest.
  icarus mcp serve                     run the MCP server directly (stdio) — what the agents
                                        installed above actually launch
  icarus daemon start [--port 8137]    run ICARUS as a persistent local HTTP service (a shared
                                        process anything on this machine can call — editors,
                                        scripts, a future local panel — instead of each spawning
                                        its own icarus process). Separate from mcp serve: that's
                                        stdio, one per agent session; this is one long-running
                                        process reached over http://127.0.0.1:<port>.
  icarus daemon stop
  icarus daemon status
  icarus server start --cert <f> --key <f>
                                        let others check your stores over TLS 1.3 with a hybrid
                                        post-quantum key exchange (X25519MLKEM768) and nothing else.
                                        Needs a token: icarus server token create --org <name>
  icarus anchor push|witness --server <url>
                                        keep the rollback anchor on such a server, and check against it
  icarus backup                        copy repo + ~/.icarus/data shards into ~/.icarus/backups/<iso>
  icarus update                        self-update: download + verify the latest release binary,
                                        atomically replace the currently running one. Compiled-
                                        binary installs only (source builds: git pull instead).
  icarus prune [--yes]                 remove EVERYTHING icarus installed: ~/.icarus (bin,
                                        config, data, src), the PATH line install.sh added, and
                                        its MCP registration from Claude Code/Cursor/Codex. Shows
                                        exactly what will be removed and asks first, unless
                                        --yes. Not reversible — ingested data goes with it.
  icarus init [--key-source keychain|keyfile|passphrase] [--key-file <path>]
                                        make the signing keys and print the root fingerprint.
                                        Needed once, before the first save. Keys are stored
                                        encrypted in ~/.icarus/keys.
  icarus key show                       fingerprint, key source and every tenant's keys
  icarus key rotate --org <name> [--alg ML-DSA-87]
                                        new signing key; earlier signatures still verify
  icarus key rewrap [--key-source <source>] [--key-file <path>]
                                        change the passphrase or where the key comes from
  icarus verify [<slot_id>] --org <name> [--anchor <file>]
                                        check ML-DSA (FIPS 204) signatures against what is stored
                                        now: one record, or the whole store with its audit log and
                                        rollback anchor. Exit code 0 verified, 2 tampering or
                                        damage, 3 rolled back to an earlier state.
  icarus audit verify --org <name>     check every signature, link and checkpoint of the audit
                                        log, and that the log and the store agree
  icarus audit log --org <name> [--from <write>] [--limit <n>]
                                        who wrote what, when
  icarus audit checkpoint --org <name> sign the audit log as it is now with SLH-DSA-SHA2-256s
                                        (FIPS 205), a second algorithm. Also made every 1024
                                        writes.
  icarus anchor export --org <name> [--out <file>]
                                        the store's rollback anchor, to keep somewhere else and
                                        give to verify --anchor
  icarus anchor accept --org <name>     after restoring a backup on purpose: accept the store as
                                        it is. The audit log records the decision.
  icarus export --org <name> --out <file> [--plaintext]
                                        verify the store, then write it to a new file (mode 0600).
                                        Sealed under the org's key unless --plaintext is given,
                                        which writes each memory's text as readable JSON lines.
  icarus export restore <file> --into <folder>
                                        put a sealed export back as an encrypted store folder
  icarus erase --org <name> [--confirm <name>]
                                        erase an org for good: destroys its key, logs a signed
                                        erasure record (no memory text), removes its store. The
                                        name is typed, or given with --confirm. Stop running icarus
                                        processes that use the org first.
  icarus audit erasures                 every erasure made here: time, store, key, signature check

  --pq recall (icarus recall --pq): an alternative to the default HNSW recall, not a universal
  upgrade — measured on real data, it builds much faster always, and queries FASTER than HNSW
  only on small/medium shards (recall_pq loses to HNSW's query latency as shard size grows).
  Good fit: shards you rebuild often. Run train-pq once first, or --pq errors with that reminder.

  env: ICARUS_PASSPHRASE, ICARUS_KEY_FILE, ICARUS_ROOT_FINGERPRINT (opening and pinning the keys)
       OPENROUTER_API_KEY (embeddings + memory generation, optional — see connect-embeddings/connect-llm)
       ANTHROPIC_API_KEY (memory generation via Anthropic's own API instead — see connect-llm)
       LITELLM_API_KEY / LITELLM_BASE_URL (embeddings via your own LiteLLM/blaiq gateway instead)
       ICARUS_HOME (default ~/.icarus)`));
        // An UNRECOGNIZED subcommand is a usage error and must exit non-zero. It used to print
        // this help and exit 0, which meant a typo in a script or CI step silently "succeeded"
        // while doing nothing — the worst possible outcome for a tool whose whole job is
        // trustworthy state. Explicitly asking for help (`help`, `--help`, `-h`, or a bare
        // `icarus` with no arguments) is NOT an error and still exits 0.
        //
        // Exit 2 rather than 1, following the long-standing convention that 2 means "wrong
        // usage" while 1 means "ran correctly and the answer was no / it failed" — that
        // distinction lets a caller tell a broken invocation apart from a real failure.
        if (cmd !== undefined && cmd !== 'help' && cmd !== '--help' && cmd !== '-h') {
          console.error(err(`unknown command: ${cmd}`));
          process.exitCode = 2;
        }
    }
  } catch (e) {
    console.error(err(e.message));
    // 2: the store is not what was written. 4: the passphrase or key file does not open the keys.
    process.exit(/ICARUS_VAULT_WRONG_SECRET/.test(e.message) ? 4 : /ICARUS_STORE_TAMPERED/.test(e.message) ? 2 : 1);
  }
}

if (require.main === module) main();

// Exported solely for deterministic local launcher tests. It retains no authority: the deadline
// and every lifecycle decision remain Rust-derived through the injected harness bridge.
module.exports = { observeManagedAdapter, parseFlags };
