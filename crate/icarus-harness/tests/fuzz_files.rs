//! Seeded mutation fuzzing of the files the harness reads back (F11): the manifest and the
//! repository policy (YAML); a stored snapshot, the task record and its contract, the checkpoint
//! log, the verification receipts, the graph receipt, the event log and head, the sealed final
//! result, a policy denial, the authority cache and sync input, the release-candidate dogfood
//! record and a stale lock owner (JSON). Each file is mutated in place, the public reader runs on
//! it, and the original is put back. A reader may refuse; a panic or a hang is a failure. Runs in
//! release; `ICARUS_FUZZ_ITERATIONS=n` multiplies the counts. A failing input is saved to the
//! temp folder.

use std::fs;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use icarus_harness::{
    authority_snapshot_digest, build_context, build_context_delta, checkpoint_task, doctor,
    explain_policy_denial, export_task, graph_source_fingerprint, init, inspect_authority_sync,
    install_authority_snapshot, load_manifest, load_repository_policy, read_snapshot,
    record_graph_receipt, release_candidate_dogfood_report, seal_task,
    start_release_candidate_dogfood, start_task, task_status, transition_task, verify_event_chain,
    write_snapshot, AuthorityDecision, AuthorityScope, AuthoritySnapshot, InitOptions,
    TaskContract, TaskRecord,
};
use serde_json::{json, Value};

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

/// Mutate `pristine` `count` times; the first run is the pristine input itself. Each input goes
/// to `run`, which answers whether the reader accepted it. A panic, or one run over two seconds,
/// fails the test and saves the input to the temp folder.
fn fuzz_bytes(
    label: &str,
    pristine: &[u8],
    count: usize,
    run: &mut dyn FnMut(&[u8]) -> bool,
) -> usize {
    let mut rng = Rng(0x4A2D ^ label.len() as u64);
    let mut accepted = 0;
    for i in 0..count {
        let input = if i == 0 {
            pristine.to_vec()
        } else {
            mutate(&mut rng, pristine)
        };
        let started = Instant::now();
        let outcome = catch_unwind(AssertUnwindSafe(|| run(&input)));
        let took = started.elapsed();
        if outcome.is_err() || took > Duration::from_secs(2) {
            let saved: PathBuf = std::env::temp_dir().join(format!(
                "icarus-fuzz-harness-{}-{i}.bin",
                label.replace(|c: char| !c.is_ascii_alphanumeric(), "_")
            ));
            let _ = fs::write(&saved, &input);
            panic!(
                "{label}: {} at iteration {i}, input saved to {}",
                if outcome.is_err() { "panic" } else { "hang" },
                saved.display()
            );
        }
        accepted += usize::from(outcome.unwrap_or(false));
    }
    eprintln!("[fuzz] harness {label}: {count} iterations, {accepted} accepted, no panic, no hang");
    accepted
}

/// Mutate one file the harness reads back: each mutated copy is written in place, read through
/// the public reader, and the original is put back. The original must still read at the end.
fn fuzz_file(label: &str, path: &Path, count: usize, read: &dyn Fn() -> bool) -> usize {
    let pristine = fs::read(path).expect("read the file to fuzz");
    let accepted = fuzz_bytes(label, &pristine, count, &mut |input: &[u8]| {
        fs::write(path, input).expect("write mutated");
        let answer = read();
        fs::write(path, &pristine).expect("restore");
        answer
    });
    assert!(read(), "{label}: the original file no longer reads");
    accepted
}

fn runtime_dir(root: &Path) -> PathBuf {
    root.join(".icarus/runtime")
}

fn criteria() -> Value {
    json!([{"id": "unit", "type": "test", "command": "npm test", "required": true}])
}

fn contract(acceptance_criteria: Value) -> TaskContract {
    TaskContract {
        allowed_paths: vec!["src/**".into()],
        forbidden_paths: vec!["secrets/**".into()],
        acceptance_criteria,
        risk: "low".into(),
        budgets: json!({"wall_time_minutes": 30}),
        authority: "local".into(),
        external_write_policy: "approval_required".into(),
        decision_references: Vec::new(),
        task_type: None,
    }
}

fn started_task(root: &Path, objective: &str) -> TaskRecord {
    start_task(root, objective, contract(criteria())).expect("start task")
}

#[test]
fn fuzz_task_record_and_contract_files() {
    let dir = repo();
    let root = dir.path();
    let task = started_task(root, "fuzz the task record");
    let task_dir = runtime_dir(root).join("tasks").join(&task.task_id);
    for name in ["task.json", "contract.v1.json"] {
        fuzz_file(
            &format!("task {name}"),
            &task_dir.join(name),
            scale(2_000),
            &|| task_status(root, &task.task_id).is_ok(),
        );
    }
}

#[test]
fn fuzz_checkpoint_log() {
    let dir = repo();
    let root = dir.path();
    let task = started_task(root, "fuzz the checkpoint log");
    checkpoint_task(
        root,
        &task.task_id,
        "planned",
        json!({"next_valid_action": "execute"}),
    )
    .expect("first checkpoint");
    checkpoint_task(root, &task.task_id, "executing", json!({})).expect("second checkpoint");
    let path = runtime_dir(root)
        .join("tasks")
        .join(&task.task_id)
        .join("checkpoints.jsonl");
    fuzz_file("checkpoint log", &path, scale(2_000), &|| {
        build_context_delta(root, &task.task_id, 1, 20_000).is_ok()
    });
}

#[test]
fn fuzz_verification_receipt_log() {
    let dir = repo();
    let root = dir.path();
    let task = started_task(root, "fuzz the verification receipts");
    let evidence = runtime_dir(root).join("evidence").join(&task.task_id);
    fs::create_dir_all(&evidence).expect("evidence folder");
    let digest = "ab".repeat(32);
    let receipt = |status: &str, exit_code: i32| {
        json!({
            "schema_version": 1,
            "task_id": task.task_id,
            "execution_id": task.execution_id,
            "criterion_id": "unit",
            "criterion_type": "test",
            "status": status,
            "command": "npm test",
            "working_directory": ".",
            "started_at": "2026-12-30T10:00:00Z",
            "finished_at": "2026-12-30T10:00:03Z",
            "exit_code": exit_code,
            "git_sha": null,
            "dirty_state_fingerprint": digest,
            "contract_digest": task.contract_digest,
            "toolchain": {},
            "output_digest": digest,
            "output_excerpt": "fixture output",
            "output_path": format!(".icarus/runtime/evidence/{}/unit.txt", task.task_id),
            "artifacts": [],
        })
        .to_string()
    };
    fs::write(
        evidence.join("commands.jsonl"),
        format!("{}\n{}\n", receipt("pass", 0), receipt("fail", 1)),
    )
    .expect("receipts");
    fuzz_file(
        "verification receipts",
        &evidence.join("commands.jsonl"),
        scale(2_000),
        &|| build_context(root, &task.task_id, 20_000).is_ok(),
    );
}

#[test]
fn fuzz_graph_receipt() {
    let dir = repo();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).expect("src");
    fs::write(root.join("src/lib.rs"), "pub fn stable() {}\n").expect("source");
    fs::create_dir_all(runtime_dir(root).join("graph")).expect("graph folder");
    fs::write(runtime_dir(root).join("graph/graph.db"), b"graph-v1").expect("graph database");
    let fingerprint = graph_source_fingerprint(root).expect("fingerprint");
    record_graph_receipt(root, fingerprint).expect("graph receipt");
    let task = started_task(root, "fuzz the graph receipt");
    fuzz_file(
        "graph receipt",
        &runtime_dir(root).join("graph/receipt.json"),
        scale(2_000),
        &|| build_context(root, &task.task_id, 20_000).is_ok(),
    );
}

#[test]
fn fuzz_event_log_and_head() {
    let dir = repo();
    let root = dir.path();
    let task = started_task(root, "fuzz the event log");
    for state in ["orienting", "contracted"] {
        transition_task(root, &task.task_id, state).expect("transition");
    }
    let repo_id = load_manifest(root).expect("manifest").repo_id;
    let chain = || {
        verify_event_chain(root, &repo_id)
            .map(|report| report.valid)
            .unwrap_or(false)
    };
    assert!(chain(), "the fresh event chain must verify");
    fuzz_file(
        "event log",
        &runtime_dir(root).join("logs/events.jsonl"),
        scale(2_000),
        &chain,
    );
    fuzz_file(
        "event head",
        &runtime_dir(root).join("state/event-head.json"),
        scale(2_000),
        &chain,
    );
}

#[test]
fn fuzz_sealed_final_result_file() {
    let dir = repo();
    let root = dir.path();
    let task = start_task(root, "fuzz the sealed receipt", contract(json!([]))).expect("start");
    for state in [
        "orienting",
        "contracted",
        "planned",
        "executing",
        "verifying",
    ] {
        transition_task(root, &task.task_id, state).expect("transition");
    }
    assert!(seal_task(root, &task.task_id).expect("seal").sealed);
    let path = runtime_dir(root)
        .join("tasks")
        .join(&task.task_id)
        .join("final-result.json");
    fuzz_file("sealed final result", &path, scale(2_000), &|| {
        export_task(root, &task.task_id, false).is_ok()
    });
}

#[test]
fn fuzz_policy_denial_file() {
    let dir = repo();
    let root = dir.path();
    let task = started_task(root, "fuzz the policy denial");
    let denial_id = "DENIAL-0123456789ABCDEFGHIJKLMNOPQRSTUVW";
    write_snapshot(
        root,
        &format!("denials/{denial_id}.json"),
        json!({
            "schema_version": 1,
            "denial_id": denial_id,
            "task_id": task.task_id,
            "execution_id": task.execution_id,
            "agent": "claude",
            "tool_name": "Write",
            "path": "secrets/key.txt",
            "reason": "path is forbidden by the contract",
            "event_sequence": 2,
        }),
    )
    .expect("denial");
    fuzz_file(
        "policy denial",
        &runtime_dir(root)
            .join("denials")
            .join(format!("{denial_id}.json")),
        scale(2_000),
        &|| explain_policy_denial(root, denial_id).is_ok(),
    );
}

#[test]
fn fuzz_authority_snapshot_cache_and_sync_input() {
    let dir = repo();
    let root = dir.path();
    let mut snapshot = AuthoritySnapshot {
        schema_version: 1,
        scope: AuthorityScope {
            user_id: "user-1".into(),
            org_id: "org-1".into(),
            project_id: "project-1".into(),
        },
        repo_id: load_manifest(root).expect("manifest").repo_id,
        revision: "revision-1".into(),
        issued_at: "2026-08-21T00:00:00Z".into(),
        expires_at: "2099-01-01T00:00:00Z".into(),
        decisions: vec![AuthorityDecision {
            id: "decision-42".into(),
            revision: "revision-1".into(),
            status: "approved".into(),
            summary: "Approved fixture decision".into(),
            tags: vec!["fixture".into()],
        }],
        approvals: vec![],
        team_skills: vec![],
        digest: String::new(),
    };
    snapshot.digest = authority_snapshot_digest(&snapshot).expect("digest");
    let text = serde_json::to_string(&snapshot).expect("json");
    install_authority_snapshot(root, &text).expect("install");

    // The cached snapshot the inspection reads back.
    let cache = runtime_dir(root).join("authority/snapshot.json");
    let conflict = runtime_dir(root).join("authority/conflict.json");
    fuzz_file("authority cache", &cache, scale(2_000), &|| {
        inspect_authority_sync(root).is_ok()
    });

    // The JSON a sync delivers. An accepted mutation replaces the cache, so the cache and any
    // conflict record are put back after every run.
    let pristine_cache = fs::read(&cache).expect("cache");
    fuzz_bytes(
        "authority sync input",
        text.as_bytes(),
        scale(2_000),
        &mut |input: &[u8]| {
            let accepted =
                install_authority_snapshot(root, &String::from_utf8_lossy(input)).is_ok();
            fs::write(&cache, &pristine_cache).expect("restore cache");
            let _ = fs::remove_file(&conflict);
            accepted
        },
    );
    assert!(inspect_authority_sync(root).is_ok());
}

#[test]
fn fuzz_release_candidate_dogfood_file() {
    let dir = repo();
    let root = dir.path();
    start_release_candidate_dogfood(root, "rc-fuzz-1").expect("dogfood start");
    fuzz_file(
        "release candidate dogfood",
        &runtime_dir(root).join("release-candidate-dogfood.json"),
        scale(2_000),
        &|| release_candidate_dogfood_report(root).is_ok(),
    );
}

#[test]
fn fuzz_stale_lock_owner_file() {
    let dir = repo();
    let root = dir.path();
    let lock = runtime_dir(root).join("locks/fuzz-stale.lock");
    fs::create_dir_all(&lock).expect("lock folder");
    fs::write(
        lock.join("owner.json"),
        "{\"pid\":999999,\"acquired_at_unix_seconds\":0}\n",
    )
    .expect("owner");
    fuzz_file(
        "stale lock owner",
        &lock.join("owner.json"),
        scale(500),
        &|| doctor(root).is_ok(),
    );
}
