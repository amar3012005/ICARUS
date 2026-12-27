// Signing needs keys that a person made with `icarus init`. Tests make their own: a key file in a
// throwaway folder outside ICARUS_HOME, never the OS key store of the machine running them.
import { existsSync, mkdtempSync } from 'node:fs';
import { spawnSync } from 'node:child_process';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const CLI = join(dirname(fileURLToPath(import.meta.url)), '..', '..', 'mneme-cli.js');

// The rollback anchor lives outside the store. Keep the tests' anchors out of the machine's own.
process.env.ICARUS_ANCHOR_DIR ||= mkdtempSync(join(tmpdir(), 'icarus-test-anchors-'));

export function initTestKeys(icarusHome) {
  if (existsSync(join(icarusHome, 'keys', 'vault.json'))) return;
  const keyFile = join(mkdtempSync(join(tmpdir(), 'icarus-test-key-')), 'vault.key');
  const result = spawnSync(process.execPath, [CLI, 'init', '--key-source', 'keyfile', '--key-file', keyFile], {
    env: { ...process.env, ICARUS_HOME: icarusHome, NO_COLOR: '1' }, encoding: 'utf8',
  });
  if (result.status !== 0) throw new Error(`icarus init failed: ${result.stdout}${result.stderr}`);
}
