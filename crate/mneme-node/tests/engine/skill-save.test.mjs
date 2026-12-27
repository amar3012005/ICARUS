// `icarus skill save` run the way a person runs it, with a stand-in for the model on this
// computer: the record it writes is signed and encrypted like any other.
import { test, after } from 'node:test';
import assert from 'node:assert/strict';
import { existsSync, mkdtempSync, readFileSync, readdirSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { spawn } from 'node:child_process';
import http from 'node:http';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { initTestKeys } from '../helpers/test-keys.mjs';

const CLI = resolve(dirname(fileURLToPath(import.meta.url)), '..', '..', 'mneme-cli.js');
const MARKER = 'MARKER-SKILL-STEP';
const SKILL = `---
name: restart-the-indexer
description: Restart the search indexer after a failed build.
---
1. ${MARKER} stop the worker.
2. Start it again.
`;

const homes = [];
after(() => homes.forEach((home) => rmSync(home, { recursive: true, force: true })));

/** A server that answers as the model would, and keeps what it was asked. */
async function standIn(answer) {
  const asked = [];
  const server = http.createServer((req, res) => {
    let body = '';
    req.on('data', (d) => { body += d; });
    req.on('end', () => {
      asked.push({ path: req.url, body: JSON.parse(body) });
      res.writeHead(200, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify(answer));
    });
  });
  await new Promise((done) => server.listen(0, '127.0.0.1', done));
  return { asked, url: `http://127.0.0.1:${server.address().port}`, close: () => server.close() };
}

function setUp(llm) {
  const home = mkdtempSync(join(tmpdir(), 'icarus-skill-'));
  homes.push(home);
  writeFileSync(join(home, 'config.json'), JSON.stringify({ dataRoot: join(home, 'data'), dim: 8,
    embeddings: { disabled: true }, llm: { disabled: false, model: 'stand-in', apiKey: 'not-a-real-key', ...llm },
    telemetry: { enabled: false } }));
  initTestKeys(home);
  writeFileSync(join(home, 'session.txt'), 'User: the indexer failed. Assistant: restarted the worker.');
  return home;
}

// Not spawnSync: the stand-in runs in this process and has to answer while the command runs.
function cli(home, args) {
  const env = { ...process.env, ICARUS_HOME: home, NO_COLOR: '1', ICARUS_ROOT_FINGERPRINT: '',
    OPENROUTER_API_KEY: '', LITELLM_API_KEY: '', ANTHROPIC_API_KEY: '', HIVEMIND_API_KEY: '' };
  return new Promise((done, fail) => {
    const child = spawn(process.execPath, [CLI, ...args], { cwd: home, env, stdio: ['ignore', 'pipe', 'pipe'] });
    let out = '';
    child.stdout.on('data', (d) => { out += d; });
    child.stderr.on('data', (d) => { out += d; });
    child.on('error', fail);
    child.on('close', (status) => done({ status, out }));
  });
}

const files = (dir) => readdirSync(dir).flatMap((name) => {
  const path = join(dir, name);
  return statSync(path).isDirectory() ? files(path) : [path];
});

const SHAPES = [
  { name: 'an OpenAI-style model', provider: 'openrouter', base: '/v1', path: '/v1/chat/completions',
    answer: { choices: [{ message: { content: SKILL } }] } },
  { name: "Anthropic's own API", provider: 'anthropic', base: '', path: '/v1/messages',
    answer: { content: [{ type: 'text', text: SKILL }] } },
];

for (const shape of SHAPES) {
  test(`a skill saved with ${shape.name} is signed, encrypted and verifies`, async () => {
    const model = await standIn(shape.answer);
    const home = setUp({ provider: shape.provider, endpoint: model.url + shape.base });
    try {
      const saved = await cli(home, ['skill', 'save', 'session.txt', '--org', 'alpha']);
      assert.equal(saved.status, 0, saved.out);
      assert.equal(model.asked.length, 1);
      assert.equal(model.asked[0].path, shape.path);
      assert.match(JSON.stringify(model.asked[0].body), /the indexer failed/);

      const file = join(home, 'skills', 'alpha', 'restart-the-indexer.md');
      assert.ok(existsSync(file), saved.out);
      assert.match(readFileSync(file, 'utf8'), new RegExp(MARKER));

      const record = await cli(home, ['verify', '0', '--org', 'alpha']);
      assert.equal(record.status, 0, record.out);
      assert.match(record.out, /signature valid/);
      const store = await cli(home, ['verify', '--org', 'alpha']);
      assert.equal(store.status, 0, store.out);
      // The store holds the record encrypted; the .md beside it is the copy a person reads.
      const stored = files(join(home, 'data'));
      assert.ok(stored.length > 0);
      for (const path of stored) assert.equal(readFileSync(path).includes(MARKER), false, path);
    } finally {
      model.close();
      await cli(home, ['daemon', 'stop']);
    }
  });
}
