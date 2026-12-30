//! Seeded mutation fuzzing of the encrypted files of a segment (F11): the chunk files of the
//! vectors region and of the edges region (`sealed/1-…` and `sealed/3-…`), and the sealed
//! `index`. Each mutated file is opened and read: every slot, its vector and its edges, and a
//! recall. Opening may refuse and a read may refuse; a panic, an abort or a hang is a failure.
//! A chunk is authenticated before its bytes are parsed, so a changed chunk should be refused
//! at open or at the read that needs it. Runs in release; `ICARUS_FUZZ_ITERATIONS=n` multiplies
//! the counts. A failing input is saved to the temp folder.

use std::fs;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use mseg::{Filter, MemoryInput, Segment};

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

const EXTREMES: [u64; 9] = [
    0,
    1,
    2,
    0xff,
    0xffff,
    0x7fff_ffff,
    0x8000_0000,
    0xffff_ffff,
    u64::MAX,
];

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

fn scale(base: usize) -> usize {
    base * std::env::var("ICARUS_FUZZ_ITERATIONS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
}

/// Every file under `dir`, by path relative to it.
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

/// An encrypted segment with vectors, text, edges (one slot spills its edges to the overflow
/// region) and a deleted slot.
fn populate(dir: &Path) {
    let mut seg = Segment::create_sealed(dir, NAME, DIM, &KEY, TENANT, STORE).expect("create");
    for i in 0..60u32 {
        let text = format!(
            "record {i} {}",
            "padding ".repeat(1 + (i as usize * 7) % 23)
        );
        let vector: Vec<f32> = (0..DIM)
            .map(|d| ((i + d as u32) % 11) as f32 - 5.0)
            .collect();
        seg.insert(MemoryInput::new(text, vector)).expect("insert");
    }
    seg.delete(3).expect("delete");
    for target in 5..12u32 {
        seg.add_edge(0, target, 2, 9).expect("edge");
    }
    seg.add_edge(1, 2, 2, 9).expect("edge");
    seg.flush().expect("flush");
}

/// Open the work copy and read it: every slot, its vector and edges, and a recall. Returns what
/// was read, or `None` when the store refused. A read that refuses is left out of what is
/// returned, so a partly readable store is compared on what it gives.
fn open_and_read(work: &Path) -> Option<String> {
    let Ok(mut seg) = Segment::open_sealed(work, NAME, &KEY, TENANT) else {
        return None;
    };
    let mut seen = String::new();
    let count = seg.slot_count();
    for slot in 0..count.min(64) {
        if let Ok(hit) = seg.get(slot) {
            seen.push_str(&format!("{slot}:{};", hit.text));
        }
        if let Ok(v) = seg.read_vector(slot as usize) {
            seen.push_str(&format!("v{slot}:{:?};", v));
        }
        if let Ok(edges) = seg.slot_edges(slot) {
            seen.push_str(&format!("e{slot}:{:?};", edges));
        }
    }
    if let Ok(hits) = seg.recall(&[1.0; DIM], &Filter::default(), 5) {
        seen.push_str(&format!(
            "r:{:?}",
            hits.iter().map(|h| h.slot_id).collect::<Vec<_>>()
        ));
    }
    Some(seen)
}

#[test]
fn fuzz_encrypted_vector_edge_and_index_files() {
    let root = tempfile::tempdir().expect("tempdir");
    let pristine = root.path().join("pristine");
    populate(&pristine);
    let sealed_dir = Path::new("sealed");
    let all = tree(&pristine);
    let targets: Vec<(PathBuf, Vec<u8>)> = all
        .iter()
        .filter(|(rel, _)| {
            let name = rel.file_name().map(|n| n.to_string_lossy().into_owned());
            rel.starts_with(sealed_dir)
                && name.is_some_and(|n| n == "index" || n.starts_with("1-") || n.starts_with("3-"))
        })
        .cloned()
        .collect();
    assert!(
        targets.len() >= 3,
        "the store has vector, edge and index files: {:?}",
        targets.iter().map(|(p, _)| p.clone()).collect::<Vec<_>>()
    );
    let work = root.path().join("work");
    let expected = open_and_read(&pristine).expect("the pristine store opens");
    let per_file = scale(1_500);
    for (rel, bytes) in targets {
        let mut rng = Rng(0xE2C5 ^ rel.to_string_lossy().len() as u64);
        let mut opened = 0;
        let mut bytes_changed_but_read = 0;
        for i in 0..per_file {
            let input = if i == 0 {
                bytes.clone()
            } else {
                mutate(&mut rng, &bytes)
            };
            let mut copy = all.clone();
            copy.retain(|(p, _)| *p != rel);
            copy.push((rel.clone(), input.clone()));
            write_tree(&copy, &work);
            let started = Instant::now();
            let outcome = catch_unwind(AssertUnwindSafe(|| open_and_read(&work)));
            let took = started.elapsed();
            // A panic, a hang, or a store that reads back different content than it held.
            let changed_content = matches!(&outcome, Ok(Some(seen)) if *seen != expected);
            if outcome.is_err() || took > Duration::from_secs(2) || changed_content {
                let name = rel.to_string_lossy().replace(['/', '\\'], "_");
                let saved: PathBuf =
                    std::env::temp_dir().join(format!("icarus-fuzz-sealed-{name}-{i}.bin"));
                let _ = fs::write(&saved, &input);
                panic!(
                    "{}: {} at iteration {i}, input saved to {}",
                    rel.display(),
                    if outcome.is_err() {
                        "panic"
                    } else if changed_content {
                        "a changed file read back as different content"
                    } else {
                        "hang"
                    },
                    saved.display()
                );
            }
            if matches!(outcome, Ok(Some(_))) {
                opened += 1;
                if input != bytes {
                    // A changed file that still reads back as the original content: reported.
                    bytes_changed_but_read += 1;
                }
            }
        }
        eprintln!(
            "[fuzz] encrypted {}: {per_file} iterations, {opened} opened with the original content \
             ({bytes_changed_but_read} of them with changed bytes), no panic, no hang",
            rel.display()
        );
    }
}
