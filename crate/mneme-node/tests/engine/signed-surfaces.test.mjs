// A memory saved from the command line and one saved over MCP both verify with `icarus verify`,
// neither can be read from the files, and changing a stored byte makes it fail with exit code 2.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { spawn, spawnSync } from 'node:child_process';
import { tmpdir } from 'node:os';
import { dirname, join, sep } from 'node:path';
import { fileURLToPath } from 'node:url';
import readline from 'node:readline';
import { initTestKeys } from '../helpers/test-keys.mjs';

const CLI = join(dirname(fileURLToPath(import.meta.url)), '..', '..', 'mneme-cli.js');

function envFor(home) {
  return { ...process.env, ICARUS_HOME: home, ICARUS_MCP_LEGACY_TOOLS: '1', NO_COLOR: '1',
    OPENROUTER_API_KEY: '', LITELLM_API_KEY: '', ANTHROPIC_API_KEY: '', HIVEMIND_API_KEY: '' };
}
const cli = (home, args) => spawnSync(process.execPath, [CLI, ...args], { cwd: home, env: envFor(home), encoding: 'utf8' });

async function mcpSave(home, args) {
  const child = spawn(process.execPath, [CLI, 'mcp-serve'], { cwd: home, env: envFor(home), stdio: ['pipe', 'pipe', 'pipe'] });
  const waiting = new Map();
  readline.createInterface({ input: child.stdout }).on('line', (line) => {
    let message;
    try { message = JSON.parse(line); } catch (_) { return; }
    waiting.get(message.id)?.(message);
  });
  const call = (id, method, params) => new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error(`no MCP answer to ${method}`)), 20_000);
    waiting.set(id, (message) => { clearTimeout(timer); resolve(message); });
    child.stdin.write(`${JSON.stringify({ jsonrpc: '2.0', id, method, params })}\n`);
  });
  try {
    await call(1, 'initialize', { protocolVersion: '2025-03-26', capabilities: {}, clientInfo: { name: 'signed-surfaces', version: '1' } });
    child.stdin.write(`${JSON.stringify({ jsonrpc: '2.0', method: 'notifications/initialized', params: {} })}\n`);
    const answer = await call(2, 'tools/call', { name: 'icarus_save_memory', arguments: args });
    assert.ok(!answer.error && !answer.result?.isError, JSON.stringify(answer));
  } finally {
    child.kill();
  }
}

function files(dir, out = []) {
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const p = join(dir, entry.name);
    if (entry.isDirectory()) files(p, out);
    else out.push(p);
  }
  return out;
}

test('command line and MCP saves verify, and a changed byte fails with exit code 2', async () => {
  const home = mkdtempSync(join(tmpdir(), 'icarus-surfaces-'));
  try {
    writeFileSync(join(home, 'config.json'), JSON.stringify({ dataRoot: join(home, 'data'), dim: 8,
      embeddings: { disabled: true }, llm: { disabled: true }, signing: { disabled: true }, telemetry: { enabled: false } }));
    initTestKeys(home);
    const saved = cli(home, ['save', 'synthetic command line memory MARKER-CLI', '--org', 's']);
    assert.equal(saved.status, 0, saved.stdout + saved.stderr);
    await mcpSave(home, { org: 's', title: 'Over MCP', content: 'synthetic MCP memory', source_type: 'decision' });

    const clean = cli(home, ['verify', '--org', 's']);
    assert.equal(clean.status, 0, clean.stdout + clean.stderr);
    assert.match(clean.stdout, /2 verified, 0 signed deletions, 0 unsigned, 0 failed/);
    assert.equal(cli(home, ['verify', '0', '--org', 's']).status, 0);

    assert.equal(cli(home, ['daemon', 'stop']).status, 0);
    // Nothing that was saved can be read from the files.
    const stored = files(join(home, 'data'));
    assert.ok(stored.every((p) => !readFileSync(p).includes('MARKER-CLI') && !readFileSync(p).includes('synthetic MCP memory')));

    // One changed byte in any of the encrypted files, the memories among them, is caught.
    const sealed = stored.filter((p) => p.includes(`${sep}sealed${sep}`));
    assert.ok(sealed.length >= 2, stored.join('\n'));
    for (const file of sealed) {
      const bytes = readFileSync(file);
      const changed = Buffer.from(bytes);
      changed[changed.length >> 1] ^= 1;
      writeFileSync(file, changed);
      const broken = cli(home, ['verify', '--org', 's']);
      assert.equal(broken.status, 2, `${file}: ${broken.stdout}${broken.stderr}`);
      assert.match(broken.stdout + broken.stderr, /did NOT verify|altered|tampered/i, file);
      assert.equal(cli(home, ['verify', '0', '--org', 's']).status, 2, file);
      writeFileSync(file, bytes);
    }
    assert.equal(cli(home, ['verify', '--org', 's']).status, 0, 'put back as it was, it verifies again');
  } finally {
    cli(home, ['daemon', 'stop']);
    rmSync(home, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 });
  }
});
