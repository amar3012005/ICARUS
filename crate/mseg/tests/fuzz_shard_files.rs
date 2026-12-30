//! Seeded mutation fuzzing of the files of a plain shard (F11): `shard.amr` (header and slots),
//! `shard.vec` (vectors), `shard.txt` (the variable text region) and `shard.edg` (edges). Each
//! file is mutated, the shard is opened and read. Opening may refuse, a read may refuse; a panic,
//! an abort or a hang is a failure. Runs in release; `ICARUS_FUZZ_ITERATIONS=n` multiplies the
//! counts. A failing input is saved to the temp folder.

use std::fs;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use mseg::{Filter, MemoryInput, Shard};

const DIM: usize = 8;
const ORG: &str = "acme";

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

/// Every file of a folder, by name.
fn files_of(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out: Vec<(String, Vec<u8>)> = fs::read_dir(dir)
        .expect("dir")
        .map(|e| e.expect("entry").path())
        .filter(|p| p.is_file())
        .filter(|p| p.file_name().is_some_and(|n| n != "shard.lock"))
        .map(|p| {
            (
                p.file_name().expect("name").to_string_lossy().into_owned(),
                fs::read(&p).expect("read"),
            )
        })
        .collect();
    out.sort();
    out
}

fn populate(root: &Path) {
    let mut shard = Shard::open(root, ORG, DIM).expect("open");
    let segment = shard.segment();
    for i in 0..40u32 {
        let text = format!(
            "record {i} {}",
            "padding ".repeat(1 + (i as usize * 7) % 23)
        );
        let vector: Vec<f32> = (0..DIM)
            .map(|d| ((i + d as u32) % 11) as f32 - 5.0)
            .collect();
        let mut mem = MemoryInput::new(text, vector);
        mem.adjacency[0] = (i + 1) % 40;
        mem.adjacency[1] = (i + 2) % 40;
        segment.insert(mem).expect("insert");
    }
    segment.delete(3).expect("delete");
    segment.add_edge(0, 5, 2, 9).expect("edge");
    segment.add_edge(0, 6, 2, 9).expect("edge");
    segment.flush().expect("flush");
}

/// Open the work copy and read it: every slot, and a recall. True when the shard opened.
fn open_and_read(work: &Path) -> bool {
    let Ok(mut shard) = Shard::open(work, ORG, DIM) else {
        return false;
    };
    let count = shard.segment().slot_count();
    for slot in 0..count.min(64) {
        let _ = shard.segment().get(slot);
    }
    let _ = shard.segment().recall(&[1.0; DIM], &Filter::default(), 5);
    true
}

fn copy_into(from: &[(String, Vec<u8>)], dir: &Path) {
    let _ = fs::remove_dir_all(dir);
    fs::create_dir_all(dir).expect("mkdir");
    for (name, bytes) in from {
        fs::write(dir.join(name), bytes).expect("write");
    }
}

#[test]
fn fuzz_plain_shard_files() {
    let root = tempfile::tempdir().expect("tempdir");
    let pristine = root.path().join("pristine");
    populate(&pristine);
    let shard_dir = pristine.join(ORG);
    let files = files_of(&shard_dir);
    let work_root = root.path().join("work");
    let per_file = scale(3_000);
    for (name, bytes) in files {
        if !matches!(
            name.as_str(),
            "shard.amr" | "shard.vec" | "shard.txt" | "shard.edg"
        ) {
            continue;
        }
        let mut rng = Rng(0xF00D ^ name.len() as u64);
        let mut accepted = 0;
        for i in 0..per_file {
            let input = if i == 0 {
                bytes.clone()
            } else {
                mutate(&mut rng, &bytes)
            };
            let mut copy = files_of(&shard_dir);
            copy.retain(|(n, _)| *n != name);
            copy.push((name.clone(), input.clone()));
            copy_into(&copy, &work_root.join(ORG));
            let started = Instant::now();
            let outcome = catch_unwind(AssertUnwindSafe(|| open_and_read(&work_root)));
            let took = started.elapsed();
            if outcome.is_err() || took > Duration::from_secs(2) {
                let saved: PathBuf =
                    std::env::temp_dir().join(format!("icarus-fuzz-shard-{name}-{i}.bin"));
                let _ = fs::write(&saved, &input);
                panic!(
                    "{name}: {} at iteration {i}, input saved to {}",
                    if outcome.is_err() { "panic" } else { "hang" },
                    saved.display()
                );
            }
            accepted += usize::from(outcome.unwrap_or(false));
        }
        eprintln!("[fuzz] plain shard {name}: {per_file} iterations, {accepted} opened, no panic, no hang");
    }
}

/// Regression (F11): a damaged vector gives a NaN score. It must neither panic the ranking
/// nor come first in a recall.
#[test]
fn a_nan_score_neither_panics_the_ranking_nor_ranks_first() {
    let root = tempfile::tempdir().expect("tempdir");
    let mut shard = Shard::open(root.path(), ORG, DIM).expect("open");
    let segment = shard.segment();
    segment
        .insert(MemoryInput::new("good", vec![1.0; DIM]))
        .expect("insert good");
    segment
        .insert(MemoryInput::new(
            "other",
            vec![0.5, -1.0, 0.25, 0.0, 1.0, -0.5, 0.75, 0.1],
        ))
        .expect("insert other");
    segment
        .insert(MemoryInput::new("nan", vec![f32::NAN; DIM]))
        .expect("insert nan");
    let hits = segment
        .recall(&[1.0; DIM], &Filter::default(), 5)
        .expect("recall must not fail");
    assert!(
        hits.iter().all(|h| h.score.is_finite()),
        "a NaN score was returned"
    );
    assert!(
        hits.iter().all(|h| h.text != "nan"),
        "the damaged record was returned"
    );
    assert_eq!(hits.first().map(|h| h.text.as_str()), Some("good"));
}
