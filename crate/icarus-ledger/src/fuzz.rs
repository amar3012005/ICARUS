//! Seeded mutation fuzzing of the parsers of on-disk input in this crate (F11).
//!
//! Every parser here takes bytes that may have been written by someone else: ledger frames,
//! write-log headers, audit entries and checkpoints, the anchor, the record message, the vault
//! file and the encrypted chunk files. A parser may refuse anything; it must never panic, never
//! hang, and never allocate what a length field claims without a check. Each input runs under
//! `catch_unwind` with a time limit; a failing input is saved to the system temp folder.
//!
//! Iteration counts are for release builds. `ICARUS_FUZZ_ITERATIONS=n` multiplies them. The
//! seeds are real encodings written by this crate, and every mutation is seeded, so a run is
//! repeatable.
#![cfg(test)]

use std::fs;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use icarus_crypto::vault::{self, Credentials, NewSource, Vault};
use mseg::{Filter, MemoryInput};

use crate::{anchor::Anchor, audit, backup, files, AnchorPlace, KeyLocation, Record, SignedShard};

mod f11_wal;

/// xorshift64*: the same mutations on every run.
pub(crate) struct Rng(pub u64);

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

/// Values that break a parser which trusts a length or count field.
const EXTREMES: [u64; 10] = [
    0,
    1,
    7,
    0x7f,
    0xff,
    0xffff,
    0x7fff_ffff,
    0x8000_0000,
    0xffff_ffff,
    u64::MAX,
];

/// One mutated copy of `base`: one to four edits. Each is a bit flip, a byte change, an
/// extreme integer written over four or eight bytes, a cut, an extension, a removal or a
/// repeated range.
pub(crate) fn mutate(rng: &mut Rng, base: &[u8]) -> Vec<u8> {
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
            5 => {
                let extra: Vec<u8> = (0..1 + rng.below(64)).map(|_| rng.next() as u8).collect();
                out.extend_from_slice(&extra);
            }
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
        out.push(rng.next() as u8);
    }
    out
}

/// What a fuzz run did, for the report.
pub(crate) struct Run {
    pub(crate) name: String,
    pub(crate) iterations: usize,
    pub(crate) accepted: usize,
}

/// Run `parse` on the seeds themselves, then on `iterations` mutations of them. `parse`
/// returns whether it accepted the input. A panic or an input that takes over two seconds
/// fails the run, and the input is saved for replay.
pub(crate) fn fuzz_bytes(
    name: &str,
    seeds: &[Vec<u8>],
    iterations: usize,
    rng_seed: u64,
    parse: impl Fn(&[u8]) -> bool,
) -> Run {
    assert!(!seeds.is_empty(), "{name}: no seed");
    let limit = Duration::from_secs(2);
    let mut rng = Rng(rng_seed | 1);
    let mut accepted = 0;
    for i in 0..iterations {
        let base = &seeds[i % seeds.len()];
        let input = if i < seeds.len() {
            base.clone()
        } else {
            mutate(&mut rng, base)
        };
        let started = Instant::now();
        let outcome = catch_unwind(AssertUnwindSafe(|| parse(&input)));
        let took = started.elapsed();
        if outcome.is_err() || took > limit {
            let saved = save(name, i, &input);
            panic!(
                "{name}: {} at iteration {i} ({} bytes, {took:?}), input saved to {}",
                if outcome.is_err() { "panic" } else { "hang" },
                input.len(),
                saved.display()
            );
        }
        accepted += usize::from(outcome.unwrap_or(false));
    }
    Run {
        name: name.to_string(),
        iterations,
        accepted,
    }
}

fn save(name: &str, at: usize, input: &[u8]) -> PathBuf {
    let safe: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let path = std::env::temp_dir().join(format!("icarus-fuzz-{safe}-{at}.bin"));
    let _ = fs::write(&path, input);
    path
}

fn iterations(base: usize) -> usize {
    let scale: usize = std::env::var("ICARUS_FUZZ_ITERATIONS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    base * scale.max(1)
}

fn report(runs: &[Run]) {
    for run in runs {
        eprintln!(
            "[fuzz] {}: {} iterations, {} accepted, no panic, no hang",
            run.name, run.iterations, run.accepted
        );
    }
}

const DIM: usize = 4;
const TENANT: &str = "acme";

/// The folders and keys of a store made for the fuzzers, under one root.
struct Layout {
    data: PathBuf,
    keys: PathBuf,
    anchors: PathBuf,
    apart: Vec<PathBuf>,
}

impl Layout {
    fn under(root: &Path) -> Self {
        let data = root.join("data");
        let home = root.join("home");
        Self {
            keys: home.join("keys"),
            anchors: root.join("anchors"),
            apart: vec![data.clone(), home.clone()],
            data,
        }
    }
    fn location(&self) -> KeyLocation {
        KeyLocation {
            dir: self.keys.clone(),
            pin: None,
            anchors: AnchorPlace::Folder(self.anchors.clone()),
        }
    }
}

fn mem(text: &str, x: f32) -> MemoryInput {
    let mut mem = MemoryInput::new(text, vec![x, 1.0, 0.5, 0.25]);
    mem.created_at = Some(1_700_000_000_000_000_000 + i64::from(x as i32));
    mem.valid_from = 1_600_000_000_000_000_000;
    mem.entity_bitmap = 0b1010;
    mem
}

/// A small encrypted store with every kind of write in it, and its audit checkpoint.
fn populate(root: &Path) -> Layout {
    let layout = Layout::under(root);
    vault::init(
        &layout.keys,
        &NewSource::Keyfile(root.join("apart/vault.key")),
        &layout.apart,
    )
    .expect("vault init");
    let mut vault =
        Vault::open(&layout.keys, &Credentials::default(), &layout.apart, None).expect("vault");
    let mut store =
        SignedShard::open(&layout.data, TENANT, DIM, layout.location(), &mut vault).expect("open");
    for i in 0..24 {
        store
            .insert(
                &mut vault,
                mem(&format!("record {i} of the fuzz seed"), i as f32),
            )
            .expect("insert");
    }
    store
        .rewrite_text(&mut vault, 0, "rewritten")
        .expect("rewrite");
    store.add_edge(&mut vault, 0, 1, 2, 7).expect("edge");
    store.delete(&mut vault, 3).expect("delete");
    store.audit_checkpoint(&mut vault).expect("checkpoint");
    store.flush().expect("flush");
    drop(store);
    layout
}

/// Every file under `dir`, by its path relative to `dir`, lock files left out.
fn tree(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let mut folders = vec![dir.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(&folder).into_iter().flatten() {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                folders.push(path);
            } else if path.file_name().is_some_and(|n| n != "shard.lock") {
                let rel = path.strip_prefix(dir).expect("under dir").to_path_buf();
                out.push((rel, fs::read(&path).expect("read")));
            }
        }
    }
    out.sort();
    out
}

fn copy_tree(from: &Path, to: &Path) {
    let _ = fs::remove_dir_all(to);
    for (rel, bytes) in tree(from) {
        let path = to.join(rel);
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(path, bytes).expect("write");
    }
}

/// Frames of a ledger or log body, from `start`, as the store reads them.
fn frames_of(bytes: &[u8], start: usize) -> Vec<&[u8]> {
    let mut at = start;
    let mut out = Vec::new();
    while let files::Next::Frame(body, used) = files::next(bytes.get(at..).unwrap_or(&[])) {
        out.push(body);
        at += used;
    }
    out
}

#[test]
fn fuzz_frame_and_header_parsers() {
    let root = tempfile::tempdir().expect("tempdir");
    let layout = populate(root.path());
    let ledger = fs::read(layout.data.join(TENANT).join(files::LEDGER)).expect("ledger");
    let audit_log = fs::read(layout.data.join(TENANT).join(files::AUDIT)).expect("audit");
    let wal = fs::read(layout.data.join(TENANT).join(files::WAL)).expect("wal");
    let checkpoints =
        fs::read(layout.data.join(TENANT).join(files::CHECKPOINTS)).expect("checkpoints");
    let n = iterations(60_000);

    let mut runs = vec![
        fuzz_bytes("ledger file", std::slice::from_ref(&ledger), n, 0xA1, |b| {
            let Some((_, _, header)) = files::read_ledger_header(b) else {
                return false;
            };
            let frames = frames_of(b, header);
            frames.iter().all(|body| {
                let mut c = files::Cursor(body);
                c.bytes().and_then(Record::decode).is_some()
            })
        }),
        fuzz_bytes(
            "audit log file",
            std::slice::from_ref(&audit_log),
            n,
            0xA2,
            |b| {
                let Some((_, _, header)) = files::read_log_header(files::AUDIT_MAGIC, b) else {
                    return false;
                };
                frames_of(b, header).iter().all(|body| {
                    let mut c = files::Cursor(body);
                    c.bytes().and_then(audit::AuditEntry::decode).is_some()
                })
            },
        ),
        fuzz_bytes(
            "write-log header (sealed)",
            std::slice::from_ref(&wal),
            n,
            0xA3,
            |b| files::read_wal_header(b, true).is_some(),
        ),
        fuzz_bytes(
            "write-log header (plain)",
            std::slice::from_ref(&wal),
            n,
            0xA4,
            |b| files::read_wal_header(b, false).is_some(),
        ),
        fuzz_bytes(
            "checkpoints file",
            std::slice::from_ref(&checkpoints),
            n,
            0xA5,
            |b| audit::read_checkpoints(b).is_ok(),
        ),
    ];
    runs.push(fuzz_bytes(
        "checkpoint message",
        &[audit_checkpoint_seed(&checkpoints)],
        n,
        0xA6,
        |b| audit::Checkpoint::decode(b).is_some(),
    ));
    report(&runs);
}

/// The first checkpoint message of the checkpoints file, as the seed of its decoder.
fn audit_checkpoint_seed(checkpoints: &[u8]) -> Vec<u8> {
    let (found, _) = audit::read_checkpoints(checkpoints).expect("checkpoints");
    let first = found.first().expect("a checkpoint");
    first.message.clone()
}

#[test]
fn fuzz_anchor_and_record_parsers() {
    let root = tempfile::tempdir().expect("tempdir");
    let layout = populate(root.path());
    let anchor_file = fs::read_dir(&layout.anchors)
        .expect("anchors")
        .next()
        .expect("an anchor")
        .expect("entry")
        .path();
    let anchor = fs::read(anchor_file).expect("anchor");
    let ledger = fs::read(layout.data.join(TENANT).join(files::LEDGER)).expect("ledger");
    let (_, _, header) = files::read_ledger_header(&ledger).expect("header");
    let records: Vec<Vec<u8>> = frames_of(&ledger, header)
        .iter()
        .filter_map(|body| files::Cursor(body).bytes().map(<[u8]>::to_vec))
        .collect();
    let n = iterations(60_000);
    let runs = vec![
        fuzz_bytes("anchor file", std::slice::from_ref(&anchor), n, 0xB1, |b| {
            Anchor::parse(b).is_ok()
        }),
        fuzz_bytes("record message", &records, n, 0xB2, |b| {
            Record::decode(b).is_some()
        }),
    ];
    report(&runs);
}

/// The store as a whole: every file of an encrypted store, mutated one at a time, then opened
/// and read. The vault file and the anchor are mutated the same way. The key file the vault
/// names is the pristine copy, so a mutation of it is not tested here.
#[test]
fn fuzz_encrypted_store_files() {
    let root = tempfile::tempdir().expect("tempdir");
    let pristine = root.path().join("pristine");
    let work = root.path().join("work");
    populate(&pristine);
    let per_file = iterations(120);
    let files = tree(&pristine);
    assert!(files.len() >= 8, "store files: {}", files.len());
    let mut runs = Vec::new();
    for (rel, bytes) in files {
        let name = rel.display().to_string();
        let run = fuzz_bytes(
            &format!("store file {name}"),
            std::slice::from_ref(&bytes),
            per_file,
            0xC0 + name.len() as u64,
            |mutated| {
                copy_tree(&pristine, &work);
                fs::write(work.join(&rel), mutated).expect("write mutated file");
                open_and_read(&work)
            },
        );
        runs.push(run);
    }
    report(&runs);
}

/// Open the work copy of the store and read it: verification, reads and a recall. Returns
/// whether the store opened. An error is the right answer for a damaged file; a panic is not.
fn open_and_read(work: &Path) -> bool {
    let layout = Layout::under(work);
    let Ok(mut vault) = Vault::open(&layout.keys, &Credentials::default(), &layout.apart, None)
    else {
        return false;
    };
    let Ok(mut store) = SignedShard::open(&layout.data, TENANT, DIM, layout.location(), &mut vault)
    else {
        return false;
    };
    let _ = store.verify_all();
    let _ = store.get(0);
    let _ = store.integrity_warning();
    let _ = store.recall(&[1.0, 1.0, 0.5, 0.25], &Filter::default(), 5);
    true
}

/// Regression (F11): an empty or zeroed anchor file is a damaged anchor, not "no anchor": an
/// emptied file must not switch the rollback check off.
#[test]
fn an_empty_anchor_file_is_damaged_not_absent() {
    use crate::anchor::{Anchor, Slot, FORMAT};
    let root = tempfile::tempdir().expect("tempdir");
    let anchors = root.path().join("anchors");
    let place = AnchorPlace::Folder(anchors.clone());
    let slot = Slot::of(&place, &root.path().join("data"), TENANT);
    assert!(matches!(slot.read(), Ok(None)), "no file is no anchor");
    let anchor = Anchor {
        format: FORMAT.into(),
        tenant: TENANT.into(),
        store: "00".into(),
        epoch: 1,
        head: "00".into(),
        root: "root".into(),
        vault_generation: 1,
    };
    slot.write(&anchor, true).expect("write anchor");
    let file = fs::read_dir(&anchors)
        .expect("anchors")
        .next()
        .expect("one anchor")
        .expect("entry")
        .path();
    for content in [&b""[..], &b"\0\0\0\0"[..], &b"  \n"[..]] {
        fs::write(&file, content).expect("write");
        assert!(slot.read().is_err(), "{content:?} read as no anchor");
    }
    fs::remove_file(&file).expect("remove");
    assert!(
        matches!(slot.read(), Ok(None)),
        "a removed anchor is no anchor"
    );
}

/// The encrypted backup (F11): every byte of a backup file is read by `backup::read`, which
/// checks the header, the trailer, the sealed manifest and every sealed chunk before it writes
/// anything. A changed backup must be refused with an error, never a panic, a hang or a fault.
#[test]
fn fuzz_encrypted_backup_file() {
    let root = tempfile::tempdir().expect("tempdir");
    let store = root.path().join("store");
    fs::create_dir_all(store.join("sub")).expect("mkdir");
    fs::write(store.join("a.bin"), vec![7u8; 5000]).expect("write");
    fs::write(store.join("sub").join("b.txt"), b"hello backup").expect("write");
    let key = [9u8; 32];
    let made = backup::create(&store, TENANT, &key, &|name| name == backup::DIR).expect("backup");
    let seed = fs::read(&made).expect("the backup file");
    backup::read(&made, &key, TENANT, None).expect("the seed backup reads back");
    let work = root.path().join("work.icbak");
    let n = iterations(20_000);
    let run = fuzz_bytes(
        "encrypted backup",
        std::slice::from_ref(&seed),
        n,
        0xF1,
        |b| {
            fs::write(&work, b).expect("write mutated backup");
            let accepted = backup::read(&work, &key, TENANT, None).is_ok();
            // Only the backup that was made may read back: a changed byte that is accepted is a hole.
            assert!(
                !accepted || b == seed.as_slice(),
                "a changed backup was accepted"
            );
            accepted
        },
    );
    report(&[run]);
}
