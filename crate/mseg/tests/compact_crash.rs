//! A compaction that is stopped anywhere leaves every memory as it was, or as it was going to be.

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use mseg::{read_live_texts_read_only, MemoryInput, Segment};
use tempfile::TempDir;

const NAME: &str = "s";
const DIM: usize = 4;

/// Every step of a compaction, in order. Before the commit point the old files stand; from it
/// on the compaction is finished by whoever opens the segment next.
const POINTS: [&str; 7] = [
    "compact-staged-text",
    "compact-staged",
    "compact-committed",
    "compact-mid-apply",
    "compact-slots-moved",
    "compact-text-replaced",
    "compact-edges-replaced",
];

fn text(i: usize) -> String {
    format!("memory {i} says {}; ", i * 7919).repeat(1 + i % 40)
}

/// What a slot must read as: `None` once deleted.
type Expected = Vec<Option<(String, Vec<(u32, u8, u8)>)>>;

/// A segment with deleted memories, rewritten texts and edge sets that spill into `.edg`,
/// some of them rewritten so that dead blocks are there to reclaim.
fn build(dir: &Path, records: usize) -> Expected {
    let mut seg = Segment::create(dir, NAME, DIM).unwrap();
    for i in 0..records {
        seg.insert(MemoryInput::new(text(i), vec![i as f32, 1.0, 0.0, 0.0]))
            .unwrap();
    }
    for i in (0..records).step_by(5) {
        for n in 0..14u32 {
            seg.add_edge(i as u32, n, 1, 1).unwrap();
        }
    }
    for i in (1..records).step_by(7) {
        seg.rewrite_text(i as u32, &format!("rewritten {i} {}", text(i + 3)))
            .unwrap();
    }
    for i in (0..records).step_by(3) {
        seg.delete(i as u32).unwrap();
    }
    seg.flush().unwrap();
    (0..records as u32)
        .map(|id| {
            let hit = seg.get(id).ok()?;
            Some((hit.text, seg.slot_edges(id).unwrap()))
        })
        .collect()
}

fn check(dir: &Path, expected: &Expected, when: &str) {
    // The read-only scan must be right before anything has finished the compaction.
    let scanned = read_live_texts_read_only(dir, NAME).unwrap();
    for record in &scanned {
        let (want, _) = expected[record.slot_id as usize]
            .as_ref()
            .unwrap_or_else(|| panic!("{when}: the scan shows deleted slot {}", record.slot_id));
        assert_eq!(&record.text, want, "{when}: scan, slot {}", record.slot_id);
    }
    assert_eq!(
        scanned.len(),
        expected.iter().flatten().count(),
        "{when}: the scan lost records"
    );

    let mut seg = Segment::open(dir, NAME).unwrap_or_else(|e| panic!("{when}: open: {e}"));
    for (id, want) in expected.iter().enumerate() {
        match want {
            Some((text, edges)) => {
                assert_eq!(&seg.get(id as u32).unwrap().text, text, "{when}: slot {id}");
                assert_eq!(
                    &seg.slot_edges(id as u32).unwrap(),
                    edges,
                    "{when}: slot {id}"
                );
            }
            None => assert!(seg.get(id as u32).is_err(), "{when}: slot {id} came back"),
        }
    }
    for suffix in ["txt.next", "edg.next", "compaction", "compaction.tmp"] {
        assert!(
            !dir.join(format!("{NAME}.{suffix}")).exists(),
            "{when}: {suffix} was left behind"
        );
    }
}

fn copy(from: &Path) -> TempDir {
    let to = tempfile::tempdir().unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        fs::copy(entry.path(), to.path().join(entry.file_name())).unwrap();
    }
    to
}

fn files(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (
                e.file_name().into_string().unwrap(),
                fs::read(e.path()).unwrap(),
            )
        })
        .collect();
    out.sort();
    out
}

/// Run in a child process: compact the segment named in the environment. Does nothing in an
/// ordinary test run.
#[test]
fn crash_child() {
    let Ok(dir) = std::env::var("MSEG_TEST_DIR") else {
        return;
    };
    let mut seg = Segment::open(&PathBuf::from(dir), NAME).unwrap();
    println!("\nready");
    seg.compact().unwrap();
}

fn child(dir: &Path) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "crash_child", "--nocapture", "--test-threads=1"])
        .env("MSEG_TEST_DIR", dir);
    command
}

#[test]
fn a_crash_at_any_step_of_a_compaction_loses_nothing() {
    let pristine = tempfile::tempdir().unwrap();
    let expected = build(pristine.path(), 300);
    let size = |dir: &Path| {
        fs::metadata(dir.join("s.txt")).unwrap().len()
            + fs::metadata(dir.join("s.edg")).unwrap().len()
    };
    for point in POINTS {
        let dir = copy(pristine.path());
        let status = child(dir.path())
            .env("ICARUS_CRASH_AT", point)
            .output()
            .unwrap()
            .status;
        assert_eq!(status.code(), Some(86), "{point} was not reached");
        check(dir.path(), &expected, point);

        // Compacting again works, and reclaims what the stopped one had not.
        let mut seg = Segment::open(dir.path(), NAME).unwrap();
        seg.compact().unwrap();
        drop(seg);
        assert!(size(dir.path()) < size(pristine.path()), "{point}");
        check(dir.path(), &expected, point);
    }
}

/// The process is killed from outside at moments spread over the whole compaction, and, now and
/// then, again while the next compaction is at work on what the last kill left.
#[test]
fn killing_a_compaction_at_any_moment_loses_nothing() {
    let pristine = tempfile::tempdir().unwrap();
    let expected = build(pristine.path(), 2000);
    let run = |dir: &Path, delay: std::time::Duration| {
        let mut process = child(dir).stdout(Stdio::piped()).spawn().unwrap();
        let mut out = BufReader::new(process.stdout.take().unwrap()).lines();
        assert!(
            out.by_ref()
                .map_while(Result::ok)
                .any(|line| line == "ready"),
            "the child could not open the segment"
        );
        std::thread::sleep(delay);
        let _ = process.kill();
        let status = process.wait().unwrap();
        drop(out); // kept open until the child is gone, so that it can finish its output
        status.success()
    };

    // How long one compaction takes here, to spread the kills over it.
    let timing = copy(pristine.path());
    let mut seg = Segment::open(timing.path(), NAME).unwrap();
    let started = std::time::Instant::now();
    seg.compact().unwrap();
    let whole = started.elapsed();
    drop(seg);

    let mut cut_short = 0;
    let trials = 60;
    for trial in 0..trials {
        let dir = copy(pristine.path());
        let finished = run(dir.path(), whole * trial / trials);
        cut_short += u32::from(!finished);
        if trial % 4 == 3 {
            run(dir.path(), whole * (trials - trial) / trials);
        }
        check(dir.path(), &expected, &format!("kill {trial}"));
    }
    assert!(cut_short > trials / 4, "only {cut_short} kills landed");
}

#[test]
fn what_an_earlier_compaction_left_is_not_touched() {
    for left in ["s.txt.compact", "s.edg.compact"] {
        let dir = tempfile::tempdir().unwrap();
        build(dir.path(), 30);
        fs::write(dir.path().join(left), b"the only copy").unwrap();
        let before = files(dir.path());
        let Err(error) = Segment::open(dir.path(), NAME) else {
            panic!("opened over {left}");
        };
        assert!(error.to_string().contains(left), "{error}");
        assert_eq!(files(dir.path()), before, "{left}: something changed");
    }
}

#[test]
fn a_damaged_journal_changes_nothing() {
    let pristine = tempfile::tempdir().unwrap();
    build(pristine.path(), 90);
    let status = child(pristine.path())
        .env("ICARUS_CRASH_AT", "compact-committed")
        .output()
        .unwrap()
        .status;
    assert_eq!(status.code(), Some(86));
    let journal = pristine.path().join("s.compaction");
    let good = fs::read(&journal).unwrap();

    let mut flipped = good.clone();
    flipped[good.len() / 2] ^= 1;
    for (what, bytes) in [
        ("flipped", flipped),
        ("cut", good[..good.len() - 5].to_vec()),
    ] {
        let dir = copy(pristine.path());
        fs::write(dir.path().join("s.compaction"), bytes).unwrap();
        let before = files(dir.path());
        assert!(Segment::open(dir.path(), NAME).is_err(), "{what}");
        assert!(
            read_live_texts_read_only(dir.path(), NAME).is_err(),
            "{what}"
        );
        assert_eq!(files(dir.path()), before, "{what}: something changed");
    }

    // A whole journal beside files it does not describe is refused too.
    let dir = copy(pristine.path());
    fs::write(dir.path().join("s.txt.next"), b"short").unwrap();
    let before = files(dir.path());
    assert!(Segment::open(dir.path(), NAME).is_err());
    assert_eq!(files(dir.path()), before);
}
