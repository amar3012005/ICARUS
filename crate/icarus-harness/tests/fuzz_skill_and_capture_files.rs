//! Seeded mutation fuzzing of the skill and learning-capture files the harness reads back (F11):
//! an active skill (JSON, read by the skill health review), a learning capture (JSON, read again
//! whenever its capture is asked for), a proposed skill (read by `evaluate_skill`), a skill
//! evaluation (read by `promote_skill`), and the learning-capture approval and saved records.
//! Each file is mutated in place, the public reader runs on it, and the original is put back. A
//! reader may refuse; a panic or a hang is a failure, and a damaged file must be refused or
//! reported, never accepted. Runs in release; `ICARUS_FUZZ_ITERATIONS=n` multiplies the counts.
//! A failing input is saved to the temp folder.

use std::fs;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use icarus_harness::{
    approve_learning_capture, create_learning_capture, evaluate_skill, init, promote_skill,
    propose_skill, record_learning_capture_saved, review_active_skills, seal_task, start_task,
    transition_task, HarnessSkill, InitOptions, LearningCaptureApproval, LearningCaptureSave,
    LearningMemoryDraft, SkillEvaluation, TaskContract,
};
use serde_json::json;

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

/// Byte-level and text-level changes, as in the other harness fuzzers.
fn mutate(rng: &mut Rng, base: &[u8]) -> Vec<u8> {
    let mut out = base.to_vec();
    for _ in 0..1 + rng.below(4) {
        let at = rng.below(out.len().max(1));
        match rng.below(9) {
            0 if !out.is_empty() => out[at] ^= 1 << rng.below(8),
            1 if !out.is_empty() => out[at] = rng.next() as u8,
            2 if !out.is_empty() => {
                const SYNTAX: &[u8] = b"{}[]:,\"'-\n#&*!|>?";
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

/// Mutate one file in place, read it through `read`, put the original back. The original must
/// still read at the end.
fn fuzz_file(label: &str, path: &Path, count: usize, read: &dyn Fn() -> bool) -> usize {
    let pristine = fs::read(path).expect("read the file to fuzz");
    let mut rng = Rng(0x5C11 ^ label.len() as u64);
    let mut accepted = 0;
    for i in 0..count {
        let input = if i == 0 {
            pristine.clone()
        } else {
            mutate(&mut rng, &pristine)
        };
        fs::write(path, &input).expect("write mutated");
        let started = Instant::now();
        let outcome = catch_unwind(AssertUnwindSafe(|| read()));
        let took = started.elapsed();
        fs::write(path, &pristine).expect("restore");
        if outcome.is_err() || took > Duration::from_secs(2) {
            let saved: PathBuf = std::env::temp_dir().join(format!(
                "icarus-fuzz-skill-{}-{i}.bin",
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
    assert!(read(), "{label}: the original file no longer reads");
    eprintln!("[fuzz] {label}: {count} iterations, {accepted} accepted, no panic, no hang");
    accepted
}

#[test]
fn fuzz_active_skill_file() {
    let dir = repo();
    let root = dir.path();
    let skill = HarnessSkill {
        schema_version: 1,
        id: "fuzz-skill".into(),
        state: "active".into(),
        triggers: vec!["cargo test".into()],
        instructions: "Run the crate tests before a merge.".into(),
        allowed_tools: vec!["Bash".into()],
        policy_requirements: Vec::new(),
        verification_steps: vec!["cargo test".into()],
        source_tasks: vec!["TASK-0001".into()],
        decision_references: Vec::new(),
        task_types: vec!["test".into()],
        file_patterns: vec!["src/**".into()],
        proof_expires_at: None,
        risk: "low".into(),
        owner: "fixture".into(),
        version: 1,
        confidence: 0.8,
        replay_results: Vec::new(),
        verification: json!({"status": "unverified"}),
    };
    let path = root.join(".icarus/skills/active/fuzz-skill.json");
    fs::create_dir_all(path.parent().expect("parent")).expect("active folder");
    fs::write(&path, serde_json::to_string_pretty(&skill).expect("json")).expect("skill");
    let pristine = review_active_skills(root).expect("the pristine skill reads");
    assert!(
        pristine
            .scanned_skill_ids
            .contains(&"fuzz-skill".to_string()),
        "the review scans the pristine skill: {pristine:?}"
    );
    // A file that does not parse as a skill must be reported as an issue, never passed by
    // silence. The read is accepted when the review ran and reported such a file.
    fuzz_file("active skill", &path, scale(2_000), &|| {
        let Ok(review) = review_active_skills(root) else {
            return false;
        };
        let bytes = fs::read(&path).unwrap_or_default();
        let parses = serde_json::from_slice::<HarnessSkill>(&bytes).is_ok();
        if !parses {
            assert!(
                review
                    .issues
                    .iter()
                    .any(|issue| issue.contains("could not inspect")),
                "a damaged skill file was not reported: {:?}",
                review.issues
            );
        }
        true
    });
}

#[test]
fn fuzz_learning_capture_file() {
    let dir = repo();
    let root = dir.path();
    let task = start_task(root, "fuzz the learning capture", contract()).expect("start");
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
    let capture = create_learning_capture(root, &task.task_id).expect("capture");
    let path = root
        .join(".icarus/runtime/learning/captures")
        .join(format!("{}.json", capture.capture_id));
    // An existing capture is read back through the same reader, so this runs its parser.
    fuzz_file("learning capture", &path, scale(2_000), &|| {
        create_learning_capture(root, &task.task_id).is_ok()
    });
}

/// A task sealed with ICARUS receipts, as a source or a capture needs it. Returns its id.
fn sealed_task(root: &Path, objective: &str) -> String {
    let task = start_task(root, objective, contract()).expect("start");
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
    task.task_id
}

/// A low-risk candidate with three independent sealed sources.
fn candidate(sources: Vec<String>) -> HarnessSkill {
    HarnessSkill {
        schema_version: 1,
        id: "fuzz-proposed".into(),
        state: "proposed".into(),
        triggers: vec!["cargo test".into()],
        instructions: "Run the crate tests before a merge.".into(),
        allowed_tools: vec!["Bash".into()],
        policy_requirements: Vec::new(),
        verification_steps: vec!["cargo test".into()],
        source_tasks: sources,
        decision_references: Vec::new(),
        task_types: vec!["test".into()],
        file_patterns: vec!["src/**".into()],
        proof_expires_at: Some("2099-12-31T23:59:59Z".into()),
        risk: "low".into(),
        owner: "fixture".into(),
        version: 1,
        confidence: 0.8,
        replay_results: Vec::new(),
        verification: json!({"status": "unverified"}),
    }
}

fn draft() -> LearningMemoryDraft {
    LearningMemoryDraft {
        title: "Crate tests gate merges".into(),
        content: "Run cargo test in the crate before a merge.".into(),
        tags: vec!["testing".into()],
        source_type: None,
        project: None,
    }
}

#[test]
fn fuzz_proposed_skill_file() {
    let dir = repo();
    let root = dir.path();
    let sources: Vec<String> = (0..3)
        .map(|n| sealed_task(root, &format!("source task {n} for the proposed skill")))
        .collect();
    let replay = start_task(root, "replay the proposed skill", contract()).expect("replay");
    propose_skill(root, candidate(sources)).expect("the candidate is proposed");
    let path = root.join(".icarus/runtime/skills/proposed/fuzz-proposed.json");
    // The pristine candidate is read by the evaluator, which records its outcome.
    evaluate_skill(root, "fuzz-proposed", &replay.task_id, None)
        .expect("the pristine candidate evaluates");
    fuzz_file("proposed skill", &path, scale(2_000), &|| {
        let bytes = fs::read(&path).unwrap_or_default();
        let parses = serde_json::from_slice::<HarnessSkill>(&bytes).is_ok();
        let result = evaluate_skill(root, "fuzz-proposed", &replay.task_id, None);
        if !parses {
            assert!(
                result.is_err(),
                "a damaged proposed skill was accepted by the evaluator"
            );
        }
        result.is_ok()
    });
}

#[test]
fn fuzz_skill_evaluation_file() {
    let dir = repo();
    let root = dir.path();
    let sources: Vec<String> = (0..3)
        .map(|n| sealed_task(root, &format!("source task {n} for the evaluated skill")))
        .collect();
    let replay = start_task(root, "replay the evaluated skill", contract()).expect("replay");
    propose_skill(root, candidate(sources)).expect("the candidate is proposed");
    // The evaluator writes the evaluation file and its hash-chained event.
    evaluate_skill(root, "fuzz-proposed", &replay.task_id, None).expect("the replay is evaluated");
    let path = root
        .join(".icarus/runtime/skills/evaluations/fuzz-proposed")
        .join(format!("{}.json", replay.task_id));
    assert!(path.exists(), "the evaluation file was written");
    // No replay is a pass with a measured improvement, so promotion must always be refused.
    let policy = "successful native replay evaluations";
    let refused = promote_skill(root, "fuzz-proposed", None).expect_err("not promoted");
    assert!(refused.to_string().contains(policy), "{refused}");
    // Promotion is refused for every input, so this loop checks the refusal itself rather than
    // the acceptance that `fuzz_file` expects: a refused promotion must never be a success.
    let pristine = fs::read(&path).expect("read the evaluation");
    let count = scale(2_000);
    let mut rng = Rng(0x5E7A ^ 9);
    for i in 0..count {
        let input = if i == 0 {
            pristine.clone()
        } else {
            mutate(&mut rng, &pristine)
        };
        fs::write(&path, &input).expect("write mutated");
        let parses = serde_json::from_slice::<SkillEvaluation>(&input).is_ok();
        let started = Instant::now();
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            promote_skill(root, "fuzz-proposed", None)
                .err()
                .map(|error| error.to_string())
        }));
        let took = started.elapsed();
        fs::write(&path, &pristine).expect("restore");
        let message = match outcome {
            Err(_) => panic!("skill evaluation: panic at iteration {i}"),
            Ok(None) => {
                panic!("skill evaluation: promoted from a mutated evaluation at iteration {i}")
            }
            Ok(Some(message)) => message,
        };
        assert!(
            took <= Duration::from_secs(2),
            "skill evaluation: hang at iteration {i}"
        );
        if !parses {
            assert!(
                !message.contains(policy),
                "a damaged evaluation file was skipped, not reported at iteration {i}: {message}"
            );
        }
    }
    eprintln!(
        "[fuzz] skill evaluation: {count} iterations, every promotion refused, no panic, no hang"
    );
}

#[test]
fn fuzz_learning_capture_approval_file() {
    let dir = repo();
    let root = dir.path();
    let task_id = sealed_task(root, "fuzz the learning approval");
    let capture = create_learning_capture(root, &task_id).expect("capture");
    let approval =
        approve_learning_capture(root, &capture.capture_id, &capture.capture_digest, draft())
            .expect("approve");
    let path = root
        .join(".icarus/runtime/learning/captures")
        .join(format!("{}.approval.json", capture.capture_id));
    let pristine = serde_json::to_value(&approval).expect("json");
    fuzz_file("learning approval", &path, scale(2_000), &|| {
        let bytes = fs::read(&path).unwrap_or_default();
        let parses = serde_json::from_slice::<LearningCaptureApproval>(&bytes).is_ok();
        let result =
            approve_learning_capture(root, &capture.capture_id, &capture.capture_digest, draft());
        if !parses {
            assert!(result.is_err(), "a damaged approval was accepted");
        }
        match result {
            Ok(found) => {
                assert_eq!(
                    serde_json::to_value(&found).expect("json"),
                    pristine,
                    "an accepted approval differs from the one given"
                );
                true
            }
            Err(_) => false,
        }
    });
}

#[test]
fn fuzz_learning_capture_saved_file() {
    let dir = repo();
    let root = dir.path();
    let task_id = sealed_task(root, "fuzz the learning save");
    let capture = create_learning_capture(root, &task_id).expect("capture");
    let approval =
        approve_learning_capture(root, &capture.capture_id, &capture.capture_digest, draft())
            .expect("approve");
    let draft_digest = approval.draft_digest.clone();
    let saved =
        record_learning_capture_saved(root, &capture.capture_id, "mem-fuzz-1", &draft_digest)
            .expect("record the save");
    let path = root
        .join(".icarus/runtime/learning/captures")
        .join(format!("{}.saved.json", capture.capture_id));
    let pristine = serde_json::to_value(&saved).expect("json");
    fuzz_file("learning save", &path, scale(2_000), &|| {
        let bytes = fs::read(&path).unwrap_or_default();
        let parses = serde_json::from_slice::<LearningCaptureSave>(&bytes).is_ok();
        let result =
            record_learning_capture_saved(root, &capture.capture_id, "mem-fuzz-1", &draft_digest);
        if !parses {
            assert!(result.is_err(), "a damaged save record was accepted");
        }
        match result {
            Ok(found) => {
                assert_eq!(
                    serde_json::to_value(&found).expect("json"),
                    pristine,
                    "an accepted save record differs from the one written"
                );
                true
            }
            Err(_) => false,
        }
    });
}
