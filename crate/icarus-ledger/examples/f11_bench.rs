//! F11 benchmark: what signing and encryption cost, against the plain engine path, on the same
//! machine and in the same run.
//!
//! Baseline ("plain"): `mseg::Shard`, the engine with no signature ledger, no audit log and no
//! encryption (a store made by ICARUS 0.1.x), driven through its segment.
//! Measured ("signed + encrypted"): `icarus_ledger::SignedShard`, the store every ICARUS 0.2
//! write goes through: each insert is signed, logged with fsync, audited, and the files are
//! encrypted at rest.
//!
//! Vectors are seeded and clustered (64 centres on the unit sphere, normalised), not real
//! embeddings: no real bge-m3 corpus was reachable from the benchmark machine. The overhead
//! ratios are comparable inside one run; absolute recall latency is not a claim about real
//! memory data. See BENCHMARKS.md.
//!
//! Run: `cargo run --release -p icarus-ledger --example f11_bench -- <out.json>`
//! Environment: `F11_BENCH_DIR` (default: a fresh folder under the system temp dir). The keys,
//! anchors and stores all live under that folder; nothing touches `~/.icarus`.

use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use icarus_crypto::vault::{self, Credentials, NewSource, Vault};
use icarus_ledger::{AnchorPlace, KeyLocation, SignedShard};
use mseg::{Filter, MemoryInput, Shard};
use zeroize::Zeroizing;

const DIM: usize = 1024;
const N: usize = 10_000;
/// Diagnostics only: `F11_BENCH_N` runs a smaller corpus. The result says how many it ran.
fn records() -> usize {
    std::env::var("F11_BENCH_N")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(N)
}
const QUERIES: usize = 200;
const ROUNDS: usize = 3;
const TOP_K: usize = 10;
const CENTRES: usize = 64;
const PASSPHRASE: &str = "f11 benchmark passphrase, long enough";

/// xorshift64*: the same numbers on every run and every machine.
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    /// Uniform in [-1, 1).
    fn unit(&mut self) -> f32 {
        ((self.next_u64() >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }
}

fn normalise(mut v: Vec<f32>) -> Vec<f32> {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    v.iter_mut().for_each(|x| *x /= norm);
    v
}

fn centres(rng: &mut Rng) -> Vec<Vec<f32>> {
    (0..CENTRES)
        .map(|_| normalise((0..DIM).map(|_| rng.unit()).collect()))
        .collect()
}

fn vector(rng: &mut Rng, centres: &[Vec<f32>]) -> Vec<f32> {
    let c = &centres[rng.below(CENTRES)];
    normalise(c.iter().map(|x| x + 0.5 * rng.unit()).collect())
}

fn memory_text(i: usize) -> String {
    format!("{{\"id\":\"{i:032x}\",\"payload\":{{\"n\":{i}}}}}")
}

fn millis(since: Instant) -> f64 {
    since.elapsed().as_secs_f64() * 1000.0
}

fn percentile(samples: &mut [f64], p: f64) -> f64 {
    samples.sort_by(|a, b| a.total_cmp(b));
    let at = ((samples.len() - 1) as f64 * p).round() as usize;
    samples[at]
}

#[derive(Default)]
struct Timings {
    insert: Vec<f64>,
    recall: Vec<f64>,
    open: Vec<f64>,
}

impl Timings {
    fn json(&mut self) -> String {
        let insert_p50 = percentile(&mut self.insert, 0.50);
        let insert_p95 = percentile(&mut self.insert, 0.95);
        let insert_max = percentile(&mut self.insert, 1.0);
        let recall_p50 = percentile(&mut self.recall, 0.50);
        let recall_p95 = percentile(&mut self.recall, 0.95);
        let open_p50 = percentile(&mut self.open, 0.50);
        format!(
            "{{\"insert_ms_p50\":{insert_p50:.3},\"insert_ms_p95\":{insert_p95:.3},\"insert_ms_max\":{insert_max:.3},\
             \"recall_ms_p50\":{recall_p50:.4},\"recall_ms_p95\":{recall_p95:.4},\"recall_samples\":{},\
             \"open_ms_p50\":{open_p50:.1},\"open_samples\":{}}}",
            self.recall.len(),
            self.open.len()
        )
    }
}

/// What one signed write is made of: an ML-DSA sign, a verify of it, and one fdatasync of a
/// write-log sized append. Measured alone, in the same run, for the report.
fn component_timings(
    base: &std::path::Path,
    keys_dir: &std::path::Path,
    signer: &mut Vault,
) -> String {
    use icarus_crypto::vault::Loaded;
    use std::io::Write;
    signer.ensure_tenant("bench").expect("tenant");
    let public = Loaded::read(keys_dir, None).expect("public keys");
    let (key_id, _) = signer.signing_key("bench").expect("key");
    let msg = vec![0x5Au8; 1200];
    let mut signs = Vec::new();
    let mut verifies = Vec::new();
    for _ in 0..200 {
        let at = Instant::now();
        let signed = signer.sign_record("bench", &msg).expect("sign");
        signs.push(millis(at));
        let at = Instant::now();
        assert!(public.verify_record("bench", &key_id, &msg, &signed.signature));
        verifies.push(millis(at));
    }
    let path = base.join("fsync-probe.bin");
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .expect("probe");
    let mut syncs = Vec::new();
    for _ in 0..200 {
        file.write_all(&[0u8; 4300]).expect("write");
        let at = Instant::now();
        file.sync_data().expect("sync");
        syncs.push(millis(at));
    }
    let _ = fs::remove_file(&path);
    format!(
        "{{\"ml_dsa_sign_ms_p50\":{:.3},\"ml_dsa_verify_ms_p50\":{:.3},\"fdatasync_ms_p50\":{:.3},\"fdatasync_ms_p95\":{:.3}}}",
        percentile(&mut signs, 0.5),
        percentile(&mut verifies, 0.5),
        percentile(&mut syncs, 0.5),
        percentile(&mut syncs, 0.95),
    )
}

/// The plain engine path: no ledger, no audit log, no encryption.
fn run_plain(base: &std::path::Path, corpus: &[Vec<f32>], queries: &[Vec<f32>]) -> Timings {
    let root = base.join("plain");
    let mut t = Timings::default();
    let mut shard = Shard::open(&root, "bench", DIM).expect("open plain shard");
    for (i, v) in corpus.iter().enumerate() {
        let mem = MemoryInput::new(memory_text(i), v.clone());
        let at = Instant::now();
        shard.segment().insert(mem).expect("plain insert");
        t.insert.push(millis(at));
    }
    shard.segment().flush().expect("plain flush");
    shard.segment().enable_hnsw().expect("plain hnsw");
    run_queries(&mut t, queries, |q| {
        shard
            .segment()
            .recall(q, &Filter::default(), TOP_K)
            .expect("plain recall")
            .len()
    });
    drop(shard);
    for _ in 0..3 {
        let at = Instant::now();
        let shard = Shard::open(&root, "bench", DIM).expect("reopen plain shard");
        t.open.push(millis(at));
        drop(shard);
    }
    t
}

/// The store every ICARUS 0.2 write goes through: signed, logged, audited, encrypted.
/// Returns the timings and whether the whole store verifies afterwards.
fn run_signed(
    base: &std::path::Path,
    keys: &KeyLocation,
    signer: &mut Vault,
    corpus: &[Vec<f32>],
    queries: &[Vec<f32>],
) -> (Timings, bool) {
    let root = base.join("data");
    let mut t = Timings::default();
    let mut store = SignedShard::open(&root, "bench", DIM, keys.clone(), signer).expect("open");
    let mut slow = Vec::new();
    for (i, v) in corpus.iter().enumerate() {
        let mem = MemoryInput::new(memory_text(i), v.clone());
        let at = Instant::now();
        store.insert(signer, mem).expect("signed insert");
        let took = millis(at);
        if took > 30.0 {
            slow.push(format!("{i}:{took:.0}"));
        }
        t.insert.push(took);
    }
    eprintln!("[f11] signed inserts over 30 ms (index:ms): {}", slow.len());
    eprintln!(
        "[f11] first slow: {}",
        slow.iter().take(40).cloned().collect::<Vec<_>>().join(" ")
    );
    store.flush().expect("flush");
    store.enable_hnsw().expect("hnsw");
    run_queries(&mut t, queries, |q| {
        store
            .recall(q, &Filter::default(), TOP_K)
            .expect("signed recall")
            .len()
    });
    let verified = store.verify_all().map(|r| r.ok()).unwrap_or(false);
    drop(store);
    for _ in 0..3 {
        // The vault is already open: this is the open of the store alone, without the
        // passphrase derivation.
        let at = Instant::now();
        let store = SignedShard::open(&root, "bench", DIM, keys.clone(), signer).expect("reopen");
        t.open.push(millis(at));
        drop(store);
    }
    (t, verified)
}

/// Each query `ROUNDS` times, so that the percentiles rest on `QUERIES * ROUNDS` samples.
fn run_queries(t: &mut Timings, queries: &[Vec<f32>], mut recall: impl FnMut(&[f32]) -> usize) {
    for _ in 0..ROUNDS {
        for q in queries {
            let at = Instant::now();
            let hits = recall(q);
            t.recall.push(millis(at));
            assert!(hits > 0, "a query returned nothing");
        }
    }
}

fn main() {
    let out = std::env::args().nth(1).map(PathBuf::from);
    let base = std::env::var_os("F11_BENCH_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join(format!("icarus-f11-{}", std::process::id())));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).expect("bench folder");

    let mut rng = Rng(0x1CA2_5EED_F11A_0001);
    let centres = centres(&mut rng);
    let n = records();
    let corpus: Vec<Vec<f32>> = (0..n).map(|_| vector(&mut rng, &centres)).collect();
    let mut qrng = Rng(0x51EE_D5ED_F11A_0002);
    let queries: Vec<Vec<f32>> = (0..QUERIES).map(|_| vector(&mut qrng, &centres)).collect();

    eprintln!("[f11] plain engine path: {n} records, {DIM} dimensions");
    let mut plain = run_plain(&base, &corpus, &queries);

    // Key file: the vault key is read from a file, so the timings have no passphrase in them.
    let home = base.join("home");
    let keys_dir = home.join("keys");
    let apart = vec![base.join("data"), home.clone()];
    vault::init(
        &keys_dir,
        &NewSource::Keyfile(base.join("apart/vault.key")),
        &apart,
    )
    .expect("vault init");
    let keys = KeyLocation {
        dir: keys_dir.clone(),
        pin: None,
        anchors: AnchorPlace::Folder(base.join("anchors")),
    };
    let mut signer =
        Vault::open(&keys_dir, &Credentials::default(), &apart, None).expect("open vault");
    let components = component_timings(&base, &keys_dir, &mut signer);
    eprintln!("[f11] components: {components}");
    eprintln!("[f11] signed + encrypted path (key file)");
    let (mut signed, verified) = run_signed(&base, &keys, &mut signer, &corpus, &queries);
    drop(signer);

    // Passphrase vault: derivation timed on its own, the store open after it.
    let pp_home = base.join("pp-home");
    let pp_keys = pp_home.join("keys");
    let pp_apart = vec![base.join("pp-data"), pp_home.clone()];
    vault::init(
        &pp_keys,
        &NewSource::Passphrase(Zeroizing::new(PASSPHRASE.into())),
        &pp_apart,
    )
    .expect("passphrase vault init");
    let creds = Credentials {
        passphrase: Some(Zeroizing::new(PASSPHRASE.into())),
        key_file: None,
    };
    let at = Instant::now();
    let mut pp_signer = Vault::open(&pp_keys, &creds, &pp_apart, None).expect("passphrase open");
    let derivation_ms = millis(at);
    let pp_keys_loc = KeyLocation {
        dir: pp_keys.clone(),
        pin: None,
        anchors: AnchorPlace::Folder(base.join("pp-anchors")),
    };
    let mut pp_store = Timings::default();
    {
        let root = base.join("pp-data");
        let mut store = SignedShard::open(&root, "bench", DIM, pp_keys_loc.clone(), &mut pp_signer)
            .expect("pp open");
        for (i, v) in corpus.iter().enumerate() {
            let mem = MemoryInput::new(memory_text(i), v.clone());
            store.insert(&mut pp_signer, mem).expect("pp insert");
        }
        store.flush().expect("pp flush");
        drop(store);
        for _ in 0..3 {
            let at = Instant::now();
            let store = SignedShard::open(&root, "bench", DIM, pp_keys_loc.clone(), &mut pp_signer)
                .expect("pp reopen");
            pp_store.open.push(millis(at));
            drop(store);
        }
    }
    let pp_open = percentile(&mut pp_store.open, 0.5);

    let result = format!(
        "{{\"records\":{n},\"dim\":{DIM},\"queries\":{QUERIES},\"rounds\":{ROUNDS},\"top_k\":{TOP_K},\
         \"plain\":{},\"signed_encrypted\":{},\"signed_encrypted_verify_all_ok\":{verified},\
         \"passphrase_derivation_ms\":{derivation_ms:.1},\"passphrase_store_open_ms_p50\":{pp_open:.1},\
         \"recall_p50_ratio\":{:.4},\"insert_p95_ms\":{:.3}}}",
        plain.json(),
        signed.json(),
        percentile(&mut signed.recall, 0.5) / percentile(&mut plain.recall, 0.5),
        percentile(&mut signed.insert, 0.95),
    );
    println!("{result}");
    if let Some(path) = out {
        fs::write(path, format!("{result}\n")).expect("write result");
    }
    let _ = fs::remove_dir_all(&base);
}
