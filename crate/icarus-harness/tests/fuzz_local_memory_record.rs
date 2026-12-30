//! Seeded mutation fuzzing of the memory line shown by `display_local_memory_record` (F11).
//!
//! A record of the repository-local AMR shard holds one JSON envelope (`id`, `title`, `content`,
//! `is_latest`). The harness shows it to a task through `build_context`. Each iteration rewrites
//! that record's text with a mutated envelope in the real shard, reads the context pack, and
//! restores the original. A record that is not shown is refused or reported: the pack carries
//! either the recalled record or a `local_memory_recall` item saying why nothing was recalled. A
//! panic or a hang is a failure. Runs in release; `ICARUS_FUZZ_ITERATIONS=n` multiplies the
//! counts. A failing input is saved to the temp folder.

use std::fs;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use icarus_harness::{build_context, init, start_task, InitOptions, TaskContract};
use mseg::{MemoryInput, Shard};
use serde_json::json;

/// The shard is named after the repository folder, as the harness derives it.
const ORG: &str = "fuzz-local-memory";
const DIM: usize = 4;
const ENVELOPE: &str = r#"{"id":"mem-1","title":"Orbital cache","content":"The orbital cache invalidation path is owned by src/cache.rs.","is_latest":true,"tags":["verified"]}"#;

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

const EXTREMES: [u64; 6] = [0, 1, 0xff, 0x7fff_ffff, 0xffff_ffff, u64::MAX];

/// Byte-level and JSON-level changes to the envelope.
fn mutate(rng: &mut Rng, base: &[u8]) -> Vec<u8> {
    let mut out = base.to_vec();
    for _ in 0..1 + rng.below(4) {
        let at = rng.below(out.len().max(1));
        match rng.below(9) {
            0 if !out.is_empty() => out[at] ^= 1 << rng.below(8),
            1 if !out.is_empty() => out[at] = rng.next() as u8,
            2 if !out.is_empty() => {
                const SYNTAX: &[u8] = b"{}[]:,\"'-\n#&*!|>?\\";
                out[at] = SYNTAX[rng.below(SYNTAX.len())];
            }
            3 if !out.is_empty() => {
                let width = (rng.below(12) + 1).min(out.len() - at);
                let value = EXTREMES[rng.below(EXTREMES.len())].to_string();
                out.splice(at..at + width, value.into_bytes());
            }
            4 => out.truncate(at),
            5 => out.extend((0..1 + rng.below(32)).map(|_| b' ' + rng.below(95) as u8)),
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
        out.push(b'\n');
    }
    out
}

fn scale(base: usize) -> usize {
    base * std::env::var("ICARUS_FUZZ_ITERATIONS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
}

fn contract() -> TaskContract {
    TaskContract {
        allowed_paths: vec!["src/**".into()],
        forbidden_paths: vec!["secrets/**".into()],
        acceptance_criteria: json!([]),
        risk: "low".into(),
        budgets: json!({"wall_time_minutes": 30}),
        authority: "local".into(),
        external_write_policy: "approval_required".into(),
        decision_references: Vec::new(),
        task_type: None,
    }
}

/// A repository whose folder name is the shard's organisation.
fn repo() -> (tempfile::TempDir, PathBuf) {
    let outer = tempfile::tempdir().expect("tempdir");
    let root = outer.path().join(ORG);
    fs::create_dir_all(&root).expect("repository folder");
    fs::write(root.join(".git"), "gitdir: fake\n").expect("git marker");
    init(&root, InitOptions::default()).expect("init");
    (outer, root)
}

fn data_root(root: &Path) -> PathBuf {
    root.join(".icarus/data")
}

/// The local memory items of the context pack: how many records were recalled, and whether the
/// pack reports the recall at all. A refused build is an ordinary answer.
fn local_memory(root: &Path, task_id: &str) -> Result<(usize, bool), String> {
    let pack = build_context(root, task_id, 20_000).map_err(|error| error.to_string())?;
    let hits = pack
        .items
        .iter()
        .filter(|item| item.kind == "local_memory_evidence")
        .count();
    let reported = pack
        .items
        .iter()
        .any(|item| item.kind == "local_memory_evidence" || item.kind == "local_memory_recall");
    Ok((hits, reported))
}

fn save(i: usize, input: &[u8]) -> PathBuf {
    let saved = std::env::temp_dir().join(format!("icarus-fuzz-local-memory-{i}.bin"));
    let _ = fs::write(&saved, input);
    saved
}

#[test]
fn fuzz_local_memory_record_line() {
    let (_outer, root) = repo();
    let slot = {
        let mut shard = Shard::open(&data_root(&root), ORG, DIM).expect("open the shard");
        let slot = shard
            .segment()
            .insert(MemoryInput::new(ENVELOPE, vec![0.0; DIM]))
            .expect("insert the record");
        shard.segment().flush().expect("flush");
        slot
    };
    let task = start_task(&root, "repair orbital cache invalidation", contract()).expect("task");
    let (pristine_hits, _) = local_memory(&root, &task.task_id).expect("the pristine record reads");
    assert_eq!(pristine_hits, 1, "the pristine record is recalled");

    let count = scale(2_000);
    let mut rng = Rng(0x3D1A);
    let mut shown = 0;
    for i in 0..count {
        let text = if i == 0 {
            ENVELOPE.to_string()
        } else {
            String::from_utf8_lossy(&mutate(&mut rng, ENVELOPE.as_bytes())).into_owned()
        };
        {
            let mut shard = Shard::open(&data_root(&root), ORG, DIM).expect("open the shard");
            shard
                .segment()
                .rewrite_text(slot, &text)
                .expect("write the record text");
            shard.segment().flush().expect("flush");
        }
        let started = Instant::now();
        let outcome = catch_unwind(AssertUnwindSafe(|| local_memory(&root, &task.task_id)));
        let took = started.elapsed();
        if outcome.is_err() || took > Duration::from_secs(2) {
            let saved = save(i, text.as_bytes());
            panic!(
                "local memory line: {} at iteration {i}, input saved to {}",
                if outcome.is_err() { "panic" } else { "hang" },
                saved.display()
            );
        }
        if let Ok((hits, reported)) = outcome.expect("no panic") {
            if !reported {
                let saved = save(i, text.as_bytes());
                panic!(
                    "local memory line: a damaged record was neither shown nor reported at iteration {i}; input saved to {}",
                    saved.display()
                );
            }
            shown += usize::from(hits > 0);
        }
    }
    // The original is put back and still reads.
    {
        let mut shard = Shard::open(&data_root(&root), ORG, DIM).expect("open the shard");
        shard
            .segment()
            .rewrite_text(slot, ENVELOPE)
            .expect("restore the record text");
        shard.segment().flush().expect("flush");
    }
    let (restored, _) = local_memory(&root, &task.task_id).expect("the restored record reads");
    assert_eq!(restored, 1, "the restored record is recalled");
    eprintln!("[fuzz] local memory line: {count} iterations, {shown} shown, no panic, no hang");
}
