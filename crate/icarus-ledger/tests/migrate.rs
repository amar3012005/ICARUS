//! Migrating a store of 0.1.x: only what an old signature proves is signed, the rest is listed,
//! and an interrupted run is finished by the next one.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::STANDARD, Engine};
use icarus_crypto::sig::{self, Algorithm, KeyPair};
use icarus_crypto::vault::{self, Credentials, NewSource, Signed, Vault};
use icarus_ledger::{
    restore_backup, Adopt, AnchorPlace, Error, KeyLocation, Migration, RecordSigner, SignedShard,
    SlotStatus,
};
use mseg::{Filter, MemoryInput, Shard, SlotImage};

const DIM: usize = 4;
const TENANT: &str = "acme";

struct World {
    root: tempfile::TempDir,
}

fn apart(root: &Path) -> Vec<PathBuf> {
    vec![root.join("data"), root.join("home")]
}

fn keys(root: &Path) -> KeyLocation {
    KeyLocation {
        dir: root.join("home/keys"),
        pin: None,
        anchors: AnchorPlace::Folder(root.join("anchors")),
    }
}

fn open_vault(root: &Path) -> Vault {
    Vault::open(
        &root.join("home/keys"),
        &Credentials::default(),
        &apart(root),
        None,
    )
    .unwrap()
}

fn open(root: &Path) -> SignedShard {
    SignedShard::open(
        &root.join("data"),
        TENANT,
        DIM,
        keys(root),
        &mut open_vault(root),
    )
    .unwrap()
}

impl World {
    /// A machine that ran 0.1.x and then `icarus init`: the vault keeps the old public key and
    /// the old secret key is gone. Returns the old key pair, to sign as 0.1.x did.
    fn upgraded() -> (Self, KeyPair) {
        let old = sig::generate(Algorithm::MlDsa65).unwrap();
        let world = Self::with_legacy_keys(Some(&old));
        (world, old)
    }
    fn with_legacy_keys(old: Option<&KeyPair>) -> Self {
        let root = tempfile::tempdir().unwrap();
        let keys_dir = root.path().join("home/keys");
        if let Some(old) = old {
            fs::create_dir_all(&keys_dir).unwrap();
            fs::write(keys_dir.join("ml-dsa-sk"), &old.secret[..]).unwrap();
            fs::write(keys_dir.join("ml-dsa-pk"), &old.public).unwrap();
        }
        vault::init(
            &keys_dir,
            &NewSource::Keyfile(root.path().join("apart/vault.key")),
            &apart(root.path()),
        )
        .unwrap();
        Self { root }
    }
    fn path(&self) -> &Path {
        self.root.path()
    }
    fn dir(&self) -> PathBuf {
        self.path().join("data").join(TENANT)
    }
    fn vault(&self) -> Vault {
        open_vault(self.path())
    }
    fn open(&self) -> SignedShard {
        open(self.path())
    }
    fn seen(&self) -> BTreeMap<u32, Option<SlotImage>> {
        let data = self.path().join("data");
        let mut shard = if self.dir().join("sealed").exists() {
            let key = self.vault().existing_data_key(TENANT).unwrap().unwrap();
            Shard::open_sealed(&data, TENANT, DIM, &key, None).unwrap()
        } else {
            Shard::open(&data, TENANT, DIM).unwrap()
        };
        let segment = shard.segment();
        (0..segment.slot_count())
            .map(|slot| (slot, segment.image(slot).ok()))
            .collect()
    }
}

/// Every file below a folder, by its path inside it.
fn files_of(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut folders = vec![dir.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).unwrap() {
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

fn holds(bytes: &[u8], needle: &[u8]) -> bool {
    bytes.windows(needle.len()).any(|w| w == needle)
}

/// Nothing of the plain store is left, and nothing in the folder, backup included, can be read.
fn nothing_plain(world: &World, needles: &[&str]) {
    let vector: Vec<u8> = [1.0_f32, 1.0, 0.5, 0.25]
        .iter()
        .flat_map(|x| x.to_le_bytes())
        .collect();
    for (name, bytes) in files_of(&world.dir()) {
        assert!(
            !(name.starts_with("shard.")
                && !["shard.ledger", "shard.wal"].contains(&name.as_str()))
                && name != "signatures.jsonl"
                && !name.starts_with("migrat"),
            "left behind: {name}"
        );
        for needle in needles {
            assert!(!holds(&bytes, needle.as_bytes()), "{name} holds {needle}");
        }
        assert!(!holds(&bytes, &vector), "{name} holds a vector");
    }
}

fn mem(text: &str) -> MemoryInput {
    MemoryInput::new(text, vec![1.0, 1.0, 0.5, 0.25])
}

/// A line of `signatures.jsonl` as 0.1.x wrote it.
fn sign_line(world: &World, old: &KeyPair, slot: u32, text: &str) {
    let payload = format!("slot:{slot}\n{text}");
    let signature = sig::sign(Algorithm::MlDsa65, &old.secret, payload.as_bytes(), &[]).unwrap();
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(world.dir().join("signatures.jsonl"))
        .unwrap();
    writeln!(
        file,
        "{{\"slot_id\":{slot},\"signature\":\"{}\",\"signed_at\":\"2025-01-01T00:00:00.000Z\"}}",
        STANDARD.encode(signature)
    )
    .unwrap();
}

/// One slot of every kind a 0.1.x store can hold:
/// 0, 1 and 6 are signed (1 signed twice, the last line counts), 2 was superseded by a flag
/// rewrite 0.1.x did not sign, 3 was never signed, 4 was changed after signing, 5 was deleted.
fn old_store(world: &World, old: &KeyPair) {
    let texts = [
        r#"{"content":"alpha","is_latest":true}"#,
        r#"{"content":"bravo, edited","is_latest":true}"#,
        r#"{"content":"charlie","is_latest":false}"#,
        r#"{"content":"delta","is_latest":true}"#,
        r#"{"content":"echo, changed by hand","is_latest":true}"#,
        r#"{"content":"foxtrot","is_latest":true}"#,
        "golf, \"quoted\"\nover two lines",
    ];
    let mut shard = Shard::open(&world.path().join("data"), TENANT, DIM).unwrap();
    for text in texts {
        shard.segment().insert(mem(text)).unwrap();
    }
    shard.segment().delete(5).unwrap();
    drop(shard);
    sign_line(world, old, 0, texts[0]);
    sign_line(world, old, 1, "bravo before the edit");
    sign_line(world, old, 1, texts[1]);
    sign_line(world, old, 2, r#"{"content":"charlie","is_latest":true}"#);
    sign_line(world, old, 4, r#"{"content":"echo","is_latest":true}"#);
    sign_line(world, old, 5, texts[5]);
    // A line that is not a signature, and one that was cut off, are passed over.
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(world.dir().join("signatures.jsonl"))
        .unwrap();
    writeln!(file, "{}", "x".repeat(200_000)).unwrap();
    sign_line(world, old, 6, texts[6]);
    write!(file, "{{\"slot_id\":0,\"signa").unwrap();
}

fn recalled(store: &mut SignedShard, k: usize) -> Vec<u32> {
    let mut slots: Vec<u32> = store
        .recall(&[1.0, 1.0, 0.5, 0.25], &Filter::default(), k)
        .unwrap()
        .iter()
        .map(|hit| hit.slot_id)
        .collect();
    slots.sort_unstable();
    slots
}

fn nothing() -> Adopt {
    Adopt::default()
}

fn slots(of: &[u32]) -> Adopt {
    Adopt {
        slots: of.iter().copied().collect::<BTreeSet<_>>(),
        ..Adopt::default()
    }
}

#[test]
fn only_what_an_old_signature_proves_is_signed() {
    let (world, old) = World::upgraded();
    old_store(&world, &old);
    let before = world.seen();
    let files = files_of(&world.dir());

    let mut store = world.open();
    // Before the migration the store reads as it did: everything that is not deleted or replaced.
    let all = recalled(&mut store, 20);
    assert!(all.contains(&3) && all.contains(&4), "{all:?}");
    let plan = store.plan_migration(&[], &nothing()).unwrap();
    assert_eq!(
        (plan.verified, plan.deleted, plan.already),
        (3, 1, 0),
        "{plan:?}"
    );
    assert_eq!(plan.unsigned, vec![3]);
    assert_eq!(plan.invalid, vec![4]);
    assert_eq!(plan.superseded, vec![2]);
    assert!(plan.adopted.is_empty() && plan.unreadable.is_empty());
    assert!(
        !world.dir().join("shard.ledger").exists(),
        "a plan writes nothing"
    );

    let done = store.migrate(&mut world.vault(), &[], &nothing()).unwrap();
    assert_eq!(plan.backup, None, "a plan makes no backup");
    let backup = done.backup.clone().expect("a migration leaves a backup");
    assert_eq!(
        Migration {
            backup: None,
            ..done
        },
        plan
    );
    drop(store);
    nothing_plain(&world, &["bravo, edited", "foxtrot", "over two lines"]);
    assert!(world.dir().join("signatures.sealed").exists());

    let mut store = world.open();
    assert!(!store.is_legacy() && !store.needs_migration());
    let report = store.verify_all().unwrap();
    assert!(!report.legacy, "{report:?}");
    assert_eq!(
        (report.verified, report.deleted, report.adopted),
        (3, 1, 0),
        "{report:?}"
    );
    assert_eq!(report.unsigned, vec![2, 3, 4]);
    assert!(report.failures.is_empty() && report.store_error.is_none());
    for slot in [2, 3, 4] {
        assert_eq!(store.verify_slot(slot).unwrap(), SlotStatus::Unsigned);
    }

    // What was left out is held back from recall, and still leaves room for `k` proven hits.
    assert_eq!(recalled(&mut store, 20), vec![0, 1, 6]);
    assert_eq!(recalled(&mut store, 3), vec![0, 1, 6]);
    // Held back from every read, not only from search; a person can still look.
    for slot in [2, 3, 4] {
        assert!(
            matches!(store.get(slot), Err(mseg::MsegError::Unsigned(s)) if s == slot),
            "slot {slot} can be read without a signature"
        );
        assert!(store.inspect(slot).is_ok());
    }

    // The content is what it was, and the backup gives back the old files, byte for byte.
    drop(store);
    assert_eq!(world.seen(), before);
    let restored = world.path().join("restored");
    assert_eq!(
        restore_backup(&mut world.vault(), &backup, &restored).unwrap(),
        TENANT
    );
    assert_eq!(files_of(&restored.join(TENANT)), files);
    // Nowhere else than a new folder, and not from a copy that was altered.
    assert!(restore_backup(&mut world.vault(), &backup, &restored).is_err());
    let sealed = fs::read(&backup).unwrap();
    for at in [9, sealed.len() / 2, sealed.len() - 20] {
        let mut altered = sealed.clone();
        altered[at] ^= 1;
        let copy = world.path().join("altered.backup");
        fs::write(&copy, altered).unwrap();
        let into = world.path().join(format!("never-{at}"));
        assert!(
            restore_backup(&mut world.vault(), &copy, &into).is_err(),
            "byte {at}"
        );
        assert!(!into.join(TENANT).join("shard.amr").exists(), "byte {at}");
    }
    let mut store = world.open();

    // Run again: nothing left to do, and the old signatures are not looked at any more.
    let again = store.migrate(&mut world.vault(), &[], &nothing()).unwrap();
    assert_eq!((again.verified, again.deleted, again.already), (0, 0, 4));
    assert_eq!(again.unsigned, vec![2, 3, 4]);

    // The store takes writes now.
    let slot = store.insert(&mut world.vault(), mem("after")).unwrap();
    assert!(matches!(
        store.verify_slot(slot).unwrap(),
        SlotStatus::Verified { adopted: false, .. }
    ));
}

#[test]
fn what_nothing_proves_is_signed_only_when_adopted_and_stays_marked() {
    let (world, old) = World::upgraded();
    old_store(&world, &old);
    let mut vault = world.vault();
    let mut store = world.open();

    // Only the records that differ by the flag.
    let done = store
        .migrate(
            &mut vault,
            &[],
            &Adopt {
                superseded: true,
                ..Adopt::default()
            },
        )
        .unwrap();
    assert_eq!(done.adopted, vec![2]);
    assert_eq!((done.unsigned, done.invalid), (vec![3], vec![4]));

    // By number, on the migrated store.
    // Naming a record that is already signed changes nothing.
    let done = store.migrate(&mut vault, &[], &slots(&[5])).unwrap();
    assert!(done.adopted.is_empty());
    assert!(matches!(
        store.migrate(&mut vault, &[], &slots(&[99])),
        Err(Error::Invalid(_))
    ));
    let done = store.migrate(&mut vault, &[], &slots(&[3, 0])).unwrap();
    assert_eq!(done.adopted, vec![3]);
    assert!(matches!(
        store.verify_slot(0).unwrap(),
        SlotStatus::Verified { adopted: false, .. }
    ));

    let done = store
        .migrate(
            &mut vault,
            &[],
            &Adopt {
                all: true,
                ..Adopt::default()
            },
        )
        .unwrap();
    assert_eq!(done.adopted, vec![4]);
    let report = store.verify_all().unwrap();
    assert!(report.ok(), "{report:?}");
    assert_eq!((report.verified, report.adopted), (6, 3));

    // The mark stays with every later version, also after reopening.
    store
        .rewrite_text(&mut vault, 3, "delta, rewritten")
        .unwrap();
    let new = store.update(&mut vault, 4, mem("echo, second")).unwrap();
    store.delete(&mut vault, 2).unwrap();
    drop(store);
    let mut store = world.open();
    for slot in [2, 3, 4] {
        assert!(
            matches!(
                store.verify_slot(slot).unwrap(),
                SlotStatus::Verified { adopted: true, .. }
            ),
            "{slot}"
        );
    }
    assert!(matches!(
        store.verify_slot(new).unwrap(),
        SlotStatus::Verified { adopted: false, .. }
    ));
    assert!(store.verify_all().unwrap().ok());
}

#[test]
fn what_differs_by_the_flag_alone_can_be_adopted_after_the_migration() {
    let (world, old) = World::upgraded();
    old_store(&world, &old);
    let mut vault = world.vault();
    let mut store = world.open();
    store.migrate(&mut vault, &[], &nothing()).unwrap();
    let flag = Adopt {
        superseded: true,
        ..Adopt::default()
    };
    let plan = store.plan_migration(&[], &flag).unwrap();
    assert_eq!(plan.adopted, vec![2], "{plan:?}");
    let done = store.migrate(&mut vault, &[], &flag).unwrap();
    assert_eq!(done.adopted, vec![2], "{done:?}");
    assert!(matches!(
        store.verify_slot(2).unwrap(),
        SlotStatus::Verified { adopted: true, .. }
    ));
    // The other records that nothing proves stay out.
    for slot in [3, 4] {
        assert_eq!(store.verify_slot(slot).unwrap(), SlotStatus::Unsigned);
    }
}

#[test]
fn an_old_key_kept_elsewhere_can_be_named() {
    // A vault made where 0.1.x never ran knows no old key.
    let old = sig::generate(Algorithm::MlDsa65).unwrap();
    let other = sig::generate(Algorithm::MlDsa65).unwrap();
    let world = World::with_legacy_keys(None);
    old_store(&world, &old);
    let mut store = world.open();

    let plan = store.plan_migration(&[], &nothing()).unwrap();
    assert_eq!((plan.verified, plan.invalid.len()), (0, 5), "{plan:?}");
    let plan = store
        .plan_migration(std::slice::from_ref(&other.public), &nothing())
        .unwrap();
    assert_eq!(plan.verified, 0);
    assert!(matches!(
        store.plan_migration(&[vec![0; 7]], &nothing()),
        Err(Error::Invalid(_))
    ));

    let done = store
        .migrate(&mut world.vault(), &[other.public, old.public], &nothing())
        .unwrap();
    assert_eq!((done.verified, done.deleted), (3, 1), "{done:?}");
    assert_eq!(done.invalid, vec![4]);
}

/// 300 signed records, more than one transaction, and one without a signature.
fn large_old_store(world: &World, old: &KeyPair) {
    let mut shard = Shard::open(&world.path().join("data"), TENANT, DIM).unwrap();
    for n in 0..301 {
        shard.segment().insert(mem(&format!("record {n}"))).unwrap();
    }
    drop(shard);
    for n in 0..300 {
        sign_line(world, old, n, &format!("record {n}"));
    }
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// Run again what was interrupted, and see that nothing is missing.
fn finish(world: &World, original: &BTreeMap<u32, Option<SlotImage>>, context: &str) {
    let mut vault = world.vault();
    let mut store = world.open();
    if store.needs_migration() {
        assert!(
            matches!(
                store.insert(&mut vault, mem("too early")),
                Err(Error::NeedsMigration)
            ),
            "{context}"
        );
        assert!(store.verify_all().unwrap().legacy, "{context}");
    }
    let done = store.migrate(&mut vault, &[], &nothing()).unwrap();
    assert_eq!(done.already + done.verified, 300, "{context}: {done:?}");
    assert_eq!(done.unsigned, vec![300], "{context}");
    drop(store);
    assert_eq!(&world.seen(), original, "{context}");
    nothing_plain_but_records(world);
    let mut store = world.open();
    let report = store.verify_all().unwrap();
    assert!(!report.legacy, "{context}: {report:?}");
    assert_eq!(report.verified, 300, "{context}: {report:?}");
    assert_eq!(report.unsigned, vec![300], "{context}");
    assert!(
        report.failures.is_empty()
            && report.store_error.is_none()
            && report.audit.is_none_or(|a| a.failures.is_empty()),
        "{context}"
    );
    store.insert(&mut vault, mem("afterwards")).unwrap();
}

/// As [`nothing_plain`], for the large store.
fn nothing_plain_but_records(world: &World) {
    nothing_plain(world, &["record 12", "record 299"]);
}

#[test]
fn migration_child() {
    let Ok(root) = std::env::var("ICARUS_TEST_ROOT") else {
        return;
    };
    let root = PathBuf::from(root);
    // Opened first: opening a store takes the vault for a moment.
    let mut store = open(&root);
    let mut vault = open_vault(&root);
    println!("\nready");
    store.migrate(&mut vault, &[], &Adopt::default()).unwrap();
}

fn child(root: &Path, point: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "migration_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("ICARUS_TEST_ROOT", root)
        .env("ICARUS_CRASH_AT", point);
    command
}

#[test]
fn a_migration_stopped_at_any_step_completes_when_run_again() {
    let (world, old) = World::upgraded();
    large_old_store(&world, &old);
    let original = world.seen();
    let start = tempfile::tempdir().unwrap();
    copy_tree(&world.path().join("data"), start.path());
    let put_back = || {
        let _ = fs::remove_dir_all(world.path().join("data"));
        let _ = fs::remove_dir_all(world.path().join("anchors"));
        copy_tree(start.path(), &world.path().join("data"));
    };
    for point in [
        "migrate-backup-written",
        "before-wal",
        "wal-partial",
        "wal-synced",
        "after-apply",
        "ledger-partial",
        "after-ledger",
        "audit-partial",
        "after-audit",
        "migrate-batch",
        "seal-chunks-written",
        "seal-index-staged",
        "seal-committed",
        "migrate-staged",
        "migrate-committed",
        "migrate-moved-data",
        "migrate-moved-log",
        "migrate-removed-one",
    ] {
        put_back();
        let status = child(world.path(), point).output().unwrap().status;
        assert_eq!(status.code(), Some(86), "never reached {point}");
        finish(&world, &original, point);
    }
}

#[test]
fn a_migration_that_is_killed_completes_when_run_again() {
    let (world, old) = World::upgraded();
    large_old_store(&world, &old);
    let original = world.seen();
    let start = tempfile::tempdir().unwrap();
    copy_tree(&world.path().join("data"), start.path());
    for wait in [0, 20, 100, 300, 900] {
        let _ = fs::remove_dir_all(world.path().join("data"));
        let _ = fs::remove_dir_all(world.path().join("anchors"));
        copy_tree(start.path(), &world.path().join("data"));
        let mut running = child(world.path(), "nowhere")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        // The reader stays open until the child is gone, so that it can always print.
        let mut lines = BufReader::new(running.stdout.take().unwrap()).lines();
        assert!(lines.by_ref().any(|line| line.unwrap() == "ready"));
        let since = Instant::now();
        while since.elapsed() < Duration::from_millis(wait) {
            std::thread::yield_now();
        }
        running.kill().unwrap();
        running.wait().unwrap();
        finish(&world, &original, &format!("killed after {wait} ms"));
    }
}

#[test]
fn a_store_that_had_a_ledger_is_not_taken_for_an_old_one() {
    let (world, old) = World::upgraded();
    old_store(&world, &old);
    let plain = tempfile::tempdir().unwrap();
    copy_tree(&world.dir(), plain.path());
    let mut vault = world.vault();
    let mut store = world.open();
    store.migrate(&mut vault, &[], &nothing()).unwrap();
    store
        .rewrite_text(&mut vault, 0, "written after the migration")
        .unwrap();
    drop(store);
    let encrypted = tempfile::tempdir().unwrap();
    copy_tree(&world.dir(), encrypted.path());

    // The logs are removed: an encrypted store without them is damaged, not old.
    for name in [
        "shard.ledger",
        "shard.wal",
        "audit.log",
        "audit.checkpoints",
    ] {
        let _ = fs::remove_file(world.dir().join(name));
    }
    let mut store = world.open();
    assert!(!store.is_legacy());
    assert!(matches!(
        store.migrate(&mut vault, &[], &nothing()),
        Err(Error::StoreTampered(_))
    ));
    assert!(store.anchor_accept(&mut vault).is_err());
    assert!(!world.dir().join("shard.ledger").exists());
    drop(store);

    // Everything the new version wrote is replaced by the files of 0.1.x, with the record that
    // was rewritten: what is left looks like 0.1.x.
    fs::remove_dir_all(world.dir()).unwrap();
    copy_tree(plain.path(), &world.dir());
    let mut shard = Shard::open(&world.path().join("data"), TENANT, DIM).unwrap();
    shard
        .segment()
        .rewrite_text(0, "written after the migration")
        .unwrap();
    drop(shard);
    let mut store = world.open();
    assert!(matches!(
        store.migrate(&mut vault, &[], &nothing()),
        Err(Error::RolledBack(_))
    ));
    assert!(!world.dir().join("shard.ledger").exists());
    assert!(!world.dir().join("sealed").exists());

    // Somebody who knows why can say so, and migrate.
    store.anchor_accept(&mut vault).unwrap();
    let done = store.migrate(&mut vault, &[], &nothing()).unwrap();
    assert_eq!(done.invalid, vec![0, 4], "the rewritten record: {done:?}");
}

#[test]
fn a_store_from_0_1_x_cannot_be_migrated_without_the_passphrase_of_a_key() {
    struct Locked;
    impl RecordSigner for Locked {
        fn signing_key(&mut self, _: &str) -> icarus_ledger::Result<(String, Algorithm)> {
            Err(Error::Invalid("locked".into()))
        }
        fn sign(&mut self, _: &str, _: &[u8]) -> icarus_ledger::Result<Signed> {
            unreachable!()
        }
        fn sign_audit(&mut self, _: &str, _: &[u8]) -> icarus_ledger::Result<Signed> {
            unreachable!()
        }
        fn sign_checkpoint(&mut self, _: &[u8]) -> icarus_ledger::Result<Signed> {
            unreachable!()
        }
        fn data_key(
            &mut self,
            _: &str,
            _: bool,
        ) -> icarus_ledger::Result<zeroize::Zeroizing<Vec<u8>>> {
            unreachable!("asked for before the signing key was")
        }
    }
    let (world, old) = World::upgraded();
    old_store(&world, &old);
    let before = files_of(&world.dir());
    let mut store = world.open();
    assert!(store.migrate(&mut Locked, &[], &nothing()).is_err());
    drop(store);
    assert_eq!(files_of(&world.dir()), before);
}
