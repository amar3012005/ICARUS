// REGRESSION (ICARUS 0.4.0): a native Windows shell must be refused by install.sh before any
// download, directory creation, file move or source build. WSL reports Linux and is not refused.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { tmpdir } from 'node:os';
import { fileURLToPath } from 'node:url';

const HERE = dirname(fileURLToPath(import.meta.url));
const ROOT = join(HERE, '..', '..', '..', '..');
const INSTALLER = join(ROOT, 'install.sh');
const INSTALLER_PS1 = join(ROOT, 'install.ps1');
const POSIX_ONLY = { skip: process.platform === 'win32' };

// A fixture PATH with a fake uname (kernel name from $ICARUS_TEST_UNAME) and tools that record
// any call. A recorded call means the installer went on to download or build: a failed test.
function fixture(kernel) {
  const dir = mkdtempSync(join(tmpdir(), 'icarus-win-refusal-'));
  const shims = join(dir, 'shims');
  mkdirSync(shims);
  const mark = join(dir, 'calls.log');
  writeFileSync(join(shims, 'uname'), '#!/bin/sh\ncase "$1" in -m) echo x86_64 ;; *) echo "$ICARUS_TEST_UNAME" ;; esac\n');
  for (const tool of ['curl', 'git', 'rustup', 'cargo', 'node']) {
    writeFileSync(join(shims, tool), `#!/bin/sh\necho ${tool} >> "$ICARUS_TEST_MARK"\nexit 1\n`);
  }
  for (const tool of ['uname', 'curl', 'git', 'rustup', 'cargo', 'node']) chmodSync(join(shims, tool), 0o755);
  return {
    dir,
    env: {
      ...process.env,
      PATH: `${shims}:${process.env.PATH}`,
      ICARUS_TEST_UNAME: kernel,
      ICARUS_TEST_MARK: mark,
      ICARUS_HOME: join(dir, 'home'),
      HOME: join(dir, 'user'),
      NO_COLOR: '1',
    },
    home: join(dir, 'home'),
    user: join(dir, 'user'),
    mark,
  };
}

function runInstaller(kernel) {
  const f = fixture(kernel);
  try {
    const run = spawnSync('bash', [INSTALLER], { env: f.env, input: '', encoding: 'utf8', cwd: f.dir, timeout: 20000 });
    return {
      status: run.status,
      output: `${run.stdout}${run.stderr}`,
      touched: existsSync(f.home) || existsSync(f.user),
      calls: existsSync(f.mark) ? readFileSync(f.mark, 'utf8') : '',
    };
  } finally {
    rmSync(f.dir, { recursive: true, force: true });
  }
}

for (const kernel of ['MINGW64_NT-10.0-19045', 'MSYS_NT-10.0-19045', 'CYGWIN_NT-10.0-19045']) {
  test(`REGRESSION: install.sh refuses native Windows (${kernel}) before any download or file change`, POSIX_ONLY, () => {
    const result = runInstaller(kernel);
    assert.notEqual(result.status, 0, 'the installer must stop');
    assert.match(result.output, /ICARUS 0\.4\.0 has no native Windows build/);
    assert.match(result.output, /Nothing was downloaded, created or changed/);
    assert.equal(result.touched, false, 'no ICARUS_HOME or user directory may be created');
    assert.equal(result.calls, '', 'no curl, git, rustup, cargo or node may run');
  });
}

test('REGRESSION: install.sh does not refuse Linux, so WSL keeps its installer path', POSIX_ONLY, () => {
  const f = fixture('Linux');
  try {
    const lib = join(f.dir, 'install-lib.sh');
    writeFileSync(lib, readFileSync(INSTALLER, 'utf8').replace(/\nmain "\$@"\s*$/, '\n'));
    const run = spawnSync('bash', ['-c', `set -euo pipefail; source "${lib}"; refuse_native_windows; echo not-refused`], {
      env: f.env, encoding: 'utf8', cwd: f.dir,
    });
    assert.equal(run.status, 0, run.stderr);
    assert.match(run.stdout, /not-refused/);
  } finally {
    rmSync(f.dir, { recursive: true, force: true });
  }
});

test('REGRESSION: install.sh runs the Windows refusal first, before any directory creation', () => {
  const installer = readFileSync(INSTALLER, 'utf8');
  const main = installer.slice(installer.indexOf('\nmain() {'));
  assert.match(main, /^\nmain\(\) \{\n  refuse_native_windows\n/);
  const tryBinary = installer.slice(installer.indexOf('try_binary_install() {'));
  assert.ok(tryBinary.indexOf('refuse_native_windows') < tryBinary.indexOf('mkdir -p "$HOME_DIR"'));
  assert.doesNotMatch(installer, /MINGW\*\|MSYS\*\|CYGWIN\*\)\s*\n\s*die "Windows shell detected/);
});

test('REGRESSION: install.ps1 refuses latest and 0.4.0 before any directory, move or request', () => {
  const installer = readFileSync(INSTALLER_PS1, 'utf8');
  const refusal = installer.indexOf('$RefusedWindowsTags');
  assert.ok(refusal > 0, 'a refusal list must exist');
  assert.match(installer, /\$RefusedWindowsTags = @\('latest', '0\.4\.0', 'v0\.4\.0'\)/);
  assert.match(installer, /\$ReleaseTag\.Trim\(\)\) \{\n  throw "ICARUS install refused/);
  for (const mutation of ['New-Item -ItemType Directory', 'Recover-InterruptedInstall\n', 'Invoke-WebRequest', 'Move-Item']) {
    const at = installer.indexOf(mutation);
    assert.ok(at > refusal, `${mutation} must come after the refusal`);
  }
});
