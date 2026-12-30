# Release 0.4.0: how it is built, checked, signed and published

This is the procedure, and the record of the last release check (section 6). The record names the commit and the
digests it was run on; the procedure stays the same for the next run.

Scope of 0.4.0: CLI `icarus`, npm package `singulance-amr`, napi crate `mneme-node`, `VERSION`, lock files,
CHANGELOG and docs all say 0.4.0. Platforms: `icarus-darwin-arm64`, `icarus-darwin-x64`, `icarus-linux-x64`,
`icarus-linux-arm64`. **Windows is not in 0.4.0.** No script, workflow, installer or doc requires or promises a
Windows asset. `install.ps1` and `icarus update` stop with a message on a Windows-less release and change nothing.

Code commit that was built, tested and packed: **`dbdb5aa`** (`server setup: make the self-signed certificate in process,
not with openssl`). The documentation commits on top of `dbdb5aa` add only documentation; no code file differs. The
current documentation commit is named in the release record `factory/icarus-8b84ac4f/release-0.4.0.md`. The **tag commit**
is a later commit, the one that adds `release/icarus-release.pub`; it is not any documentation commit.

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
Gatekeeper warning. Gatekeeper behaviour on a browser download was not tested for 0.4.0. After re-signing, run
the smoke script on the signed binary (on Intel under Rosetta).

Then, in `dist/` (copy the final binaries there first):

    sh scripts/release-checksums.sh make  <dist-dir> 0.4.0    # <asset>.sha256 sidecars and SHA256SUMS
    sh scripts/release-checksums.sh check <dist-dir> 0.4.0    # recomputes; fails until SHA256SUMS.minisig verifies

## 2. Signing (the key holder only; 0.4.0 is not released until this section is done)

Installers and `icarus update` check the SHA-256 sidecar of the same release. They do not check a signature.
The signature on `SHA256SUMS` is checked by `scripts/release-checksums.sh check` against the public key
committed at `release/icarus-release.pub`. The private key is never in the repository.

Real paths on the release Mac (`#amars-macbook-pro-3`). Run them in this order, on that Mac only:

    brew install minisign                                                   # not installed on 30 Dec 2026
    minisign -G -E -p ~/.minisign/icarus-release.pub -s ~/.minisign/icarus-release.key   # once, with a passphrase
    mkdir -p "/Users/amar/SINGULANCE Proactive/icarus-e2e/release-0.4.0/sign-repo/release"
    cp ~/.minisign/icarus-release.pub "/Users/amar/SINGULANCE Proactive/icarus-e2e/release-0.4.0/sign-repo/release/icarus-release.pub"
    cd "/Users/amar/SINGULANCE Proactive/icarus-e2e/release-0.4.0/dist" && \
      minisign -S -s ~/.minisign/icarus-release.key -c "ICARUS 0.4.0 release checksums" -t "icarus 0.4.0 SHA256SUMS" -m SHA256SUMS
    cd "/Users/amar/SINGULANCE Proactive/icarus-e2e/release-0.4.0/sign-repo" && \
      sh scripts/release-checksums.sh check "/Users/amar/SINGULANCE Proactive/icarus-e2e/release-0.4.0/dist" 0.4.0

Check `minisign -v` first: 0.12 and earlier make Ed25519 keys by default, so leave `-E` out of the `-G` line there.

**Key pin.** Matching copies on the tag, the release notes and the website are a cross-check, not a pin. After making the key,
the key holder gives the full public key (the second line of `icarus-release.pub`) in the SINGULANCE workspace chat, and posts it
from an account of his own that does not publish the release (for example LinkedIn). The operator compares the key in the tag
tree with the chat copy before any push, tag or publish; users compare with the key holder's own post.

`-E` makes an Ed25519 key. Current minisign defaults to a key type that writes `SHA256SUMS.minisig2`,
which `check` does not read. The public key file is one new file in a commit after `dbdb5aa`; the signature
is a release asset, not a repository file. Until `release/icarus-release.pub` and `SHA256SUMS.minisig` exist,
`check` exits 1 and 0.4.0 must not be tagged, released or published. Once the key holder has signed, `check`
must pass against `release/icarus-release.pub` at the tag commit before any step of section 3.

The same public key (its exact bytes, with its key ID) is also published on a second channel that is not the release
download: the 0.4.0 page of the ICARUS website, served over HTTPS, and the 0.4.0 GitHub release notes, read while signed
in. Publish it there at the same time as the release, and check both copies against `release/icarus-release.pub` at the
tag commit. Section 7 compares the two.

## 3. Publish (in order)

Prerequisites, all required before step 1: (a) the key holder's signature exists as `dist/SHA256SUMS.minisig`;
(b) `scripts/release-checksums.sh check <dist-dir> 0.4.0` passes against `release/icarus-release.pub`
in the tag commit; (c) each npm tarball matches its digest in section 6.4. Nothing is pushed, tagged,
released or published before these hold.


1. Check the remote: `git ls-remote origin factory/icarus-8b84ac4f`. On 30 Dec 2026 `origin` pointed to `ca3afa6`,
   which is an ancestor of `dbdb5aa` (41 commits on top), so a plain fast-forward push is possible and no force is needed.
2. Push the branch (no force): `git push origin factory/icarus-8b84ac4f`.
3. Tag the release commit (annotated, the same bot identity): `git tag -a v0.4.0 -m "ICARUS 0.4.0" <commit> && git push origin v0.4.0`.
   The tag commit is the commit that adds `release/icarus-release.pub`, so the pinned key is in the tagged tree.
   The tag commit is a later commit than the documentation commit: it is the one that adds `release/icarus-release.pub`
   on top of the documentation commit named in the release record (`factory/icarus-8b84ac4f/release-0.4.0.md`). Neither
   `dbdb5aa` nor the documentation commit is the tag commit. Its hash is recorded in the release notes once that commit
   exists.
4. GitHub release, not a draft, marked latest, with the assets from `dist/` (names as in `dist/`). `releases/latest`
   must serve v0.4.0, or it serves v0.3.98:
   `gh release create v0.4.0 --repo singulancelabs/ICARUS --title "ICARUS 0.4.0" --notes-file <notes.md> --latest dist/icarus-darwin-arm64 dist/icarus-darwin-arm64.sha256 dist/icarus-darwin-x64 dist/icarus-darwin-x64.sha256 dist/icarus-linux-x64 dist/icarus-linux-x64.sha256 dist/icarus-linux-arm64 dist/icarus-linux-arm64.sha256 dist/SHA256SUMS dist/SHA256SUMS.minisig`
   `dist/SHA256SUMS.minisig` is a required asset. The release is created only after the signature verifies (prerequisites above).
5. Cold check: download `releases/latest/download/<asset>` and its `.sha256`, compare with `dist/SHA256SUMS`, run each
   Linux and macOS binary with `--version` (must print `0.4.0`); the x64 binary must pass `codesign --verify --strict`.
   Also run `minisign -V -p release/icarus-release.pub -m SHA256SUMS` on the downloaded `SHA256SUMS`; it must report the signature verified.
6. npm, from a clean checkout of the tag, `crate/mneme-node`: `npm ci --ignore-scripts`; place the four `.node` files in
   `artifacts/bindings-<triple>/`; `npx napi create-npm-dir -t .`; `npx napi artifacts --dir artifacts`; then publish
   the platform packages first and the root package last, with the owner's npm token. Publish the files whose digests are
   in section 6.4, as packed: `npm publish <file>.tgz`. Do not repack or rebuild them; a repack changes the bytes. Check
   each digest before publishing. The root tarball carries all four addons, so it runs on its own.
   The 0.4.0 digests of the four platform tarballs are unchanged from the earlier set; the root tarball changed.
7. Check: `npm view singulance-amr@0.4.0 version`; install into an empty folder; `icarus --version` prints 0.4.0.
8. Update README "publish pending" wording and CHANGELOG "not yet published" to the published state, in a commit.

GitHub Actions is not run for this release (its workflows need the billing that is locked). Steps 4 to 6 are by hand.

## 4. Install paths

- `install.sh` (macOS, Linux): downloads its own asset, verifies the sidecar, preflights `--version`.
- `install.ps1` (native Windows): refuses `latest`, `0.4.0` and `v0.4.0` before it creates a directory,
  moves a file or makes a request, and says so. Other tags keep their path. Nothing is installed or changed.
- `install.sh`: refuses in Git Bash, MSYS and Cygwin before any download, directory creation or source build.
  WSL reports Linux and uses this installer as on Linux.
- `icarus update`: same check on macOS and Linux. On Windows it fetches the latest asset first and stops on a
  404 before writing anything; this depends on the release having no Windows asset (see section 5).

## 5. Known limits of 0.4.0

- **The OpenSSL limit is removed for `icarus server setup`.** It makes its own certificate with `node:crypto`
  (`crate/mneme-node/self-signed-cert.js`, ECDSA P-256, SANs for the host, `localhost` and `127.0.0.1`; the key file is
  mode 0600). It never runs the `openssl` command. The release check runs setup with `PATH=/usr/bin:/bin` (stock macOS
  LibreSSL is on that path, not used) and a fake `openssl` first on PATH that must not be called: it is not called.
  Earlier 0.4.0 text said setup needed OpenSSL 3.5+ on PATH; that is no longer true.
- The post-quantum TLS group (`X25519MLKEM768`) still comes from the OpenSSL inside Node, which needs OpenSSL 3.5 or
  newer there. That is Node's own library, not the `openssl` command. The server refuses a classical-only client on
  every run (section 6).
- **`icarus server setup` can reuse a mismatched certificate pair (accepted for 0.4.0; deferred to 0.4.1; found by source review, not reproduced; DECISIONS.md, 31 Dec 2026).**
  `prepareTls` (`crate/mneme-node/server.js`) writes `tls/cert.pem` first and `tls/key.pem` second, in the server folder
  `<ICARUS_HOME or MNEME_HOME, default ~/.icarus>/server/tls`. It reuses the pair when both files exist, without checking
  that they match. If an earlier repair stopped after one file was written, the pair can be mismatched (the old key
  beside a new certificate), or a key can be cut short; later setups keep reusing it.
  Recovery: stop the server; move both files aside (in the `tls` folder: `mv cert.pem cert.pem.old` and `mv key.pem key.pem.old`);
  run `icarus server setup --org <name> --host <address>` again. Check the new pair: the two lines printed by
  `diff <(openssl x509 -in cert.pem -noout -pubkey) <(openssl pkey -in key.pem -pubout)` must be the same (no output from diff).
  Clients that trusted the old certificate must be given the new one.
- **The self-signed certificate has no `::1` address (accepted for 0.4.0; deferred to 0.4.1; DECISIONS.md, 31 Dec 2026).** `prepareTls` lists `localhost`
  and `127.0.0.1`, and adds the `--host` value only when it is not one of `127.0.0.1`, `localhost`, `0.0.0.0`, `::` or `::1`.
  So `::1` is never listed, even when asked for, and a client that connects to `https://[::1]:8443` fails hostname validation.
  Workaround: give setup or start your own certificate that lists `::1` (`--cert <file> --key <file>`), or use `127.0.0.1`.
- **Intel macOS was run only under Rosetta** on Apple Silicon (x86_64 Node 24.22.1, checksum-verified), not on Intel hardware.
- **Linux ARM64 was run only in an arm64 container** on Apple Silicon, not on an arm64 server.
- **Linux x64 was run in an emulated container** on Apple Silicon for the build and tests, not on x64 hardware.
- Signatures: `install.sh`, `install.ps1` and `icarus update` check the same-release SHA-256 only. The minisign
  signature on `SHA256SUMS` is made by the key holder (section 2), and is checked by hand (section 7).

## 6. Record of the release check (30 Dec 2026, code commit `dbdb5aa`)

### 6.1 Build, tests and smoke per platform

| Platform | Built and tested | Smoke (`smoke/smoke.sh`) | Server setup check (`setup-nopath.sh`, v2 below) | npm install test |
|---|---|---|---|---|
| darwin-arm64 | native, M5 Max; Rust 1.100.1, Node 24.22.1; `npm test` 225 pass / 0 fail; `test:engine` 37 / 0 | all PASS, `RESULT fail=0` | v2: PASS, `fail=0` | PASS |
| darwin-x64 | cross-built on the arm64 Mac, re-signed; tests under Rosetta with x86_64 Node 24.22.1: 225 / 0, 37 / 0 | all PASS under Rosetta, `RESULT fail=0` | v2: PASS, `fail=0` | PASS (under Rosetta) |
| linux-x64 | Docker `ubuntu:24.04`, `linux/amd64` emulated; Rust 1.101.0, Node 22.24.0: 225 / 0, 37 / 0 | all PASS, `RESULT fail=0` | not run (smoke covers setup) | PASS |
| linux-arm64 | Docker `ubuntu:24.04`, `linux/arm64` on Apple Silicon: 225 / 0, 37 / 0 | all PASS, `RESULT fail=0` | not run (smoke covers setup) | PASS |
| windows | not built | not run | not run | not run |

Rust workspace tests were not re-run in this chain. No Rust or napi source changed since `cbe86bf`; the last full run
(`cargo test --workspace --locked` on the Mac, Rust 1.100.1) was 329 passed, 0 failed, 1 ignored, from the 0.4.0 QA record.

The npm install test installed the packed tarballs into an empty folder, ran `icarus --version`, `init`, `save`,
`recall`, `verify`, started `server setup`, and read `/audit-verify` over TLS with the printed token (HTTP 200).
Each run also checked that the classical-only client is refused (that check is in smoke).

### 6.2 Server setup check: as run, and the v2 harness

The first run of `setup-nopath.sh` on both macOS binaries returned `fail=1`. The failing line is
`GET /audit-verify with token 404 not_found`. Cause, measured on the Mac: `/audit-verify` returns 404 for an org with no
saved record and 200 after one save. The smoke test saves a record before it asks for the audit log; the setup check did
not. The setup itself passed in every run (init, server listening with a token, `/api/security/pqc` 200, `/audit-verify`
without a token 401, classical-only client refused, and the second setup with a fake `openssl` made the certificate with
exit 0 and the fake `openssl` never called).

`setup-nopath-v2.sh` (in the release folder) adds the same save before the setup, with a unique org per run. It removes no
check that the first version runs. Result: `fail=0` on darwin-arm64 and darwin-x64. The v2 run is the record for
the OpenSSL-limit removal; the first run is kept as observed.

Two things found on the Mac while testing, not fixed in 0.4.0:

- **Org stores are not isolated by `HOME`.** The binary writes its org store to `/Users/amar/.icarus/data/<org>` even when
  `HOME` points to a temporary folder. A daemon started by `save` kept running after its temporary `HOME` was deleted,
  holding that org's lock. A later `save` on the same org failed with "shard is still locked", and a reused org name
  with another key failed with `ICARUS_STORE_WRONG_KEY`. The daemons started by these tests were stopped. Org folders
  created by these tests remain under `/Users/amar/.icarus/data/` (among them `acme`, `rel…`, `vsave000147`). They were not deleted.
- Test harnesses should use a unique org per run and stop their daemons; the v2 script does the first, not the second.
- **Disposition for reruns (decided 31 Dec 2026, DECISIONS.md).** Org stores go under `ICARUS_HOME` (or `MNEME_HOME`), which
  the binary reads for the data root; a `HOME` override does not move them. Every rerun must (1) create a fresh empty folder
  per run, (2) export `ICARUS_HOME=<that folder>` before any `icarus` command, (3) use a unique org name, and (4) before it
  deletes the folder, run `ICARUS_HOME=<that folder> icarus daemon stop` and check that no daemon is left. Only then remove
  the folder. The org folders from the 0.4.0 check listed in this section remain on the release Mac and are not deleted
  by this rule. Changing the product's default data root is not part of 0.4.0.

### 6.3 Code and signing state

- `dbdb5aa` changes against `cbe86bf`: `crate/mneme-node/package.json` (one `files` entry, `self-signed-cert.js`),
  `self-signed-cert.js` and `server.js` (in-process certificate), the two new unit and engine tests, `install.sh`,
  `install.ps1`, `.github/workflows/*`, `README.md`, `docs/RELEASE-0.4.0.md`, `scripts/macos-bun-entitlements.plist`.
  No Rust file, no `Cargo.toml`, no `build.rs`, no napi config and no lock file changed. The four `.node` addons are
  therefore from `cbe86bf` in the npm packages (section 6.4).
- Signing: not signed. No key was created and there is no `SHA256SUMS.minisig`; `check` exits 1, so 0.4.0 is not released.
- Publish state: see the release record `factory/icarus-8b84ac4f/release-0.4.0.md` for what was pushed, tagged, released or
  published on the day, with the commands and their results.

### 6.4 Digests

Binaries (`scripts/release-checksums.sh make`, dist from `dbdb5aa` builds; `shasum -a 256 -c SHA256SUMS`: all OK):

| Asset | sha256 | Note |
|---|---|---|
| icarus-darwin-arm64 | `0d389d3441d163a537c379250e7531c7319082fbc6bdc4e334e31eba23e51240` | built at `dbdb5aa`; 0.4.0 record before: `1ed86c6f…fa96` (a6fee21 build, not the same bytes) |
| icarus-darwin-x64 | `4fcda49c2a5d6511eac765e125615dc70fc84eb480f007a3b8851f3a98ccf7e3` | re-signed ad hoc, `codesign --verify --strict` OK; before: `9bb082e6…7285` |
| icarus-linux-x64 | `cd83815eed6042a842b69d0f86d4d96ad71da6c166466bdc23c3af4dbba953a0` | built at `dbdb5aa` in container |
| icarus-linux-arm64 | `20ca6b99786cd8318e6338688e104d5e8cf1a6ec99d08af693e8145f1404a221` | built at `dbdb5aa` in container |
| SHA256SUMS | `ab5e8746b0a062cb6abe18d04b61c704220cd0ab01f8e978aaf2369d603ab9ea` | the manifest; `.minisig` not made |

Sizes: darwin-arm64 155,612,370; darwin-x64 168,168,512; linux-x64 180,984,336; linux-arm64 161,336,752 bytes.

npm tarballs (`npm pack` from a clean clone at `dbdb5aa`; the four `.node` addons from `cbe86bf`, the set in
`aside-0.4.0-a6fee21/nodes/`):

```text
994110fc4a23994d43b0a199f3504322c37fa6d3e74acc66d53d065ef5e16f57  singulance-amr-0.4.0.tgz               (root, 18,998,743 bytes; changed)
41d9c3cd8eac78b45b51bd2b77db47b7ebe4537771edf4a20bf6ee8eac360156  singulance-amr-darwin-arm64-0.4.0.tgz  (unchanged)
e78f56e4b7b12e67fd31cea428e878b5a846a69bb99303877ca79c0017f6cb95  singulance-amr-darwin-x64-0.4.0.tgz    (unchanged)
dc369de77d2b61e312735d5c134f9618949bac5cfb6f24cfc022294c0c6b9056  singulance-amr-linux-arm64-gnu-0.4.0.tgz (unchanged)
3a4729929c85eb8424d2334fcf2030ce94975435fcd7123fdd8fbf354afbea42  singulance-amr-linux-x64-gnu-0.4.0.tgz   (unchanged)
```

The root tarball differs from the earlier one because `files` now lists `self-signed-cert.js` and `server.js` changed.

### 6.5 Open points (owner decisions)

1. **Decided: the root npm package keeps all four addons for 0.4.0** (about 19 MB; `native.js` picks the platform file first).
   The tarball bytes in section 6.4 are final. Reason and record: DECISIONS.md, 31 Dec 2026.
2. **Installers and `icarus update` do not verify the signature.** Only the same-release SHA-256 is checked. Adding
   `SHA256SUMS.minisig` verification is a later release.
3. **`icarus update` on Windows** relies on the release having no Windows asset (section 4).
4. **Ad-hoc signing** is not Developer ID and not notarized. Gatekeeper on a browser download is not tested.
5. Windows is not built. `ci.yml` still tests on Windows (CI). PowerShell 5.1 and a Windows host were not run.
6. GitHub CI is locked by billing: no SBOM, no attestations, no workflow run for this release.
7. Org stores are not isolated by `HOME`, and a daemon survives its test folder (section 6.2). The rule for reruns is in
   section 6.2 (set `ICARUS_HOME` per run, stop the daemon before removing the folder). Changing the product default is later.
8. Website: the patch says writes are "not blocked by indexing, except during the first graph build". The repo's THESIS
   has no such statement. Keep or revert to the THESIS wording.
9. The arm64 and x64 binary digests in the earlier 0.4.0 record (`1ed86c6f…`, `9bb082e6…`) are superseded by section 6.4.

## 7. Checking a 0.4.0 download by hand (for users)

Use this when you download a 0.4.0 binary from the release page instead of the installer. Installers and `icarus update` check
only the SHA-256 of the same release, so this check is the only one that tests the key holder's signature.

1. Get the public key from the tagged tree: `git show v0.4.0:release/icarus-release.pub > icarus-release.pub` (run in a
   clone of the repository). Then compare it with the same key on two other channels, which must agree with each other and
   with the tagged file: (a) the 0.4.0 page of the ICARUS website, read over HTTPS; (b) the 0.4.0 GitHub release notes, read
   while signed in to GitHub. The key holder publishes the identical public key on both (section 2). Compare the full key
   and its key ID. If any of the three differ, or one channel cannot be read, stop: do not use the files.
2. Download `SHA256SUMS`, `SHA256SUMS.minisig` and the binary for your platform (with its `.sha256` file) from the 0.4.0 release.
3. Verify the signature on the checksum list:

       minisign -V -p icarus-release.pub -m SHA256SUMS

   It must print `Signature and comment signature verified`. Any other result means do not use the files.
4. Verify the binary against the signed list (macOS: `shasum -a 256`; Linux: `sha256sum`):

       shasum -a 256 -c --ignore-missing SHA256SUMS

   It must print `OK` for your binary, for example `icarus-darwin-arm64: OK`.
5. Only then make it executable and run `./icarus-<platform> --version`; it must print `0.4.0`.

A valid signature shows that the key holder signed these checksums. It does not show that the code is safe. 0.4.0 has no Windows
binary; on native Windows use WSL, which runs the Linux build.
