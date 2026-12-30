//! Seeded mutation tests (F11) for the migration readers that were still unfuzzed: the commit
//! marker `migration.commit` (its sealed file list, `Pending::read`) and the retrieval path of the
//! legacy signature index (`Signatures::read`, `Signatures::open` and `get`). 2,000 iterations
//! each; `ICARUS_FUZZ_ITERATIONS=n` multiplies the count.

use super::*;
use icarus_crypto::seal::StoreKey;
use icarus_crypto::vault::{self, Credentials, NewSource, Vault};
use std::fs;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::{Duration, Instant};

const TENANT: &str = "acme";
const STORE_ID: [u8; 16] = [3; 16];
const ITERATIONS: usize = 2_000;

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

const EXTREMES: [u64; 10] = [
    0,
    1,
    2,
    7,
    0xff,
    0xffff,
    0x7fff_ffff,
    0x8000_0000,
    0xffff_ffff,
    u64::MAX,
];

/// One to four edits: bit flips, byte changes, extreme integers over 4 or 8 bytes (counts and
/// lengths), cuts, extensions, removals and repeated ranges.
fn mutate(rng: &mut Rng, base: &[u8]) -> Vec<u8> {
    let mut out = base.to_vec();
    for _ in 0..1 + rng.below(4) {
        let at = rng.below(out.len().max(1));
        match rng.below(9) {
            0 if !out.is_empty() => out[at] ^= 1 << rng.below(8),
            1 if !out.is_empty() => out[at] = rng.next() as u8,
            2 | 3 => {
                let width = if rng.below(2) == 0 { 4 } else { 8 };
                let value = if rng.below(4) == 0 {
                    rng.next()
                } else {
                    EXTREMES[rng.below(EXTREMES.len())]
                };
                let bytes = value.to_le_bytes();
                for (n, slot) in out.iter_mut().skip(at).take(width).enumerate() {
                    *slot = bytes[n];
                }
            }
            4 => out.truncate(at),
            5 => out.extend((0..1 + rng.below(48)).map(|_| rng.next() as u8)),
            6 if !out.is_empty() => {
                let len = 1 + rng.below(out.len() - at);
                out.drain(at..at + len);
            }
            7 if !out.is_empty() => {
                let len = 1 + rng.below(out.len() - at);
                let copy = out[at..at + len].to_vec();
                out.splice(at..at, copy);
            }
            _ => {}
        }
    }
    if out.is_empty() {
        out.push(0);
    }
    out
}

fn scale(base: usize) -> usize {
    base * std::env::var("ICARUS_FUZZ_ITERATIONS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
}

/// A name of a file inside a store folder, as the marker may name it: non-empty, relative, and
/// spelled once (no empty part, no `.` or `..`).
fn canonical(name: &str) -> bool {
    !name.is_empty()
        && name
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

fn check_pending(p: &Pending) -> std::result::Result<(), String> {
    for (name, _, _) in &p.files {
        if !canonical(name) {
            return Err(format!("the marker was read as naming the file {name:?}"));
        }
    }
    Ok(())
}

/// The marker's list as the writer lays it out.
fn list_of(replaced: [u8; 16], files: &[(String, u64, [u8; 48])]) -> Vec<u8> {
    let mut list = replaced.to_vec();
    list.extend_from_slice(&(files.len() as u32).to_le_bytes());
    for (name, size, hash) in files {
        files::push_bytes(&mut list, name.as_bytes());
        list.extend_from_slice(&size.to_le_bytes());
        list.extend_from_slice(hash);
    }
    list
}

/// `migration.commit`: its sealed list of files is read by `Pending::read`. The list is changed
/// and sealed again under the store key (the reader then meets the change itself); the marker
/// bytes are also mutated raw. Whatever is read back must name canonical files only.
#[test]
fn fuzz_migration_marker_list_and_bytes() {
    let root = tempfile::tempdir().expect("tempdir");
    let apart = vec![root.path().join("data"), root.path().join("home")];
    let keys_dir = root.path().join("home/keys");
    vault::init(
        &keys_dir,
        &NewSource::Keyfile(root.path().join("apart/vault.key")),
        &apart,
    )
    .expect("vault");
    let mut signer = Vault::open(&keys_dir, &Credentials::default(), &apart, None).expect("open");
    let data_key = signer.data_key(TENANT).expect("data key");
    let skey = StoreKey::new(&data_key, &STORE_ID, TENANT);
    let dir = root.path().join("data").join(TENANT);
    let staged = dir.join(STAGE).join(TENANT);
    fs::create_dir_all(staged.join("sealed")).expect("mkdir");
    fs::write(staged.join("shard.amr"), vec![1u8; 300]).expect("write");
    fs::write(staged.join("shard.txt"), b"text region").expect("write");
    fs::write(staged.join("sealed/index"), vec![2u8; 80]).expect("write");
    let pending = Pending::of(&staged, [0; 16]).expect("of");
    pending.commit(&dir, STORE_ID, &skey).expect("commit");
    let pristine = fs::read(dir.join(COMMIT)).expect("marker");
    let files_list: Vec<(String, u64, [u8; 48])> = pending.files.clone();
    let list = list_of([0; 16], &files_list);
    assert!(
        Pending::read(&dir, TENANT, &mut signer).is_ok(),
        "the pristine marker reads"
    );

    let n = scale(ITERATIONS);
    let mut rng = Rng(0x4D16_0001);
    let mut answered = 0usize;
    for mode in ["resealed list", "raw bytes"] {
        for i in 0..n {
            let marker = if mode == "resealed list" {
                let changed = if i == 0 {
                    list.clone()
                } else {
                    mutate(&mut rng, &list)
                };
                let mut m = COMMIT_MAGIC.to_vec();
                m.extend_from_slice(&STORE_ID);
                m.extend_from_slice(&skey.seal(&[b"migration"], &changed).expect("seal"));
                m
            } else if i == 0 {
                pristine.clone()
            } else {
                mutate(&mut rng, &pristine)
            };
            fs::write(dir.join(COMMIT), &marker).expect("write marker");
            let started = Instant::now();
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                Pending::read(&dir, TENANT, &mut signer)
            }));
            let took = started.elapsed();
            let fail = |what: &str| -> ! {
                let saved = std::env::temp_dir().join(format!("icarus-f11-marker-{i}.bin"));
                let _ = fs::write(&saved, &marker);
                panic!(
                    "migration marker ({mode}): {what} at iteration {i}, input saved to {}",
                    saved.display()
                )
            };
            let answer = match outcome {
                Err(_) => fail("panic"),
                Ok(_) if took > Duration::from_secs(2) => fail("hang"),
                Ok(answer) => answer,
            };
            if let Ok(pending) = answer {
                answered += 1;
                if let Err(why) = check_pending(&pending) {
                    fail(&why);
                }
            }
        }
    }
    let _ = fs::remove_file(dir.join(COMMIT));
    eprintln!(
        "[fuzz] migration marker: {} iterations, {answered} read, no panic, no hang",
        2 * n
    );
}

/// Regression (F11): a marker that names an empty file, or a name not spelled once, is refused. An
/// empty name has no path components at all, so a check of components alone let it through.
#[test]
fn a_marker_naming_an_empty_or_non_canonical_file_is_refused() {
    let root = tempfile::tempdir().expect("tempdir");
    let apart = vec![root.path().join("data"), root.path().join("home")];
    let keys_dir = root.path().join("home/keys");
    vault::init(
        &keys_dir,
        &NewSource::Keyfile(root.path().join("apart/vault.key")),
        &apart,
    )
    .expect("vault");
    let mut signer = Vault::open(&keys_dir, &Credentials::default(), &apart, None).expect("open");
    let data_key = signer.data_key(TENANT).expect("data key");
    let skey = StoreKey::new(&data_key, &STORE_ID, TENANT);
    let dir = root.path().join("data").join(TENANT);
    fs::create_dir_all(&dir).expect("mkdir");
    for name in ["", "sub/", "a//b", "./x", "../x", "/abs"] {
        let list = list_of([0; 16], &[(name.to_string(), 1, [0; 48])]);
        let mut marker = COMMIT_MAGIC.to_vec();
        marker.extend_from_slice(&STORE_ID);
        marker.extend_from_slice(&skey.seal(&[b"migration"], &list).expect("seal"));
        fs::write(dir.join(COMMIT), &marker).expect("write marker");
        assert!(
            Pending::read(&dir, TENANT, &mut signer).is_err(),
            "a marker naming {name:?} was read"
        );
    }
    let _ = fs::remove_file(dir.join(COMMIT));
}

/// Lines for nine slots, and one line longer than the line limit between them (as the index
/// test of this crate builds its sample).
fn sample() -> Vec<u8> {
    let mut out = Vec::new();
    for i in 0..24u32 {
        out.extend_from_slice(
            format!(
                "{{\"slot_id\":{},\"signature\":\"c2lnAAEC\",\"key_id\":\"k{}\"}}\n",
                i % 9,
                i % 3
            )
            .as_bytes(),
        );
        if i == 11 {
            out.extend(std::iter::repeat_n(b'x', 70_000));
            out.push(b'\n');
        }
    }
    out
}

/// Line-aware mutations: byte edits, syntax characters, cuts, extensions, removals, copies and
/// stray newlines, so that lines are split, joined and broken.
fn mutate_lines(rng: &mut Rng, base: &[u8]) -> Vec<u8> {
    let mut out = base.to_vec();
    for _ in 0..1 + rng.below(4) {
        let at = rng.below(out.len().max(1));
        match rng.below(9) {
            0 if !out.is_empty() => out[at] ^= 1 << rng.below(8),
            1 if !out.is_empty() => out[at] = rng.next() as u8,
            2 if !out.is_empty() => {
                const SYNTAX: &[u8] = b"{}[]:,\"\\\n 0-9";
                out[at] = SYNTAX[rng.below(SYNTAX.len())];
            }
            3 => out.truncate(at),
            4 => out.extend((0..1 + rng.below(48)).map(|_| b' ' + rng.below(90) as u8)),
            5 if !out.is_empty() => {
                let len = 1 + rng.below(out.len() - at);
                out.drain(at..at + len);
            }
            6 if !out.is_empty() => {
                let end = (at + 1 + rng.below(200)).min(out.len());
                let copy = out[at..end].to_vec();
                out.splice(at..at, copy);
            }
            7 => out.insert(at, b'\n'),
            _ => {}
        }
    }
    out
}

/// The last well-formed line of `slot`, read the way `index_lines` reads the file: a line is
/// taken whole when it is shorter than the line limit, or exactly the limit and ends in a newline.
fn reference(input: &[u8], slot: u32) -> Option<(Vec<u8>, Option<String>)> {
    let mut found = None;
    for seg in input.split_inclusive(|&b| b == b'\n') {
        let whole = seg.len() < LINE_MAX as usize
            || (seg.len() == LINE_MAX as usize && seg.ends_with(b"\n"));
        if !whole {
            continue;
        }
        if let Some((s, sig)) = parse_line(seg) {
            if s == slot {
                found = Some((sig.bytes, sig.key_id));
            }
        }
    }
    found
}

/// The legacy signature index and its retrieval: `Signatures::read` (plain file) and
/// `Signatures::open` (sealed file, decrypted in memory), each asked for every slot with `get`.
/// The answer must be the last well-formed line of that slot, byte for byte.
#[test]
fn fuzz_signature_index_retrieval_get() {
    let pristine = sample();
    let root = tempfile::tempdir().expect("tempdir");
    let key = StoreKey::new(&[9; 32], &[1; 16], TENANT);
    let plain_path = root.path().join(SIGNATURES);
    let sealed_path = root.path().join(SIGNATURES_SEALED);
    let n = scale(ITERATIONS);
    let mut rng = Rng(0x51_6E_0002);
    let mut checked = 0usize;
    for i in 0..n {
        let input = if i == 0 {
            pristine.clone()
        } else {
            mutate_lines(&mut rng, &pristine)
        };
        fs::write(&plain_path, &input).expect("write plain");
        fs::write(
            &sealed_path,
            key.seal(&[b"signatures"], &input).expect("seal"),
        )
        .expect("write sealed");
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            let plain = Signatures::read(&plain_path).map_err(|e| e.to_string())?;
            let sealed = Signatures::open(&sealed_path, &key).map_err(|e| e.to_string())?;
            let mut got = Vec::new();
            for slot in 0..12u32 {
                let a = plain.get(slot).map_err(|e| e.to_string())?;
                let b = sealed.get(slot).map_err(|e| e.to_string())?;
                got.push((
                    slot,
                    a.map(|s| (s.bytes, s.key_id)),
                    b.map(|s| (s.bytes, s.key_id)),
                ));
            }
            Ok::<_, String>(got)
        }));
        let fail = |what: &str| -> ! {
            let saved = std::env::temp_dir().join(format!("icarus-f11-signature-index-{i}.bin"));
            let _ = fs::write(&saved, &input);
            panic!(
                "signature index retrieval: {what} at iteration {i}, input saved to {}",
                saved.display()
            )
        };
        let answer = match outcome {
            Err(_) => fail("panic"),
            Ok(answer) => answer,
        };
        match answer {
            // A file that cannot be read back is an error, never a wrong answer; it cannot
            // arise from this input, so it is a failure here.
            Err(e) => fail(&format!("the index refused its own file: {e}")),
            Ok(rows) => {
                for (slot, plain_got, sealed_got) in rows {
                    let want = reference(&input, slot);
                    if plain_got != want || sealed_got != want {
                        fail(&format!(
                            "slot {slot} was read as a line other than its last well-formed one"
                        ));
                    }
                    checked += 1;
                }
            }
        }
    }
    eprintln!("[fuzz] signature index retrieval: {n} iterations, {checked} slot answers checked, no panic, no hang");
}
