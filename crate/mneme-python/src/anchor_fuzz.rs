//! Seeded mutation fuzzing of `MnemeStore::anchor_check` (F11), the Python binding's rollback
//! check. The method is driven as Python drives it: a store is opened on real files, its anchor
//! is exported, and that anchor text is mutated (bytes, whole fields, extreme epochs and
//! generations, other tenants and stores) and passed back in through the method itself.
//!
//! Oracles, on every iteration:
//! - the call never panics or hangs; it either refuses the text (a `ValueError`) or returns a
//!   dict whose `status` is one of `matches`, `rolled_back`, `damaged`, `not_checked`;
//! - `matches` is returned only for an anchor that agrees with the store on everything the
//!   anchor records: tenant, store, root, epoch and head. The one field allowed to be lower than
//!   the store's is `vault_generation`, since an older vault generation still matches;
//! - the check does not change the store: its position and integrity are the same afterwards.
//!
//! The Python method is the Rust method of the same name, called directly, so the check runs
//! without an interpreter-level harness. Runs in release; `ICARUS_FUZZ_ITERATIONS=n` multiplies
//! the counts. A failing input is saved to the temp folder.

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use icarus_crypto::vault::{self, NewSource};
use icarus_ledger::Anchor;
use pyo3::prelude::*;

use super::MnemeStore;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

fn scale(base: usize) -> usize {
    base * std::env::var("ICARUS_FUZZ_ITERATIONS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
}

/// Check `anchor` against `store`: the status string, or the refusal.
fn check(store: &mut MnemeStore, anchor: &str) -> Result<String, String> {
    Python::attach(|py| -> PyResult<String> {
        let dict = store.anchor_check(py, anchor)?;
        let status = dict
            .get_item("status")?
            .expect("anchor_check always reports a status");
        status.extract::<String>()
    })
    .map_err(|e| e.to_string())
}

fn hex_text(rng: &mut Rng, len: usize) -> String {
    (0..len)
        .map(|_| char::from_digit(rng.below(16) as u32, 16).unwrap())
        .collect()
}

/// The anchor as JSON, built from its fields, so each field can be replaced on its own.
fn anchor_json(a: &Anchor) -> String {
    format!(
        "{{\"format\":\"{}\",\"tenant\":\"{}\",\"store\":\"{}\",\"epoch\":{},\"head\":\"{}\",\"root\":\"{}\",\"vault_generation\":{}}}",
        a.format, a.tenant, a.store, a.epoch, a.head, a.root, a.vault_generation
    )
}

/// A byte-level change to a JSON text.
fn mutate_bytes(rng: &mut Rng, base: &[u8]) -> Vec<u8> {
    let mut out = base.to_vec();
    for _ in 0..1 + rng.below(3) {
        let at = rng.below(out.len().max(1));
        match rng.below(5) {
            0 if !out.is_empty() => out[at] ^= 1 << rng.below(8),
            1 if !out.is_empty() => out[at] = b"0123456789abcdef{}\":,-x "[rng.below(24)],
            2 => out.truncate(at),
            3 if !out.is_empty() => {
                let len = 1 + rng.below(out.len() - at);
                out.drain(at..at + len);
            }
            _ => out.extend_from_slice(b"\"epoch\":1,"),
        }
    }
    out
}

/// A whole-field change: the kinds of anchor a copy, a replaced store, or a different tenant
/// would present to the check.
fn mutate_fields(rng: &mut Rng, base: &Anchor) -> String {
    let mut a = base.clone();
    match rng.below(9) {
        0 => a.tenant = "other-tenant".into(),
        1 => a.store = hex_text(rng, a.store.len()),
        2 => a.head = hex_text(rng, a.head.len()),
        3 => a.root = hex_text(rng, a.root.len()),
        4 => {
            const EPOCHS: [u64; 6] = [0, 1, 2, u64::MAX, u64::MAX - 1, 1 << 32];
            a.epoch = EPOCHS[rng.below(EPOCHS.len())];
        }
        5 => {
            const GENERATIONS: [u64; 4] = [0, 1, u64::MAX, 1 << 40];
            a.vault_generation = GENERATIONS[rng.below(GENERATIONS.len())];
        }
        6 => a.format = "icarus-anchor/0".into(),
        7 => a.epoch = a.epoch.wrapping_add(1 + rng.below(3) as u64),
        _ => {
            // The uppercase hex of the same head: the same bytes, a different text.
            a.head = a.head.to_uppercase();
        }
    }
    anchor_json(&a)
}

#[test]
fn fuzz_anchor_check_against_a_live_store() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let root: PathBuf =
        std::env::temp_dir().join(format!("mneme-f11-anchor-{}-{nanos}", std::process::id()));
    let data = root.join("data");
    let home = root.join("home");
    let keys = home.join("keys");
    let apart = root.join("apart");
    fs::create_dir_all(&apart).expect("apart folder");
    fs::create_dir_all(&data).expect("data folder");
    // Anchors are kept in their own folder, not in the store or the keys.
    std::env::set_var("ICARUS_ANCHOR_DIR", root.join("anchors"));
    std::env::remove_var("ICARUS_ROOT_FINGERPRINT");
    vault::init(
        &keys,
        &NewSource::Keyfile(apart.join("vault.key")),
        &[data.clone(), home.clone()],
    )
    .expect("vault");

    let dim = 4;
    let mut store = MnemeStore::open(
        data.display().to_string(),
        "acme".into(),
        dim,
        Some(keys.display().to_string()),
    )
    .expect("open the store");
    for (n, text) in ["alpha", "beta", "gamma"].iter().enumerate() {
        let mut v = vec![0.0f32; dim];
        v[n % dim] = 1.0;
        store.insert((*text).into(), v, 0).expect("insert a memory");
    }
    let exported = store.anchor_export().expect("export the anchor");
    let original = Anchor::parse(exported.as_bytes()).expect("the exported anchor parses");
    assert_eq!(
        check(&mut store, &exported).expect("the exported anchor is accepted"),
        "matches",
        "the store matches its own anchor"
    );
    let position_before = store.position();

    let count = scale(2_000);
    let mut rng = Rng(0xA11C_0DE);
    let mut matched = 0usize;
    let mut refused = 0usize;
    for i in 0..count {
        let input: Vec<u8> = match i % 3 {
            0 => exported.as_bytes().to_vec(),
            1 => mutate_fields(&mut rng, &original).into_bytes(),
            _ => mutate_bytes(&mut rng, exported.as_bytes()),
        };
        let text = String::from_utf8_lossy(&input).into_owned();
        let started = Instant::now();
        let outcome =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| check(&mut store, &text)));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "anchor_check hung at {i}"
        );
        let save = || {
            let saved = std::env::temp_dir().join(format!("icarus-fuzz-anchor-{i}.json"));
            let _ = fs::write(&saved, &input);
            saved.display().to_string()
        };
        let Ok(result) = outcome else {
            panic!(
                "anchor_check panicked at iteration {i}, input saved to {}",
                save()
            );
        };
        match result {
            Err(_) => refused += 1,
            Ok(status) => {
                assert!(
                    ["matches", "rolled_back", "damaged", "not_checked"].contains(&status.as_str()),
                    "unknown status {status} at {i}"
                );
                if status == "matches" {
                    matched += 1;
                    let parsed = Anchor::parse(text.as_bytes()).unwrap_or_else(|e| {
                        panic!(
                            "matches for an anchor that does not parse at {i}: {e}; saved {}",
                            save()
                        )
                    });
                    assert_eq!(
                        parsed.tenant,
                        original.tenant,
                        "matches a foreign tenant at {i}: saved {}",
                        save()
                    );
                    assert_eq!(
                        parsed.store,
                        original.store,
                        "matches another store at {i}: saved {}",
                        save()
                    );
                    assert_eq!(
                        parsed.root,
                        original.root,
                        "matches another vault at {i}: saved {}",
                        save()
                    );
                    assert_eq!(
                        parsed.epoch,
                        original.epoch,
                        "matches another epoch at {i}: saved {}",
                        save()
                    );
                    assert_eq!(
                        parsed.head,
                        original.head,
                        "matches another head at {i}: saved {}",
                        save()
                    );
                    assert_eq!(
                        parsed.format,
                        original.format,
                        "matches another format at {i}: saved {}",
                        save()
                    );
                    assert!(
                        parsed.vault_generation <= original.vault_generation,
                        "matches a newer vault generation than the store's at {i}: saved {}",
                        save()
                    );
                }
            }
        }
        assert_eq!(
            store.position(),
            position_before,
            "anchor_check changed the store at iteration {i}"
        );
    }
    let report = store.shard.verify_all().expect("verify after the fuzz");
    assert!(report.ok(), "the store is not intact after the fuzz");
    drop(store);
    let _ = fs::remove_dir_all(&root);
    eprintln!(
        "[fuzz] anchor_check: {count} iterations, {matched} matched, {refused} refused, no panic, no hang"
    );
}
