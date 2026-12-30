# Release 0.4.0: how it is built, checked, signed and published

This is the procedure. It carries no results: what was built and run, with its checksums, is recorded
with each release, not here, so this file never goes stale against the build it describes.

Scope of 0.4.0: CLI `icarus`, npm package `singulance-amr`, napi crate `mneme-node`, `VERSION`, lock files,
CHANGELOG and docs all say 0.4.0. Platforms: `icarus-darwin-arm64`, `icarus-darwin-x64`, `icarus-linux-x64`,
`icarus-linux-arm64`. **Windows is not in 0.4.0.** No script, workflow, installer or doc requires or promises a
Windows asset. `install.ps1` and `icarus update` stop with a message on a Windows-less release and change nothing.

## 1. Build (one canonical set, from a clean checkout of the release commit)

Each asset is `bun build --compile ./mneme-cli.js --outfile <asset>` after `npx napi build --release --target <triple>`
in `crate/mneme-node`, as `.github/workflows/release-cli.yml` does. Triples: `aarch64-apple-darwin`,
`x86_64-apple-darwin`, `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`.

**Code signature of the macOS builds.** `bun build --compile` on an arm64 host that cross-compiles
`bun-darwin-x64` copies Bun's signed base and injects the program without re-signing. The result fails
`codesign --verify` ("invalid signature (code or signature have been modified)"). The release workflow
re-signs a macOS asset only when its signature does not verify (step "Ensure the macOS build has a valid
code signature"). For a local build, do the same by hand, keeping the old file aside:

    codesign --verify --strict built/icarus-darwin-x64 || \
      codesign --force --sign - --options runtime --entitlements scripts/macos-bun-entitlements.plist built/icarus-darwin-x64
    codesign --verify --strict --verbose=2 built/icarus-darwin-x64

Ad-hoc signing is not a Developer ID signature and is not notarized. A browser download may show a
Gatekeeper warning. Whether the curl download in `install.sh` or `icarus update` meets Gatekeeper differently
was not tested on a Mac for 0.4.0. After re-signing, run the smoke script on the signed binary (on Intel under
Rosetta, with an `openssl` 3.5 or newer first on PATH, see section 5).

Then, in `dist/` (copy the final binaries there first):

    scripts/release-checksums.sh make  dist 0.4.0    # <asset>.sha256 sidecars and SHA256SUMS
    scripts/release-checksums.sh check dist 0.4.0    # recomputes; fails until SHA256SUMS.minisig verifies

## 2. Signing (the key holder only)

Installers and `icarus update` check the SHA-256 sidecar of the same release. They do not check a signature.
The signature on `SHA256SUMS` is checked by `scripts/release-checksums.sh check` against the public key
committed at `release/icarus-release.pub`. The private key is never in the repository.

    brew install minisign
    minisign -G -E -p ~/.minisign/icarus-release.pub -s ~/.minisign/icarus-release.key  # once, with a passphrase
    cp ~/.minisign/icarus-release.pub release/icarus-release.pub                          # commit this
    cd dist && minisign -S -E -s ~/.minisign/icarus-release.key -m SHA256SUMS            # writes SHA256SUMS.minisig
    cd .. && scripts/release-checksums.sh check dist 0.4.0

`-E` makes an Ed25519 key. Current minisign defaults to a key type that writes `SHA256SUMS.minisig2`,
which `check` does not read. The public key file is one new file in the release commit; the signature
is a release asset, not a repository file. The tagged commit is the one that contains the public key.

## 3. Publish (in order; only after the owner says go)

1. Push the release commit to `factory/icarus-8b84ac4f` and the release tag `v0.4.0` (CLI).
2. Create the GitHub release `v0.4.0` (not a draft) with the four binaries, their `.sha256` sidecars,
   `SHA256SUMS` and `SHA256SUMS.minisig`. It must be the latest release, or `releases/latest` serves v0.3.98.
3. Cold-check: download `releases/latest/download/icarus-<platform>` and its `.sha256` for each built platform,
   verify the hash and run `--version` (must print `0.4.0`).
4. npm, engine package: from a clean checkout, `npx napi create-npm-dir -t .` (one package dir per platform in `napi.triples`), `npx napi artifacts --dir artifacts`,
   then `npx napi prepublish -t npm --skip-gh-release` with the owner's npm token. Publish from a clean checkout so
   that no local `singulance-amr.node` goes into the root package.
5. Update README "publish pending" wording to the published state.

GitHub Actions is not run for this release (its workflows need the billing that is locked). Steps 2 to 4 are by hand.

## 4. Install paths

- `install.sh` (macOS, Linux): downloads its own asset, verifies the sidecar, preflights `--version`.
- `install.ps1` (native Windows): refuses `latest`, `0.4.0` and `v0.4.0` before it creates a directory,
  moves a file or makes a request, and says so. Other tags keep their path. Nothing is installed or changed.
- `install.sh`: refuses in Git Bash, MSYS and Cygwin before any download, directory creation or source build.
  WSL reports Linux and uses this installer as on Linux.
- `icarus update`: same check on macOS and Linux. On Windows it fetches the latest asset first and stops on a
  404 before writing anything; this depends on the release having no Windows asset (see section 5).

## 5. Known limits of 0.4.0

- **`icarus server setup` needs an `openssl` 3.5 or newer on PATH.** The binary runs the `openssl` command to make
  the certificate. Stock macOS `/usr/bin/openssl` is LibreSSL: setup stops with `DECODE_ERROR` (seen on arm64, with
  PATH having no Homebrew). Homebrew OpenSSL 4 works. Not fixed in 0.4.0; the install path that a user sees must say so.
- **Intel macOS was run only under Rosetta** on Apple Silicon (x86_64 Node 24, checksum-verified), not on Intel hardware.
- **Linux ARM64 was run only in an arm64 container** on Apple Silicon, not on an arm64 server.
- **Linux x64 was run in an emulated container** on Apple Silicon for the build and tests, not on x64 hardware.
- Signatures: `install.sh`, `install.ps1` and `icarus update` check the same-release SHA-256 only. The minisign
  signature is checked by hand (section 2).
