<h1 align="center">ICARUS</h1>

<p align="center">
  <strong>The memory filesystem for AI agents.</strong><br />
  One durable, memory-mapped file per tenant. Rich recall without running another service.
</p>

<p align="center">
  <a href="https://github.com/singulancelabs/ICARUS/releases/latest"><img src="https://img.shields.io/github/v/release/singulancelabs/ICARUS?label=CLI&color=2d7dff" alt="Latest CLI release" /></a>
  <a href="./LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-83b5ff" alt="Apache 2.0 license" /></a>
  <img src="https://img.shields.io/badge/core-Rust-10192b" alt="Rust core" />
  <img src="https://img.shields.io/badge/storage-local%20%2B%20mmap-10192b" alt="Local memory-mapped storage" />
</p>

<p align="center">
  <a href="https://icarus.singulancelabs.com">Website</a> ·
  <a href="https://github.com/singulancelabs/ICARUS#start-here">Start here</a> ·
  <a href="https://github.com/singulancelabs/ICARUS#the-case-for-a-memory-file">Why ICARUS</a> ·
  <a href="https://github.com/singulancelabs/ICARUS#what-happens-on-recall">Recall</a> ·
  <a href="https://github.com/singulancelabs/ICARUS#use-it-from-your-agent">Agent CLI</a> ·
  <a href="https://github.com/singulancelabs/ICARUS#technical-reference">Reference</a> ·
  <a href="docs/HARNESS_QUICKSTART.md">Harness quickstart</a> ·
  <a href="docs/ADAPTER_CERTIFICATION.md">Harness adapters</a> ·
  <a href="docs/TELEMETRY.md">Privacy-preserving telemetry</a>
</p>

<img src="assets/icarus-readme-storyboard.jpg" alt="ICARUS campaign storyboard: introduction, local recall, inspectable AMR memory files, local developer capability, and AMR format overview" width="100%" />

---

## One flagship, optional modules

ICARUS is the community and documentation entrypoint. Choose the capabilities you need;
installing memory never opts a repository into governance or starts another service.

| Module | Status | Source / entrypoint | Account |
| --- | --- | --- | --- |
| Memory | Default | `crate/`, `crate/mneme-node/`; `icarus mcp install codex` | None for local use |
| Harness | Explicit opt-in | `crate/icarus-harness/`; `icarus mcp install codex --harness` | None for local use |
| Agent Bus | Experimental, proposed bridge not shipped | Separate private source; [integration contract](docs/AGENT_BUS_INTEGRATION.md) | No public installer |
| Computer Use | Experimental, separate evaluation | [HIVEMIND-Computer-use](https://github.com/amar3012005/HIVEMIND-Computer-use) | External provider requirements apply |

Optional source checkouts live under `modules/`; inspect them with `python3 scripts/modules.py status`.
See [local source setup](modules/README.md) and [module ownership and boundaries](docs/MODULES.md). Modules keep independent dependencies,
artifacts and install paths. Runtime-Runner remains a separate product repository.

Optional `icarus connect` signs in to a **SINGULANCE developer account** using the existing
HIVEMIND email/Google identity service and returns to your terminal. Developer identity needs no
purchase or company workspace and does not grant customer tenant access. Local memory stays
usable offline. Email and Google browser-to-terminal sign-in are live in CLI v0.3.91;
see [authentication and verification](docs/DEVELOPER_AUTH.md).

## The case for a memory file

Most vector databases are designed for document search. Agent memory has a different shape: a
question may need semantic similarity, exact terms, historical validity, and relationship hops at
once. ICARUS keeps that path inside a tenant-owned `.amr` shard instead of spreading it across a
vector service, a relational store, and a graph database.

> **The idea:** make context a local capability. Open a shard, write memories, ask for the right
> context, and keep working—without a server, an account, or a network hop in the critical path.

<table>
  <tr>
    <td width="33%" align="center"><strong>ONE SHARD</strong><br /><sub>A durable per-org memory file and its sidecars.</sub></td>
    <td width="33%" align="center"><strong>FOUR SIGNALS</strong><br /><sub>Semantic · lexical · temporal · graph.</sub></td>
    <td width="33%" align="center"><strong>ZERO SERVICES</strong><br /><sub>Memory-mapped, local-first, ready for an agent loop.</sub></td>
  </tr>
</table>

## Start here

### 01 — Install the agent CLI

CLI **0.4.0** (publish pending) is one self-contained binary on macOS Apple Silicon/Intel and Linux
x64/ARM64. No Node.js or Rust toolchain is needed on those platforms. Linux needs glibc 2.35 or newer
(tested on Ubuntu 22.04, 24.04, 26.04 and Debian 12). There is no Windows build in 0.4.0;
the last Windows build is v0.3.98.

**macOS / Linux / WSL:**

```bash
curl -fsSL https://raw.githubusercontent.com/singulancelabs/ICARUS/main/install.sh | bash
```

**Windows:** ICARUS 0.4.0 has no native Windows build. `install.ps1` refuses `latest`, `0.4.0` and `v0.4.0`
before it downloads anything, creates a directory or moves a file, and says so. `install.sh` refuses in
Git Bash, MSYS and Cygwin, also before any download. WSL runs as Linux and uses the `install.sh` command above.
To install the last Windows build, v0.3.98, run `install.ps1 -ReleaseTag v0.3.98`.

The POSIX installer guides you through optional setup. Open a new terminal after installation, or make
the command available in your current terminal with:

```bash
export PATH="$HOME/.icarus/bin:$PATH"
icarus --version
```

The POSIX installer shows byte-based progress with percentage, transfer speed, and ETA when the
server provides a size. Unknown-length downloads show actual bytes received; the binary and
checksum transfers are labeled separately.

The POSIX installer asks which product lane to start with:

1. **ICARUS V2 — Agent Memory** (default): local `.amr` storage, lexical/BM25 recall, and
   optional MCP integration. It needs no account, LLM, embedding key, or always-running service.
2. **ICARUS V2 + Knowledge Space** (preview): reserved for a locally supervised document
   extraction and embedding sidecar. The public installer currently keeps this in honest lexical
   mode until it can provision and health-check both sidecars; it does not pretend a local model
   was installed.
3. **ICARUS V2 + Harness**: adds explicit, repository-bound governance setup for high-risk work.
   It is never implied by installing MCP memory tools.

For non-interactive installs, set `ICARUS_INSTALL_PROFILE=memory`, `knowledge`, or `harness`
before the command. Selecting `harness` still requires an explicit repository command later;
that prevents a curl installer from attaching governance to the wrong directory.

After installation finishes, choose **Auto** to connect every supported agent configuration found
in your user account, or select **Codex**, **Claude Code**, **Cursor**, or **Skip**. User-wide setup
preserves your current repository and does not enable Harness. Restart connected agents to load
MCP tools. Repeat that step later with:

```bash
icarus mcp install --global              # Auto: all supported clients found
icarus mcp install codex --global        # Only Codex, in this user account
icarus mcp install claude --global       # Only Claude Code
```

For non-interactive POSIX installation, set `ICARUS_INSTALL_AGENTS=auto`, `codex`, `claude`, `cursor`, or
`skip` in the installer's environment. Without that setting, non-interactive installation leaves
agent registration for later. Auto recognizes existing local client configuration, not running
processes. Supported clients are Codex, Claude Code, and Cursor.

### Verify a downloaded release

`/update` validates the release checksum before replacing its executable. For a manual download,
verify the checksum. The 0.4.0 binaries carry GitHub build attestations (`gh attestation verify`, below).
The maintainer's signature on `SHA256SUMS` (see `scripts/release-checksums.sh`) is checked by hand.
`install.sh` and `icarus update` check only the SHA-256 sidecar of the same release, not that signature.
For 0.4.0 the check of the maintainer's signature is done by hand, as section 7 of `docs/RELEASE-0.4.0.md` describes:
take the public key from the v0.4.0 tag, compare it with the copies on the ICARUS website (over HTTPS) and in the signed-in
GitHub release notes, use it only if all three agree, then run `minisign -V -p icarus-release.pub -m SHA256SUMS` and
`shasum -a 256 -c --ignore-missing SHA256SUMS`. A valid signature shows the key holder signed the checksums, not that the code is safe.

The commands below work for v0.3.60 and newer:

```bash
shasum -a 256 -c icarus-darwin-arm64.sha256
gh attestation verify ./icarus-darwin-arm64 -R singulancelabs/ICARUS
# Verify the signed SPDX SBOM predicate for the same binary.
gh attestation verify ./icarus-darwin-arm64 -R singulancelabs/ICARUS \
  --predicate-type https://spdx.dev/Document/v2.3
```

```bash
# Optional: register ICARUS as a memory MCP server for a coding agent and this repository.
# This creates the repo-local memory shard; it does not turn on harness governance.
icarus mcp install codex
```

For high-risk repository work only, opt the current repository into harness governance:

```bash
icarus mcp install codex --harness
```

### 02 — Try local memory

Save a fact and recall it. No account, API key, embedding provider, or daemon setup is required.

```bash
icarus save "The release checklist lives in docs/release.md" --org first-memory
icarus recall "release checklist" --org first-memory
icarus status
```

### 03 — Optional developer sign-in

```bash
icarus connect
```

Choose email or Google in the **ICARUS developer account** browser page. For email, enter the
six-digit code from the ICARUS email; then choose **Verify and continue**. The browser returns to
the waiting terminal, which confirms sign-in. Keep that terminal open; it waits up to fifteen
minutes. If it expires after the browser verified you, run `icarus connect` again to finish using
that browser session.

This signs in to developer identity only. It requires no purchase or company workspace, grants
no hosted customer API access, and does not upload your memory. You can skip it and keep using
local memory offline. `icarus connect --logout` removes the local developer credential.

### Upgrade an existing installation

```bash
icarus update --check
icarus update
```

Restart coding-agent sessions after an update so their MCP process uses the new binary. The
standalone CLI and the `singulance-amr` npm engine have independent releases; the npm package is
an integration library, not the CLI installer.

ICARUS provides a single MCP second-brain toolkit: `icarus({action:"discover",args:{query:"coding"}})` finds operations, `describe` returns one schema, and the chosen action accepts familiar memory/coding arguments inside `args`. Older binaries retain individual tools until upgraded. Local memory works without an embedding model. See the [toolkit guide](docs/MCP_TOOLKIT.md) and [main agent skill](skills/icarus-agent-memory/SKILL.md); coding and history guidance load only when needed.

## The performance profile

Real `bge-m3` embeddings compared with Qdrant 1.18.2. These figures were measured on the engine before
signing and encryption (CLI v0.3.x); the measured figures for 0.4.0, with signing and encryption on, are in
[`BENCHMARKS.md`](./BENCHMARKS.md). Every number has a reproduction path—see
[`BENCHMARKS.md`](./BENCHMARKS.md) for machine details, methodology, and limitations.

| Benchmark @ 1M vectors | ICARUS | Qdrant |
|:--|--:|--:|
| Recall latency, top 10 | **1.33 ms** | 2.06 ms via REST |
| Recall quality, recall@5 vs exact | **1.00** | 1.00 |
| Bi-temporal + two graph hops | **1.93 ms** | Multiple calls |
| Storage per memory | **~600 B** | ~4,500 B |
| Vector compression | **32× PQ** | 4× int8 |
| Operational footprint | **one file** | Cluster |

## Post-quantum security

> Signing, keys and the audit log are in CLI 0.4.0 and newer. There is no Windows build of 0.4.0; the last CLI for Windows, v0.3.98, does not include them.
>
> Use 0.4.1 or newer. In the 0.4.0 downloaded binary (`install.sh`), `save` and `recall` fail with `ICARUS_VAULT_LOCKED` on a passphrase vault; run `icarus update`. The npm package was not affected.

Every memory ICARUS writes is signed by default, in every install — not a toggle, not a paid tier. ICARUS has no hosted server: the server is one you run yourself with `icarus server`. Full design and numbers: [singulancelabs.com/research/post-quantum-cryptography](https://singulancelabs.com/research/post-quantum-cryptography).

| Surface | Post-quantum mechanism | Standard |
|:--|:--|:--|
| Memory writes | ML-DSA-65 signature per memory, on by default | FIPS 204 (lattice) |
| At rest | Store files, write log and backups sealed with AES-256-GCM-SIV | RFC 8452, 256-bit keys |
| Transport | [The server](SECURITY.md#the-server) speaks TLS 1.3 with the hybrid X25519MLKEM768 key exchange only; its certificate is classical | FIPS 203 (lattice KEM) |
| Audit trail | Hash-chained and signed, tamper-evident; SLH-DSA-SHA2-256s checkpoints | FIPS 205 (hash-based) |
| Verification | `/api/security/pqc` is public; `/verify-memory` and `/audit-verify` need a token of the tenant | — |

- **Keys.** Secret keys are stored only wrapped by a key-encryption key, never in the clear.
- **At rest.** No file of a store holds readable memory content ([what stays visible](SECURITY.md#encryption-at-rest)).

### Keys: run `icarus init` once

```bash
icarus init                      # choose where the protecting key comes from; prints a root fingerprint
icarus key show                  # fingerprint and each tenant's keys
icarus key rotate --org acme     # new signing key; earlier signatures still verify
icarus key rewrap --key-source passphrase   # change the passphrase or key source
icarus verify --org acme         # check records and audit log; rollback is found only against the anchor (below)
icarus audit log --org acme      # who wrote what, when
icarus anchor export --org acme --out acme-anchor.json   # keep it away from this machine
icarus server token create --org acme                    # for someone who checks from outside
icarus server start --cert cert.pem --key key.pem        # port 8443, this machine only unless --host
```

To run the server in one step, after `icarus init`:

```bash
icarus server setup --org acme --host 203.0.113.10       # makes a self-signed certificate and a token, then starts
icarus server setup --org acme --cert cert.pem --key key.pem --no-start   # your own certificate; prepare only
```

The token is shown once. Its certificate is an ordinary one, so a client must trust it by its file,
and only a client that offers the hybrid key exchange (`X25519MLKEM768`) connects.

Nothing can be saved or read before `icarus init`; keys are never made silently. The vault lives in
`~/.icarus/keys` and is protected by one of:

| Source | Where the protecting key is | Unattended (MCP server, daemon, CI) |
|:--|:--|:--|
| `keychain` | macOS Keychain or Windows Credential Manager | yes |
| `keyfile` | a file kept apart from the data (`--key-file`, or `ICARUS_KEY_FILE`) | yes |
| `passphrase` | typed, or `ICARUS_PASSPHRASE` (12 characters or more) | only with `ICARUS_PASSPHRASE` set |

Keep the root fingerprint somewhere else and set `ICARUS_ROOT_FINGERPRINT` to it: a vault that was
swapped for another one is then refused. Without that pin a swapped vault is not detected.
**If the passphrase or key is lost, the memories cannot be read again.** Reading needs the key as well
as writing.

**Coming from 0.1.x?** Your store opens again after a one-time migration, which signs and encrypts
it and keeps an encrypted backup of what was there:

```bash
icarus init                                  # once
icarus migrate store --org acme --dry-run    # what would be signed, and what would be held back
icarus migrate store --org acme
```

Only records whose old signature verifies are signed. The others are listed and kept out of recall
until you adopt them ([details](SECURITY.md#stores-written-by-01x)).

`icarus verify` exits with 2 when something was altered and 3 when the store was rolled back. To
check a store without trusting ICARUS itself, `verifier/icarus_verify.py` does it with Python's
standard library only ([details](SECURITY.md#checking-a-store-without-icarus)).

## What happens on recall

```text
your question
     │
     ├── semantic candidates     HNSW / product quantization
     ├── lexical evidence        native BM25
     ├── time constraints        bi-temporal filters
     └── relationship context    two-hop adjacency traversal
                                  │
                                  ▼
                         exact f32 rescore
                                  │
                                  ▼
                          context for your agent
```

The engine keeps the pieces needed for that path in the same mapped shard: fixed-width records,
compressed vectors, LZ4 text, HNSW state, product-quantization codebooks, and graph adjacency.
See [`SPEC.md`](./SPEC.md) for the frozen format and [`THESIS.md`](./THESIS.md) for the design.

## Use it from your agent

The CLI makes a local memory system available to a coding agent immediately.

```bash
# Build an org's local knowledge from a directory.
icarus ingest ./project --org acme

# Find context for an agent task.
icarus recall "Where is authentication decided?" --org acme

# Keep the shard compact and inspect its state.
icarus compact --org acme
icarus status
```

<details>
<summary><strong>What the CLI can do</strong></summary>

| Command | Purpose |
|:--|:--|
| `icarus ingest <dir> --org <name>` | Extract, embed, and store text, Markdown, JSON, CSV, and log files. |
| `icarus recall "<question>" --org <name>` | Run ranked local recall. |
| `icarus mcp install` | Register the MCP server with available coding-agent clients. |
| `icarus compact --org <name>` | Reclaim storage from deleted memories. |
| `icarus status` | Show local shard state. |

</details>

## Govern a coding task

For repository-scale coding work, ICARUS can run as a deterministic harness around an installed
coding agent: immutable contracts, bounded local context, isolated worktrees, executed verification
receipts, and a seal gate. It does not call an LLM itself or turn an agent claim into proof.

```bash
icarus harness init --agent claude
icarus task start --objective "Add scoped authentication" --contract contract.json
icarus context build --task TASK-… --budget 20000 --format markdown
icarus run --task TASK-… --agent claude
```

Read the [Harness quickstart](docs/HARNESS_QUICKSTART.md) before using a managed task, and the
[adapter certification matrix](docs/ADAPTER_CERTIFICATION.md) for the exact current guarantees.
Run `icarus mcp install <claude|codex|cursor>` from a repository root to register durable local
memory for that agent and create a stable repository org. It never requires a harness for normal
coding work. Opt in to governance only when it is warranted with
`icarus mcp install <claude|codex|cursor> --harness`.

## Use it from Node

```js
const { MnemeVectorStore } = require('singulance-amr');

const store = new MnemeVectorStore({ dataRoot: '~/.icarus/data', dim: 1024 });
await store.upsert('org_acme', [
  { id: 'm1', vector: embed('user prefers dark mode'), payload: { kind: 'preference' } },
]);

const hits = await store.search('org_acme', embed('ui settings'), 5);
// [{ id, score, payload }]
```

ICARUS is a drop-in for the vector layer in Qdrant-style agent stacks. For direct access to the
engine, open a `MnemeStore`, insert a vector, then call `recall`:

```js
const { MnemeStore } = require('singulance-amr');

const shard = MnemeStore.open('~/.icarus/data', 'org_acme', 1024);
shard.insert('user prefers dark mode', new Float32Array(vec), Date.now() * 1e6);
shard.enableHnsw();
const hits = shard.recall(new Float32Array(queryVec), 5);
```

## Use it from Python

The Python binding uses the same Rust core and on-disk format—not a second implementation.

```bash
git clone https://github.com/singulancelabs/ICARUS
cd ICARUS/crate/mneme-python
pip install maturin && maturin develop --release
```

```python
from mneme_python import MnemeStore, init_vault

# Once per computer: the vault for the signing keys. Keep the key file away from the data.
init_vault("/path/to/data", key_file="/path/to/secret/icarus.key")
store = MnemeStore("/path/to/data", "org_acme", dim=1024)
store.insert("user prefers dark mode", embed("user prefers dark mode"), valid_from=0)
hits = store.recall(embed("ui settings"), top_k=5)
```

For the supported Python source build, see the
[Python guide](./crate/mneme-python/README.md#install).

## Technical reference

<table>
  <tr><th align="left">Layer</th><th align="left">What it owns</th></tr>
  <tr><td><code>mseg-format</code></td><td>The byte-accurate, spec-locked `.amr` layout.</td></tr>
  <tr><td><code>mseg</code></td><td>Segments, CRUD, compaction, HNSW overlay, and shard lifecycle.</td></tr>
  <tr><td><code>mnsw-index</code></td><td>Thin usearch HNSW wrapper.</td></tr>
  <tr><td><code>mpq</code></td><td>Product quantization, ADC, and drift controls.</td></tr>
  <tr><td><code>mneme-bm25</code></td><td>Shared native BM25 scoring for Node and Python.</td></tr>
  <tr><td><code>mneme-node</code></td><td>N-API binding, CLI, MCP server, and Node vector store.</td></tr>
  <tr><td><code>mneme-python</code></td><td>PyO3 binding plus LangChain and LlamaIndex integrations.</td></tr>
</table>

<details>
<summary><strong>Native lexical search</strong></summary>

ICARUS’s lexical layer is real document-frequency/IDF BM25, shared by both bindings—not a
substring heuristic.

```js
const hits = store.bm25Search('warranty terms', 10);
```

```python
hits = store.bm25_search("warranty terms", top_k=10)
```

Tokenization is language-neutral: lowercase plus a Unicode-alphanumeric split, with no stemming
or stopword list.

</details>

<details>
<summary><strong>Build and verify from source</strong></summary>

```bash
cd crate
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
bash ../bench/run_p1.sh
```

`cargo test --workspace` runs the Rust workspace suites. The Python extension has its own test
instructions in [`crate/mneme-python/README.md`](./crate/mneme-python/README.md).

</details>

---

<p align="center">
  <strong>ICARUS</strong> · local memory infrastructure for agents<br />
  <sub>Built in Rust · exposed through Node, Python, CLI, and MCP · licensed Apache-2.0</sub>
</p>
