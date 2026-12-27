//! A damaged store is an error: never a panic, never an outsized allocation, never a rewrite.

use std::fs;
use std::path::Path;

use mseg::{MemoryInput, MsegError, Shard};

const DIM: usize = 4;
const FILES: [&str; 4] = ["shard.amr", "shard.vec", "shard.txt", "shard.edg"];

fn store(root: &Path) {
    let mut shard = Shard::open(root, "acme", DIM).unwrap();
    for n in 0..3 {
        shard
            .segment()
            .insert(MemoryInput::new("a memory", vec![n as f32, 1.0, 0.0, 0.0]))
            .unwrap();
    }
    shard.segment().flush().unwrap();
}

fn files(root: &Path) -> Vec<Vec<u8>> {
    FILES
        .iter()
        .map(|name| fs::read(root.join("acme").join(name)).unwrap())
        .collect()
}

fn overwrite(path: &Path, at: usize, bytes: &[u8]) {
    let mut all = fs::read(path).unwrap();
    all[at..at + bytes.len()].copy_from_slice(bytes);
    fs::write(path, all).unwrap();
}

/// Offsets in the 64-byte header (SPEC §1.2).
const DIM_AT: usize = 8;
const SLOT_COUNT_AT: usize = 12;

#[test]
fn a_header_that_cannot_be_right_is_refused_and_nothing_is_changed() {
    for (at, value) in [
        (DIM_AT, 0u32),
        (DIM_AT, 262_160),
        (DIM_AT, u32::MAX),
        (SLOT_COUNT_AT, 1_000_000),
        (SLOT_COUNT_AT, u32::MAX),
    ] {
        let root = tempfile::tempdir().unwrap();
        store(root.path());
        overwrite(
            &root.path().join("acme").join("shard.amr"),
            at,
            &value.to_le_bytes(),
        );
        let before = files(root.path());
        let opened = Shard::open(root.path(), "acme", DIM);
        assert!(
            matches!(opened, Err(MsegError::Corrupt(_))),
            "offset {at} = {value}"
        );
        assert_eq!(files(root.path()), before, "offset {at} = {value}");
    }
}

#[test]
fn a_missing_slot_file_does_not_wipe_the_rest() {
    let root = tempfile::tempdir().unwrap();
    store(root.path());
    let dir = root.path().join("acme");
    fs::remove_file(dir.join("shard.amr")).unwrap();
    let text = fs::read(dir.join("shard.txt")).unwrap();
    assert!(matches!(
        Shard::open(root.path(), "acme", DIM),
        Err(MsegError::Corrupt(_))
    ));
    assert_eq!(fs::read(dir.join("shard.txt")).unwrap(), text);
    assert!(!dir.join("shard.amr").exists());
}

#[test]
fn a_store_cut_short_while_growing_still_opens() {
    let root = tempfile::tempdir().unwrap();
    store(root.path());
    // The slot file grew and the vector file did not: only what both hold is used.
    let amr = root.path().join("acme").join("shard.amr");
    let longer = fs::metadata(&amr).unwrap().len() + 4096 * 202;
    fs::OpenOptions::new()
        .write(true)
        .open(&amr)
        .unwrap()
        .set_len(longer)
        .unwrap();
    let mut shard = Shard::open(root.path(), "acme", DIM).unwrap();
    assert_eq!(shard.segment().live_count(), 3);
}
