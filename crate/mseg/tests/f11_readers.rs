//! Seeded mutation tests for the readers that F11 still listed as unfuzzed in `mseg`. Each test
//! changes the bytes of one input, then drives the reader itself (not a shared decoder), with
//! 2,000 seeded iterations. A refusal is an ordinary answer; a panic, a hang or an answer the
//! input does not license is a failure, and the input is saved to the temp folder.
//!
//! * `read_live_texts_read_only`: the plain scanner over `.amr`, `.txt`, `.vec` and `.edg`.
//! * `read_live_texts_sealed`: the encrypted scanner over the index and the text and slot chunk
//!   files. Authenticated content: an answer must hold the pristine text.
//! * `slot_edges` over the plain `.edg` overflow region.
//! * `Sealed::open` and its decoded manifest: the manifest is re-sealed with the store key after
//!   each change, so the decoder itself reads the change.
//! * `Segment::pq_codebook` (`load_codebook`): the plain `.mpq` file.
//!
//! `ICARUS_FUZZ_ITERATIONS=n` multiplies the counts.

use std::fs;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use icarus_crypto::seal::StoreKey;
use mseg::{
    read_live_texts_read_only, read_live_texts_sealed, Filter, MemoryInput, ReadOnlyRecord, Segment,
};

const ITERATIONS: usize = 2_000;
const DIM: usize = 8;
const NAME: &str = "shard";
const TENANT: &str = "acme";
const STORE: [u8; 16] = [7; 16];
const KEY: [u8; 32] = [42; 32];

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
    0xff,
    0xffff,
    0x7fff_ffff,
    0x8000_0000,
    0xffff_ffff,
    0x1_0000_0000,
    u64::MAX,
];

/// One to four edits: bit flips, byte changes, extreme integers over 4 or 8 bytes (length and
/// count fields), cuts, extensions, removals and repeated ranges.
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
            5 => out.extend((0..1 + rng.below(64)).map(|_| rng.next() as u8)),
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

/// Every file under `dir` except the lock, by path relative to it.
fn tree(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in fs::read_dir(&d).expect("dir") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file() && path.file_name().is_some_and(|n| n != "shard.lock") {
                let rel = path.strip_prefix(dir).expect("under dir").to_path_buf();
                out.push((rel, fs::read(&path).expect("read")));
            }
        }
    }
    out.sort();
    out
}

fn write_tree(files: &[(PathBuf, Vec<u8>)], dir: &Path) {
    let _ = fs::remove_dir_all(dir);
    for (rel, bytes) in files {
        let path = dir.join(rel);
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(path, bytes).expect("write");
    }
}

/// Run `read` on `iterations` mutations of `target` inside the store `all`. `read` returns
/// `None` for a refusal, or `Some(answer)`; `accept` says whether an answer is licensed by the
/// input. Returns how many inputs were answered.
#[allow(clippy::too_many_arguments)]
fn drive<T>(
    label: &str,
    all: &[(PathBuf, Vec<u8>)],
    target: &Path,
    seed: u64,
    iterations: usize,
    work: &Path,
    read: impl Fn(&Path) -> Option<T>,
    accept: impl Fn(&T) -> Result<(), String>,
) -> usize {
    let bytes = all
        .iter()
        .find(|(rel, _)| rel == target)
        .map(|(_, b)| b.clone())
        .unwrap_or_else(|| panic!("{label}: {} is in the store", target.display()));
    let mut rng = Rng(seed | 1);
    let mut answered = 0;
    for i in 0..iterations {
        let input = if i == 0 {
            bytes.clone()
        } else {
            mutate(&mut rng, &bytes)
        };
        let mut copy: Vec<(PathBuf, Vec<u8>)> = all.to_vec();
        copy.retain(|(p, _)| p != target);
        copy.push((target.to_path_buf(), input.clone()));
        write_tree(&copy, work);
        let started = Instant::now();
        let outcome = catch_unwind(AssertUnwindSafe(|| read(work)));
        let took = started.elapsed();
        let fail = |what: &str| -> ! {
            let name = target.to_string_lossy().replace(['/', '\\'], "_");
            let saved = std::env::temp_dir().join(format!("icarus-f11-{name}-{i}.bin"));
            let _ = fs::write(&saved, &input);
            panic!(
                "{label}: {what} at iteration {i} on {}, input saved to {}",
                target.display(),
                saved.display()
            )
        };
        let answer = match outcome {
            Err(_) => fail("panic"),
            Ok(_) if took > Duration::from_secs(2) => fail("hang"),
            Ok(answer) => answer,
        };
        if let Some(value) = &answer {
            if let Err(why) = accept(value) {
                fail(&why);
            }
            answered += 1;
        }
    }
    eprintln!(
        "[fuzz] {label} {}: {iterations} iterations, {answered} answered, no panic, no hang",
        target.display()
    );
    answered
}

fn scale(base: usize) -> usize {
    base * std::env::var("ICARUS_FUZZ_ITERATIONS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
}

/// A plain store: 60 memories, one deleted, one without text, and edges that spill past the
/// inline ones (slots 0 and 1 hold more edges than EDGE_SLOTS).
fn populate_plain(dir: &Path) {
    let mut seg = Segment::create(dir, NAME, DIM).expect("create");
    for i in 0..60u32 {
        let text = format!(
            "plain record {i} {}",
            "padding ".repeat(1 + (i as usize * 7) % 23)
        );
        let vector: Vec<f32> = (0..DIM)
            .map(|d| ((i + d as u32) % 11) as f32 - 5.0)
            .collect();
        seg.insert(MemoryInput::new(text, vector)).expect("insert");
    }
    seg.insert(MemoryInput::new(String::new(), vec![0.5; DIM]))
        .expect("insert without text");
    seg.delete(3).expect("delete");
    for target in 5..14u32 {
        seg.add_edge(0, target, 2, 9).expect("edge");
    }
    for target in 2..9u32 {
        seg.add_edge(1, target, 1, 4).expect("edge");
    }
    seg.flush().expect("flush");
}

/// The same kind of store, encrypted.
fn populate_sealed(dir: &Path) {
    let mut seg = Segment::create_sealed(dir, NAME, DIM, &KEY, TENANT, STORE).expect("create");
    for i in 0..60u32 {
        let text = format!(
            "sealed record {i} {}",
            "padding ".repeat(1 + (i as usize * 7) % 23)
        );
        let vector: Vec<f32> = (0..DIM)
            .map(|d| ((i + d as u32) % 11) as f32 - 5.0)
            .collect();
        seg.insert(MemoryInput::new(text, vector)).expect("insert");
    }
    seg.delete(3).expect("delete");
    seg.add_edge(0, 5, 2, 9).expect("edge");
    seg.flush().expect("flush");
}

fn text_of(records: &[ReadOnlyRecord]) -> Vec<(u32, String)> {
    records
        .iter()
        .map(|r| (r.slot_id, r.text.clone()))
        .collect()
}

/// Plain scanner: no panic, no hang, and nothing larger than the format allows comes back. The
/// plain files carry no content authentication; the ledger above them is what checks content.
#[test]
fn fuzz_read_live_texts_read_only_scanner() {
    let root = tempfile::tempdir().expect("tempdir");
    let pristine = root.path().join("pristine");
    populate_plain(&pristine);
    let all = tree(&pristine);
    let work = root.path().join("work");
    let n = scale(ITERATIONS);
    for file in ["shard.amr", "shard.txt", "shard.vec", "shard.edg"] {
        drive(
            "read_live_texts_read_only",
            &all,
            Path::new(file),
            0x5EED ^ file.len() as u64,
            n,
            &work,
            |dir| read_live_texts_read_only(dir, NAME).ok(),
            |records| {
                if records.len() > 4096 {
                    return Err("more records than the slot region can hold".into());
                }
                if records.iter().any(|r| r.text.len() > mseg::MAX_TEXT_BYTES) {
                    return Err("a text longer than the format allows".into());
                }
                Ok(())
            },
        );
    }
}

/// Encrypted scanner: every text it returns must be the text the store holds, because each
/// chunk is authenticated before it is read.
#[test]
fn fuzz_read_live_texts_sealed_scanner() {
    let root = tempfile::tempdir().expect("tempdir");
    let pristine = root.path().join("pristine");
    populate_sealed(&pristine);
    let all = tree(&pristine);
    let expected =
        text_of(&read_live_texts_sealed(&pristine, NAME, &KEY, TENANT).expect("pristine"));
    assert!(!expected.is_empty());
    let work = root.path().join("work");
    let n = scale(ITERATIONS);
    let targets: Vec<PathBuf> = all
        .iter()
        .map(|(rel, _)| rel.clone())
        .filter(|rel| {
            let name = rel
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            rel.starts_with("sealed")
                && (name == "index" || name.starts_with("0-") || name.starts_with("2-"))
        })
        .collect();
    assert!(targets.len() >= 3, "targets: {targets:?}");
    for target in targets {
        let seed = 0xA5ED ^ target.to_string_lossy().len() as u64;
        drive(
            "read_live_texts_sealed",
            &all,
            &target,
            seed,
            n,
            &work,
            |dir| {
                read_live_texts_sealed(dir, NAME, &KEY, TENANT)
                    .ok()
                    .map(|r| text_of(&r))
            },
            |got| {
                for (slot, text) in got {
                    let held = expected.iter().find(|(s, _)| s == slot).map(|(_, t)| t);
                    if held != Some(text) {
                        return Err(format!(
                            "slot {slot} read back a text the store does not hold"
                        ));
                    }
                }
                Ok(())
            },
        );
    }
}

/// `slot_edges` on a plain store, through the slot header and the overflow region. Every slot
/// is read; a refusal or an answer is ordinary, a panic or a hang is not.
#[test]
fn fuzz_plain_overflow_edges_through_slot_edges() {
    let root = tempfile::tempdir().expect("tempdir");
    let pristine = root.path().join("pristine");
    populate_plain(&pristine);
    let all = tree(&pristine);
    let work = root.path().join("work");
    let n = scale(ITERATIONS);
    for file in ["shard.edg", "shard.amr"] {
        drive(
            "slot_edges (overflow)",
            &all,
            Path::new(file),
            0xED6E ^ file.len() as u64,
            n,
            &work,
            |dir| {
                let seg = Segment::open(dir, NAME).ok()?;
                let mut out = Vec::new();
                for slot in 0..seg.slot_count().min(64) {
                    if let Ok(edges) = seg.slot_edges(slot) {
                        out.push((slot, edges));
                    }
                }
                Some(out)
            },
            |edges| {
                if edges.iter().any(|(_, e)| e.len() > 65_536) {
                    return Err("more edges than the overflow region can hold".into());
                }
                Ok(())
            },
        );
    }
}

/// `Sealed::open` and its decoded index manifest. The manifest is read under the store key, so
/// a changed manifest is re-sealed under that key and the decoder itself reads the change. A
/// store that opens must read back the texts it holds.
#[test]
fn fuzz_sealed_manifest_decoder_resealed() {
    let root = tempfile::tempdir().expect("tempdir");
    let pristine = root.path().join("pristine");
    populate_sealed(&pristine);
    let all = tree(&pristine);
    let index = all
        .iter()
        .find(|(rel, _)| rel == Path::new("sealed/index"))
        .map(|(_, b)| b.clone())
        .expect("index");
    let store: [u8; 16] = index[8..24].try_into().expect("store id");
    let key = StoreKey::new(&KEY, &store, TENANT);
    let manifest = key
        .open(&[b"index"], &index[24..])
        .expect("the pristine manifest opens");
    let expected =
        text_of(&read_live_texts_sealed(&pristine, NAME, &KEY, TENANT).expect("pristine"));
    let n = scale(ITERATIONS);
    let work = root.path().join("work");
    let mut rng = Rng(0x4D41_4E49);
    let mut opened = 0usize;
    for i in 0..n {
        let changed: Vec<u8> = if i == 0 {
            manifest.to_vec()
        } else {
            mutate(&mut rng, &manifest)
        };
        let sealed = key.seal(&[b"index"], &changed).expect("seal");
        let mut index_bytes = index[..24].to_vec();
        index_bytes.extend_from_slice(&sealed);
        let mut copy = all.clone();
        copy.retain(|(p, _)| p != Path::new("sealed/index"));
        copy.push((PathBuf::from("sealed/index"), index_bytes));
        write_tree(&copy, &work);
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            Segment::open_sealed(&work, NAME, &KEY, TENANT)
                .ok()
                .map(|mut seg| {
                    let mut seen = Vec::new();
                    for slot in 0..seg.slot_count().min(64) {
                        if let Ok(hit) = seg.get(slot) {
                            seen.push((slot, hit.text));
                        }
                    }
                    let _ = seg.recall(&[1.0; DIM], &Filter::default(), 5);
                    seen
                })
        }));
        let fail = |what: &str| -> ! {
            let saved = std::env::temp_dir().join(format!("icarus-f11-manifest-{i}.bin"));
            let _ = fs::write(&saved, &changed);
            panic!(
                "sealed manifest: {what} at iteration {i}, manifest saved to {}",
                saved.display()
            )
        };
        let answer = match outcome {
            Err(_) => fail("panic"),
            Ok(answer) => answer,
        };
        if let Some(seen) = answer {
            opened += 1;
            for (slot, text) in &seen {
                let held = expected.iter().find(|(s, _)| s == slot).map(|(_, t)| t);
                if held != Some(text) {
                    fail(&format!(
                        "it opened and read slot {slot} as a text the store does not hold"
                    ));
                }
            }
        }
    }
    eprintln!("[fuzz] sealed manifest decoder: {n} iterations, {opened} opened, no panic, no hang");
}

/// `load_codebook`, reached through `pq_codebook`: the plain `.mpq` codebook of a trained segment.
#[test]
fn fuzz_pq_codebook_file_through_pq_codebook() {
    let root = tempfile::tempdir().expect("tempdir");
    let pristine = root.path().join("pristine");
    let dim = 64;
    {
        let mut seg = Segment::create(&pristine, NAME, dim).expect("create");
        for i in 0..400u32 {
            let v: Vec<f32> = (0..dim)
                .map(|d| (((i as usize * 31 + d * 17) % 97) as f32 - 48.0) / 48.0)
                .collect();
            seg.insert(MemoryInput::new(format!("m{i}"), v))
                .expect("insert");
        }
        seg.train_pq(2026).expect("train");
        seg.flush().expect("flush");
    }
    let all = tree(&pristine);
    let work = root.path().join("work");
    drive(
        "pq_codebook (load_codebook)",
        &all,
        Path::new("shard.mpq"),
        0x0C0D,
        scale(ITERATIONS),
        &work,
        |dir| {
            let mut seg = Segment::open(dir, NAME).ok()?;
            seg.pq_codebook().ok().map(|_| ())
        },
        |_| Ok(()),
    );
}
