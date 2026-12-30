//! An encrypted store keeps nothing in clear, refuses every changed byte and every other key,
//! and a flush that is stopped anywhere leaves it as it was or as it was going to be.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::SystemTime;

use mseg::{read_live_texts_read_only, Filter, MemoryInput, MsegError, Segment, Shard};
use tempfile::TempDir;

const NAME: &str = "shard";
const TENANT: &str = "acme";
const STORE: [u8; 16] = [7; 16];
const KEY: [u8; 32] = [42; 32];
const DIM: usize = 16;
const MARKER: &str = "PLAINTEXTMARKER";

fn text(i: usize) -> String {
    format!("{MARKER} memory {i} says {}", i * 7919)
}

/// Pseudo-random components: finding their bytes on disk by chance does not happen, and no
/// two records point the same way.
fn vector(i: usize) -> Vec<f32> {
    let mut x = 0x9e37_79b9_7f4a_7c15_u64.wrapping_mul(i as u64 + 1) | 1;
    (0..DIM)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 40) as f32 / (1u32 << 23) as f32 - 1.0
        })
        .collect()
}

fn create(dir: &Path) -> Segment {
    Segment::create_sealed(dir, NAME, DIM, &KEY, TENANT, STORE).unwrap()
}

fn open(dir: &Path) -> mseg::Result<Segment> {
    Segment::open_sealed(dir, NAME, &KEY, TENANT)
}

fn insert(seg: &mut Segment, range: std::ops::Range<usize>) {
    for i in range {
        seg.insert(MemoryInput::new(text(i), vector(i))).unwrap();
    }
}

fn check(seg: &mut Segment, records: usize, when: &str) {
    assert_eq!(seg.slot_count() as usize, records, "{when}");
    for i in (0..records).step_by((records / 50).max(1)) {
        assert_eq!(seg.get(i as u32).unwrap().text, text(i), "{when}: slot {i}");
        assert_eq!(seg.read_vector(i).unwrap(), vector(i), "{when}: slot {i}");
    }
}

fn files(dir: &Path) -> BTreeMap<PathBuf, (Vec<u8>, SystemTime)> {
    let mut out = BTreeMap::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(dir) = todo.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                todo.push(entry.path());
            } else {
                let modified = entry.metadata().unwrap().modified().unwrap();
                out.insert(entry.path(), (fs::read(entry.path()).unwrap(), modified));
            }
        }
    }
    out
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// The marker, or 12 bytes in a row of any stored vector, anywhere in any file.
fn leaks(dir: &Path, records: usize) -> Vec<String> {
    let needles: std::collections::HashSet<[u8; 12]> = (0..records)
        .flat_map(|i| {
            let bytes: Vec<u8> = vector(i).iter().flat_map(|x| x.to_le_bytes()).collect();
            bytes.as_chunks::<12>().0.to_vec()
        })
        .collect();
    let mut found = Vec::new();
    for (path, (bytes, _)) in files(dir) {
        if contains(&bytes, MARKER.as_bytes()) {
            found.push(format!("text in {}", path.display()));
        }
        if bytes.windows(12).any(|w| needles.contains(w)) {
            found.push(format!("a vector in {}", path.display()));
        }
    }
    found
}

/// More records than the first capacity, with edges that spill over, rewrites, deletions, a
/// PQ codebook and a saved graph: every region has something in it.
fn full_store(dir: &Path, records: usize) {
    let mut seg = create(dir);
    seg.enable_hnsw().unwrap();
    insert(&mut seg, 0..records);
    for n in 0..14u32 {
        seg.add_edge(3, n, 1, 1).unwrap();
    }
    seg.rewrite_text(5, &format!("{MARKER} rewritten")).unwrap();
    seg.delete(7).unwrap();
    seg.train_pq(1).unwrap();
    seg.index_drain();
}

#[test]
fn nothing_is_in_clear_and_everything_comes_back() {
    let dir = TempDir::new().unwrap();
    full_store(dir.path(), 1500);
    assert_eq!(leaks(dir.path(), 1500), Vec::<String>::new());
    for ext in ["amr", "vec", "txt", "edg", "mnsw", "mpq"] {
        assert!(!dir.path().join(format!("{NAME}.{ext}")).exists(), "{ext}");
    }

    let mut seg = open(dir.path()).unwrap();
    assert!(seg.is_sealed());
    assert_eq!(seg.sealed_store_id(), Some(STORE));
    assert_eq!(seg.slot_count(), 1500);
    assert_eq!(seg.live_count(), 1499);
    assert_eq!(seg.get(5).unwrap().text, format!("{MARKER} rewritten"));
    assert_eq!(seg.get(1400).unwrap().text, text(1400));
    assert_eq!(seg.read_vector(1400).unwrap(), vector(1400));
    assert_eq!(seg.slot_edges(3).unwrap().len(), 14);
    assert!(seg.get(7).is_err());
    let exact = seg.recall(&vector(900), &Filter::default(), 1).unwrap();
    assert_eq!(exact[0].slot_id, 900);
    let pq = seg.recall_pq(&vector(900), &Filter::default(), 1).unwrap();
    assert_eq!(pq[0].slot_id, 900);
    seg.enable_hnsw().unwrap();
    // The graph is built in the background (F11): wait for the build before counting its vectors.
    seg.index_drain();
    assert!(seg.hnsw_len() >= 1499);
    let near = seg.recall(&vector(900), &Filter::default(), 1).unwrap();
    assert_eq!(near[0].slot_id, 900);
}

/// The control for the scan above: the same records in a plain store are found by it.
#[test]
fn the_scan_finds_what_a_plain_store_holds() {
    let dir = TempDir::new().unwrap();
    let mut seg = Segment::create(dir.path(), NAME, DIM).unwrap();
    insert(&mut seg, 0..20);
    seg.flush().unwrap();
    drop(seg);
    let found = leaks(dir.path(), 20);
    assert!(found.iter().any(|f| f.starts_with("text")), "{found:?}");
    assert!(found.iter().any(|f| f.starts_with("a vector")), "{found:?}");
}

#[test]
fn a_flush_with_nothing_new_writes_nothing() {
    let dir = TempDir::new().unwrap();
    full_store(dir.path(), 100);
    let before = files(dir.path());
    {
        let mut seg = open(dir.path()).unwrap();
        check_some(&mut seg);
        seg.flush().unwrap();
    }
    assert_eq!(files(dir.path()), before);
}

fn check_some(seg: &mut Segment) {
    assert_eq!(seg.get(1).unwrap().text, text(1));
    seg.recall(&vector(1), &Filter::default(), 3).unwrap();
}

fn assert_refused(dir: &Path, when: &str) {
    match open(dir) {
        Ok(_) => panic!("{when}: opened"),
        Err(MsegError::Corrupt(_) | MsegError::WrongKey(_) | MsegError::Io(_)) => {}
        Err(other) => panic!("{when}: {other}"),
    }
}

#[test]
fn every_changed_byte_of_every_file_is_refused() {
    let dir = TempDir::new().unwrap();
    full_store(dir.path(), 200);
    let good = files(dir.path());
    let sealed: Vec<_> = good
        .iter()
        .filter(|(p, _)| p.parent().unwrap().ends_with("sealed"))
        .collect();
    // One index and at least one chunk of each of the six regions.
    for region in 0..6 {
        let prefix = format!("{region}-");
        assert!(
            sealed.iter().any(|(p, _)| p
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with(&prefix)),
            "region {region} has no file"
        );
    }
    for (path, (bytes, _)) in &sealed {
        let is_index = path.ends_with("index");
        let len = bytes.len();
        let offsets: Vec<usize> = if is_index {
            (0..len).collect()
        } else {
            (0..90)
                .chain([len / 3, len / 2, len - 17, len - 1])
                .filter(|&o| o < len)
                .collect()
        };
        for at in offsets {
            let mut bad = bytes.clone();
            bad[at] ^= 1;
            fs::write(path, &bad).unwrap();
            assert_refused(dir.path(), &format!("{} byte {at}", path.display()));
        }
        for (what, bad) in [
            ("cut", bytes[..len - 1].to_vec()),
            ("longer", [&bytes[..], &[0]].concat()),
            ("empty", Vec::new()),
        ] {
            fs::write(path, &bad).unwrap();
            assert_refused(dir.path(), &format!("{} {what}", path.display()));
        }
        fs::write(path, bytes).unwrap();
    }
    // A file missing, and two files in each other's places.
    let chunks: Vec<_> = sealed
        .iter()
        .filter(|(p, _)| !p.ends_with("index"))
        .collect();
    fs::remove_file(chunks[0].0).unwrap();
    assert_refused(dir.path(), "a chunk removed");
    fs::write(chunks[0].0, &chunks[1].1 .0).unwrap();
    fs::write(chunks[1].0, &chunks[0].1 .0).unwrap();
    assert_refused(dir.path(), "chunks swapped");
    fs::write(chunks[0].0, &chunks[0].1 .0).unwrap();
    fs::write(chunks[1].0, &chunks[1].1 .0).unwrap();
    let mut seg = open(dir.path()).unwrap();
    assert_eq!(seg.get(1).unwrap().text, text(1));
}

#[test]
fn another_key_opens_nothing_and_writes_nothing() {
    let root = TempDir::new().unwrap();
    {
        let mut shard = Shard::open_sealed(root.path(), TENANT, DIM, &KEY, Some(STORE)).unwrap();
        insert(shard.segment(), 0..10);
    }
    let dir = root.path().join(TENANT);
    // What a stopped flush leaves must survive an open that fails.
    fs::write(dir.join("sealed/index.new"), b"staged").unwrap();
    fs::write(dir.join("sealed/0-000000-0000009999"), b"left over").unwrap();
    let before = files(root.path());

    let other = [43; 32];
    for new_store in [None, Some([1; 16])] {
        let refused = Shard::open_sealed(root.path(), TENANT, DIM, &other, new_store);
        assert!(matches!(refused, Err(MsegError::WrongKey(_))));
    }
    // The key is bound to the tenant too.
    assert!(matches!(
        Segment::open_sealed(&dir, NAME, &KEY, "someone-else"),
        Err(MsegError::WrongKey(_))
    ));
    assert!(matches!(
        Shard::open(root.path(), TENANT, DIM),
        Err(MsegError::WrongKey(_))
    ));
    assert!(matches!(
        read_live_texts_read_only(&dir, NAME),
        Err(MsegError::WrongKey(_))
    ));
    assert!(Shard::open_sealed(root.path(), "nobody", DIM, &KEY, None).is_err());
    assert_eq!(files(root.path()), before);
    assert!(!root.path().join("nobody").exists());

    // With its key it opens, and the leftovers go.
    let mut shard = Shard::open_sealed(root.path(), TENANT, DIM, &KEY, None).unwrap();
    check(shard.segment(), 10, "after the refusals");
    assert!(!dir.join("sealed/index.new").exists());
    assert!(!dir.join("sealed/0-000000-0000009999").exists());
}

#[test]
fn a_plain_store_is_not_opened_as_an_encrypted_one() {
    let root = TempDir::new().unwrap();
    {
        let mut shard = Shard::open(root.path(), TENANT, DIM).unwrap();
        insert(shard.segment(), 0..5);
    }
    let before = files(root.path());
    for new_store in [None, Some(STORE)] {
        assert!(Shard::open_sealed(root.path(), TENANT, DIM, &KEY, new_store).is_err());
    }
    assert_eq!(files(root.path()), before);
}

#[test]
fn compaction_reclaims_and_keeps_every_memory() {
    let dir = TempDir::new().unwrap();
    {
        let mut seg = create(dir.path());
        insert(&mut seg, 0..300);
        for i in (0..300).step_by(3) {
            seg.delete(i).unwrap();
        }
        assert!(seg.compact().unwrap() > 0);
    }
    let mut seg = open(dir.path()).unwrap();
    for i in 0..300 {
        match i % 3 {
            0 => assert!(seg.get(i as u32).is_err()),
            _ => assert_eq!(seg.get(i as u32).unwrap().text, text(i)),
        }
    }
}

// --- a flush that is stopped --------------------------------------------------------------

const POINTS: [(&str, bool); 3] = [
    // (where the process dies, whether the flush had committed)
    ("seal-chunks-written", false),
    ("seal-index-staged", false),
    ("seal-committed", true),
];

/// Run in its own process by the test below; does nothing on its own.
#[test]
fn child() {
    let (Ok(dir), Ok(work)) = (std::env::var("SEALED_DIR"), std::env::var("SEALED_WORK")) else {
        return;
    };
    let point = std::env::var("SEALED_POINT").unwrap();
    let mut seg = open(Path::new(&dir)).unwrap();
    std::env::set_var("ICARUS_CRASH_AT", point);
    if work == "insert" {
        insert(&mut seg, 1500..2500);
        seg.flush().unwrap();
    } else {
        seg.compact().unwrap();
    }
    std::process::exit(1); // the point was never reached
}

fn die_at(dir: &Path, work: &str, point: &str) {
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["child", "--exact", "--nocapture"])
        .env("SEALED_DIR", dir)
        .env("SEALED_WORK", work)
        .env("SEALED_POINT", point)
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(86), "{work} at {point}");
}

#[test]
fn a_stopped_flush_loses_nothing_committed() {
    for (point, committed) in POINTS {
        let dir = TempDir::new().unwrap();
        {
            let mut seg = create(dir.path());
            insert(&mut seg, 0..1500);
        }
        die_at(dir.path(), "insert", point);
        assert_eq!(leaks(dir.path(), 2500), Vec::<String>::new(), "{point}");
        let mut seg = open(dir.path()).unwrap_or_else(|e| panic!("{point}: {e}"));
        check(&mut seg, if committed { 2500 } else { 1500 }, point);
        // And it goes on working.
        let at = seg.slot_count() as usize;
        insert(&mut seg, at..at + 10);
        seg.flush().unwrap();
        drop(seg);
        check(&mut open(dir.path()).unwrap(), at + 10, point);
    }
}

#[test]
fn a_stopped_compaction_loses_nothing() {
    for (point, _) in POINTS {
        let dir = TempDir::new().unwrap();
        {
            let mut seg = create(dir.path());
            insert(&mut seg, 0..600);
            for i in (0..600).step_by(2) {
                seg.delete(i).unwrap();
            }
        }
        die_at(dir.path(), "compact", point);
        let mut seg = open(dir.path()).unwrap_or_else(|e| panic!("{point}: {e}"));
        for i in (1..600).step_by(2) {
            assert_eq!(seg.get(i as u32).unwrap().text, text(i), "{point}: {i}");
        }
        assert_eq!(seg.live_count(), 300);
    }
}
