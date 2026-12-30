//! The store-level rules of "every write is signed before it is committed", each one tried
//! against the real files.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use icarus_crypto::vault::{self, Credentials, NewSource, Vault};
use icarus_ledger::{AnchorPlace, AnchorStatus, Error, KeyLocation, SignedShard, SlotStatus};
use mseg::{Filter, MemoryInput, Shard, SlotImage};
use sha2::{Digest, Sha384};

const DIM: usize = 4;
const TENANT: &str = "acme";

struct World {
    root: tempfile::TempDir,
}

impl World {
    fn new() -> Self {
        let world = Self::at(tempfile::tempdir().unwrap());
        vault::init(
            &world.keys_dir(),
            &NewSource::Keyfile(world.root.path().join("apart/vault.key")),
            &world.apart(),
        )
        .unwrap();
        world
    }
    fn at(root: tempfile::TempDir) -> Self {
        Self { root }
    }
    fn data(&self) -> PathBuf {
        self.root.path().join("data")
    }
    fn keys_dir(&self) -> PathBuf {
        self.root.path().join("home/keys")
    }
    fn apart(&self) -> Vec<PathBuf> {
        vec![self.data(), self.root.path().join("home")]
    }
    fn dir(&self, tenant: &str) -> PathBuf {
        self.data().join(tenant)
    }
    fn keys(&self) -> KeyLocation {
        KeyLocation {
            dir: self.keys_dir(),
            pin: None,
            anchors: AnchorPlace::Folder(self.anchors()),
        }
    }
    /// Where the rollback anchors are kept: not part of any store.
    fn anchors(&self) -> PathBuf {
        self.root.path().join("anchors")
    }
    fn forget_anchor(&self) {
        let _ = fs::remove_dir_all(self.anchors());
    }
    fn saved_anchors(&self) -> Vec<(PathBuf, Vec<u8>)> {
        fs::read_dir(self.anchors())
            .into_iter()
            .flatten()
            .map(|file| file.unwrap().path())
            .map(|path| (path.clone(), fs::read(path).unwrap()))
            .collect()
    }
    fn put_anchors(&self, saved: &[(PathBuf, Vec<u8>)]) {
        self.forget_anchor();
        fs::create_dir_all(self.anchors()).unwrap();
        for (path, bytes) in saved {
            fs::write(path, bytes).unwrap();
        }
    }
    fn vault(&self) -> Vault {
        open_vault(&self.keys_dir(), &self.apart())
    }
    fn open(&self) -> SignedShard {
        self.open_as(TENANT)
    }
    fn open_as(&self, tenant: &str) -> SignedShard {
        SignedShard::open(&self.data(), tenant, DIM, self.keys(), &mut self.vault()).unwrap()
    }
    /// The data files of an encrypted store, opened behind the ledger's back: what somebody
    /// who holds the data key but no signing key can do.
    fn raw(&self, tenant: &str) -> Shard {
        let key = self.vault().existing_data_key(tenant).unwrap().unwrap();
        Shard::open_sealed(&self.data(), tenant, DIM, &key, None).unwrap()
    }
}

fn open_vault(keys: &Path, apart: &[PathBuf]) -> Vault {
    Vault::open(keys, &Credentials::default(), apart, None).unwrap()
}

fn mem(text: &str, x: f32) -> MemoryInput {
    let mut mem = MemoryInput::new(text, vec![x, 1.0, 0.5, 0.25]);
    mem.created_at = Some(1_700_000_000_000_000_000 + i64::from(x as i32));
    mem.valid_from = 1_600_000_000_000_000_000;
    mem.entity_bitmap = 0b1010;
    mem
}

/// What a reader can see of a store.
fn observe(store: &mut Shard) -> BTreeMap<u32, Option<SlotImage>> {
    let segment = store.segment();
    (0..segment.slot_count())
        .map(|slot| (slot, segment.image(slot).ok()))
        .collect()
}

fn seen(world: &World) -> BTreeMap<u32, Option<SlotImage>> {
    observe(&mut world.raw(TENANT))
}

/// Every file of a store, by its path inside the store's folder.
fn snapshot(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut folders = vec![dir.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).into_iter().flatten() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
            } else if path.file_name().is_some_and(|n| n != "shard.lock") {
                let name = path
                    .strip_prefix(dir)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_string();
                files.insert(name, fs::read(path).unwrap());
            }
        }
    }
    files
}

fn restore(dir: &Path, files: &BTreeMap<String, Vec<u8>>) {
    for name in snapshot(dir).keys() {
        if !files.contains_key(name) {
            fs::remove_file(dir.join(name)).unwrap();
        }
    }
    for (name, bytes) in files {
        let path = dir.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }
}

/// Four records with every kind of write behind them: slot 0 rewritten and linked, slot 1
/// superseded by slot 3, slot 2 deleted.
fn populate(store: &mut SignedShard, vault: &mut Vault) {
    let a = store.insert(vault, mem("alpha record", 1.0)).unwrap();
    let b = store.insert(vault, mem("bravo record", 2.0)).unwrap();
    let c = store.insert(vault, mem("charlie record", 3.0)).unwrap();
    store.rewrite_text(vault, a, "alpha rewritten").unwrap();
    store.add_edge(vault, a, b, 2, 7).unwrap();
    // More links than a slot holds inline, so the overflow file is in use too.
    for kind in 1..=5 {
        store.add_edge(vault, a, b, kind, 7).unwrap();
    }
    store
        .update(vault, b, mem("bravo second version", 4.0))
        .unwrap();
    store.delete(vault, c).unwrap();
}

fn assert_clean(store: &mut SignedShard) {
    let report = store.verify_all().unwrap();
    assert!(report.ok(), "{report:?}");
}

#[test]
fn every_kind_of_write_is_signed_and_survives_reopening() {
    let world = World::new();
    let mut vault = world.vault();
    let mut store = world.open();
    populate(&mut store, &mut vault);
    assert_clean(&mut store);
    let report = store.verify_all().unwrap();
    assert_eq!((report.verified, report.deleted), (3, 1));
    drop(store);

    // Verifying needs the public keys only.
    let mut store = world.open();
    assert_clean(&mut store);
    assert!(matches!(
        store.verify_slot(0).unwrap(),
        SlotStatus::Verified {
            generation: 8,
            deleted: false,
            ..
        }
    ));
    assert!(matches!(
        store.verify_slot(2).unwrap(),
        SlotStatus::Verified { deleted: true, .. }
    ));
    assert_eq!(store.get(0).unwrap().text, "alpha rewritten");
    let hits = store
        .recall(&[4.0, 1.0, 0.5, 0.25], &Filter::default(), 10)
        .unwrap();
    assert!(hits.iter().any(|h| h.text == "bravo second version"));
    assert!(hits.iter().all(|h| h.text != "charlie record"));

    // A freed slot is used again, under a new identity.
    let d = store.insert(&mut vault, mem("delta record", 5.0)).unwrap();
    assert_eq!(d, 2);
    assert!(matches!(
        store.verify_slot(d).unwrap(),
        SlotStatus::Verified {
            generation: 1,
            deleted: false,
            ..
        }
    ));
    assert_clean(&mut store);
}

#[test]
fn a_write_that_cannot_be_signed_leaves_no_trace() {
    let world = World::new();
    let mut vault = world.vault();
    let mut store = world.open();
    populate(&mut store, &mut vault);
    store.flush().unwrap();
    let before = snapshot(&world.dir(TENANT));

    // The signing keys are gone: nothing is written, by any kind of write.
    let vault_file = world.keys_dir().join("vault.json");
    let kept = fs::read(&vault_file).unwrap();
    fs::remove_file(&vault_file).unwrap();
    assert!(store.insert(&mut vault, mem("not signed", 9.0)).is_err());
    assert!(store.rewrite_text(&mut vault, 0, "not signed").is_err());
    assert!(store.add_edge(&mut vault, 0, 3, 1, 1).is_err());
    assert!(store.update(&mut vault, 0, mem("not signed", 9.0)).is_err());
    assert!(store.delete(&mut vault, 0).is_err());
    assert_eq!(snapshot(&world.dir(TENANT)), before);

    fs::write(&vault_file, kept).unwrap();
    store.insert(&mut vault, mem("signed again", 9.0)).unwrap();
    assert_clean(&mut store);
}

#[test]
fn records_that_cannot_be_right_are_refused() {
    let world = World::new();
    let mut vault = world.vault();
    let mut store = world.open();
    let short = MemoryInput::new("x", vec![1.0]);
    assert!(store.insert(&mut vault, short).is_err());
    for bad in [f32::NAN, f32::INFINITY] {
        assert!(matches!(
            store.insert(&mut vault, mem("x", bad)),
            Err(Error::Invalid(_))
        ));
    }
    let mut layered = mem("x", 1.0);
    layered.layer = 4;
    assert!(store.insert(&mut vault, layered).is_err());
    let huge = "x".repeat(65_537);
    assert!(store.insert(&mut vault, mem(&huge, 1.0)).is_err());
    assert_eq!(store.slot_count(), 0);
}

#[test]
fn a_change_to_any_signed_part_is_reported_and_never_signed_over() {
    let world = World::new();
    let mut vault = world.vault();
    let mut store = world.open();
    populate(&mut store, &mut vault);
    drop(store);
    let good = snapshot(&world.dir(TENANT));
    let original = seen(&world);

    type Change = fn(&mut SlotImage);
    let changes: [(&str, Change); 8] = [
        ("text", |i| i.text[0] ^= 1),
        ("vector", |i| {
            i.vector[1] = f32::from_bits(i.vector[1].to_bits() ^ 1)
        }),
        ("edges", |i| i.edges[0].2 ^= 1),
        ("creation time", |i| i.created_at ^= 1),
        ("valid-from time", |i| i.valid_from ^= 1),
        ("entity bitmap", |i| i.entity_bitmap ^= 1),
        ("layer", |i| i.layer ^= 1),
        ("superseded state", |i| i.superseded = !i.superseded),
    ];
    for (what, change) in changes {
        restore(&world.dir(TENANT), &good);
        // Going back to the good copy is a rollback, which is not what is tested here.
        world.forget_anchor();
        let mut raw = world.raw(TENANT);
        let mut image = original[&0].clone().unwrap();
        change(&mut image);
        raw.segment().apply(0, &image).unwrap();
        drop(raw);

        let mut store = world.open();
        let status = store.verify_slot(0).unwrap();
        assert_eq!(
            status,
            SlotStatus::Failed(format!("the {what} is not what was signed"))
        );
        assert!(!store.verify_all().unwrap().ok());
        // Signing it again would launder the change.
        for refused in [
            store.rewrite_text(&mut vault, 0, "fresh"),
            store.add_edge(&mut vault, 0, 3, 1, 1),
            store.update(&mut vault, 0, mem("fresh", 8.0)).map(drop),
        ] {
            assert!(matches!(refused, Err(Error::RecordTampered(_))), "{what}");
        }
        // It can still be thrown away.
        store.delete(&mut vault, 0).unwrap();
        assert_clean(&mut store);
    }
}

/// Flip one byte at a time in every file of a store. Each flip must be reported, or refused,
/// or else change nothing that a reader can see.
#[test]
fn no_single_byte_change_goes_unnoticed() {
    let world = World::new();
    let mut vault = world.vault();
    let mut store = world.open();
    populate(&mut store, &mut vault);
    drop(store);
    let dir = world.dir(TENANT);
    let good = snapshot(&dir);
    let original = seen(&world);

    let mut vault = world.vault();
    let mut tried = 0;
    let mut silent = Vec::new();
    // Trying every byte takes minutes, so by default long runs that all take the same path
    // (the padding after a header, the body of a signature, the middle of a ciphertext) are
    // sampled; `ICARUS_EXHAUSTIVE=1` tries every byte.
    let exhaustive = std::env::var_os("ICARUS_EXHAUSTIVE").is_some();
    for (name, bytes) in &good {
        let sealed = name.starts_with("sealed/");
        let last_used = bytes.iter().rposition(|&b| b != 0).map_or(0, |at| at + 1);
        let offsets: Vec<usize> = if exhaustive {
            (0..bytes.len()).collect()
        } else if sealed {
            // The whole header, the tag at the end, and a sample of what lies between.
            (0..bytes.len())
                .filter(|&at| at < 96 || at + 32 >= bytes.len() || at % 4999 == 0)
                .collect()
        } else {
            // Every byte up to the last used one, then a sample of the unused space behind it.
            let logged = matches!(name.as_str(), "shard.ledger" | "audit.log");
            (0..last_used)
                .filter(|&at| !logged || at < 512 || at % 13 == 0 || at % 97 == 0)
                .chain((last_used..bytes.len()).step_by(4093))
                .collect()
        };
        for at in offsets {
            tried += 1;
            let mut altered = bytes.clone();
            altered[at] ^= 0x01;
            restore(&dir, &good);
            fs::write(dir.join(name), &altered).unwrap();

            let Ok(mut store) =
                SignedShard::open(&world.data(), TENANT, DIM, world.keys(), &mut vault)
            else {
                continue;
            };
            let reported = store.verify_all().map_or(true, |r| !r.ok());
            drop(store);
            if reported {
                continue;
            }
            // A sealed file has no byte that may change: it is authenticated as a whole.
            if sealed || seen(&world) != original {
                silent.push(format!("{name} byte {at}"));
            }
        }
    }
    assert!(
        good.keys()
            .any(|name| name.starts_with("sealed/") && name != "sealed/index"),
        "no chunk was tried: {:?}",
        good.keys()
    );
    assert!(tried > 500, "only {tried} bytes tried");
    assert!(silent.is_empty(), "unnoticed: {silent:?}");
}

#[test]
fn signatures_do_not_move_between_tenants_or_slots() {
    let world = World::new();
    let mut vault = world.vault();
    for tenant in [TENANT, "other"] {
        let mut store = world.open_as(tenant);
        store.insert(&mut vault, mem("same text", 1.0)).unwrap();
        store.insert(&mut vault, mem("second", 2.0)).unwrap();
    }
    let theirs = snapshot(&world.dir("other"));

    // One tenant's whole store under another tenant's name: it does not open, and nothing
    // is written into it.
    let ours = snapshot(&world.dir(TENANT));
    restore(&world.dir(TENANT), &theirs);
    assert!(SignedShard::open(&world.data(), TENANT, DIM, world.keys(), &mut vault).is_err());
    assert_eq!(snapshot(&world.dir(TENANT)), theirs);

    // Their logs beside our data: the ledger itself says whose it is.
    restore(&world.dir(TENANT), &ours);
    for name in [
        "shard.ledger",
        "shard.wal",
        "audit.log",
        "audit.checkpoints",
    ] {
        match theirs.get(name) {
            Some(bytes) => fs::write(world.dir(TENANT).join(name), bytes).unwrap(),
            None => drop(fs::remove_file(world.dir(TENANT).join(name))),
        }
    }
    let mut store = world.open();
    let report = store.verify_all().unwrap();
    assert!(report.store_error.unwrap().contains("another tenant"));
    assert!(store.insert(&mut vault, mem("x", 3.0)).is_err());
    drop(store);

    // One slot's content under another slot's signature.
    let mut raw = world.raw("other");
    let first = raw.segment().image(0).unwrap();
    let second = raw.segment().image(1).unwrap();
    raw.segment().apply(0, &second).unwrap();
    raw.segment().apply(1, &first).unwrap();
    drop(raw);
    let mut store = world.open_as("other");
    for slot in [0, 1] {
        assert!(matches!(
            store.verify_slot(slot).unwrap(),
            SlotStatus::Failed(_)
        ));
    }
}

#[test]
fn a_deleted_record_cannot_come_back_and_a_record_cannot_be_dropped() {
    let world = World::new();
    let mut vault = world.vault();
    let mut store = world.open();
    store.insert(&mut vault, mem("keep", 1.0)).unwrap();
    store.insert(&mut vault, mem("remove me", 2.0)).unwrap();
    store.flush().unwrap();
    let mut raw_image = None;
    {
        drop(store);
        let mut raw = world.raw(TENANT);
        raw_image.replace(raw.segment().image(1).unwrap());
    }
    let mut store = world.open();
    store.delete(&mut vault, 1).unwrap();
    drop(store);
    let good = snapshot(&world.dir(TENANT));

    // Put the deleted content back.
    let mut raw = world.raw(TENANT);
    raw.segment().apply(1, &raw_image.unwrap()).unwrap();
    drop(raw);
    let mut store = world.open();
    assert_eq!(
        store.verify_slot(1).unwrap(),
        SlotStatus::Failed("a deleted record reappeared".into())
    );
    drop(store);

    // Delete a record behind the ledger's back.
    restore(&world.dir(TENANT), &good);
    let mut raw = world.raw(TENANT);
    raw.segment().delete(0).unwrap();
    drop(raw);
    let mut store = world.open();
    assert_eq!(
        store.verify_slot(0).unwrap(),
        SlotStatus::Failed("deleted without a signed tombstone".into())
    );
    // The freed slot is not quietly written over.
    assert!(matches!(
        store.insert(&mut vault, mem("x", 3.0)),
        Err(Error::StoreTampered(_))
    ));
    drop(store);

    // Add a record behind the ledger's back.
    restore(&world.dir(TENANT), &good);
    let mut raw = world.raw(TENANT);
    raw.segment().insert(mem("planted", 7.0)).unwrap();
    drop(raw);
    let mut store = world.open();
    assert!(!store.verify_all().unwrap().ok());
}

#[test]
fn a_damaged_ledger_stops_writes_and_is_left_as_it_is() {
    let world = World::new();
    let mut vault = world.vault();
    let mut store = world.open();
    populate(&mut store, &mut vault);
    drop(store);
    let dir = world.dir(TENANT);
    let good = snapshot(&dir);

    let ledger = &good["shard.ledger"];
    let cases: [(&str, Vec<u8>); 3] = [
        ("cut short", ledger[..ledger.len() - 3].to_vec()),
        (
            "extended",
            [ledger.as_slice(), &ledger[ledger.len() - 40..]].concat(),
        ),
        ("edited", {
            let mut edited = ledger.clone();
            edited[ledger.len() / 2] ^= 1;
            edited
        }),
    ];
    for (what, altered) in cases {
        restore(&dir, &good);
        fs::write(dir.join("shard.ledger"), &altered).unwrap();
        let mut store = world.open();
        assert!(store.verify_all().unwrap().store_error.is_some(), "{what}");
        assert!(store.insert(&mut vault, mem("x", 1.0)).is_err(), "{what}");
        assert!(store.get(0).is_ok(), "reads still work: {what}");
        let warning = store.integrity_warning().unwrap();
        assert!(
            warning.starts_with("ICARUS_STORE_TAMPERED"),
            "{what}: {warning}"
        );
        drop(store);
        assert_eq!(
            fs::read(dir.join("shard.ledger")).unwrap(),
            altered,
            "{what}"
        );
    }

    // Taking the ledger and the write log away does not make it a store of an earlier ICARUS.
    restore(&dir, &good);
    fs::remove_file(dir.join("shard.ledger")).unwrap();
    fs::remove_file(dir.join("shard.wal")).unwrap();
    let mut store = world.open();
    assert!(store.verify_all().unwrap().store_error.is_some());
    assert!(store.insert(&mut vault, mem("x", 1.0)).is_err());
    drop(store);

    // With the audit log gone as well it still is not one: it is encrypted, which no store
    // of an earlier ICARUS is. With an anchor and without, nothing is written.
    fs::remove_file(dir.join("audit.log")).unwrap();
    for anchored in [true, false] {
        if !anchored {
            world.forget_anchor();
        }
        let mut store = world.open();
        let report = store.verify_all().unwrap();
        assert!(!report.legacy && !report.ok(), "{report:?}");
        assert!(report.store_error.is_some(), "{report:?}");
        assert!(matches!(
            store.insert(&mut vault, mem("x", 1.0)),
            Err(Error::StoreTampered(_))
        ));
        assert!(store.anchor_accept(&mut vault).is_err());
        assert!(!dir.join("shard.ledger").exists());
    }
}

#[test]
fn a_store_from_0_1_x_is_readable_and_not_writable() {
    let world = World::new();
    let mut vault = world.vault();
    let mut old = Shard::open(&world.data(), TENANT, DIM).unwrap();
    old.segment().insert(mem("from before", 1.0)).unwrap();
    drop(old);
    let before = snapshot(&world.dir(TENANT));

    let mut store = world.open();
    assert_eq!(store.get(0).unwrap().text, "from before");
    let report = store.verify_all().unwrap();
    assert!(report.legacy && !report.ok());
    assert_eq!(report.unsigned, vec![0]);
    assert!(matches!(
        store.insert(&mut vault, mem("new", 2.0)),
        Err(Error::NeedsMigration)
    ));
    assert!(matches!(
        store.delete(&mut vault, 0),
        Err(Error::NeedsMigration)
    ));
    drop(store);
    assert_eq!(snapshot(&world.dir(TENANT)), before);
}

#[test]
fn old_signatures_hold_after_the_signing_key_is_rotated() {
    let world = World::new();
    let mut vault = world.vault();
    let mut store = world.open();
    store.insert(&mut vault, mem("before", 1.0)).unwrap();
    vault.rotate_signing_key(TENANT, None).unwrap();
    store.insert(&mut vault, mem("after", 2.0)).unwrap();
    assert_clean(&mut store);
    let id = |store: &mut SignedShard, slot| match store.verify_slot(slot).unwrap() {
        SlotStatus::Verified { key_id, .. } => key_id,
        other => panic!("{other:?}"),
    };
    assert_ne!(id(&mut store, 0), id(&mut store, 1));
}

#[test]
fn many_rewrites_checkpoint_and_compact_the_ledger() {
    let world = World::new();
    let mut vault = world.vault();
    let mut store = world.open();
    store.insert(&mut vault, mem("counter", 1.0)).unwrap();
    for n in 0..1100 {
        store
            .rewrite_text(&mut vault, 0, &format!("counter {n}"))
            .unwrap();
    }
    let ledger = fs::metadata(world.dir(TENANT).join("shard.ledger"))
        .unwrap()
        .len();
    assert!(
        ledger < 400 * 1024,
        "ledger was not compacted: {ledger} bytes"
    );
    assert_clean(&mut store);
    drop(store);
    let mut store = world.open();
    assert_clean(&mut store);
    assert_eq!(store.get(0).unwrap().text, "counter 1099");
    store.compact().unwrap();
    assert_clean(&mut store);
    assert_eq!(store.get(0).unwrap().text, "counter 1099");
}

// --- crashes ----------------------------------------------------------------------------------

/// Run in a child process: open the store named in the environment, do one write, and die at
/// the point named in `ICARUS_CRASH_AT`. Does nothing in an ordinary test run.
#[test]
fn crash_child() {
    let Ok(root) = std::env::var("ICARUS_TEST_ROOT") else {
        return;
    };
    let root = PathBuf::from(root);
    let apart = vec![root.join("data"), root.join("home")];
    let mut vault = open_vault(&root.join("home/keys"), &apart);
    let keys = KeyLocation {
        dir: root.join("home/keys"),
        pin: None,
        anchors: AnchorPlace::Folder(root.join("anchors")),
    };
    let mut store = SignedShard::open(&root.join("data"), TENANT, DIM, keys, &mut vault).unwrap();
    match std::env::var("ICARUS_TEST_OP").unwrap().as_str() {
        "insert" => drop(store.insert(&mut vault, mem("new record", 9.0)).unwrap()),
        "rewrite" => store.rewrite_text(&mut vault, 0, "new text").unwrap(),
        "edge" => store.add_edge(&mut vault, 0, 3, 1, 1).unwrap(),
        "update" => drop(
            store
                .update(&mut vault, 0, mem("new version", 9.0))
                .unwrap(),
        ),
        "delete" => store.delete(&mut vault, 0).unwrap(),
        "compact" => drop(store.compact().unwrap()),
        // Says when it starts, so that it can be killed from outside while at work.
        "compact-announced" => {
            println!("\nready");
            store.compact().unwrap();
        }
        other => panic!("unknown operation {other}"),
    }
    store.flush().unwrap();
}

/// Whether the child died (at its crash point) rather than finishing.
fn crash(world: &World, op: &str, point: &str) -> bool {
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "crash_child", "--nocapture", "--test-threads=1"])
        .env("ICARUS_TEST_ROOT", world.root.path())
        .env("ICARUS_TEST_OP", op)
        .env("ICARUS_CRASH_AT", point)
        .output()
        .unwrap();
    let code = output.status.code();
    assert!(
        matches!(code, Some(0 | 86)),
        "{op} at {point}: {code:?}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    code == Some(86)
}

#[test]
fn a_crash_at_any_step_leaves_the_write_whole_or_absent() {
    let world = World::new();
    let mut vault = world.vault();
    let mut store = world.open();
    populate(&mut store, &mut vault);
    drop(store);
    let dir = world.dir(TENANT);
    let start = snapshot(&dir);
    let before = seen(&world);
    let anchors = world.saved_anchors();
    let put_back = || {
        restore(&dir, &start);
        world.put_anchors(&anchors);
    };

    for op in ["insert", "rewrite", "edge", "update", "delete"] {
        put_back();
        assert!(!crash(&world, op, "nowhere"), "{op} did not finish");
        let after = seen(&world);
        assert_ne!(after, before, "{op}");

        let mut points = vec![
            "before-wal",
            "wal-partial",
            "wal-synced",
            "after-apply",
            "ledger-partial",
            "after-ledger",
            "audit-partial",
            "after-audit",
            "checkpoint-engine-flushed",
            "checkpoint-ledger-synced",
            "checkpoint-wal-tmp",
            "seal-chunks-written",
            "seal-index-staged",
            "seal-committed",
        ];
        if op == "update" {
            points.push("mid-apply");
        }
        for point in points {
            put_back();
            assert!(crash(&world, op, point), "{op}: never reached {point}");
            let mut store = world.open();
            let report = store.verify_all().unwrap();
            assert!(report.ok(), "{op} at {point}: {report:?}");
            drop(store);
            let now = seen(&world);
            if matches!(point, "before-wal" | "wal-partial") {
                assert_eq!(now, before, "{op} at {point} must not have happened");
            } else {
                // Times taken while writing differ between runs: compare what was asked for.
                assert_eq!(shape(&now), shape(&after), "{op} at {point} must be whole");
            }
            // And the store takes writes again.
            let mut store = world.open();
            store.insert(&mut vault, mem("afterwards", 11.0)).unwrap();
            assert_clean(&mut store);
        }
    }
}

fn shape(seen: &BTreeMap<u32, Option<SlotImage>>) -> Vec<(u32, bool, bool, Vec<u8>, usize)> {
    seen.iter()
        .map(|(&slot, image)| {
            let i = image.as_ref().unwrap();
            (slot, i.deleted, i.superseded, i.text.clone(), i.edges.len())
        })
        .collect()
}

#[test]
fn a_crash_while_compacting_the_ledger_loses_nothing() {
    let world = World::new();
    let mut vault = world.vault();
    let mut store = world.open();
    populate(&mut store, &mut vault);
    drop(store);
    assert!(crash(&world, "compact", "compact-ledger-replaced"));
    let mut store = world.open();
    assert_clean(&mut store);
    store.insert(&mut vault, mem("afterwards", 11.0)).unwrap();
    assert_clean(&mut store);
    drop(store);
    assert_clean(&mut world.open());
}

/// A store whose compaction has plenty to move: deleted, replaced and linked records.
fn churned(world: &World, records: u32) {
    let mut vault = world.vault();
    let mut store = world.open();
    for i in 0..records {
        let long = format!("record {i} holds {}; ", i * 7919).repeat(1 + i as usize % 30);
        store.insert(&mut vault, mem(&long, i as f32)).unwrap();
    }
    for i in (0..records).step_by(9) {
        for n in 0..12 {
            store.add_edge(&mut vault, i, n, 1, 1).unwrap();
        }
    }
    for i in (1..records).step_by(7) {
        store
            .rewrite_text(&mut vault, i, &format!("rewritten {i}"))
            .unwrap();
    }
    for i in (0..records).step_by(3) {
        store.delete(&mut vault, i).unwrap();
    }
}

fn assert_compaction_lost_nothing(
    world: &World,
    before: &BTreeMap<u32, Option<SlotImage>>,
    when: &str,
) {
    let mut store = world.open();
    let report = store.verify_all().unwrap();
    assert!(report.ok(), "{when}: {report:?}");
    drop(store);
    assert_eq!(&seen(world), before, "{when}");
    let mut store = world.open();
    store.compact().unwrap();
    assert_clean(&mut store);
    drop(store);
    assert_eq!(&seen(world), before, "{when}, compacted again");
}

#[test]
fn a_crash_at_any_step_of_a_compaction_loses_nothing() {
    let world = World::new();
    churned(&world, 60);
    let dir = world.dir(TENANT);
    let start = snapshot(&dir);
    let anchors = world.saved_anchors();
    let before = seen(&world);
    // An encrypted segment is rewritten in memory and committed by one flush: these are the
    // steps of that flush, and the one in the middle of moving the slots.
    for point in [
        "compact-mid-apply",
        "seal-chunks-written",
        "seal-index-staged",
        "seal-committed",
    ] {
        restore(&dir, &start);
        world.put_anchors(&anchors);
        assert!(crash(&world, "compact", point), "never reached {point}");
        assert_compaction_lost_nothing(&world, &before, point);
    }
}

#[test]
fn killing_a_compaction_at_any_moment_loses_nothing() {
    let world = World::new();
    churned(&world, 150);
    let dir = world.dir(TENANT);
    let start = snapshot(&dir);
    let anchors = world.saved_anchors();
    let before = seen(&world);
    let put_back = || {
        restore(&dir, &start);
        world.put_anchors(&anchors);
    };

    let child = |delay: Option<Duration>| {
        let mut process = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "crash_child", "--nocapture", "--test-threads=1"])
            .env("ICARUS_TEST_ROOT", world.root.path())
            .env("ICARUS_TEST_OP", "compact-announced")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = BufReader::new(process.stdout.take().unwrap()).lines();
        assert!(
            out.by_ref()
                .map_while(Result::ok)
                .any(|line| line == "ready"),
            "the child could not open the store"
        );
        let started = Instant::now();
        if let Some(delay) = delay {
            std::thread::sleep(delay);
            let _ = process.kill();
        } else {
            // Read on until the compaction is over.
            let _ = out.by_ref().map_while(Result::ok).count();
        }
        let took = started.elapsed();
        let status = process.wait().unwrap();
        (status.success(), took)
    };

    let (finished, whole) = child(None);
    assert!(finished);
    let trials = 24;
    let mut cut_short = 0;
    for trial in 0..trials {
        put_back();
        let (finished, _) = child(Some(whole * trial / trials));
        cut_short += u32::from(!finished);
        assert_compaction_lost_nothing(&world, &before, &format!("kill {trial}"));
    }
    assert!(cut_short > trials / 4, "only {cut_short} kills landed");
}

// --- the audit log and the rollback anchor ----------------------------------------------------

/// A log file cut into its header and its frames.
fn frames(bytes: &[u8]) -> (Vec<u8>, Vec<Vec<u8>>) {
    let tenant = u16::from_le_bytes([bytes[10], bytes[11]]) as usize;
    let mut at = 8 + 2 + 2 + 16 + tenant + 8;
    let header = bytes[..at].to_vec();
    let mut out = Vec::new();
    while at < bytes.len() {
        let len = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        out.push(bytes[at..at + 16 + len].to_vec());
        at += 16 + len;
    }
    (header, out)
}

fn joined(header: &[u8], frames: &[Vec<u8>]) -> Vec<u8> {
    let mut out = header.to_vec();
    frames.iter().for_each(|f| out.extend_from_slice(f));
    out
}

/// A frame with its body changed and its checksum made right again, as someone who means it
/// would do.
fn reframed(frame: &[u8], change: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
    let mut body = frame[8..frame.len() - 8].to_vec();
    change(&mut body);
    let len = body.len() as u32;
    let mut summed = len.to_le_bytes().to_vec();
    summed.extend_from_slice(&body);
    let mut out = len.to_le_bytes().to_vec();
    out.extend_from_slice(&(!len).to_le_bytes());
    out.extend_from_slice(&body);
    out.extend_from_slice(&Sha384::digest(&summed)[..8]);
    out
}

/// A record or an audit entry with its signature taken off.
fn unsigned(body: &mut Vec<u8>) {
    let signed = u32::from_le_bytes(body[..4].try_into().unwrap()) as usize;
    body.truncate(4 + signed);
    body.extend_from_slice(&0u32.to_le_bytes());
}

/// The last byte of what was signed, just before the signature.
fn edit_signed_part(body: &mut [u8]) {
    let signed = u32::from_le_bytes(body[..4].try_into().unwrap()) as usize;
    body[4 + signed - 1] ^= 1;
}

fn assert_reported(world: &World, what: &str) {
    let mut store = world.open();
    let report = store.verify_all().unwrap();
    assert!(!report.ok(), "{what}: {report:?}");
}

#[test]
fn a_signature_taken_away_is_reported() {
    let world = World::new();
    let mut vault = world.vault();
    let mut store = world.open();
    populate(&mut store, &mut vault);
    drop(store);
    let dir = world.dir(TENANT);
    let good = snapshot(&dir);

    for file in ["shard.ledger", "audit.log"] {
        let (header, all) = frames(&good[file]);
        for at in [0, all.len() / 2, all.len() - 1] {
            // The signature alone.
            let mut altered = all.clone();
            altered[at] = reframed(&altered[at], unsigned);
            restore(&dir, &good);
            fs::write(dir.join(file), joined(&header, &altered)).unwrap();
            assert_reported(&world, &format!("{file}: signature {at} removed"));

            // The whole line.
            let mut altered = all.clone();
            altered.remove(at);
            restore(&dir, &good);
            fs::write(dir.join(file), joined(&header, &altered)).unwrap();
            assert_reported(&world, &format!("{file}: entry {at} removed"));
        }
    }
}

#[test]
fn an_edited_or_cut_audit_log_is_reported() {
    let world = World::new();
    let mut vault = world.vault();
    let mut store = world.open();
    populate(&mut store, &mut vault);
    let report = store.verify_all().unwrap();
    let audit = report.audit.unwrap();
    assert_eq!(audit.entries, store.position().0);
    assert!(audit.failures.is_empty());
    drop(store);
    let dir = world.dir(TENANT);
    let good = snapshot(&dir);
    let (header, all) = frames(&good["audit.log"]);
    let last = all.len() - 1;
    let middle = all.len() / 2;

    type Edit = Box<dyn Fn(&mut Vec<Vec<u8>>)>;
    let cases: [(&str, Edit); 7] = [
        ("cut short", Box::new(move |f| f.truncate(middle))),
        ("emptied", Box::new(|f| f.clear())),
        ("reordered", Box::new(move |f| f.swap(middle, middle + 1))),
        ("repeated", Box::new(move |f| f.push(f[last].clone()))),
        (
            "an old entry edited",
            Box::new(move |f| f[middle] = reframed(&f[middle], |b| edit_signed_part(b))),
        ),
        (
            "the last entry edited",
            Box::new(move |f| f[last] = reframed(&f[last], |b| edit_signed_part(b))),
        ),
        (
            "an old signature edited",
            Box::new(move |f| f[middle] = reframed(&f[middle], |b| *b.last_mut().unwrap() ^= 1)),
        ),
    ];
    for (what, edit) in cases {
        let mut altered = all.clone();
        edit(&mut altered);
        restore(&dir, &good);
        fs::write(dir.join("audit.log"), joined(&header, &altered)).unwrap();
        assert_reported(&world, what);
    }

    restore(&dir, &good);
    fs::remove_file(dir.join("audit.log")).unwrap();
    let mut store = world.open();
    let report = store.verify_all().unwrap();
    assert!(report.store_error.unwrap().contains("audit log is missing"));
    assert!(store.insert(&mut vault, mem("x", 1.0)).is_err());
}

#[test]
fn an_older_copy_of_the_whole_store_is_reported_and_not_written_to() {
    let world = World::new();
    let mut vault = world.vault();
    let mut store = world.open();
    populate(&mut store, &mut vault);
    drop(store);
    let dir = world.dir(TENANT);
    let old = snapshot(&dir);

    let mut store = world.open();
    store.insert(&mut vault, mem("written later", 8.0)).unwrap();
    assert!(matches!(store.rollback(), AnchorStatus::Matches { .. }));
    let exported = store.anchor_export().unwrap();
    drop(store);

    restore(&dir, &old);
    let mut store = world.open();
    let report = store.verify_all().unwrap();
    assert!(!report.ok());
    assert!(matches!(report.rollback, AnchorStatus::RolledBack(_)));
    // Nothing is wrong inside the copy itself: only the anchor knows.
    assert!(report.store_error.is_none() && report.failures.is_empty());
    assert!(report.audit.unwrap().failures.is_empty());
    assert_eq!(store.get(0).unwrap().text, "alpha rewritten");
    for refused in [
        store.insert(&mut vault, mem("x", 1.0)).map(drop),
        store.rewrite_text(&mut vault, 0, "x"),
        store.delete(&mut vault, 0),
    ] {
        assert!(matches!(refused, Err(Error::RolledBack(_))), "{refused:?}");
    }
    assert!(matches!(
        store.audit_checkpoint(&mut vault),
        Err(Error::RolledBack(_))
    ));

    // Accepting it is possible, deliberate, and written down.
    store.set_source("cli").unwrap();
    store.anchor_accept(&mut vault).unwrap();
    let accepted = store.audit_entries(store.position().0, 1).unwrap();
    assert_eq!(
        (accepted[0].op.name(), accepted[0].source.as_str()),
        ("anchor-reset", "cli")
    );
    store.insert(&mut vault, mem("carry on", 9.0)).unwrap();
    assert_clean(&mut store);
    // The copy of the anchor kept elsewhere still says what happened.
    assert!(matches!(
        store.check_anchor(&exported).unwrap(),
        AnchorStatus::RolledBack(_)
    ));
    drop(store);
    assert_clean(&mut world.open());
}

#[test]
fn without_an_anchor_rollback_is_not_checked_and_says_so() {
    let world = World::new();
    let mut vault = world.vault();
    let mut store = world.open();
    populate(&mut store, &mut vault);
    let exported = store.anchor_export().unwrap();
    drop(store);
    world.forget_anchor();

    let mut store = world.open();
    let report = store.verify_all().unwrap();
    assert!(report.ok());
    assert!(matches!(report.rollback, AnchorStatus::NotChecked(_)));
    assert!(matches!(
        store.check_anchor(&exported).unwrap(),
        AnchorStatus::Matches { .. }
    ));
    drop(store);
    // Looking never makes an anchor.
    assert!(world.saved_anchors().is_empty());
    let mut store = world.open();
    store.insert(&mut vault, mem("x", 1.0)).unwrap();
    assert!(matches!(store.rollback(), AnchorStatus::Matches { .. }));
    drop(store);
    assert_eq!(world.saved_anchors().len(), 1);
}

#[test]
fn a_deleted_store_is_not_quietly_started_again() {
    let world = World::new();
    let mut vault = world.vault();
    let mut store = world.open();
    store.insert(&mut vault, mem("was here", 1.0)).unwrap();
    drop(store);
    fs::remove_dir_all(world.dir(TENANT)).unwrap();

    let mut store = world.open();
    let report = store.verify_all().unwrap();
    assert!(!report.ok());
    assert!(matches!(report.rollback, AnchorStatus::RolledBack(_)));
    assert!(matches!(
        store.insert(&mut vault, mem("x", 1.0)),
        Err(Error::RolledBack(_))
    ));
    assert!(!world.dir(TENANT).join("shard.ledger").exists());
    store.anchor_accept(&mut vault).unwrap();
    store.insert(&mut vault, mem("anew", 1.0)).unwrap();
    assert_clean(&mut store);
}

#[test]
fn an_older_vault_is_a_rollback_too() {
    let world = World::new();
    let mut vault = world.vault();
    let mut store = world.open();
    store.insert(&mut vault, mem("one", 1.0)).unwrap();
    drop(store);
    let old_store = snapshot(&world.dir(TENANT));
    let old_vault = fs::read(world.keys_dir().join("vault.json")).unwrap();
    vault.rotate_signing_key("other", None).unwrap();
    vault.rotate_signing_key(TENANT, None).unwrap();
    world.open().insert(&mut vault, mem("two", 2.0)).unwrap();

    restore(&world.dir(TENANT), &old_store);
    fs::write(world.keys_dir().join("vault.json"), old_vault).unwrap();
    let mut store = world.open();
    assert!(matches!(store.rollback(), AnchorStatus::RolledBack(_)));
    assert!(!store.verify_all().unwrap().ok());
}

#[test]
fn a_checkpoint_shows_that_the_log_was_cut_without_any_anchor() {
    let world = World::new();
    let mut vault = world.vault();
    let mut store = world.open();
    populate(&mut store, &mut vault);
    drop(store);
    let dir = world.dir(TENANT);
    let old = snapshot(&dir);

    let mut store = world.open();
    store.insert(&mut vault, mem("attested", 8.0)).unwrap();
    let covered = store.audit_checkpoint(&mut vault).unwrap();
    assert_eq!(covered, store.position().0);
    store
        .insert(&mut vault, mem("not yet attested", 9.0))
        .unwrap();
    let audit = store.verify_all().unwrap().audit.unwrap();
    assert_eq!((audit.checkpointed, audit.entries), (covered, covered + 1));
    drop(store);
    let newest = snapshot(&dir);
    world.forget_anchor();

    restore(&dir, &old);
    fs::write(dir.join("audit.checkpoints"), &newest["audit.checkpoints"]).unwrap();
    let mut store = world.open();
    let why = store.verify_all().unwrap().store_error.unwrap();
    assert!(why.contains("it was cut"), "{why}");
    assert!(store.insert(&mut vault, mem("x", 1.0)).is_err());
    drop(store);

    // One byte anywhere in the file, the last frame included, is tampering: the file is never
    // appended to, so no part of it is an unfinished write.
    restore(&dir, &newest);
    let whole = &newest["audit.checkpoints"];
    for at in [
        0,
        whole.len() / 3,
        whole.len() / 2,
        whole.len() - 40,
        whole.len() - 1,
    ] {
        let mut altered = whole.clone();
        altered[at] ^= 1;
        fs::write(dir.join("audit.checkpoints"), &altered).unwrap();
        let mut store = world.open();
        let report = store.verify_all().unwrap();
        assert!(!report.ok(), "byte {at}: {report:?}");
        assert!(
            store.insert(&mut vault, mem("x", 1.0)).is_err(),
            "byte {at}"
        );
    }

    restore(&dir, &newest);
    let (header, mut all) = frames(&newest["audit.checkpoints"]);
    all[0] = reframed(&all[0], |b| *b.last_mut().unwrap() ^= 1);
    fs::write(dir.join("audit.checkpoints"), joined(&header, &all)).unwrap();
    let mut store = world.open();
    let audit = store.verify_all().unwrap().audit.unwrap();
    assert!(
        audit
            .failures
            .iter()
            .any(|f| f.contains("not validly signed")),
        "{audit:?}"
    );
}

#[test]
fn only_a_known_source_is_written_to_the_log() {
    let world = World::new();
    let mut vault = world.vault();
    let mut store = world.open();
    assert!(store.set_source("someone else").is_err());
    store.set_source("mcp").unwrap();
    store.insert(&mut vault, mem("one", 1.0)).unwrap();
    store.add_edge(&mut vault, 0, 0, 1, 1).unwrap();
    store.set_source("daemon").unwrap();
    store.delete(&mut vault, 0).unwrap();
    let log = store.audit_entries(1, 10).unwrap();
    let said: Vec<_> = log
        .iter()
        .map(|e| (e.seq, e.op.name(), e.source.as_str(), e.changes.len()))
        .collect();
    assert_eq!(
        said,
        [
            (1, "insert", "mcp", 1),
            (2, "link", "mcp", 1),
            (3, "delete", "daemon", 1)
        ]
    );
    assert!(log[2].changes[0].deleted);
    assert_eq!(store.audit_entries(3, 10).unwrap().len(), 1);
}

// --- encryption at rest -----------------------------------------------------------------------

#[test]
fn no_file_of_a_store_holds_what_was_stored() {
    let world = World::new();
    let mut vault = world.vault();
    let mut store = world.open();
    // Nothing in it repeats, so compression leaves it readable where it is not encrypted.
    let marker = "qzv8-Hj3k.Wm5x_Lr2n:Tb7y";
    let vector = [0.123_456_7_f32, -7.654_321, 0.000_987_6, 41.5];
    let raw: Vec<u8> = vector.iter().flat_map(|x| x.to_le_bytes()).collect();
    store
        .insert(&mut vault, MemoryInput::new(marker, vector.to_vec()))
        .unwrap();
    let clean = |when: &str| {
        for (name, bytes) in snapshot(&world.dir(TENANT)) {
            for (what, needle) in [("text", marker.as_bytes()), ("vector", raw.as_slice())] {
                assert!(
                    !bytes.windows(needle.len()).any(|w| w == needle),
                    "{when}: {name} holds the {what}"
                );
            }
        }
    };
    // While the write is only in the log, after it reached the engine, and after closing.
    clean("written");
    store.flush().unwrap();
    clean("flushed");
    store.compact().unwrap();
    drop(store);
    clean("closed");
    assert_eq!(world.open().get(0).unwrap().text, marker);
}

#[test]
fn the_key_of_another_vault_opens_nothing_and_writes_nothing() {
    let world = World::new();
    let mut vault = world.vault();
    let mut store = world.open();
    populate(&mut store, &mut vault);
    drop(store);
    let before = snapshot(&world.dir(TENANT));
    let other = World::new();
    let mut theirs = other.vault();
    // A vault with no key for this tenant, then one that has a key of its own.
    for _ in 0..2 {
        assert!(SignedShard::open(&world.data(), TENANT, DIM, world.keys(), &mut theirs).is_err());
        assert_eq!(snapshot(&world.dir(TENANT)), before);
        theirs.data_key(TENANT).unwrap();
    }
}

#[test]
fn a_damaged_anchor_is_reported_and_never_written_over() {
    let world = World::new();
    let mut vault = world.vault();
    let mut store = world.open();
    populate(&mut store, &mut vault);
    assert_eq!(store.integrity_warning(), None);
    drop(store);
    let good = world.saved_anchors();
    assert_eq!(good.len(), 1);
    let (path, bytes) = good[0].clone();

    // Any changed byte: never "there is no anchor", and if the store no longer matches what
    // the file says, nothing is written, over the store or over the file.
    let mut damaged = 0;
    for at in 0..bytes.len() {
        let mut flipped = bytes.clone();
        flipped[at] ^= 1;
        fs::write(&path, &flipped).unwrap();
        let mut store = world.open();
        match store.rollback().clone() {
            AnchorStatus::Matches { .. } => continue,
            AnchorStatus::NotChecked(why) => panic!("byte {at}: {why}"),
            AnchorStatus::Damaged(_) => damaged += 1,
            AnchorStatus::RolledBack(_) => {}
        }
        assert!(store.integrity_warning().is_some(), "byte {at}");
        assert!(
            store.insert(&mut vault, mem("x", 1.0)).is_err(),
            "byte {at}"
        );
        drop(store);
        assert_eq!(fs::read(&path).unwrap(), flipped, "byte {at}");
    }
    // Most changes to the names and quotes leave no anchor at all; most changes to the
    // values leave one that says something else, which reads as a rollback.
    assert!(damaged > bytes.len() / 4, "{damaged} of {}", bytes.len());

    // Cut short it is damaged too, also when the store it speaks of is gone.
    let half = &bytes[..bytes.len() / 2];
    fs::write(&path, half).unwrap();
    let mut store = world.open();
    assert!(matches!(store.rollback(), AnchorStatus::Damaged(_)));
    assert!(!store.verify_all().unwrap().ok());
    assert!(matches!(
        store.insert(&mut vault, mem("x", 1.0)),
        Err(Error::StoreTampered(_))
    ));
    assert!(store
        .integrity_warning()
        .unwrap()
        .starts_with("ICARUS_STORE_TAMPERED"));

    // Accepting is what replaces it.
    store.anchor_accept(&mut vault).unwrap();
    store.insert(&mut vault, mem("after", 2.0)).unwrap();
    drop(store);
    let mut store = world.open();
    assert!(matches!(store.rollback(), AnchorStatus::Matches { .. }));
    assert_eq!(store.integrity_warning(), None);
    drop(store);

    // An emptied or zeroed anchor is damaged, not absent (F11): emptying it must not switch the
    // rollback check off. Writes refuse until a person accepts the store, which replaces it.
    for left in [Vec::new(), vec![0; bytes.len()]] {
        fs::write(&path, &left).unwrap();
        let mut store = world.open();
        assert!(
            matches!(store.rollback(), AnchorStatus::Damaged(_)),
            "{:?}",
            store.rollback()
        );
        assert!(store.insert(&mut vault, mem("y", 3.0)).is_err());
        store.anchor_accept(&mut vault).unwrap();
        drop(store);
        assert!(matches!(
            world.open().rollback(),
            AnchorStatus::Matches { .. }
        ));
    }

    // A store that is gone is not made again behind a damaged anchor.
    fs::write(&path, half).unwrap();
    fs::remove_dir_all(world.dir(TENANT)).unwrap();
    let mut store = world.open();
    assert!(matches!(store.rollback(), AnchorStatus::Damaged(_)));
    assert!(store.insert(&mut vault, mem("x", 1.0)).is_err());
    assert!(!world.dir(TENANT).join("shard.ledger").exists());
}

#[test]
fn a_chunk_file_that_is_gone_is_tampering_not_a_disk_error() {
    let world = World::new();
    let mut vault = world.vault();
    let mut store = world.open();
    populate(&mut store, &mut vault);
    drop(store);
    let sealed = world.dir(TENANT).join("sealed");
    let chunk = fs::read_dir(&sealed)
        .unwrap()
        .map(|file| file.unwrap().path())
        .find(|path| {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            name.split('-').count() == 3
        })
        .unwrap();
    fs::remove_file(chunk).unwrap();
    let opened = SignedShard::open(&world.data(), TENANT, DIM, world.keys(), &mut world.vault());
    let Err(error) = opened else {
        panic!("a store with a chunk missing was opened");
    };
    assert!(matches!(error, Error::StoreTampered(_)), "{error:?}");
}
