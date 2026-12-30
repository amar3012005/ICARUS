# Release 0.2.0: how it is built without GitHub Actions

Status: prepared locally, nothing published. The owner decides each outward step (npm publish, the git
tag, the GitHub release, the website wording).

## What a release is

1. `singulance-amr` 0.2.0 on npm: the Node package with the native addon (`crate/mneme-node`).
   The per-platform addon packages are added to `optionalDependencies` by `napi prepublish` at publish time.
   Publish from a clean checkout, never from a folder that holds a locally built `singulance-amr.node`: the
   root package ships `*.node` when one is present, and a binary of one platform would break the others.
2. The CLI `icarus` 0.2.0: one executable per platform (`icarus-darwin-arm64`, `icarus-darwin-x64`,
   `icarus-linux-x64`, `icarus-linux-arm64`, `icarus-win32-x64.exe`), each with a `<asset>.sha256` sidecar, a
   `SHA256SUMS` file and, from the key holder, a signature on `SHA256SUMS`.

## Platform status

| Platform | Built where | Checked | Status |
|---|---|---|---|
| Linux x64 | this build machine (Linux x86_64, Node 22.23.5, Rust 1.101) | npm test, engine tests, pack and install from the tarball, CLI save/recall/verify, server setup, hybrid and classical TLS | built and checked here |
| macOS arm64 | Apple M5 Max, macOS 27.0.1 (linked computer `#amars-macbook-pro-3`) | see the Mac build log | built on the Mac, see `icarus-e2e/f12-0.2.0/` |
| macOS x64 | not built | — | needs an Intel Mac, or a cross build from the arm64 Mac (below) |
| Linux arm64 | not built | — | cross build possible (below); cannot be run here |
| Windows x64 | not built | — | needs a Windows machine (below) |

## Commands

Every build starts from the release commit with the toolchain pinned: Rust 1.89 or newer (1.101 was used),
Node 22 (for the engine tests; the release binary is built with bun).

```sh
# 1. the Node package and its tests
cd crate/mneme-node
npm ci --ignore-scripts          # works with npm 10 and npm 11
npx napi build --release --target <rust-triple>
npm test && npm run test:engine
npm pack                         # check it: install it into an empty folder and run icarus --version

# 2. the single-file CLI for this platform (the same step as the release workflow)
npm install --prefix ../../tools bun@latest
../../tools/node_modules/.bin/bun build --compile ./mneme-cli.js --outfile icarus-<asset>

# 3. check the binary runs and reports the version, then the graph check of the workflow
./icarus-<asset> --version
ICARUS_TEST_BIN=./icarus-<asset> node --test tests/engine/server.test.mjs

# 4. checksums (never signs): from the repository root
scripts/release-checksums.sh make <dist-dir> 0.2.0
```

Cross builds, not run here:

- macOS x64 from an arm64 Mac: `rustup target add x86_64-apple-darwin`, `napi build --target x86_64-apple-darwin`,
  `bun build --compile --target=bun-darwin-x64`.
- Linux arm64 on an x86 Linux machine: `rustup target add aarch64-unknown-linux-gnu` and a cross C compiler
  (`zig cc -target aarch64-linux-gnu` or `gcc-aarch64-linux-gnu`), then `napi build --target aarch64-unknown-linux-gnu`
  and `bun build --compile --target=bun-linux-arm64`. The binary is not run until it is on an arm64 machine.
- Windows x64: `x86_64-pc-windows-msvc` needs the MSVC toolchain, which only Windows provides (or cargo-xwin, which
  downloads Microsoft's SDK under its licence). The build is then run on Windows and checked with
  `icarus-win32-x64.exe --version`.

## Signing

The checksums are signed by the person who holds the release key, never by the build machine. The script
looks for `SHA256SUMS.minisig` and checks it against `release/icarus-release.pub`, which is committed once the
key holder has chosen the key and its tool (minisign is proposed). Until both exist, `check` reports the
release as unsigned and the release is not published.

## What is not available without GitHub Actions

- The attestations (`gh attestation verify`) and the SBOM attached by the workflow: not produced.
- The GitHub release, the "latest" pointer and the cold-download checks in `release-cli.yml`: run them by hand
  once the assets are uploaded.
