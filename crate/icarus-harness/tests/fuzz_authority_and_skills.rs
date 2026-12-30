//! Seeded mutation fuzzing of two harness readers that the other fuzzers do not reach (F11):
//!
//! 1. `inspect_authority_sync` reads the authority conflict record next to the cached snapshot.
//!    Each iteration mutates the record and inspects the repository. The report must never be
//!    a clean cache while a conflict record exists: a readable record is reported as the pending
//!    conflict it is, an unreadable one as a conflict that cannot be read. Outbound requests are
//!    refused whenever the record exists.
//! 2. `active_verified_skills`, the context scan behind `build_context`. Each iteration mutates
//!    an active skill file and builds the context. The skill is in the pack exactly when it is
//!    active, verified, inside its proof window, of the task's type and its file patterns reach
//!    the contract's paths. Skills under `retired/` and damaged files never enter the pack.
//!
//! A reader may refuse; a panic, a hang or a wrong answer is a failure. Runs in release;
//! `ICARUS_FUZZ_ITERATIONS=n` multiplies the counts. A failing input is saved to the temp folder.

use std::fs;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use icarus_harness::{
    authority_snapshot_digest, build_authority_sync_request, build_context, init,
    inspect_authority_sync, install_authority_snapshot, load_manifest, start_task, AuthorityScope,
    AuthoritySnapshot, AuthoritySyncConflict, InitOptions, TaskContract,
};
use serde_json::{json, Value};
use time::format_description::well_known::Rfc3339;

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

/// Byte-level and text-level changes, as in the other harness fuzzers.
fn mutate(rng: &mut Rng, base: &[u8]) -> Vec<u8> {
    let mut out = base.to_vec();
    for _ in 0..1 + rng.below(4) {
        let at = rng.below(out.len().max(1));
        match rng.below(8) {
            0 if !out.is_empty() => out[at] ^= 1 << rng.below(8),
            1 if !out.is_empty() => out[at] = rng.next() as u8,
            2 if !out.is_empty() => {
                const SYNTAX: &[u8] = b"{}[]:,\"'-\n#&*!|>?";
                out[at] = SYNTAX[rng.below(SYNTAX.len())];
            }
            3 if !out.is_empty() => {
                const EXTREMES: [&str; 5] = ["0", "-1", "18446744073709551616", "true", "null"];
                let width = (rng.below(12) + 1).min(out.len() - at);
                let value = EXTREMES[rng.below(EXTREMES.len())];
                out.splice(at..at + width, value.as_bytes().iter().copied());
            }
            4 => out.truncate(at),
            5 => out.extend((0..1 + rng.below(32)).map(|_| b' ' + rng.below(95) as u8)),
            6 if !out.is_empty() => {
                let len = 1 + rng.below(out.len() - at);
                out.drain(at..at + len);
            }
            _ => {}
        }
    }
    out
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
    dir
}

fn rfc3339(offset: time::Duration) -> String {
    (time::OffsetDateTime::now_utc() + offset)
        .format(&Rfc3339)
        .expect("timestamp")
}

fn scope() -> AuthorityScope {
    AuthorityScope {
        user_id: "fuzz-user".into(),
        org_id: "fuzz-org".into(),
        project_id: "fuzz-project".into(),
    }
}

/// A signed authority snapshot for `root` at `revision`, valid for an hour.
fn snapshot(root: &Path, revision: &str) -> AuthoritySnapshot {
    let mut snap = AuthoritySnapshot {
        schema_version: 1,
        scope: scope(),
        repo_id: load_manifest(root).expect("manifest").repo_id,
        revision: revision.into(),
        issued_at: rfc3339(time::Duration::ZERO),
        expires_at: rfc3339(time::Duration::hours(1)),
        decisions: Vec::new(),
        approvals: Vec::new(),
        team_skills: Vec::new(),
        digest: String::new(),
    };
    snap.digest = authority_snapshot_digest(&snap).expect("digest");
    snap
}

fn conflict_path(root: &Path) -> PathBuf {
    root.join(".icarus/runtime/authority/conflict.json")
}

#[test]
fn fuzz_authority_conflict_record() {
    let dir = repo();
    let root = dir.path();
    install_authority_snapshot(
        root,
        &serde_json::to_string(&snapshot(root, "rev-a")).unwrap(),
    )
    .expect("the first snapshot installs");
    let competing = serde_json::to_string(&snapshot(root, "rev-b")).unwrap();
    assert!(
        install_authority_snapshot(root, &competing).is_err(),
        "a competing revision is refused and recorded"
    );
    let pristine = fs::read(conflict_path(root)).expect("the conflict record exists");
    let parsed: AuthoritySyncConflict =
        serde_json::from_slice(&pristine).expect("the pristine record parses");
    let inspection = inspect_authority_sync(root).expect("inspect");
    assert_eq!(inspection.conflict.as_ref(), Some(&parsed));
    assert!(inspection.usable_for_local_tasks && !inspection.usable_for_external_actions);

    let task_id = "TASK-0001";
    let count = scale(2_000);
    let mut rng = Rng(0xA0_7E_C0);
    let mut readable = 0usize;
    for i in 0..count {
        let input = if i == 0 {
            pristine.clone()
        } else {
            mutate(&mut rng, &pristine)
        };
        fs::write(conflict_path(root), &input).expect("write mutated record");
        let started = Instant::now();
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            let inspection =
                inspect_authority_sync(root).expect("inspection never errors on a record");
            let request = build_authority_sync_request(root, task_id, scope());
            (inspection, request.is_err())
        }));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "authority inspection hung at {i}"
        );
        fs::write(conflict_path(root), &pristine).expect("restore");
        let save = || {
            let saved = std::env::temp_dir().join(format!("icarus-fuzz-conflict-{i}.json"));
            let _ = fs::write(&saved, &input);
            saved.display().to_string()
        };
        let Ok((inspection, refused)) = outcome else {
            panic!(
                "authority inspection panicked at iteration {i}, input saved to {}",
                save()
            );
        };
        assert!(
            refused,
            "an outbound request was built while a conflict record exists at {i}: saved {}",
            save()
        );
        assert!(
            inspection.usable_for_local_tasks && !inspection.usable_for_external_actions,
            "the cached snapshot's local and external use changed at {i}"
        );
        match serde_json::from_slice::<AuthoritySyncConflict>(&input) {
            Ok(record) => {
                readable += 1;
                assert_eq!(
                    inspection.conflict.as_ref(),
                    Some(&record),
                    "a readable record was not reported at {i}: saved {}",
                    save()
                );
                assert!(
                    inspection.reason.contains("conflict is pending"),
                    "reason does not report the pending conflict at {i}: {}",
                    inspection.reason
                );
            }
            Err(_) => {
                assert!(
                    inspection.conflict.is_none(),
                    "an unreadable record produced a conflict at {i}"
                );
                assert!(
                    inspection.reason.contains("cannot be read"),
                    "an unreadable conflict record reads as clean at {i}: {}",
                    inspection.reason
                );
            }
        }
    }
    // With the record removed the cache is clean again.
    fs::remove_file(conflict_path(root)).expect("remove the record");
    let clean = inspect_authority_sync(root).expect("inspect");
    assert!(clean.conflict.is_none());
    assert!(
        clean.reason.contains("valid for local context only"),
        "{}",
        clean.reason
    );
    eprintln!(
        "[fuzz] authority conflict record: {count} iterations, {readable} readable, no panic, no hang"
    );
}

/// The skill-file predicate, from the contract: active, verified, inside its proof window, of
/// the task's type, and a non-blank file pattern whose literal prefix meets the allowed path.
fn skill_should_enter_pack(
    skill: &Value,
    task_type: &str,
    allowed: &str,
    now: time::OffsetDateTime,
) -> bool {
    let Some(object) = skill.as_object() else {
        return false;
    };
    let active = object.get("state").and_then(Value::as_str) == Some("active");
    let verified = object
        .get("verification")
        .and_then(|v| v.get("status"))
        .and_then(Value::as_str)
        == Some("verified");
    let proven = object
        .get("proof_expires_at")
        .and_then(Value::as_str)
        .and_then(|v| time::OffsetDateTime::parse(v, &Rfc3339).ok())
        .map_or(false, |expiry| expiry > now);
    let types_match = object
        .get("task_types")
        .and_then(Value::as_array)
        .map_or(false, |types| {
            types.iter().any(|t| t.as_str() == Some(task_type))
        });
    let pattern_meets = object
        .get("file_patterns")
        .and_then(Value::as_array)
        .map_or(false, |patterns| {
            patterns.iter().filter_map(Value::as_str).any(|pattern| {
                if pattern.trim().is_empty() {
                    return false;
                }
                let prefix = pattern.split(['*', '?', '[']).next().unwrap_or(pattern);
                prefix.starts_with(allowed) || allowed.starts_with(prefix)
            })
        });
    active && verified && proven && types_match && pattern_meets
}

#[test]
fn fuzz_active_skill_selection() {
    let dir = repo();
    let root = dir.path();
    let contract = TaskContract {
        allowed_paths: vec!["src/**".into()],
        forbidden_paths: vec!["secrets/**".into()],
        acceptance_criteria: json!([]),
        risk: "low".into(),
        budgets: json!({"wall_time_minutes": 30}),
        authority: "local".into(),
        external_write_policy: "approval_required".into(),
        decision_references: Vec::new(),
        task_type: Some("test".into()),
    };
    let task = start_task(root, "fuzz skill selection", contract).expect("start the task");
    let task_id = task.task_id.clone();

    let proof = rfc3339(time::Duration::days(1));
    let skill = |id: &str, state: &str, status: &str, proof_at: &str| {
        json!({
            "schema_version": 1,
            "id": id,
            "state": state,
            "triggers": ["cargo test"],
            "instructions": "Run the crate tests before a merge.",
            "allowed_tools": ["Bash"],
            "policy_requirements": [],
            "verification_steps": ["cargo test"],
            "source_tasks": ["TASK-0001"],
            "decision_references": [],
            "task_types": ["test"],
            "file_patterns": ["src/**"],
            "proof_expires_at": proof_at,
            "risk": "low",
            "owner": "fixture",
            "version": 1,
            "confidence": 0.8,
            "replay_results": [],
            "verification": {"status": status},
        })
    };
    let skills = root.join(".icarus/skills");
    let steady = skills.join("active/steady.json");
    let retired = skills.join("retired/old.json");
    let compat = skills.join("compat.json");
    let target = skills.join("active/fuzz-skill.json");
    for (path, value) in [
        (&steady, skill("steady", "active", "verified", &proof)),
        (&retired, skill("old", "active", "verified", &proof)),
        (&compat, skill("compat", "active", "verified", &proof)),
    ] {
        fs::create_dir_all(path.parent().unwrap()).expect("skill folder");
        fs::write(path, serde_json::to_string_pretty(&value).unwrap()).unwrap();
    }
    let pristine =
        serde_json::to_vec_pretty(&skill("fuzz-skill", "active", "verified", &proof)).unwrap();
    fs::write(&target, &pristine).expect("target skill");

    let sources = |pack: &icarus_harness::ContextPack| -> Vec<String> {
        pack.items
            .iter()
            .filter(|item| item.kind == "verified_skill")
            .map(|item| item.source.clone())
            .collect()
    };
    let first = build_context(root, &task_id, 1_000_000).expect("the pristine context builds");
    let found = sources(&first);
    assert!(
        found.contains(&".icarus/skills/active/steady.json".to_string()),
        "{found:?}"
    );
    assert!(
        found.contains(&".icarus/skills/compat.json".to_string()),
        "{found:?}"
    );
    assert!(
        found.contains(&".icarus/skills/active/fuzz-skill.json".to_string()),
        "{found:?}"
    );
    assert!(
        !found.iter().any(|s| s.contains("retired")),
        "a retired skill entered the pack: {found:?}"
    );

    let count = scale(2_000);
    let mut rng = Rng(0x5_7_11_C0);
    let mut included = 0usize;
    let now = time::OffsetDateTime::now_utc();
    for i in 0..count {
        let input = if i == 0 {
            pristine.clone()
        } else {
            mutate(&mut rng, &pristine)
        };
        fs::write(&target, &input).expect("write mutated skill");
        let started = Instant::now();
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            build_context(root, &task_id, 1_000_000)
        }));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "context build hung at {i}"
        );
        fs::write(&target, &pristine).expect("restore");
        let save = || {
            let saved = std::env::temp_dir().join(format!("icarus-fuzz-skill-pack-{i}.json"));
            let _ = fs::write(&saved, &input);
            saved.display().to_string()
        };
        let Ok(pack) = outcome else {
            panic!(
                "context build panicked at iteration {i}, input saved to {}",
                save()
            );
        };
        let pack =
            pack.unwrap_or_else(|e| panic!("context build refused at {i}: {e}; saved {}", save()));
        let found = sources(&pack);
        assert!(
            !found.iter().any(|s| s.contains("retired")),
            "a retired skill entered the pack at {i}: saved {}",
            save()
        );
        assert!(
            found.contains(&".icarus/skills/active/steady.json".to_string()),
            "the intact skill was dropped at {i}"
        );
        let in_pack = found.contains(&".icarus/skills/active/fuzz-skill.json".to_string());
        let should = serde_json::from_slice::<Value>(&input)
            .ok()
            .map_or(false, |v| skill_should_enter_pack(&v, "test", "src/", now));
        assert_eq!(
            in_pack,
            should,
            "skill selection disagrees with the contract at iteration {i}: saved {}",
            save()
        );
        included += usize::from(in_pack);
    }
    // A blank file pattern names no path: a skill carrying only blank patterns never matches, even
    // though an empty literal prefix would overlap every allowed path.
    for blank in [json!([""]), json!(["   "])] {
        let mut value = skill("fuzz-skill", "active", "verified", &proof);
        value["file_patterns"] = blank.clone();
        fs::write(&target, serde_json::to_vec_pretty(&value).unwrap())
            .expect("blank-pattern skill");
        let pack = build_context(root, &task_id, 1_000_000).expect("the context builds");
        assert!(
            !sources(&pack).contains(&".icarus/skills/active/fuzz-skill.json".to_string()),
            "a skill with only blank patterns {blank} was selected"
        );
    }
    fs::write(&target, &pristine).expect("restore");
    let restored =
        build_context(root, &task_id, 1_000_000).expect("the pristine context builds again");
    assert!(sources(&restored).contains(&".icarus/skills/active/fuzz-skill.json".to_string()));
    // The compatibility-location skill (compat.json) is mutated too, not left as a clean control: it
    // is in the pack exactly when the same predicate holds for its bytes, and never when retired.
    let compat_pristine =
        serde_json::to_vec_pretty(&skill("compat", "active", "verified", &proof)).unwrap();
    let mut compat_included = 0usize;
    for i in 0..count {
        let input = if i == 0 {
            compat_pristine.clone()
        } else {
            mutate(&mut rng, &compat_pristine)
        };
        fs::write(&compat, &input).expect("write mutated compatibility skill");
        let started = Instant::now();
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            build_context(root, &task_id, 1_000_000)
        }));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "compatibility skill context build hung at {i}"
        );
        fs::write(&compat, &compat_pristine).expect("restore compatibility skill");
        let Ok(pack) = outcome else {
            panic!("context build panicked on the compatibility skill at iteration {i}");
        };
        let pack = pack.unwrap_or_else(|e| {
            panic!("context build refused on the compatibility skill at {i}: {e}")
        });
        let found = sources(&pack);
        assert!(
            !found.iter().any(|s| s.contains("retired")),
            "a retired skill entered the pack at {i}"
        );
        assert!(
            found.contains(&".icarus/skills/active/steady.json".to_string()),
            "the intact skill was dropped at {i} while the compatibility skill was mutated"
        );
        let in_pack = found.contains(&".icarus/skills/compat.json".to_string());
        let should = serde_json::from_slice::<Value>(&input)
            .ok()
            .map_or(false, |v| skill_should_enter_pack(&v, "test", "src/", now));
        assert_eq!(
            in_pack, should,
            "compatibility skill selection disagrees with the contract at iteration {i}"
        );
        compat_included += usize::from(in_pack);
    }
    fs::write(&compat, &compat_pristine).expect("restore compatibility skill");
    eprintln!(
        "[fuzz] active verified skills: {count} iterations, {included} selected, {compat_included} compatibility-location selected, no panic, no hang"
    );
}
