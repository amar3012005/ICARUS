//! The store-level rules of "every write is signed before it is committed", each one tried
//! against the real files.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use icarus_crypto::vault::{self, Credentials, NewSource, Vault};
use icarus_ledger::{Error, KeyLocation, SignedShard, SlotStatus};
use mseg::{Filter, MemoryInput, Shard, SlotImage};

const DIM: usize = 4;
const TENANT: &str = "acme";
/// Every file of a store that holds, or vouches for, content.
const STORE_FILES: [&str; 6] = [
    "shard.amr",
    "shard.vec",
    "shard.txt",
    "shard.edg",
    "shard.ledger",
    "shard.wal",
];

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
        }
    }
    fn vault(&self) -> Vault {
        open_vault(&self.keys_dir(), &self.apart())
    }
    fn open(&self) -> SignedShard {
        self.open_as(TENANT)
    }
    fn open_as(&self, tenant: &str) -> SignedShard {
        SignedShard::open(&self.data(), tenant, DIM, self.keys()).unwrap()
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
    observe(&mut Shard::open(&world.data(), TENANT, DIM).unwrap())
}

fn snapshot(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    STORE_FILES
        .iter()
        .filter_map(|name| Some((name.to_string(), fs::read(dir.join(name)).ok()?)))
        .collect()
}

fn restore(dir: &Path, files: &BTreeMap<String, Vec<u8>>) {
    let _ = fs::remove_file(dir.join("shard.mnsw"));
    for (name, bytes) in files {
        fs::write(dir.join(name), bytes).unwrap();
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
        let mut raw = Shard::open(&world.data(), TENANT, DIM).unwrap();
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

    let mut tried = 0;
    let mut silent = Vec::new();
    for (name, bytes) in &good {
        let last_used = bytes.iter().rposition(|&b| b != 0).map_or(0, |at| at + 1);
        // Every byte up to the last used one, then a sample of the unused space behind it.
        // Trying each of them takes minutes, so by default long runs that all take the same
        // path (the padding after the engine header, the body of the signatures) are sampled;
        // `ICARUS_EXHAUSTIVE=1` tries every byte.
        let exhaustive = std::env::var_os("ICARUS_EXHAUSTIVE").is_some();
        let dense = |at: &usize| {
            exhaustive
                || match name.as_str() {
                    "shard.amr" => *at < 64 || *at >= 4096,
                    "shard.ledger" => *at < 512 || *at % 13 == 0,
                    _ => true,
                }
        };
        let offsets = (0..last_used)
            .filter(|at| dense(at) || *at % 97 == 0)
            .chain((last_used..bytes.len()).step_by(4093));
        for at in offsets {
            tried += 1;
            let mut altered = bytes.clone();
            altered[at] ^= 0x01;
            restore(&dir, &good);
            fs::write(dir.join(name), &altered).unwrap();

            let Ok(mut store) = SignedShard::open(&world.data(), TENANT, DIM, world.keys()) else {
                continue;
            };
            let reported = store.verify_all().map_or(true, |r| !r.ok());
            drop(store);
            if reported {
                continue;
            }
            if seen(&world) != original {
                silent.push(format!("{name} byte {at}"));
            }
        }
    }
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

    // One tenant's whole store under another tenant's name.
    restore(&world.dir(TENANT), &theirs);
    let mut store = world.open();
    let report = store.verify_all().unwrap();
    assert!(report.store_error.unwrap().contains("another tenant"));
    assert!(store.insert(&mut vault, mem("x", 3.0)).is_err());
    drop(store);

    // One slot's content under another slot's signature.
    let mut raw = Shard::open(&world.data(), "other", DIM).unwrap();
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
        let mut raw = Shard::open(&world.data(), TENANT, DIM).unwrap();
        raw_image.replace(raw.segment().image(1).unwrap());
    }
    let mut store = world.open();
    store.delete(&mut vault, 1).unwrap();
    drop(store);
    let good = snapshot(&world.dir(TENANT));

    // Put the deleted content back.
    let mut raw = Shard::open(&world.data(), TENANT, DIM).unwrap();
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
    let mut raw = Shard::open(&world.data(), TENANT, DIM).unwrap();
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
    let mut raw = Shard::open(&world.data(), TENANT, DIM).unwrap();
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
        drop(store);
        assert_eq!(
            fs::read(dir.join("shard.ledger")).unwrap(),
            altered,
            "{what}"
        );
    }

    // Without its ledger a store counts as never signed: read-only.
    restore(&dir, &good);
    fs::remove_file(dir.join("shard.ledger")).unwrap();
    fs::remove_file(dir.join("shard.wal")).unwrap();
    let mut store = world.open();
    assert!(store.verify_all().unwrap().legacy);
    assert!(matches!(
        store.insert(&mut vault, mem("x", 1.0)),
        Err(Error::NeedsMigration)
    ));
}

#[test]
fn a_store_from_0_1_x_is_readable_and_not_writable() {
    let world = World::new();
    let mut vault = world.vault();
    let mut old = Shard::open(&world.data(), TENANT, DIM).unwrap();
    old.segment().insert(mem("from before", 1.0)).unwrap();
    drop(old);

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
    assert!(!world.dir(TENANT).join("shard.ledger").exists());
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
    };
    let mut store = SignedShard::open(&root.join("data"), TENANT, DIM, keys).unwrap();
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
    !output.status.success()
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

    for op in ["insert", "rewrite", "edge", "update", "delete"] {
        restore(&dir, &start);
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
            "checkpoint-engine-flushed",
            "checkpoint-ledger-synced",
            "checkpoint-wal-tmp",
        ];
        if op == "update" {
            points.push("mid-apply");
        }
        for point in points {
            restore(&dir, &start);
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
