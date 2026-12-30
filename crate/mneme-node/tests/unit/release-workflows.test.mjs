import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const HERE = dirname(fileURLToPath(import.meta.url));
const ROOT = join(HERE, '..', '..', '..', '..');

function workflow(name) {
  // Git may check workflow fixtures out with CRLF on Windows. These tests validate the
  // workflow contract, not a contributor's checkout line-ending setting.
  return readFileSync(join(ROOT, '.github', 'workflows', name), 'utf8').replace(/\r\n/g, '\n');
}

test('CLI releases use v* tags', () => {
  assert.match(workflow('release-cli.yml'), /tags:\s*\['v\*'\]/);
});

test('REGRESSION: npm engine releases use a distinct engine-v* tag namespace', () => {
  const engine = workflow('release.yml');
  assert.match(engine, /tags:\s*\['engine-v\*'\]/);
  assert.doesNotMatch(engine, /tags:\s*\['v\*'\]/);
});

test('REGRESSION: Node CI installs declared dependencies before running unit tests', () => {
  const ci = workflow('ci.yml');
  assert.match(ci, /working-directory: crate\/mneme-node\n\s+run: npm ci\n\n\s+- name: Node tests/);
});

test('REGRESSION: native MCP shard round-trip has its own addon-build CI gate', () => {
  const ci = workflow('ci.yml');
  assert.match(ci, /node-native-mcp:/, 'the real MCP shard test must not be confused with the toolchain-free framing suite');
  assert.match(ci, /name: Build the local native addon\n\s+working-directory: crate\/mneme-node\n\s+run: npm run build:debug/);
  assert.match(ci, /name: Native MCP shard round-trip\n\s+working-directory: crate\/mneme-node\n\s+run: npm run test:engine/);
});

test('REGRESSION: native engine tests do not rely on a shell glob', () => {
  const pkg = JSON.parse(readFileSync(join(ROOT, 'crate', 'mneme-node', 'package.json'), 'utf8'));
  const runner = readFileSync(join(ROOT, 'crate', 'mneme-node', 'scripts', 'test-engine.mjs'), 'utf8');
  assert.equal(pkg.scripts['test:engine'], 'node scripts/test-engine.mjs');
  assert.match(runner, /spawn\(process\.execPath, \['--test', \.\.\.tests\]/);
  assert.match(runner, /no native engine tests found/);
});

test('REGRESSION: normal Node tests do not rely on shell glob expansion', () => {
  const pkg = JSON.parse(readFileSync(join(ROOT, 'crate', 'mneme-node', 'package.json'), 'utf8'));
  const runner = readFileSync(join(ROOT, 'crate', 'mneme-node', 'scripts', 'test-suite.mjs'), 'utf8');
  assert.equal(pkg.scripts.test, 'node scripts/test-suite.mjs');
  assert.match(runner, /\['unit', 'smoke'\]/);
  assert.match(runner, /spawn\(process\.execPath, \['--test', \.\.\.tests\]/);
});

test('REGRESSION: public CI parses the Windows installer and runs Node tests on Windows', () => {
  const ci = workflow('ci.yml');
  assert.match(ci, /os: \[ubuntu-latest, ubuntu-24\.04-arm, macos-latest, windows-latest\]/);
  assert.match(ci, /Windows installer syntax[\s\S]*Get-Content install\.ps1 -Raw/);
});

test('REGRESSION: normal CI independently exercises the compiled CLI with a native shard', () => {
  const ci = workflow('ci.yml');
  assert.match(ci, /compiled-cli:/, 'compiled artifact verification must not exist only in the release workflow');
  assert.match(ci, /bun build --compile \.\/mneme-cli\.js --outfile/);
  assert.match(ci, /ICARUS_HOME="\$HOME_DIR" "\$BIN" save "compiled binary native shard round trip" --org ci-e2e/);
  assert.match(ci, /ICARUS_HOME="\$HOME_DIR" "\$BIN" recall "compiled binary native shard" --org ci-e2e/);
});

test('REGRESSION: compiled graph storage embeds SQL.js WASM instead of retaining its build path', () => {
  const assets = readFileSync(join(ROOT, 'crate', 'mneme-node', 'wasm-assets.bun.mjs'), 'utf8');
  const graph = readFileSync(join(ROOT, 'crate', 'mneme-node', 'graph-native.js'), 'utf8');
  const ci = workflow('ci.yml');
  const release = workflow('release-cli.yml');
  assert.match(assets, /sql\.js\/dist\/sql-wasm\.wasm/);
  assert.match(graph, /locateFile:\s*\(\)\s*=>\s*assets\.sql/);
  for (const workflowText of [ci, release]) {
    assert.match(workflowText, /SQL_WASM="node_modules\/sql\.js\/dist\/sql-wasm\.wasm"/);
    assert.match(workflowText, /mv "\$SQL_WASM" "\$SQL_WASM\.source-only"/,
      'compiled graph tests must hide SQL.js source WASM so a retained CI path cannot pass');
  }
});

test('REGRESSION: CLI 0.4.0 ships no Windows executable, and install.ps1 says so instead of downloading one', () => {
  const release = workflow('release-cli.yml');
  const installer = readFileSync(join(ROOT, 'install.ps1'), 'utf8');
  // Owner decision for 0.4.0: Linux and macOS now, Windows later. The release workflow must not
  // require a Windows build, and no cold-verify job may expect one.
  assert.doesNotMatch(release, /windows-latest/);
  assert.doesNotMatch(release, /cold-windows:/);
  assert.doesNotMatch(release, /icarus-win32-x64/);
  // install.ps1 still names the asset, so a missing one gets an explicit message on a 404.
  assert.match(installer, /\$Asset = 'icarus-win32-x64\.exe'/);
  assert.match(installer, /if \(\$Code -eq 404\)/);
  assert.match(installer, /ICARUS 0\.4\.0 ships Linux and macOS only/);
  assert.match(installer, /Get-FileHash -LiteralPath \$Candidate -Algorithm SHA256/);
  assert.match(installer, /Move-Item -LiteralPath \$Candidate -Destination \$Target -Force/);
});

test('REGRESSION: release artifact checksums use a Windows-portable SHA-256 implementation', () => {
  const release = workflow('release-cli.yml');
  assert.match(release, /crypto\.createHash\("sha256"\)/);
  assert.doesNotMatch(release, /run: shasum -a 256 "\$\{\{ matrix\.asset \}\}"/);
});

test('REGRESSION: CLI releases publish and cold-verify a native Linux ARM executable', () => {
  const release = workflow('release-cli.yml');
  const ci = workflow('ci.yml');
  // Built on 22.04: a newer runner raises the glibc floor and the binary stops starting on older Linux.
  assert.match(release, /host: ubuntu-22\.04-arm\s+target: aarch64-unknown-linux-gnu\s+asset: icarus-linux-arm64/);
  assert.match(release, /host: ubuntu-22\.04\s+target: x86_64-unknown-linux-gnu\s+asset: icarus-linux-x64/);
  assert.match(release, /GLIBC_2\.35/);
  assert.match(release, /cold-linux-arm:/);
  assert.match(release, /runs-on: ubuntu-24\.04-arm/);
  assert.match(ci, /os: \[ubuntu-latest, ubuntu-24\.04-arm, macos-latest, windows-latest\]/);
});

test('REGRESSION: CLI releases publish signed provenance for every platform binary', () => {
  const release = workflow('release-cli.yml');
  assert.match(release, /id-token: write/);
  assert.match(release, /attestations: write/);
  assert.match(release, /uses: actions\/attest@v4/);
  assert.match(release, /subject-path: crate\/mneme-node\/\$\{\{ matrix\.asset \}\}/);
});

test('REGRESSION: every CLI release binary carries a published SPDX SBOM and SBOM attestation', () => {
  const release = workflow('release-cli.yml');
  assert.match(release, /uses: anchore\/sbom-action@e22c389904149dbc22b58101806040fa8d37a610/);
  assert.match(release, /format: spdx-json/);
  assert.match(release, /output-file: crate\/mneme-node\/\$\{\{ matrix\.asset \}\}\.spdx\.json/);
  assert.match(release, /sbom-path: crate\/mneme-node\/\$\{\{ matrix\.asset \}\}\.spdx\.json/);
  assert.match(release, /icarus-linux-x64\.spdx\.json/);
});

test('REGRESSION: first-time binary install verifies the exact platform checksum before execution', () => {
  const installer = readFileSync(join(ROOT, 'install.sh'), 'utf8');
  assert.match(installer, /release_asset_checksum\(\)/);
  assert.match(installer, /"\$\{url\}\.sha256"/);
  assert.match(installer, /name == wanted/);
  assert.match(installer, /downloaded binary failed SHA-256 verification/);
  assert.match(installer, /chmod \+x "\$BIN_DIR\/icarus\.tmp"/);
  assert.ok(installer.indexOf('downloaded binary failed SHA-256 verification') < installer.indexOf('chmod +x "$BIN_DIR/icarus.tmp"'));
});

test('REGRESSION: installer preserves a rollback binary and recovers an interrupted handoff', () => {
  const installer = readFileSync(join(ROOT, 'install.sh'), 'utf8');
  assert.match(installer, /recover_interrupted_binary_install\(\)/);
  assert.match(installer, /commit_verified_binary\(\)/);
  assert.match(installer, /icarus\.rollback-tmp/);
  assert.match(installer, /icarus\.previous/);
  assert.match(installer, /could not commit the new CLI — restoring the previous install/);
  assert.ok(installer.indexOf('commit_verified_binary "$BIN_DIR/icarus.tmp"') > installer.indexOf('downloaded binary failed SHA-256 verification'));
});

test('REGRESSION: installer persists its command path independently of the child shell PATH', () => {
  const installer = readFileSync(join(ROOT, 'install.sh'), 'utf8');
  assert.match(installer, /ICARUS command path configured for new Bash, Zsh, and POSIX-shell terminals/);
  assert.match(installer, /\$HOME\/\.profile.*\$HOME\/\.bashrc.*\$HOME\/\.zshrc/s);
  assert.match(installer, /# >>> ICARUS PATH >>>/);
  assert.match(installer, /This installer cannot change the shell that launched it/);
});
