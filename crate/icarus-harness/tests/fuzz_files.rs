//! Seeded mutation fuzzing of the files the harness reads back (F11): the manifest and the
//! repository policy (YAML), and a stored snapshot (JSON). Each file is mutated in place, the
//! readers run on it, and the original is put back. A reader may refuse; a panic or a hang is a
//! failure. Runs in release; `ICARUS_FUZZ_ITERATIONS=n` multiplies the counts. A failing input
//! is saved to the temp folder.

use std::fs;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use icarus_harness::{
    init, load_manifest, load_repository_policy, read_snapshot, write_snapshot, InitOptions,
};
use serde_json::json;

const SNAPSHOT: &str = "fuzz/state.json";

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

/// Byte-level and text-level changes: a text format (YAML, JSON) is mostly hit by the second
/// kind, which keeps the file readable while changing its values, keys and structure.
fn mutate(rng: &mut Rng, base: &[u8]) -> Vec<u8> {
    let mut out = base.to_vec();
    for _ in 0..1 + rng.below(4) {
        let at = rng.below(out.len().max(1));
        match rng.below(10) {
            0 if !out.is_empty() => out[at] ^= 1 << rng.below(8),
            1 if !out.is_empty() => out[at] = rng.next() as u8,
            2 if !out.is_empty() => out[at] = b' ' + (rng.below(95) as u8),
            3 if !out.is_empty() => {
                const SYNTAX: &[u8] = b"{}[]:,\"'-\n#&*!|>?";
                out[at] = SYNTAX[rng.below(SYNTAX.len())];
            }
            4 if !out.is_empty() => {
                let width = (rng.below(12) + 1).min(out.len() - at);
                let value = EXTREMES[rng.below(EXTREMES.len())].to_string();
                out.splice(at..at + width, value.into_bytes());
            }
            5 => out.truncate(at),
            6 => out.extend((0..1 + rng.below(32)).map(|_| b' ' + rng.below(95) as u8)),
            7 if !out.is_empty() => {
                let len = 1 + rng.below(out.len() - at);
                out.drain(at..at + len);
            }
            8 if !out.is_empty() => {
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

/// The files the readers take: named by their last component.
fn find(dir: &Path, name_is: &dyn Fn(&str) -> bool, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("dir") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            if path.file_name().is_some_and(|n| n != ".git") {
                find(&path, name_is, out);
            }
        } else if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(name_is)
        {
            out.push(path);
        }
    }
}

fn repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    fs::write(dir.path().join(".git"), "gitdir: fake\n").expect("git marker");
    init(
        dir.path(),
        InitOptions {
            agents: vec!["claude".into()],
        },
    )
    .expect("init");
    write_snapshot(
        dir.path(),
        SNAPSHOT,
        json!({"seq": 1, "items": ["alpha", "beta"], "note": "a stored snapshot"}),
    )
    .expect("snapshot");
    dir
}

/// Run every reader the harness has for these files. True when the manifest and the policy
/// were read; a refusal is an ordinary answer.
fn read_all(root: &Path) -> bool {
    let manifest = load_manifest(root).is_ok();
    let _ = load_repository_policy(root);
    let _ = read_snapshot(root, SNAPSHOT);
    manifest
}

#[test]
fn fuzz_harness_manifest_policy_and_snapshot_files() {
    let dir = repo();
    let root = dir.path();
    let mut targets = Vec::new();
    find(
        root,
        &|n| matches!(n, "manifest.yaml" | "default.yaml" | "state.json"),
        &mut targets,
    );
    targets.retain(|p| {
        p.components()
            .all(|c| c.as_os_str() != "schemas" && c.as_os_str() != ".git")
    });
    assert!(targets.len() >= 3, "found {targets:?}");

    let per_file = scale(2_000);
    for path in targets {
        let pristine = fs::read(&path).expect("read");
        let label = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .display()
            .to_string();
        let mut rng = Rng(0x4A2D ^ label.len() as u64);
        let mut read_ok = 0;
        for i in 0..per_file {
            let input = if i == 0 {
                pristine.clone()
            } else {
                mutate(&mut rng, &pristine)
            };
            fs::write(&path, &input).expect("write mutated");
            let started = Instant::now();
            let outcome = catch_unwind(AssertUnwindSafe(|| read_all(root)));
            let took = started.elapsed();
            fs::write(&path, &pristine).expect("restore");
            if outcome.is_err() || took > Duration::from_secs(2) {
                let saved: PathBuf = std::env::temp_dir().join(format!(
                    "icarus-fuzz-harness-{}-{i}.bin",
                    label.replace(['/', '\\', '.'], "_")
                ));
                let _ = fs::write(&saved, &input);
                panic!(
                    "{label}: {} at iteration {i}, input saved to {}",
                    if outcome.is_err() { "panic" } else { "hang" },
                    saved.display()
                );
            }
            read_ok += usize::from(outcome.unwrap_or(false));
        }
        eprintln!(
            "[fuzz] harness {label}: {per_file} iterations, the manifest read in {read_ok}, no panic, no hang"
        );
    }
    // The original still reads after the fuzzing.
    assert!(read_all(root));
    assert_eq!(
        read_snapshot(root, SNAPSHOT)
            .expect("snapshot")
            .expect("present")["seq"],
        1
    );
}
