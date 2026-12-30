// The published package must contain every file its entry points load. A file missing from
// package.json "files" installs fine and then fails at the first command (this happened with
// theme.js, tui.js, harness.js and wasm-assets.bun.mjs before 0.2.0).
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync, existsSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = join(dirname(fileURLToPath(import.meta.url)), '..', '..');
const pkg = JSON.parse(readFileSync(join(ROOT, 'package.json'), 'utf8'));
const ENTRY_POINTS = ['index.js', 'mneme-cli.js', 'native.js', 'server.js', 'mcp-serve.js'];

function shipped(name) {
  return pkg.files.some((pattern) => {
    if (pattern === name) return true;
    if (pattern.startsWith('*')) return name.endsWith(pattern.slice(1));
    return false;
  });
}

// Every relative import that a shipped file makes, followed transitively from the entry points.
function closure() {
  const seen = new Set();
  const queue = [...ENTRY_POINTS];
  while (queue.length) {
    const file = queue.shift();
    if (seen.has(file)) continue;
    seen.add(file);
    const path = join(ROOT, file);
    if (!existsSync(path)) continue;
    const source = readFileSync(path, 'utf8');
    const re = /(?:require\(\s*|from\s+|import\(\s*)['"]\.\/([^'"]+)['"]/g;
    let m;
    while ((m = re.exec(source))) {
      const target = m[1].match(/\.(js|mjs|cjs|json|node)$/) ? m[1] : `${m[1]}.js`;
      queue.push(target);
    }
  }
  return [...seen];
}

test('every file the entry points load is listed in package.json files', () => {
  const missing = closure().filter((f) => f !== 'x.js' && !shipped(f) && existsSync(join(ROOT, f)));
  assert.deepEqual(missing, [], `not in package.json "files": ${missing.join(', ')}`);
});
