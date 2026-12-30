# Benchmark methodology

Every number in the README and `THESIS.md` traces to a run recorded in
[`bench/RESULTS.md`](./bench/RESULTS.md), append-only, each line stamped with the git SHA that
produced it. This file explains *how* those numbers were produced, so a claim can be checked
rather than trusted.

## The one rule: real embeddings, never synthetic vectors

Every benchmark corpus is real `bge-m3` embeddings of real text (the LongMemEval dataset for the
10k-scale runs). Random/synthetic vectors are never used for a performance number in this repo —
they have no cluster structure, so an ANN index (HNSW, PQ, IVF, anything) behaves nothing like it
does on real data. A benchmark on random vectors is not evidence of anything; it's a number that
happens to exist.

## Scale-test corpora are real-base + deterministic perturbation, not synthetic

The 1M-vector latency numbers (P3-5, `bench_1m.rs`) fan a real 10k `bge-m3` base out to 1M by
seeded, deterministic small-noise perturbation + renormalization of the real vectors — not random
vectors. This is valid for *latency* (HNSW/PQ traversal cost depends on graph/codebook size and
real-ish cluster structure, not on every vector being a unique real memory) but NOT valid for
*recall quality* — quality numbers are measured separately on the 100%-real 10k corpus
(`bench/quality_vs_qdrant.py`), never on the perturbed 1M set. Every entry in `RESULTS.md` says
which kind of number it is.

## Comparison baseline

Qdrant 1.18.2, REST API, int8 scalar quantization (Qdrant's own recommended production config —
comparing against Qdrant's *worst* config would be a rigged comparison). Same real embeddings
inserted into both systems, same queries, same machine, same run.

## Reproduce it yourself

```bash
cd crate
bash ../bench/run_p1.sh
```

This reproduces the headline number, mneme vs Qdrant, on your own machine. Nothing in `bench/`
requires network access beyond the initial embedding fetch (the corpus is cached after the first
run) — reproduce the exact numbers on your own hardware, not just ours.

## What's measured vs what's asserted

| Claim | Measured how | Where |
|---|---|---|
| 13x faster than Qdrant REST | `mseg_scan_p50_ms` vs `qdrant_rest_p50_ms`, real 10k bge-m3 | RESULTS.md P1 |
| 1.33ms recall@10 @ 1M | HNSW p50, real-base perturbed 1M | RESULTS.md P3-5 |
| recall quality parity (1.00) | recall@5 vs exact float32 ground truth, 100% real 10k | RESULTS.md P6 |
| 32x PQ compression, near-zero quality loss | PQ M=128/K=256, ADC scan + exact rescore top-100 | RESULTS.md P4 |
| PQ vs HNSW scale-dependent tradeoff (PQ wins small/medium, loses large) | Direct A/B, same corpus/queries, both paths | see PQ section below |

## The PQ-vs-HNSW tradeoff, honestly

This is the one number in this repo that does NOT resolve to "ours is better" — it's a genuine
tradeoff, measured at two scales with the *same* harness (`mseg/src/bin/pq_bench.rs`):

| scale | HNSW build | PQ build | HNSW query (recall=1.0) | PQ query (recall=1.0) |
|---|---|---|---|---|
| 10k | ~4s | 7.2s | 2.76ms | **1.71ms — PQ wins both** |
| 100k | 341.5s | **54.2s (6.3x faster)** | 4.44ms | 13.58ms — HNSW wins query |

PQ scans every code at O(n) with a cheap per-item cost; HNSW's near-O(log n) traversal wins on
query latency once the shard grows. Neither is "the right default" — `recall_pq()` is opt-in for
exactly this reason. See `crate/mneme-node/mcp-serve.js`'s `icarus_train_pq` tool description for
the same tradeoff surfaced to an agent calling it directly.

## A regression we shipped, then reverted, on purpose

Early in this repo's history, HNSW index *build* time was parallelized by default (rayon
concurrent insertion) for a real ~6x build-speed win at 10k. Re-measured at 100k/1M before trusting
it further: query latency regressed 34%-100% at those scales (concurrent insertion changes the
graph's shape in a way that degrades search-time navigability — recall stayed correct, latency
didn't). Reverted to opt-in-only (`MNEME_BUILD_PARALLEL=1`). Documented here because "we measured a
regression and reverted it" is the kind of thing benchmark claims should survive, not hide.

## F11: what signing and encryption cost, and how the parsers behave

> Partly superseded: the results and the crash list below are the first F11 run at `c464d20`. The section "F11 re-run after the fixes" at the end of this file is current where the two differ.

Reproduce the timings with `bash bench/run_f11.sh` (prints the machine first, then one JSON line,
and writes it to `bench/f11-result.json`). The fuzzers run as ordinary tests:
`cargo test --release -p icarus-ledger --lib fuzz_`, `-p mseg --test fuzz_shard_files`,
`-p mpq --test fuzz_format`, `-p mnsw-index --test fuzz_format`. `ICARUS_FUZZ_ITERATIONS=n`
multiplies the counts. Every run is seeded, so a repeat tries the same inputs.

### Machine and baseline

- Machine: AMD EPYC 9355P (8 vCPU visible, one thread per core), 31 GB RAM, Linux 7.0.0-48-generic
  x86_64, overlay file system (`fdatasync` latency varies between runs, see below), rustc 1.101.0,
  Node v22.23.5.
- Code: the F11 working tree, on top of `ca3afa6` (the parent of the commit that adds this section), release
  profile (LTO thin, one codegen unit), run with `cargo run --release -p icarus-ledger --example f11_bench`.
- Baseline ("plain"): the plain engine path, `mseg::Shard`, which has no signature ledger, no audit
  log and no encryption. It runs in the same process, on the same machine and the same vectors, in the
  same run. It is not commit `32a2137`.
- Measured: `icarus_ledger::SignedShard` (the path every ICARUS 0.2 write takes): each insert is signed
  (ML-DSA-65), logged with an fsync, audited and written encrypted. The napi layer is not included.
- Vectors: seeded and clustered, 64 centres on the unit sphere with noise, normalised. They are NOT
  real embeddings: the bge-m3 corpus (`bench/data/corpus_f32.bin`) is not on this machine and no
  embedding key is set, so the real-corpus numbers were not measured. Compare ratios inside one run;
  do not read the recall milliseconds as a claim about real memory data.
- Load: the other coder's builds shared this machine during run A (load average about 10). Runs B and
  C were quieter (load 7.5 to 3 and 3 to 5). Both the load and the disk's fsync latency are in each run's
  record below.

### Timings: 10,000 records, 1024 dimensions, top-10, 200 queries, 3 rounds

| Target (from SPEC.md) | Run A (loaded) | Run B (quiet) | Run C (quiet) | Verdict |
|---|---|---|---|---|
| insert p95 with signing and encryption <= 15 ms | 62.46 ms | 14.33 ms | 12.96 ms | MET in B and C; MISSED in A |
| recall p50 <= 1.20 x unencrypted | 0.998 | 1.028 | 0.920 | MET in all three |
| open <= 2 s, excluding passphrase derivation | 710 ms | 238 ms | 223 ms | MET in all three |

Raw figures (ms):

| Run | Path | insert p50 | insert p95 | insert max | recall p50 | recall p95 | open p50 |
|---|---|---|---|---|---|---|---|
| A | plain | 0.003 | 0.010 | 84.7 | 7.06 | 66.1 | 0.2 |
| A | signed + encrypted | 12.72 | 62.46 | 1055 | 7.05 | 21.75 | 710.5 |
| B | plain | 0.003 | 0.012 | 13.2 | 5.67 | 9.47 | 0.2 |
| B | signed + encrypted | 5.67 | 14.33 | 405 | 5.82 | 7.76 | 238.3 |
| C | plain | 0.003 | 0.012 | 60.1 | 5.75 | 7.78 | 0.2 |
| C | signed + encrypted | 5.17 | 12.96 | 674 | 5.29 | 6.24 | 223.0 |

- Passphrase derivation (Argon2id, `Vault::open` with a passphrase), timed on its own: 253 ms in run A,
  151 ms in B and 131 ms in C. It is not in the open figures.
- Every signed store passed `verify_all` after the timed inserts.
- The plain insert does not fsync, so its insert times are not a cost comparison; they show the cost
  of the durability commit point. The recall p50 ratio is the comparison that matters.

What one signed write is made of, measured in each run on its own (p50): ML-DSA-65 sign 0.76 to 0.85 ms,
verify 0.13 to 0.14 ms, one `fdatasync` of a write-log-sized append 8.9 ms in the loaded diagnostic,
4.2 ms in run B, 1.1 ms in run C (p95 3.3 to 9.7 ms). The insert is bound by that one fsync: it is the
commit point, and it stays.

Where the insert tail comes from (3,000-record diagnostic, loaded): inserts over 30 ms recur every 64
commits, which is the checkpoint (segment flush and write-log reset), at 30 to 375 ms, and grow with the
store. The other slow inserts are fsync outliers. Reducing the checkpoint cost needs an incremental
flush of the sealed segment (only the chunks that changed). That is an engine change and was not made
in F11. Run A's miss is therefore the disk and the checkpoint, not the signature: the signature costs
under 1 ms.

### Fuzzing: seeded mutation, release build

A mutation is one to four edits: a bit flip, a byte change, an extreme value (0, 1, 0x7f, 0xff, 0xffff,
0x7fffffff, 0x80000000, 0xffffffff, u64::MAX) written over a length-sized field, a cut, an extension, a
removal or a repeated range. A failure is a panic, a hang (over 2 s for one input) or a process crash;
the failing input is saved to the temp folder. "Accepted" is an input the parser took without an error.
It is not a safety result: tampering that an open accepts is reported by `verify`, and the byte-flip
tests of F3 and F4 cover that.

| Parser (on-disk or network input) | Where | Iterations | Accepted | Result |
|---|---|---|---|---|
| Ledger frames and records (`shard.ledger`) | `icarus-ledger/src/fuzz.rs` | 60,000 | 59,938 | no panic, no hang |
| Audit log frames and entries (`audit.log`) | same | 60,000 | 59,921 | no panic, no hang |
| Write-log header, sealed (`shard.wal`) | same | 60,000 | 6,104 | no panic, no hang |
| Write-log header, plain | same | 60,000 | 0 | no panic, no hang |
| Audit checkpoints file (`audit.checkpoints`) | same | 60,000 | 1,910 | no panic, no hang |
| Checkpoint message | same | 60,000 | 8,538 | no panic, no hang |
| Anchor JSON | same | 60,000 | 4,901 | no panic, no hang |
| Record message (ledger entry body) | same | 60,000 | 9,182 | no panic, no hang |
| Encrypted store, all 12 files one at a time (`shard.ledger`, `shard.wal`, `audit.log`, `audit.checkpoints`, four `sealed/` chunks and index, `vault.json`, the anchor, `vault.lock`) | same, opened and read after each mutation | 120 per file, 1,440 in all | 4 to 120 per file | no panic, no hang |
| Plain shard `shard.amr` (header and slots) | `mseg/tests/fuzz_shard_files.rs` | 3,000 | 2,937 | no panic, no hang |
| Plain shard `shard.vec` (vectors) | same | 3,000 | 2,960 | no panic, no hang (after the fix below) |
| Plain shard `shard.txt` (variable text region) | same | 3,000 | 3,000 | no panic, no hang |
| Plain shard `shard.edg` (edges) | same | 3,000 | 3,000 | no panic, no hang |
| `.mpq` codebook (header and centroids) | `mpq/tests/fuzz_format.rs` | 150,000 | 51,782 | no panic, no hang |
| `.mnsw` saved index, raw mutations (framed) | `mnsw-index/tests/fuzz_format.rs` | 40,000 | 1,577 | no panic, no hang (after the fix below) |
| `.mnsw` usearch payload behind a correct digest | same, ignored by default | planned 20,000 | - | SIGSEGV in search (residual, below) |
| Vault file `vault.json` | store-level, above | 120 | 7 | no panic, no hang |

Not fuzzed in this pass: the encrypted backup (`restore_backup`), the server's request and token
parsing (`server.js`, `server-tokens.js`), the `.edg` and `.vec` files of an encrypted store beyond
the store-level pass, `mneme-probe` and the Harness files. These are named in the handoff as open.

### Crashes and findings, and what was done

1. `.mnsw` loader, raw mutation: usearch segfaulted (SIGSEGV) on a damaged saved index. Fixed: the
   file now has a frame (magic `MNSWIDX1`, dimension, payload length, SHA-384 of the payload), checked
   before usearch sees a byte. Regression test: `a_damaged_or_foreign_saved_index_is_refused_before_usearch_reads_it`.
2. `.mnsw` crafted graph with a correct digest: usearch loads it and then segfaults in `search`
   (reproduce: `cargo test --release -p mnsw-index --test fuzz_format -- --ignored`, with the saved input
   from the fuzzer). NOT FIXED in usearch. Mitigated: a plain store no longer loads its saved graph (it is
   rebuilt from the records; this costs open speed on legacy plain stores only), and a sealed store reads
   its graph from AEAD-authenticated chunks. Residual: whoever holds the store key can craft a graph and
   crash the process (denial of service; the key holder can already read everything). The test that
   finds it is ignored by default.
3. Plain shard `shard.vec`, damaged vector: a NaN score made a comparison that was not a total order, and
   Rust's sort panicked in recall. Fixed: the ranking uses `total_cmp` and leaves out a score that is not
   finite, so a NaN never ranks first. Regression test: `a_nan_score_neither_panics_the_ranking_nor_ranks_first`.
4. Server, slot past the end: answered 500. Fixed: the worker maps "no such slot" to 404 `slot_not_found`.
   No automated regression test for this mapping yet (the engine suite's server tests do not cover it).
5. `recall_with_hops`: expanded from a deleted slot, whose `adjacency[0]` is the free-list link, and so
   walked the free list. Fixed: a deleted slot is not expanded. Test: `a_deleted_slot_does_not_lead_the_hop_walk`
   (a guard; the rerank already hid the deleted record, so this test does not show the old walk).
6. Minor findings from QA, fixed with tests: the CLI took a `.icarus` folder above the working folder over
   an explicit `ICARUS_HOME` (`findRepoIcarusDataRoot` now returns nothing when a home is set); `migrate --help`
   ran a migration (it prints the usage now); a model refusal was saved as a skill (a skill must now have
   frontmatter with a kebab-case name and a description, and a body); an empty or zeroed anchor file read as
   "no anchor" (it is now a damaged anchor: writes refuse until `icarus anchor accept`). That last change
   reverses an assertion in `icarus-ledger/tests/store.rs` that asserted the old behaviour, so the test now
   asserts the new one. SECURITY.md now says the 0.1.x `audit.jsonl` is not removed by the migration.

### Test totals

- `cargo test --workspace --release`: 242 passed, 0 failed, 2 ignored (the crafted-graph fuzzer, and the
  replay helper that reproduces it).
- `cargo clippy --workspace --all-targets -- -D warnings`: clean. `cargo fmt --all -- --check`: clean.
- `npm test` in `crate/mneme-node`: 181 of 181. `npm run test:engine`: 27 of 27.

### Not proven

- Real embeddings, the real corpus, and the recall quality of the signed path (the vectors are synthetic).
- macOS, Windows and ARM64 timings: only Linux x64 was measured.
- The insert p95 target is met only while the disk's fsync is fast: run A missed, in the period when the loaded diagnostic measured an fdatasync p50 of 8.9 ms.
  A sound fix (incremental checkpoints, or batching the commit of many records) is an engine change,
  not made here.
- Power loss and the real behaviour of `fdatasync` on the user's disk.
- Memory limits: no allocator instrumentation was used. Huge allocations are not measured; a
  length field that asks for a huge buffer would show up as a hang or a crash, and none was seen.
- Crafted `.mnsw` graphs (residual, above) and any parser not in the table.
- `cargo-fuzz`: no nightly toolchain is in the build toolchain, so the fuzzers are seeded mutation tests.

## F11 re-run after the fixes

Machine: Apple M5 Max Mac (`#amars-macbook-pro-3`), Darwin 27.0.0 arm64, rustc 1.100.1, Node v24.22.1. The machine line printed by `run_f11.sh` reads `commit: c464d20` because the fix commits were made after the runs; the tree measured is `90aa4ef`. macOS has no `/proc/loadavg`, so load is not recorded. Other work ran on the same Mac during the runs; this clone had no other build.

Commits: `be21e34` (saved index holds vectors and rebuilds the graph), `11a7914` (backup and probe fuzz), `0dde873` (server limiter, server parser fuzz, 404 test, macOS server tests), `90aa4ef` (clippy: `is_multiple_of` in `mseg/src/pq.rs`).

### What changed and what the tests showed

- **Saved index (`.mnsw`), the SIGSEGV.** The file now holds the slot vectors (one entry per slot: id and f32 values) in a `MNSWIDX2` frame with an entry count and a SHA-384 of the body. `load_from_buffer` checks the frame, every whole entry, finite values and that each slot appears once, then rebuilds the graph with `add`. usearch never reads bytes from a file. `fuzz_mnsw_usearch_payload` is no longer ignored: `[fuzz] mnsw payload behind a correct frame: 20000 iterations, 5828 accepted`, no panic, no hang. A file in the old `MNSWIDX1` format is refused.
- **Encrypted backup.** `fuzz_encrypted_backup_file`, 20,000 seeded mutations: `[fuzz] encrypted backup: 20000 iterations, 607 accepted, no panic, no hang`. The test asserts that every accepted mutation is byte-identical to the backup that was made; no changed byte was accepted.
- **Probe segment reader (`mneme-probe`).** `fuzz_probe_segment_reader`, 20,000 seeded mutations: `[fuzz] probe segment reader: 20000 iterations, 6141 accepted, no panic, no hang`.
- **Server request and token parsing.** Seeded fuzz in `tests/unit/server-parsers-fuzz.test.mjs`, unit run:
  - `[fuzz] server anchor body: 20000 iterations, 3230 accepted, 16770 refused, no fault`
  - `[fuzz] server request body: 20000 iterations, 3456 accepted, 16544 refused, no fault`
  - `[fuzz] server bearer token: 20000 iterations, 886 accepted, 19114 refused, no fault`
  - `[fuzz] server token file: 3000 iterations, 189 accepted, 2811 refused, no fault`
  No parser fault was found, so nothing needed fixing in these four.
- **Refused tokens (`crate/mneme-node/server.js`).** Ten refused tokens from an address no longer lock out `/health` or a valid token from that address. The eleventh refused token gets `429` with `Retry-After: 60`. The test `bad requests are refused, and repeated refused tokens are rate limited` now asserts `/health` 200, a valid `audit-verify` 200 and a valid `verify-memory` 200 after the lock point. Replaces the old assertion that a valid token was refused in that state.
- **Slot past the end.** `a slot past the end of the store answers 404`: slot 999 and slot 0xffffffff answer `404 slot_not_found`; slot 1 still answers 200. This test is new.
- **macOS.** The engine server tests no longer bind `127.0.0.2`, `127.0.0.3` or `127.0.0.9`. Each test that counts refused tokens starts a server of its own, so the counts do not depend on other loopback addresses.

### Test and check output

- `cargo test --workspace --release` (before the final formatting and `pq.rs` commits): `259 passed, 0 failed, 1 ignored` (the replay helper `replay_saved_index`). The final run on `90aa4ef` (`WS_EXIT 0`): `260 passed, 0 failed, 1 ignored`, the ignored one being the replay helper.
- `cargo clippy --workspace --all-targets -- -D warnings`: exit 0 (clean on rustc 1.100.1). It had flagged `mseg/src/pq.rs:20`, unchanged baseline code, before the one-line `is_multiple_of` change.
- `cargo fmt --all -- --check`: exit 0.
- `npm run build` (napi, release): exit 0.
- `npm test`: `ℹ tests 187`, `ℹ pass 187`, `ℹ fail 0`.
- `npm run test:engine`: `ℹ tests 28`, `ℹ pass 28`, `ℹ fail 0`.
- `npm run test:smoke`: `ℹ tests 18`, `ℹ pass 18`, `ℹ fail 0`.

### Benchmark (`bash bench/run_f11.sh`, two runs)

| SPEC target | Run 1 | Run 2 | Verdict |
|---|---:|---:|---|
| insert p95 with signing and encryption <= 15 ms | 8.143 ms | 8.135 ms | met in both |
| recall p50 <= 1.20 x plain | 1.0514 | 1.0004 | met in both |
| open <= 2 s, excluding passphrase derivation | 99.5 ms | 99.2 ms | met, but the open does not load the graph (below) |

Raw lines:

```
{"records":10000,"dim":1024,"queries":200,"rounds":3,"top_k":10,"plain":{"insert_ms_p50":0.005,"insert_ms_p95":0.009,"insert_ms_max":3.036,"recall_ms_p50":6.9575,"recall_ms_p95":7.5125,"recall_samples":600,"open_ms_p50":0.1,"open_samples":3},"signed_encrypted":{"insert_ms_p50":6.822,"insert_ms_p95":8.143,"insert_ms_max":255.699,"recall_ms_p50":7.3148,"recall_ms_p95":7.4773,"recall_samples":600,"open_ms_p50":99.5,"open_samples":3},"signed_encrypted_verify_all_ok":true,"passphrase_derivation_ms":100.6,"passphrase_store_open_ms_p50":92.6,"recall_p50_ratio":1.0514,"insert_p95_ms":8.143}
{"records":10000,"dim":1024,"queries":200,"rounds":3,"top_k":10,"plain":{"insert_ms_p50":0.005,"insert_ms_p95":0.009,"insert_ms_max":2.697,"recall_ms_p50":7.3203,"recall_ms_p95":7.5682,"recall_samples":600,"open_ms_p50":0.2,"open_samples":3},"signed_encrypted":{"insert_ms_p50":6.747,"insert_ms_p95":8.135,"insert_ms_max":255.419,"recall_ms_p50":7.3230,"recall_ms_p95":7.6081,"recall_samples":600,"open_ms_p50":99.2,"open_samples":3},"signed_encrypted_verify_all_ok":true,"passphrase_derivation_ms":104.6,"passphrase_store_open_ms_p50":92.8,"recall_p50_ratio":1.0004,"insert_p95_ms":8.135}
[f11] components: {"ml_dsa_sign_ms_p50":0.515,"ml_dsa_verify_ms_p50":0.097,"fdatasync_ms_p50":3.859,"fdatasync_ms_p95":4.225}
[f11] signed inserts over 30 ms (index:ms): 155 (run 1), 157 (run 2)
```

Re-run on `19e6766` (the code of `90aa4ef`; the machine line of `run_f11.sh` prints `commit: 19e6766`),
two runs made for this check:

| SPEC target | Run A | Run B | Verdict |
|---|---:|---:|---|
| insert p95 with signing and encryption <= 15 ms | 8.059 ms | 8.106 ms | met in both |
| recall p50 <= 1.20 x plain | 1.0396 | 0.9889 | met in both |
| open <= 2 s, excluding passphrase derivation | 98.5 ms | 99.0 ms | met (store open; the graph is not loaded) |

Raw lines (`signed_encrypted_verify_all_ok` true in both):

```
{"records":10000,"dim":1024,"queries":200,"rounds":3,"top_k":10,"plain":{"insert_ms_p50":0.005,"insert_ms_p95":0.008,"insert_ms_max":3.086,"recall_ms_p50":6.8126,"recall_ms_p95":7.4425,"recall_samples":600,"open_ms_p50":0.2,"open_samples":3},"signed_encrypted":{"insert_ms_p50":6.262,"insert_ms_p95":8.059,"insert_ms_max":258.120,"recall_ms_p50":7.0825,"recall_ms_p95":7.7855,"recall_samples":600,"open_ms_p50":98.5,"open_samples":3},"signed_encrypted_verify_all_ok":true,"passphrase_derivation_ms":106.0,"passphrase_store_open_ms_p50":93.2,"recall_p50_ratio":1.0396,"insert_p95_ms":8.059}
{"records":10000,"dim":1024,"queries":200,"rounds":3,"top_k":10,"plain":{"insert_ms_p50":0.005,"insert_ms_p95":0.009,"insert_ms_max":2.625,"recall_ms_p50":7.3581,"recall_ms_p95":7.5489,"recall_samples":600,"open_ms_p50":0.2,"open_samples":3},"signed_encrypted":{"insert_ms_p50":6.458,"insert_ms_p95":8.106,"insert_ms_max":258.661,"recall_ms_p50":7.2762,"recall_ms_p95":7.4313,"recall_samples":600,"open_ms_p50":99.0,"open_samples":3},"signed_encrypted_verify_all_ok":true,"passphrase_derivation_ms":104.6,"passphrase_store_open_ms_p50":93.0,"recall_p50_ratio":0.9889,"insert_p95_ms":8.106}
```

The slow inserts are the checkpoints (records 1024, 2048, and so on, at 249 to 255 ms); the p95 is set by the fsync-bound commits. A loaded run was not repeated, so the 62.46 ms loaded miss of the first run is not re-measured here.

### Cost of the new loader (not in the benchmark above)

The benchmark's reopen calls `SignedShard::open` and does not call `enable_hnsw`, so its open time does not include the graph. `examples/f11_rebuild_cost.rs` was a temporary measurement and is not committed. On 10,000 vectors of 1024 dimensions, this Mac, release build:

| Vectors | Graph build (add) | `save_to_buffer` | `load_from_buffer` (validate and rebuild) |
|---|---:|---:|---:|
| 64 clusters, noise 0.15, normalised (the benchmark's kind) | 13.49 s | not timed | 13.48 s |
| uniform random in [-1, 1] | 53.47 s | 41.0 ms, 41 MB | 53.54 s |

A store whose graph is enabled pays this at the first `enable_hnsw`, not at open. The spec target "open at most 2 s" is met for the store open (99 ms), not for an open that also enables the graph. This is the price of not handing file bytes to usearch; see SECURITY.md.

### Still not proven or not done

- Real embeddings, the real bge-m3 corpus and the recall quality of the signed path: the vectors are synthetic.
- Linux x64 and Windows timings after the change; only this Mac was measured.
- Graph rebuild when the graph is enabled: 13.5 s (clustered) to 53.5 s (uniform random) at 10,000 x 1024 (above). Options not taken: parallel rebuild (changes the graph shape and the latency, as recorded in this file for parallel build), a smaller `efc` (costs recall), or a verified usearch format (none exists).
- Fuzzing of the Harness files (`icarus-harness`), and of the `.edg` and `.vec` files of an encrypted store beyond the store-level pass: not done in this pass.
- The replay helper `replay_saved_index` stays ignored; it is a debugging aid.

## F11 background graph build (30 December, current)

This section is current. It replaces "Graph rebuild when the graph is enabled" and the "Not fuzzed" list above, where they differ.

Machine: Apple M5 Max Mac (`#amars-macbook-pro-3`), Darwin 27.0.0 arm64, rustc 1.100.1, Node v24.22.1. Code: `01c6203` plus `d57ed53` (the graph change, the new tests and the fuzzers); this section is added in `6b7d0dc`. Vectors: the same seeded clustered vectors as above (synthetic, not real embeddings). Command: `bash bench/run_f11.sh` (quiet), and `F11_BUSY=4 bash bench/run_f11.sh` (loaded: four busy threads spin during the signed inserts).

### What changed

`enable_hnsw` copies the live vectors and returns; the graph is built in a background thread. Until the build is complete, recall is an exact scan of the live records, which gives the same answers as the graph; then it uses the graph. A saved `.mnsw` is written only when the graph is complete and is not loaded at open. Writes made during the build are queued behind it in order. A flush during the build writes no graph and does not wait. Closing the store stops a build that is running after the add in hand.

### Timings: 10,000 records, 1024 dimensions, signed and encrypted, key file (passphrase derivation excluded)

| Measure | Quiet | Loaded (4 busy threads) | Target | Verdict |
|---|---:|---:|---|---|
| Store open, graph not enabled (p50) | 103.3 ms | 102.7 ms | - | - |
| Open with the graph enabled, to the return of `enable_hnsw` (p50 / max) | 108.8 / 113.6 ms | 108.1 / 112.8 ms | open <= 2 s | MET |
| `enable_hnsw` return alone | 12.5 ms | 7.6 ms | - | - |
| Graph complete, measured from open (p50) | 52.8 s | 52.7 s | none (recall is exact until then) | - |
| Signed insert p50 / p95 | 8.96 / 11.59 ms | 5.93 / 7.03 ms | p95 <= 15 ms | MET in both |
| Recall p50 ratio, signed / plain | 1.0087 | 0.9970 | <= 1.20 | MET in both |
| `verify_all` after the timed inserts | ok | ok | - | - |

Raw JSON, quiet: `{"records":10000,"dim":1024,"busy_threads":0,"signed_encrypted":{"insert_ms_p50":8.957,"insert_ms_p95":11.590,"insert_ms_max":308.375,"open_ms_p50":103.3},"graph_enable_return_ms":12.54,"graph_build_ms":52690.4,"open_with_graph_ms_p50":108.8,"open_with_graph_ms_max":113.6,"graph_ready_after_open_ms_p50":52774.6,"passphrase_derivation_ms":89.0,"passphrase_open_with_graph_ms_p50":98.8,"recall_p50_ratio":1.0087,"insert_p95_ms":11.590}`

Raw JSON, loaded: `{"records":10000,"dim":1024,"busy_threads":4,"signed_encrypted":{"insert_ms_p50":5.934,"insert_ms_p95":7.028,"insert_ms_max":254.106,"open_ms_p50":102.7},"graph_enable_return_ms":7.64,"graph_build_ms":52622.8,"open_with_graph_ms_p50":108.1,"open_with_graph_ms_max":112.8,"graph_ready_after_open_ms_p50":52726.1,"passphrase_derivation_ms":88.5,"passphrase_open_with_graph_ms_p50":99.0,"recall_p50_ratio":0.9970,"insert_p95_ms":7.028}`

Components, same runs: ML-DSA-65 sign p50 0.52 ms, verify p50 0.097 ms, one `fdatasync` p50 4.1 ms (quiet, p95 8.0 ms) and 4.0 ms (loaded, p95 4.1 ms). Quiet inserts over 30 ms: 156 (the checkpoints every 1024 records, at about 250 to 300 ms, and fsync outliers). The insert p95 is set by the fsync-bound commit.

Notes on the loaded case. The earlier loaded miss (62.46 ms at `c464d20`) was measured while other coders' builds ran on the same machine; it is not the same load and it is not re-measured as the same case. The four busy threads here give a light, deterministic load; the insert p95 stayed under the target.

Discrepancy, not resolved: the earlier separate measurement of the clustered graph build on this Mac was 13.5 s (above). This run measures 52.7 s for the same kind of vectors inside the benchmark, so the figure for the build is not settled. Both are reported; only the open target is claimed.

### Behaviour during a build: tests

- `crate/mseg/tests/background_graph.rs` (5 tests): recall gives the same answers before and after the graph is ready; an empty segment is ready at once; a write and a delete during the build are kept (the freed slot is reused, the deleted record does not come back, the new record is found); a flush during the build writes no graph and does not wait; closing during the build does not wait for the graph.
- `crate/icarus-ledger/tests/background_graph.rs` (2 tests): signed writes and a delete during the build survive a reopen, and the store verifies; closing during the build leaves a store that verifies and erases.
- Caveat: these tests call `hnsw_ready` and `index_drain`, which do not exist at `01c6203`, so they do not compile there. They were not run against the old code. The 1,500-record ledger test does not assert that the build is still running when the delete happens (the build may finish first); the mseg test does assert it (20,000 records).

### Fuzzing: new parser coverage (seeded mutation, release build)

| Input | Where | Iterations | Result |
|---|---|---:|---|
| Harness `.icarus/runtime/fuzz/state.json` | `icarus-harness/tests/fuzz_files.rs` | 2,000 | no panic, no hang; the manifest read in 2,000 |
| Harness `.icarus/policies/default.yaml` | same | 2,000 | no panic, no hang; the manifest read in 2,000 |
| Harness `.icarus/manifest.yaml` | same | 2,000 | no panic, no hang; the manifest read in 237 |
| Encrypted vector chunk (`sealed/1-…`) | `mseg/tests/fuzz_sealed_files.rs` | 1,500 | 54 opened, all with the original content, 0 with changed bytes; no panic, no hang |
| Encrypted edge chunk (`sealed/3-…`) | same | 1,500 | 54 opened, all with the original content, 0 with changed bytes; no panic, no hang |
| Encrypted sealed index (`sealed/index`) | same | 1,500 | 45 opened, all with the original content, 0 with changed bytes; no panic, no hang |

The encrypted files are mutated on disk and read back through the segment's own reader (every slot, its vector, its edges and a recall); the parser is therefore exercised through the real read path, not on a copy of its bytes. No crash was found, so nothing needed a fix in this step. At that commit, harness coverage was the manifest, policy and snapshot readers. Later commits (`1b9ce1b`, `35b56ae`) add the task, contract, checkpoint, receipt, event, sealed result, authority and lock readers and the text region reader; the text region fuzzer found a corrupt raw length accepted as shorter text, now refused. Both are fuzzed now, in the same pass:
- Compaction journal decoder (`Journal::decode`, `mseg/src/segment/compaction.rs`, `fuzz_journal`): 2,000 raw-byte mutations and 2,000 body mutations with the checksum recomputed; 203 of the body mutations were accepted, and every accepted one encodes back to its input bytes. The first run found a wrong acceptance: a journal with unknown flag bits, or a non-zero pointer for an absent block, decoded and then encoded to other bytes. `decode` now refuses both. Fixed in this commit.
- Codex app-server line parser (`read_message`, `icarus-harness/src/codex_app_server.rs`, `fuzz_line_parser`): 2,000 mutations of each of two JSON-RPC lines, `[fuzz] codex app-server line 0: 2000 iterations, 242 accepted` and `line 1: 2000 iterations, 342 accepted`. No panic, no hang, and every read stopped at its line. No defect found.

Other readers covered in this pass (each 2,000 seeded iterations unless noted): legacy key bytes read by `sig::public_of` (`icarus-crypto/src/sig.rs`, `fuzz_key_bytes`; accepted exactly when the length matches its format, for all four algorithms); the erasure record (`icarus-ledger/src/erase.rs`, `fuzz_erase_record`; 292 accepted, all encode back to their input); the legacy `signatures.jsonl` index (`icarus-ledger/src/migrate.rs`, `fuzz_signature_index`; 17,952 offsets checked, each holding a line for its slot); the active skill file and the learning capture file (`icarus-harness/tests/fuzz_skill_and_capture_files.rs`; a damaged skill is reported as an issue, never passed silently).

Fuzzed next, in the same pass (icarus-harness, 2,000 seeded iterations each, no panic, no hang): the proposed skill file, read by `evaluate_skill` (`tests/fuzz_skill_and_capture_files.rs`, `fuzz_proposed_skill_file`: 127 accepted, every damaged file refused); the skill evaluation file, read by `promote_skill` and `native_skill_evaluations` (`fuzz_skill_evaluation_file`: every mutated input refused, none promoted); the learning-capture approval record (`fuzz_learning_capture_approval_file`: 61 accepted, each equal to the approved record) and the saved record (`fuzz_learning_capture_saved_file`: 51 accepted, each equal to the saved record); and the memory line shown by `display_local_memory_record` (`tests/fuzz_local_memory_record.rs`: the record is rewritten in a real repository-local shard and read through `build_context`; 1,824 shown, every other input reported). No defect was found by these fuzzers. The Codex app-server line reader had no byte cap, which the code reading found rather than the fuzzer: `read_message` now refuses a line past 16 MiB without its end, and the `line_cap` unit tests in `icarus-harness/src/codex_app_server.rs` cover the cap. Not claimed: harness readers not named in this section and in the table above.

Commits `8730889`, `813c1c4` and `808bef7` add mutation tests for the further readers listed by the check of `315cc9f`: storage, ledger and vault readers, the harness, probe, BM25 and anchor inputs, and the Node package's JSON readers and native bindings. The list is a static inventory, not measured branch coverage.

### Test totals (this commit's tree, macOS, release)

- `cargo test --workspace --release`: 269 passed, 0 failed, 1 ignored (the replay helper `replay_saved_index`).
- `npm run build`: exit 0. `npm test`: 187 of 187. `npm run test:engine`: 28 of 28. `npm run test:smoke`: 18 of 18.

### Still not proven

- Time to a complete graph at 10,000 x 1,024 is 52.7 s here and is not a target; the discrepancy with the earlier 13.5 s figure is open.
- Recall latency and answers while the graph is still building are tested for correctness, not timed.
- Real embeddings, Linux and Windows timings after this change: not measured.
- Power loss and the real `fdatasync` on the user's disk: not measured.

## F11 decoded regions: which test changes the decoded bytes

A sealed store keeps each region encrypted on disk. A change to the ciphertext is refused by chunk authentication before any decoder sees the bytes, so a ciphertext-only test does not reach a decoder (`fuzz_sealed_files` and `read_live_texts_sealed` are of that kind). For a decoded region the test decrypts one chunk, changes its plaintext in place (the length is kept), seals it again for its own place, writes its SHA-384 into the manifest, seals the manifest again, and then reads the store through the real decoder. Every count below is 2,000 seeded iterations (`ICARUS_FUZZ_ITERATIONS=n` multiplies them); iteration 0 is the unmutated input and must be accepted with the stored content.

| Store | Decoded region or file | Decoder reached | Test that changes the decoded bytes | Result |
|---|---|---|---|---|
| mseg, sealed | index manifest | `Sealed::open` manifest parse | `mseg/tests/f11_readers.rs::fuzz_sealed_manifest_decoder_resealed` (existed before) | no panic, no hang; opened answers equal the store |
| mseg, sealed | slots (region 0) | `open_sealed` header and slot reads, `get`, `slot_edges`, `recall` | `mseg/tests/f11_decoded_regions.rs::fuzz_decoded_slots_region_through_open_sealed` (new) | no panic, no hang; 430 opened with changed content |
| mseg, sealed | vectors (region 1) | `read_vector`, `recall` | `…::fuzz_decoded_vectors_region_through_open_sealed` (new) | no panic, no hang; 1,320 opened with changed content |
| mseg, sealed | text (region 2) | `read_text` (LZ4 block, raw length check), `get` | `…::fuzz_decoded_text_region_through_open_sealed` (new) | no panic, no hang; every text within `MAX_TEXT_BYTES`; 1,997 opened with changed text |
| mseg, sealed | edges (region 3) | `read_edge_bytes`, `slot_edges` | `…::fuzz_decoded_edges_region_through_open_sealed` (new) | no panic, no hang; 1,124 opened with changed edges |
| mseg, sealed | PQ codebook (region 4) | `load_codebook`, `mpq::from_bytes`, `pq_codebook`, `recall_pq` | `…::fuzz_decoded_codebook_region_through_pq_codebook` (new; half the iterations forge the header shape) | two defects found and fixed, below; the final run is clean |
| mseg, sealed | HNSW graph (region 5) | `mnsw_index::MnswIndex::load_from_buffer` on the decrypted region | `…::fuzz_decoded_graph_region_through_load_from_buffer` (new) | no panic, no hang; 0 changed graphs accepted (the frame carries SHA-384 of its body) |
| mseg, plain | `.mpq` codebook file | `load_codebook`, `pq_codebook` | `mseg/tests/f11_readers.rs::fuzz_pq_codebook_file_through_pq_codebook` (existed); the shape fix below applies here too | no panic, no hang |
| icarus-ledger, sealed | write log transactions (`shard.wal`) | `read_log`, `Record::decode`, `files::read_content` | `icarus-ledger/src/fuzz/f11_wal.rs::fuzz_wal_transactions_and_content_through_read_log` (existed; reseals the decoded first transaction) | no panic, no hang |
| icarus-ledger, sealed | backup manifest (`backup-manifest`) | backup restore decode | `icarus-ledger/tests/f11_readers.rs::fuzz_backup_decoded_contents_through_restore` (existed; reseals) | no panic, no hang |
| icarus-ledger, sealed | migration marker list (`migration`) | marker and list decode | `icarus-ledger/src/migrate/f11_tests.rs::fuzz_migration_marker_list_and_bytes` (existed; reseals) | no panic, no hang |
| icarus-ledger, sealed | legacy signature index (`signatures`) | `parse_line`, signature lookup | `icarus-ledger/src/migrate/f11_tests.rs::fuzz_signature_index_retrieval_get` (existed; reseals) | no panic, no hang |
| icarus-crypto, sealed | vault bundle (nested, re-signed with the root key) and base64 values | `Loaded::parse`, `unb64` | `icarus-crypto/src/vault/f11_parse.rs::fuzz_vault_nested_bundle_resigned`, `fuzz_vault_base64_values`, `fuzz_vault_file_parse_whole_file` (existed) | no panic, no hang |
| icarus-crypto, sealed | wrapped secret | `wrap::unwrap` | `icarus-crypto/src/vault/f11_parse.rs::fuzz_wrapped_secret_decoded_bytes_rewrapped` (new: the decoded secret is changed, rewrapped and unwrapped; 2,000 round trips) and `fuzz_wrapped_secret_unwrap` (existed, ciphertext) | the secret has no format of its own; the check is the exact round trip and the label binding |

Not sealed, so no decoded layer to change: the erasure log lines, `audit.jsonl`, `signatures.jsonl` on disk, the anchor file, and the public-key and signature inputs (`icarus-crypto/src/sig/f11_inputs.rs`).

Task checkpoint input: `crate/mneme-node/tests/unit/f11-mutation-cli.test.mjs` now asserts that the unmutated checkpoint file reaches the parser (not refused as unreadable, oversize, or not JSON) and that the process exits 0. Its task ID comes from the contract seed's `task start`, since `TASK-1` is not a valid ID.

### Defects found by the decoded-region tests, and fixed

1. **A codebook of another shape was accepted and used** (`mseg/src/segment.rs`, `load_codebook`). The decoder checks the length against `m * k * (dim / m)` and `m` against `dim` only, so a header with `m = 1`, or `dim = 32` with `k = 512` (same length), was accepted. `recall_pq` then used it. Found at iteration 3 (`m = 1`). Fix: `load_codebook` refuses a codebook whose `dim` is not the segment's, whose `m` is not `pick_m(dim)` (the value `train_pq` writes), or whose `k` is 0 or above 256. This covers the sealed and the plain `.mpq` path.
2. **A codebook with `k` above 256 panicked** (`mpq/src/format.rs`, `from_bytes`). The header check accepted it, and `PqCodebook::from_parts` asserts `k <= 256` (a code is one byte). Found at iteration 5. Fix: `from_bytes` refuses `k == 0` or `k > 256` as corrupt, before `from_parts` is reached.

### What the decoded-region tests do not prove

- A resealed chunk is authentic to the store key. The segment does not check the changed content against the ledger's signed records, so a changed text, vector or edge that is accepted is counted, not failed. Their truth is checked above this layer, by the ledger tests in the table.
- The `.mpq` format has no digest, so a changed centroid is accepted. Only the shape is checked; the test counts the opened answers, and a refused codebook shows as "codebook refused" in the answer.
- The graph region is not read by `Segment::open` (the graph is rebuilt in the background), so its decoder is reached through `load_from_buffer` directly on the decrypted bytes, not through a segment open.
- No timing is claimed for these tests. The 2-second hang bound is a check, not a measured latency.

### Test totals (this commit's tree, Linux cloud computer, release)

- `cargo test --workspace --release -j2` (from `crate/`): 330 passed, 0 failed, 1 ignored (the replay helper `replay_saved_index`), 77 test binaries. The nested-bundle SLH-DSA test takes several minutes.
- `npm run build` (`crate/mneme-node`): exit 0. `npm test`: 210 of 210. `npm run test:engine`: 31 of 31. `npm run test:smoke`: 18 of 18.
- The mseg decoded-region tests alone: 6 of 6 (`cargo test -p mseg --release --test f11_decoded_regions`); the codebook test was run before and after the two fixes.
