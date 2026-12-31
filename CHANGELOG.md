# Changelog

Notable changes to mneme / the `.amr` format. Pre-1.0: pin a commit or a published
`singulance-amr` version.

The **format is frozen** — the 202-byte slot in `SPEC.md` has not changed a field since the
RFC, and a spec-lock test enforces it. Entries below are engine, binding and tooling.

## 0.4.1 - 2026-12-31

### Fixed
- The downloaded (single-file) CLI could not `save` or `recall` with a passphrase vault: the passphrase did not reach the native code and the command failed with `ICARUS_VAULT_LOCKED`. The npm package was not affected. Stores and keys are unchanged.

## 0.4.0 - 2026-12-31

Security release for the store format. It is numbered 0.4.0 for every part (CLI, npm package `singulance-amr`,
napi crate, VERSION) because the latest published CLI is v0.3.98: a lower number would look like a downgrade to
`icarus update`. The engine changes below were prepared under the number 0.2.0 and never published.

Platforms: Linux x64, Linux arm64, macOS arm64, macOS x64. **No Windows build in 0.4.0.** The last Windows build is
v0.3.98. What it changes for a user:

- Every record is signed (ML-DSA-65) over its whole content, the time and its place in the store, before it counts as saved. Signing cannot be switched off.
- Every tenant file of a store is encrypted at rest (AES-256-GCM-SIV, keys derived with HKDF-SHA-384). Secret keys are kept wrapped by a key-encryption key (from a passphrase, the OS keychain or a key file), never in the clear.
- Stores written by 0.1.x are read-only until `icarus migrate store --org <name>` runs. It re-signs the records whose old signature verifies, holds back the others, and keeps an encrypted backup. A held-back record is adopted only by hand (`--adopt`).
- The audit log is hash-chained and signed; audit checkpoints use SLH-DSA. `icarus verify` reports tampering (exit 2) and, with a rollback anchor kept outside the store, a rolled back store (exit 3). Without an anchor, verify says "rollback not checked" and claims nothing about rollback.
- `icarus erase --org <name>` erases a tenant by destroying its data key, and records the erasure in a signed log that holds no memory text.
- `icarus server` accepts TLS 1.3 connections with the X25519MLKEM768 hybrid key exchange only, and refuses clients that offer classical key exchange alone. Certificates are still classical.

What it does not do: no third-party audit, no FIPS certification, no protection against code running as the same user while a store is unlocked, and no encrypted search. See SECURITY.md for the full list of limits.

### Changed
- Opening a store with the search graph enabled no longer waits for the graph. `enable_hnsw`
  returns once the vectors are copied, and the graph is built in a background thread. Until it is
  complete, recall is an exact scan of the live records (the same answers), and then the graph.
  `SignedShard::hnsw_ready` reports whether it is complete and `SignedShard::index_drain` waits for
  it. Napi `enableHnsw` has the same behaviour.
- A saved `.mnsw` index is written only once the graph is complete, and it is not loaded at open:
  the graph is built again from the records, so no usearch graph is read from a store file.

### Fixed
- Adds to the search graph reach it in the order they were made. A full queue now waits for the
  indexing thread instead of applying an add in the caller, which could leave an older vector in
  the graph for a reused slot.
- Closing a store during a graph build stops the build after the add in hand; it no longer waits
  for the whole graph.
- A store that cannot be opened or trusted is no longer an empty answer: `recall` fails without
  the key, and on a damaged or rolled back store it warns, or fails when it has nothing to show.
- An altered rollback anchor is reported as damaged and stops writes. It was read as no anchor.
- A missing encrypted chunk file is reported as tampering, not as a disk error.

### Added
- Seeded fuzz tests for the encrypted vector, edge and index files of a store (the chunk files
  and the sealed index: an opened file must read back the original content), and for the harness
  manifest, policy and stored snapshot files. Run them with the other release tests.
- `icarus erase --org <name>` erases a tenant for good (crypto-shredding): its data key and signing
  secrets are destroyed in the vault, a signed erasure record that holds no memory text is logged in
  `keys/erasures.jsonl` (`icarus audit erasures` lists and checks it), and the store is removed. The
  tenant cannot be made again with the old key. Erasure resumes after a crash, and refuses while a
  process holds the store open. SECURITY.md lists what it cannot shred.
- `icarus export --org <name> --out <file>` writes a store to a new file after verifying it. Sealed
  under the tenant's key by default; `--plaintext` (mode 0600) writes the memories' text as JSON
  lines. `icarus export restore <file> --into <folder>` puts a sealed export back.
- `icarus server setup --org <name>`: one command that makes a self-signed certificate when none is
  given, makes one verify token for the tenant and starts the server (`--no-start` stops before listening).
  The setup prompt for an AI agent is in `docs/SERVER_SETUP_PROMPT.md`.
- `icarus server`: lets someone outside the machine check a store over TLS 1.3 with the hybrid
  X25519MLKEM768 key exchange only. Tokens are per tenant, expire and can be revoked. It also
  keeps the rollback anchor as a witness (`icarus anchor push`, `icarus anchor witness`).

### Breaking
- **`/delete` and the `delete_org` operation erase the tenant** (a signed erasure record, its key
  destroyed). They used to remove the folder with no record, and now refuse when there is no key
  vault. Use `icarus erase --org <name>` from the command line.
- The key vault format gains an optional `erasure` entry per tenant. Vaults without it read as before.
- Building from source now needs **Rust 1.89+** (was 1.77+).
- The Python wheel now needs **Python 3.9+** (`abi3-py39`, was 3.8), after the move to pyo3 0.30.
- **Run `icarus init` before saving.** Keys are no longer generated on first use.
- **The old unencrypted secret keys in `~/.icarus/keys` are destroyed** when the vault is made.
  Old signatures still verify, but an older ICARUS version cannot sign with this home again.
- A signature that cannot be made is now an error, not a silently unsigned record.
- **Signing cannot be switched off.** `signing.disabled` in `config.json` is ignored.
- **A store written by this version must not be written by 0.1.x again**: its records would have no
  ledger entry and would be reported as unsigned.
- New files in every tenant folder: `shard.ledger` and `shard.wal`. Back them up with the rest.
- `icarus verify` exits with code 2 when a record does not verify.
- Deleting a record now needs the signing keys, because the deletion is signed.
- New files in every tenant folder also include `audit.log` and `audit.checkpoints`.
- `icarus verify` also checks the audit log and the rollback anchor; exit code 3 means the store
  was rolled back to an earlier state.
- The `reason` of the MCP delete tool is accepted and no longer stored: the signed audit log takes
  no free text.
- **A store written by 0.1.x is read-only until it is migrated** with
  `icarus migrate store --org <name>`. Records whose old signature does not verify are then held
  back from every read until a person adopts them.
- The local daemon speaks protocol 6: with a passphrase vault, a write through it needs the
  passphrase from the caller. A running older daemon is replaced automatically.
- Audit checkpoints are signed with SLH-DSA-SHA2-256s (was 128s).
- The Node addon no longer exports functions that hand out or accept raw secret keys.
- A store holding `shard.txt.compact` or `shard.edg.compact`, left by a stopped compaction of an
  earlier version, is refused and left untouched (see SECURITY.md).

### Fixed
- A crash during `compact` could leave records reading as other records' text, and compacting
  again could destroy the only good copy. Compaction is now committed through a journal and
  finished or discarded on the next open.
- A saved search index older than the store no longer hides newer records: it is brought up to
  date when loaded, or rebuilt when it is far behind.
- A plain store no longer keeps a saved index on disk that a later write made out of date.
- A record written into a deleted record's slot, with the index loaded, is found by search.

### Changed
- Updated the Rust and Node dependencies, including fixes for published advisories.
- No crate is published to crates.io (`publish = false`).

### Added
- `icarus migrate store`: signs the records of a 0.1.x store whose old signature verifies, lists
  the rest, and can be run again after an interruption (`--dry-run`, `--adopt`, `--old-key`).
- `crate/icarus-ledger`: signature over the whole record, made before the change is committed,
  with a write log that finishes or discards an interrupted write on the next open.
- `icarus verify` without a slot id checks the whole store; `verify_slot` / `verify_all` in the
  Node and Python bindings.
- Signed, hash-chained audit log with SLH-DSA-SHA2-256s checkpoints: `icarus audit
  verify|log|checkpoint`.
- Rollback anchor kept outside the store: `icarus anchor export|accept`, `icarus verify --anchor`.
- `verifier/icarus_verify.py`: a second implementation that checks a store with Python's standard
  library only.
- Encrypted key vault with `icarus init`, `icarus key show|rotate|rewrap`, three key sources
  (OS key store, key file, passphrase) and a root fingerprint you can pin.
- `icarus-crypto` crate with known-answer tests for ML-DSA-65/87 (FIPS 204), ML-KEM-768
  (FIPS 203), SLH-DSA-SHA2-128s (FIPS 205), AES-256-GCM-SIV and HKDF-SHA-384, run against the
  public NIST ACVP and Wycheproof vectors. This checks the implementations we depend on against
  published answers. It is not an audit and not a FIPS validation.
- CI gate: `cargo deny`, `cargo audit` and `npm audit`.

## v0.3.98

### Fixed
- Corrected memories resolve to their latest retained slot before and after daemon restart.
- Deleting a corrected memory tombstones every retained revision of that same memory id.
- Windows smoke fixtures wait for the MCP child to exit before deleting its working directory.

### Added
- **One second-brain MCP toolkit:** `icarus({action,args})` discovers and describes actions on
  demand instead of advertising every schema. Existing action arguments and common HIVEMIND
  aliases are supported; `ICARUS_MCP_LEGACY_TOOLS=1` retains the individual tool surface.
- **Local time travel:** timeline, snapshots and diffs over retained structured AMR versions,
  with explicit learned/effective timestamps and honest limitations for legacy corrections.
- **Progressive agent guidance:** main, coding and history skills, bounded session handoffs,
  SINGULANCE/Amar Sai product context and links, and preserved marked instruction blocks.
- **Optional Web Intelligence and synthesis:** customer-scoped web adapters and grounded local
  evidence for the calling agent when no synthesis model is configured. Developer identity
  grants no customer web authority. Local memory remains usable without embeddings.

### Changed
- Daemon RPC protocol advances to 3 for history and filtered recall; restart coding clients
  after upgrading so all sessions use the current executable and daemon protocol.

## v0.3.93

### Fixed
- **Repeat agent setup:** already-registered clients now report their actual configuration path.
  Existing MCP entries remain unchanged when user-wide setup is repeated.

## v0.3.92

### Fixed
- **Real download progress:** the POSIX installer measures received bytes against the response's
  actual size and displays a compact percentage/bar, speed and ETA. Unknown-length transfers
  show bytes received; binary and checksum downloads have separate labels.

### Added
- **Agent choice after install:** choose Auto, Codex, Claude Code, Cursor, or Skip after setup.
- **User-wide MCP registration:** `icarus mcp install [auto|codex|claude|cursor] --global` preserves
  unrelated MCP entries and leaves project files, memory shards and Harness untouched. Auto
  registers supported client configurations already present in the user account. Named project
  setup without `--global` retains its existing behavior.

## v0.3.91

### Fixed
- **Email sign-in wait:** the native terminal now waits up to 15 minutes, covering the ten-minute
  email code validity plus time to open the browser and find the message. A timeout explains how
  to reconnect using an already verified browser session. State, PKCE and the short server
  authorization-code lifetime are unchanged.

## v0.3.90

### Changed
- **Optional developer identity:** `icarus connect` uses SINGULANCE email/Google login with
  developer-specific context, a loopback callback, state and S256 PKCE. Identity credentials stay
  separate from hosted customer keys; local memory does not require sign-in.
- **Explicit module workspace:** Memory and opt-in Harness retain their existing paths. Independent
  Bus and Computer Use source checkouts are optional, experimental and excluded from flagship tracking.

### Added
- **Opt-in anonymous usage metrics:** `icarus telemetry enable|disable|status|flush` records only
  bounded lifecycle metadata. This includes MCP registrations and Harness initializations by
  selected coding agent, never source, prompts, memories, repositories, credentials, or accounts.
  The event queue is local, short-deadline, and non-blocking.
- **Aggregate metrics collector:** the deployable `telemetry/` Cloudflare Worker stores salted
  installation hashes in D1 and exposes authenticated install, active-use, funnel, version, and
  Harness-by-agent aggregates.

## v0.3.89

### Changed
- **Memory-first installation:** the installer now asks for an explicit Agent Memory, Knowledge
  Space preview, or Harness profile. Agent Memory is the default and starts with local lexical
  recall; it does not require a model, remote provider, or harness.
- **Explicit harness opt-in:** `icarus mcp install <agent>` now creates a repository-local memory
  shard and memory instructions without creating a harness. Add `--harness` to bind governed
  instructions and initialize a harness for that repository.

### Added
- **Agent Bus integration contract:** `docs/AGENT_BUS_INTEGRATION.md` defines the future optional
  bridge to the existing local `bus.v1` Agent Bus: bounded envelopes carry ICARUS memory ids,
  never transcripts or authority, and a missing bus cannot block local memory.

## v0.3.88

### Fixed
- **Cross-agent durable handoffs:** the local daemon now declares a versioned RPC protocol. A newer CLI/MCP client replaces an older incompatible daemon before it handles repository-scoped memory, preventing saves from falling back to a separately opened shard or silently using the wrong data root. Daemon operation errors now remain actionable instead of becoming misleading shard-lock failures.

## v0.3.87

### Added
- **Durable dual-scope memory:** `.amr` shards under `<repo>/.icarus/data` and `~/.icarus/data` are the source of truth. `icarus_recall` unions both; `icarus_save_memory` accepts `scope: repo|user`. `icarus backup` copies both trees. Project gitignore no longer ignores `.icarus/data/`.
- **Compiled daemon + MCP fallback:** `icarus daemon --run` works from a Bun-compiled binary (no baked GHA `daemon.js` path). MCP `callMemory` falls back to in-process `executeMemoryOperation` if the daemon never becomes ready.
- **launchd KeepAlive:** `icarus mcp install` and `install.sh` write `ai.icarus.daemon.plist` so the lock-server stays up without being the durability path.

## v0.3.86

### Fixed
- **CLI release Node tests:** `harnessStartTask` now forwards optional `worktree` and `branch` (undefined when unbound). The lifecycle unit test matches that arity so `release-cli` can publish `/update` assets.

## v0.3.85

### Fixed
- **Task-bound Git worktrees:** governed `planned → executing`, checkpoint, verify, seal, and resume now inspect only the worktree recorded on the task (`git worktree list --porcelain`). A dirty repository root or a stale sibling under `.codex/worktrees/` no longer blocks a healthy bound checkout. `icarus task start --worktree` / `icarus_task_start` bind path and branch; `icarus task doctor` / `icarus_task_doctor` report missing/stale registrations and can rebind the same task id. Repair is `git worktree prune` or rebind — never deleting `.codex`.
- **Memory-first agent contract:** installed MCP instructions and harness tool copy keep recall/save as the default session loop. `icarus_harness_init` is once-if-missing and does not block memory tools. Full task lifecycle remains high-risk only and requires an explicit worktree.

### Fixed (prior unreleased)
- **Non-blocking agent update checks:** `icarus update --check` now reports whether a newer
  release exists without downloading it. Installed agent instructions check first and run a
  needed update in the background, so release maintenance never stalls the user's task.
- **Self-update runtime false fallback:** `/update` now preflights its staged release binary with
  `icarus --version` rather than `icarus status`. It no longer rejects a valid update simply
  because the new binary has not started its local runtime yet.
- **Installer runtime false fallback:** downloaded release binaries are now preflighted with
  `icarus --version` rather than `icarus status`. A new installation no longer mistakes an
  uninitialized local runtime for an unusable CLI, then incorrectly falls into the Node/Rust
  source-build path. Native Windows shells now receive the PowerShell installer command instead
  of a misleading unsupported-platform fallback.
- **Persistent shell command discovery:** first install now writes one managed, idempotent PATH
  block to POSIX login, interactive Bash, and Zsh startup files (plus any existing Bash login
  file), regardless of the installer child process's temporary PATH. `icarus prune` removes the
  same blocks without touching unrelated shell configuration. The installer now explains the
  unavoidable parent-shell boundary while guaranteeing that every newly opened terminal resolves
  `icarus` normally.
- **Offline-first embedding and rerank fallback:** local ingestion now persists every evidence
  chunk as BM25-searchable lexical data if a configured embedding provider is unavailable, and
  opens a per-ingest circuit after the first failure instead of waiting again for every batch.
  Local recall bounds auxiliary embedding/rerank calls to one short, no-retry attempt and returns
  the same lexical/RRF candidate order without provider-error output when either is unavailable.
- **Risk-based agent operating policy:** installed project instructions now require
  targeted recall and durable decision, incident, refactor, and patch-lesson capture without
  turning every investigation or small edit into a governed task. Full task lifecycle gates are
  reserved for production, security, destructive, tenant, billing, migration, or broad-refactor
  risk; graph and doctor work is explicitly on-demand.
- **Context-budget reservation order:** mandatory contract, policy, state, and worktree context
  now reserves the requested budget before optional graph, decision, and skill context is added.
  Small valid context requests therefore degrade optional detail instead of failing with
  `budget_unsatisfied` merely because optional evidence was considered first.
- **MCP recall selection guidance:** the recall tool now tells agents to retrieve prior project
  knowledge when it could materially affect an answer or implementation, rather than treating
  broad recall as required ceremony for greetings, routine status, or self-contained edits.
- **Graph-build diagnostics and liveness:** `icarus graph build` now reports bounded parser,
  resolution, database, and receipt stages while it runs. A failure names its exact stage,
  repository, and underlying error instead of collapsing to a bare process exit.
- **Direct-MCP handoff lifecycle:** entering `executing` through MCP now creates a durable,
  explicitly compatibility-mode `mcp` run record. Handoff also repairs a missing record for an
  already-executing legacy MCP task, preserving the audited `executing → verifying` boundary.
- **Bounded context packs:** mandatory task context now renders canonical compact contract/state
  JSON while retaining the original contract digest for provenance. Rejected optional entries no
  longer leave a stale over-budget count in the returned pack.
- **Packaged graph SQL runtime:** compiled CLIs now embed SQL.js's `sql-wasm.wasm` and pass
  its embedded path through SQL.js's `locateFile` hook. `icarus graph build` therefore no
  longer retains the CI checkout path or fails after installation. CI and release graph checks
  now hide the source-copy WASM to prove this portability boundary.
- **Live `/update` progress:** self-update now streams the release response and renders a
  TQDM-style single-line progress bar with bytes and percentage, followed by an explicit
  SHA-256 verification state. It retains the same checksum and atomic-replacement guarantees.
- **Managed MCP task lifecycle:** the MCP server now exposes Rust-authorized
  \`icarus_task_transition\`. A task started through MCP previously remained in \`created\`
  with no agent-accessible path to \`executing\`, causing every managed write to be correctly
  denied. Installed agent instructions now specify the required legal progression before writes.
- **MCP graph-build regression coverage:** the protocol smoke suite now performs a real graph
  build and status request through MCP, proving a graph parser failure is returned as a tool
  result rather than silently closing the JSON-RPC transport.
- **Windows cold-release verification:** checksum sidecars are now downloaded to disk and parsed
  as raw text, avoiding a PowerShell HTTP-content representation mismatch while still proving the
  exact downloaded Windows binary against its single expected SHA-256 record.

### Added
- **Memory-first agent setup:** installed skills and project instructions now explicitly treat
  ICARUS as a persistent, local-first agent memory filesystem. They document fact, decision,
  instruction, event, and short-lived task tags; clarify that save/recall needs no LLM or
  embedding provider; and retain the governed harness only for high-risk work.
- **Mandatory agent-session bootstrap:** project instruction installers now require every new
  agent session to initialize a missing repository harness through the new native-backed
  `icarus_harness_init` MCP tool before search, planning, or edits. The rule is idempotent,
  blocks on initialization failure, then requires graph/context use for coding work.
- **Packaged graph-builder gate:** every compiled CLI artifact now builds and queries a
  JavaScript, TypeScript, and Rust fixture before release publication. This prevents a missing
  Tree-sitter WASM grammar from reaching macOS users as a runtime-only graph-build failure.
- **Provenance-bound learning capture:** a sealed task can now produce a receipt-derived memory
  candidate. A coding agent must explicitly review and approve a concise structured draft before
  ICARUS stores it in the local AMR shard with immutable task/capture provenance tags and an
  audit-chain receipt.
- **Release provenance attestations:** each published CLI platform binary is now accompanied by
  a GitHub/Sigstore build-provenance attestation bound to its exact digest, public source commit,
  and release workflow. Consumers can independently inspect it with
  `gh attestation verify <binary> -R singulancelabs/ICARUS`; this is intentionally additive to the
  published SHA-256 sidecar, not a claim that offline signature verification is complete.
- **Signed SPDX SBOMs:** every published CLI platform binary now has a platform-named SPDX JSON
  release asset and a GitHub/Sigstore SBOM attestation bound to that binary. Consumers can verify
  the SBOM predicate with `gh attestation verify <binary> -R singulancelabs/ICARUS --predicate-type
  https://spdx.dev/Document/v2.3`.
- **Update checksum enforcement:** `/update` now fetches the release `.sha256` sidecar and refuses
  a missing, ambiguous, wrong-platform, or mismatched digest before executing or atomically
  replacing the current binary.
- **Rollback-safe first install/update:** the `install.sh` binary path now retains one
  last-known-good executable, restores it after an interrupted handoff, and restores it
  immediately if the final candidate move fails. This is verified in an isolated temporary
  ICARUS home; it never operates on a developer's real installation during tests.
- **Rust atomic-snapshot interruption regression:** a feature-gated child-process test now exits
  after the snapshot candidate is fsync'd and atomically renamed, before directory fsync returns.
  The parent proves the post-interruption snapshot remains complete JSON and can be safely
  rewritten. This is process-crash coverage, not a claim to emulate physical power loss.
- **Managed-agent conformance process:** public native-addon CI now launches a disposable fake
  Claude-compatible process through the real CLI, Rust task lifecycle, documented pre/post hooks,
  path authorization, scope reconciliation, and verification handoff. It is evidence for the
  compatibility path only, not a certification claim for Claude or Codex.
- **Independent binary and MCP acceptance gates:** normal public CI now builds the Rust addon
  and drives the real MCP stdio process through local evidence ingest, structured memory save,
  lexical recall, and get-by-ID against a disposable shard with no network or credentials. A
  separate macOS/Linux job compiles the Bun executable outside the release workflow, then proves
  that the resulting binary can open its embedded native shard, save a memory, and recall it.
- **Artifact-evidence containment:** Rust now validates artifact criteria through the managed
  workspace containment check before probing existence. An in-repository symlink to a path
  outside the checkout cannot create a criterion receipt or be used as sealing evidence.
- **NUL-delimited Git scope proofs:** Rust now derives changed-path lists for checkpoints,
  current-workspace reconciliation, and sealing from `git status --porcelain=v1 -z`, including
  both sides of renames/copies. A forbidden source cannot be hidden by renaming it to an allowed
  destination, and whitespace/newline filenames are never reinterpreted by line parsing.
- **Rust-owned current-workspace scope reconciliation:** managed runs now snapshot only the
  hashes of pre-existing dirty/untracked Git entries at launch, then compare the post-run delta
  in Rust. Existing user work remains untouched; a newly changed out-of-contract path is
  durably recorded and blocks lifecycle advancement before verification or sealing. The Node
  CLI only displays the native result. Non-Git current workspaces explicitly record that this
  scope proof is unavailable and remain compatibility-only.
- **Rust-owned managed-run wall-time budgets:** a task contract may set
  `budgets.wall_time_minutes` (1–1,440). Rust validates and fixes the deadline in the prepared
  execution; the launcher only terminates the child at that deadline, records the lifecycle
  boundary, and blocks the task with a durable checkpoint. An expired deadline also rejects a
  new adapter start or verification handoff, so Node cannot extend it.
- **Managed Claude completion gate:** an executing managed task must explicitly hand off to
  Rust-owned verification before Claude's documented `Stop` hook can end the session. The
  handoff is audited and does not claim successful verification or permit sealing; current
  ICARUS receipts remain required.
- **Claude managed-run evidence hooks:** task-scoped Claude settings now capture completed
  `Edit`/`Write` calls (`PostToolUse`) and stop requests (`Stop`) in ICARUS's Rust-owned,
  tamper-evident audit chain. Pre-action authorization remains the only blocking hook; post and
  stop receipts are deliberately observational and do not falsely claim verification, sealing,
  or full command interception.
- **Python binding** (`mneme-python`, pyo3 + maturin, `abi3-py38` — one wheel across Python
  3.8-3.13+). Same engine and on-disk format the Node binding wraps, not a reimplementation:
  open, insert (plain and layered), vector recall (plain and layer-filtered), native BM25,
  typed graph edges/traversal, lifecycle (delete, flush, live_count). Verified with the SAME
  corpus and query as the Node binding's own test — both bindings produced the identical BM25
  score (0.9145), proving they share one scoring implementation rather than two that could
  drift. 12 pytest tests, all passing, run from a real built wheel (`maturin develop --release`),
  not mocked. `extension-module` is deliberately NOT a default Cargo feature — adding it broke
  `cargo test --workspace` for the whole repo when first tried; maturin supplies it at build
  time instead, so plain cargo commands keep working across the workspace.
- **`mneme-bm25`**: the BM25 scoring module extracted into its own crate, shared by both
  bindings. Written once as a copy inside `mneme-node`, immediately duplicated into
  `mneme-python` — recognized as the same drift risk documented elsewhere for this codebase
  (independently-maintained copies of one rule), and extracted before it could diverge.
- **LangChain and LlamaIndex integrations** (`mneme_integrations`, optional extras
  `mneme-python[langchain]` / `[llamaindex]`, lazy-imported). `MnemeRetriever` implements
  LangChain's `BaseRetriever`; `MnemeVectorStore` implements LlamaIndex's
  `BasePydanticVectorStore` (`add`/`query`/`delete`). Both tested against the real framework
  classes with a real store, not mocks — verified `retriever.invoke()` and
  `vector_store.query()` end to end, including delete. Known limitation stated in the
  LlamaIndex adapter's own docs: `delete(ref_doc_id)` resolves through an in-memory id map that
  is not persisted across a process restart; deleting by the engine's own slot id always works.
- **Native BM25 lexical search** (`MnemeStore.bm25Search(query, topK)`). The engine previously had
  vector recall, graph edges and temporal operations but no lexical search of any kind. Real
  document-frequency/IDF statistics (standard non-negative Robertson/Sparck-Jones variant),
  language-neutral Unicode tokenization (no stemming, no stopword list — those are per-language
  and exactly the brittle logic this engine avoids elsewhere), 9 unit tests covering ranking
  correctness, length normalization, and query-term deduplication. Corpus-wide scan per call
  (same cost shape as this engine's existing JS-side lexical lanes); a persistent postings index
  for large corpora is a natural follow-up, not part of this change. Known limitation: `Hit` does
  not yet surface a record's layer, so results are not layer-filterable — stated in the method's
  doc comment rather than silently assumed away.
- **Docs for open-source use**: `CONTRIBUTING.md`, `SECURITY.md`, `docs/API.md` (full Node
  API reference generated from `index.d.ts`), `examples/quickstart.mjs`, this changelog.

### Fixed
- **Packaged graph runtime:** Bun-compiled CLIs now embed and route the core
  `web-tree-sitter` runtime WASM as well as language grammars, preventing installed binaries
  from resolving a nonexistent CI build path when graph indexing starts.
- **Release checksum sidecars:** corrected the portable checksum writer to terminate each
  sidecar entry with a real newline, so strict Linux/Windows cold-download verification and
  `/update` accept the exact platform asset binding.
- **Windows release checksum:** the cross-platform artifact job now hashes with Node's built-in
  crypto instead of macOS/Linux-only `shasum`, so the Windows binary can reach publication.
- `crate/Cargo.toml` `repository` pointed at the private monorepo; now points at this
  repository.

## 2026-08-05 — bi-temporal graph layer + layered recall

### Added
- `crate/mseg/src/graph.rs` — typed adjacency and 2-hop traversal held in-slot.
- `insertLayered(text, vector, validFrom, layer)` and `recallLayer(query, topK, layer)` —
  one shard holds memory / evidence / cognitive layers, queried separately (`-1` = all).
- `traverseTyped`, `asOf`, `insertAt`, `update` — typed graph walk and bi-temporal
  point-in-time recall (transaction time vs valid time).
- `crate/mseg/src/bin/bench_graph.rs`, `bench_real.rs` — graph + real-embedding benches.
- `crate/mseg/tests/memory_engine_probe.rs` — engine probe suite.

## 2026-07-04 — P8 production hardening

### Added
- Native id→slot index (~24 B/record in Rust) — `findById` is O(1) with no JS-side Map.
- `rewriteText(slotId, text)` — in-place record-text mutation for metadata-only updates
  (tags, recall counters, supersession) without touching vector/edges/temporal stamps.
- `recordsPage(fromSlot, limit)` — streaming scan, O(page) JS heap instead of O(shard).

### Changed
- Removes the JS-heap scale wall: 1M memories seeded at ~100k/s with RSS flat ~190 MB.

## 2026-07-03 — npm packaging

### Changed
- npm package renamed `mneme-node` → **`singulance-amr`**, multi-platform prebuilt binaries
  via the release workflow (`npm install singulance-amr`, zero toolchain, Node ≥ 18).
- `index.d.ts` + README shipped in the package.

### Fixed
- CI: install the `g++` aarch64-linux cross-compiler (usearch is C++).

## 2026-07-02 — format rename

### Changed
- On-disk format renamed `.mseg` → **`.amr`** (magic `MNEME` → `AMR`). Layout unchanged.

### Fixed
- Async indexer deadlock on capacity growth; steady-state soak now passes.
