# Release 0.2.0: how it is built without GitHub Actions

Status: prepared locally, nothing published, nothing pushed. The owner decides each outward step (npm publish,
the git tag, the GitHub release, the website wording, the signature on SHA256SUMS).

## What a release is

1. `singulance-amr` 0.2.0 on npm: the Node package with the native addon (`crate/mneme-node`).
   The per-platform addon packages are added to `optionalDependencies` by `napi prepublish` at publish time.
   Publish from a clean checkout, never from a folder that holds a locally built `singulance-amr.node`: the
   root package ships `*.node` when one is present, and a binary of one platform would break the others.
2. The CLI `icarus` 0.2.0: one executable per platform (`icarus-darwin-arm64`, `icarus-darwin-x64`,
   `icarus-linux-x64`, `icarus-linux-arm64`, `icarus-win32-x64.exe`), each with a `<asset>.sha256` sidecar, a
   `SHA256SUMS` file and, from the key holder, a signature on `SHA256SUMS`.

## Platform status (commit a129810, docs after it: d76e4ad)

| Platform | Built where | Checked | Status |
|---|---|---|---|
| Linux x64 | this build machine (Linux x86_64, Node 22.23.5, Rust 1.101) | npm test 211/0, engine 37/0, pack, install into an empty folder, `icarus --version` 0.2.0, `server setup` and `server start` from a clean home, `/health` 200 over TLS 1.3, binary graph check, server tests on the binary 9/9 | built and checked; sha256 `badff2f9b188fb850129f0d8f54daea78cbcd58b6ba681458c19a8177f101550` |
| macOS arm64 | Apple M5 Max, `#amars-macbook-pro-3` | npm test 211/0, engine 37/0, pack, install into an empty folder, binary `--version` 0.2.0, graph check, server tests on the binary 9/9 | built and checked; sha256 `636a52f1fdbca3c8227bfa46c56106d5e9e3b0dbc12ef8faeced5fe6461f2738` |
| macOS x64 | the same Mac, cross target `x86_64-apple-darwin` | the binary is Mach-O x86_64; `--version` 0.2.0 under Rosetta; not run on Intel hardware | built, partly checked; sha256 `dadf063d84fa9c43c7dd0c4ceda83017ad998ac738104b410fbc38b19f48784f` |
| Linux arm64 | this Linux x86 machine, cross build with zig (below) | the file is an aarch64 ELF; never run (no arm64 machine, no qemu here) | built, not run; sha256 `fce617d6fc28fa882de9bc26b481f2764f5d9d81d59aecb5756b692c7761b7f2` |
| Windows x64 | not built | — | needs MSVC (a Windows machine, or cargo-xwin with Microsoft's SDK under its licence) |

The checksum script was run on a temporary folder with the real Linux binary and four labelled stand-ins: it wrote
the sidecars and `SHA256SUMS`, passed, failed on a tampered file, and refused a wrong version. The stand-ins were
not release assets.

## Commands

Every build starts from the release commit with the toolchain pinned: Rust 1.89 or newer (1.101 was used),
Node 22 (for the engine tests; the release binary is built with bun).

```sh
# 1. the Node package and its tests (npm 11 works: the lock file matches package.json)
cd crate/mneme-node
npm ci --ignore-scripts
npx napi build --release --target <rust-triple>      # or --platform for a file named by platform
npm test && npm run test:engine
mkdir -p ../../dist/pack && npm pack --pack-destination ../../dist/pack   # the folder must exist first

# 2. the single-file CLI for this platform (the same step as the release workflow)
npm install --prefix ../../tools bun@latest
../../tools/node_modules/.bin/bun build --compile ./mneme-cli.js --outfile icarus-<asset>

# 3. check the binary runs and reports the version, then the graph check of the workflow
./icarus-<asset> --version
ICARUS_TEST_BIN=./icarus-<asset> node --test tests/engine/server.test.mjs

# 4. checksums (never signs): from the repository root
scripts/release-checksums.sh make <dist-dir> 0.2.0
```

### Cross builds (how the three missing binaries were made)

- macOS x64 from an arm64 Mac (done): `rustup target add x86_64-apple-darwin`,
  `npx napi build --release --target x86_64-apple-darwin`, then
  `bun build --compile --target=bun-darwin-x64 ./mneme-cli.js --outfile icarus-darwin-x64`.
- Linux arm64 from an x86 Linux machine (done): `rustup target add aarch64-unknown-linux-gnu`, then zig as the C and
  C++ compiler, installed with pip (`ziglang`). Each wrapper drops any `--target=` argument that cc-rs passes and
  calls `python -m ziglang cc|c++ -target aarch64-linux-gnu`. Set `CC_`, `CXX_`, `AR_` and
  `CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER` for `aarch64_unknown_linux_gnu`, then
  `npx napi build --release --target aarch64-unknown-linux-gnu` and
  `bun build --compile --target=bun-linux-arm64 ./mneme-cli.js --outfile icarus-linux-arm64`.
  The binary is not run until it is on an arm64 machine.
- Windows x64: `x86_64-pc-windows-msvc` needs the MSVC toolchain, which only Windows provides (or cargo-xwin, which
  downloads Microsoft's SDK under its licence). Build it on Windows, then check it with
  `icarus-win32-x64.exe --version`.

### Checksums observed on 30 Dec 2026 (not reconciled)

Two builds of several assets exist, from the same commit family, and bun's output is not byte-identical
between them. A release needs one build per asset, recorded once.

| Asset | Build | sha256 | Ran |
|---|---|---|---|
| icarus-darwin-arm64 | built on the Mac at a129810 (`icarus-e2e/f12-0.2.0/`) | `562b70936227d3980125f024ea141a3a5cf71f48947016c6068de41b2b845a46` | `--version` 0.2.0, graph check, server suite 9/9 |
| icarus-darwin-arm64 | the other build recorded in the platform table above | `636a52f1fdbca3c8227bfa46c56106d5e9e3b0dbc12ef8faeced5fe6461f2738` | not located on disk |
| icarus-darwin-x64 | the platform table above | `dadf063d84fa9c43c7dd0c4ceda83017ad998ac738104b410fbc38b19f48784f` | not located on disk |
| icarus-linux-x64 | built in the worktree at a129810 (`dist-f12/`) | `628072c7c75e7143f5b17109f24c6fb0ed7b14568bbeded58b441cdb9d5ebad0` | `--version` 0.2.0, graph check, server suite 9/9 |
| icarus-linux-x64 | `dist-0.2.0/` in the workspace | `badff2f9b188fb850129f0d8f54daea78cbcd58b6ba681458c19a8177f101550` | `--version` 0.2.0 |
| icarus-linux-arm64 | `dist-0.2.0/` in the workspace | `fce617d6fc28fa882de9bc26b481f2764f5d9d81d59aecb5756b692c7761b7f2` | not run (no arm64 machine) |
| icarus-darwin-x64 | `checksum-test/` holds a 49-byte stand-in only | — | not located; its sha is in the table above |

The release asset for each platform is the one built by the chosen pipeline; the others are discarded.

## Signing

The checksums are signed by the person who holds the release key, never by the build machine. The script
looks for `SHA256SUMS.minisig` and checks it against `release/icarus-release.pub`, which is committed once the
key holder has chosen the key and its tool (minisign is proposed). Until both exist, `check` reports the
release as unsigned and the release is not published.

## What is not available without GitHub Actions

- The attestations (`gh attestation verify`) and the SBOM attached by the workflow: not produced.
- The GitHub release, the "latest" pointer and the cold-download checks in `release-cli.yml`: run them by hand
  once the assets are uploaded. Note: `install.sh` and `install.ps1` read `releases/latest`. The public CLI is at
  v0.3.98 and `VERSION` now says 0.2.0, so a 0.2.0 release marked latest would be older than the version users
  already have. The owner decides the version number before publishing.
