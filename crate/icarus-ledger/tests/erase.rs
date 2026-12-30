//! Erasure and export of a tenant, against the real files. Every folder is temporary: nothing
//! is written to ~/.icarus or to a machine's anchor store.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use icarus_crypto::vault::{self, Credentials, NewSource, Vault};
use icarus_ledger::{
    encode_erasure, erase_tenant, erasure_log, export_tenant, restore_backup, AnchorPlace, Error,
    KeyLocation, RecordSigner, SignedShard, ERASURE_LOG,
};
use mseg::MemoryInput;

const DIM: usize = 4;
const TENANT: &str = "acme";
const OTHER: &str = "globex";
/// Text that must never appear in any erasure record, log or export header.
const SECRET_TEXT: &str = "alpha rewritten";

struct World {
    root: tempfile::TempDir,
}

impl World {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let world = Self { root };
        vault::init(
            &world.keys_dir(),
            &NewSource::Keyfile(world.root.path().join("apart/vault.key")),
            &world.apart(),
        )
        .unwrap();
        world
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
    fn anchors(&self) -> PathBuf {
        self.root.path().join("anchors")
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
    fn vault(&self) -> Vault {
        Vault::open(
            &self.keys_dir(),
            &Credentials::default(),
            &self.apart(),
            None,
        )
        .unwrap()
    }
    fn open(&self, tenant: &str) -> SignedShard {
        SignedShard::open(&self.data(), tenant, DIM, self.keys(), &mut self.vault()).unwrap()
    }
    fn work(&self, tenant: &str) {
        let mut vault = self.vault();
        let mut store = self.open(tenant);
        let a = store.insert(&mut vault, mem(SECRET_TEXT, 1.0)).unwrap();
        store.insert(&mut vault, mem("bravo record", 2.0)).unwrap();
        store.add_edge(&mut vault, a, 1, 2, 7).unwrap();
        store.flush().unwrap();
    }
    fn out(&self, name: &str) -> PathBuf {
        let dir = self.root.path().join("exports");
        fs::create_dir_all(&dir).unwrap();
        dir.join(name)
    }
}

fn mem(text: &str, x: f32) -> MemoryInput {
    let mut mem = MemoryInput::new(text, vec![x, 1.0, 0.5, 0.25]);
    mem.created_at = Some(1_700_000_000_000_000_000 + i64::from(x as i32));
    mem.valid_from = 1_600_000_000_000_000_000;
    mem.entity_bitmap = 0b1010;
    mem
}

/// Every file below `dir`, by path, with its bytes.
fn files_of(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn visit(dir: &Path, prefix: &str, out: &mut BTreeMap<String, Vec<u8>>) {
        for entry in fs::read_dir(dir).into_iter().flatten() {
            let entry = entry.unwrap();
            let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
            if entry.path().is_dir() {
                visit(&entry.path(), &format!("{name}/"), out);
            } else {
                out.insert(name, fs::read(entry.path()).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    visit(dir, "", &mut out);
    out
}

fn holds(bytes: &[u8], needle: &str) -> bool {
    bytes.windows(needle.len()).any(|w| w == needle.as_bytes())
}

/// A signer that refuses everything, for the case where erasure must change nothing.
struct Refusing;

impl RecordSigner for Refusing {
    fn signing_key(
        &mut self,
        _: &str,
    ) -> icarus_ledger::Result<(String, icarus_crypto::sig::Algorithm)> {
        Err(Error::Io("refused".into()))
    }
    fn sign(&mut self, _: &str, _: &[u8]) -> icarus_ledger::Result<icarus_crypto::vault::Signed> {
        Err(Error::Io("refused".into()))
    }
    fn sign_audit(
        &mut self,
        _: &str,
        _: &[u8],
    ) -> icarus_ledger::Result<icarus_crypto::vault::Signed> {
        Err(Error::Io("refused".into()))
    }
    fn sign_checkpoint(&mut self, _: &[u8]) -> icarus_ledger::Result<icarus_crypto::vault::Signed> {
        Err(Error::Io("refused".into()))
    }
    fn data_key(&mut self, _: &str, _: bool) -> icarus_ledger::Result<zeroize::Zeroizing<Vec<u8>>> {
        Err(Error::Io("refused".into()))
    }
}

// ---- check step 1: export a tenant ----------------------------------------------------------

#[test]
fn export_verifies_first_and_is_sealed_unless_plaintext_is_asked_for() {
    let w = World::new();
    w.work(TENANT);
    let mut vault = w.vault();

    // Default: an encrypted copy. It holds no memory text and opens with the tenant's key.
    let sealed = w.out("acme.icbak");
    let exported = export_tenant(
        &w.data(),
        TENANT,
        DIM,
        &w.keys(),
        &mut vault,
        &sealed,
        false,
    )
    .unwrap();
    assert!(!exported.plaintext);
    assert_eq!(exported.verified, 2);
    let bytes = fs::read(&sealed).unwrap();
    assert!(
        !holds(&bytes, SECRET_TEXT),
        "the sealed export holds memory text"
    );
    let into = w.root.path().join("restored");
    let back = restore_backup(&mut vault, &sealed, &into).unwrap();
    assert_eq!(back, TENANT);
    let mut restored = SignedShard::open(&into, TENANT, DIM, w.keys(), &mut vault).unwrap();
    assert!(restored.verify_all().unwrap().ok());
    drop(restored);

    // Plaintext only on the flag: one JSON line per memory, private to the owner.
    let plain = w.out("acme.jsonl");
    let exported =
        export_tenant(&w.data(), TENANT, DIM, &w.keys(), &mut vault, &plain, true).unwrap();
    assert!(exported.plaintext);
    let text = fs::read_to_string(&plain).unwrap();
    assert!(text.contains(SECRET_TEXT));
    assert!(text.lines().next().unwrap().contains("\"plaintext\":true"));
    assert_eq!(text.lines().count(), 3, "header, then two memories");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&plain).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(&sealed).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    // An export is never written over.
    let again = export_tenant(&w.data(), TENANT, DIM, &w.keys(), &mut vault, &plain, false);
    assert!(matches!(again, Err(Error::Invalid(_))));
}

#[test]
fn export_refuses_a_tampered_store_and_writes_nothing() {
    let w = World::new();
    w.work(TENANT);
    let mut vault = w.vault();
    // Change one byte near the end of the ledger file of the store.
    let ledger = w.dir(TENANT).join("shard.ledger");
    let mut bytes = fs::read(&ledger).unwrap();
    let last = bytes.len() - 9;
    bytes[last] ^= 0x01;
    fs::write(&ledger, &bytes).unwrap();

    let out = w.out("tampered.icbak");
    let result = export_tenant(&w.data(), TENANT, DIM, &w.keys(), &mut vault, &out, false);
    assert!(result.is_err(), "a tampered store was exported");
    assert!(!out.exists() && !out.with_extension("icbak.part").exists());
}

// ---- check step 2: erase a tenant -----------------------------------------------------------

#[test]
fn erasure_destroys_the_key_and_old_backups_no_longer_open() {
    let w = World::new();
    w.work(TENANT);
    w.work(OTHER);
    let mut vault = w.vault();

    // Copies made before the erasure: an encrypted export and the vault file.
    let backup = w.out("before.icbak");
    export_tenant(
        &w.data(),
        TENANT,
        DIM,
        &w.keys(),
        &mut vault,
        &backup,
        false,
    )
    .unwrap();
    let vault_copy = w.root.path().join("vault-before.json");
    fs::copy(w.keys_dir().join("vault.json"), &vault_copy).unwrap();

    let erased = erase_tenant(&w.data(), TENANT, DIM, &w.keys(), &mut vault).unwrap();
    assert!(erased.folder_removed);
    assert!(!erased.resumed);
    assert_eq!(erased.record.tenant, TENANT);
    assert!(!w.dir(TENANT).exists(), "the store folder is still there");

    // The vault holds no data key and no signing secret for the tenant any more.
    let file: serde_json::Value =
        serde_json::from_slice(&fs::read(w.keys_dir().join("vault.json")).unwrap()).unwrap();
    let bundle: serde_json::Value = serde_json::from_str(file["bundle"].as_str().unwrap()).unwrap();
    assert!(bundle["tenants"][TENANT]["erasure"].is_object());
    assert!(file["secrets"]["data_keys"].get(TENANT).is_none());
    assert!(file["secrets"]["data_keys"].get(OTHER).is_some());

    // The old encrypted backup no longer opens with the current vault.
    let into = w.root.path().join("from-backup");
    assert!(restore_backup(&mut vault, &backup, &into).is_err());
    assert!(!into.exists(), "a failed restore wrote files");

    // Nothing can make the tenant again under the old key.
    let recreate = SignedShard::open(&w.data(), TENANT, DIM, w.keys(), &mut vault);
    assert!(recreate.is_err());
    assert!(
        !w.dir(TENANT).exists(),
        "recreating the tenant wrote a store"
    );

    // The other tenant is untouched.
    let mut other = w.open(OTHER);
    assert!(other.verify_all().unwrap().ok());
    other.insert(&mut vault, mem("still here", 9.0)).unwrap();
    drop(other);

    // The known limit: a copy of vault.json made before the erasure still wraps the key.
    // Erasure cannot reach a copy that already exists (SECURITY.md).
    let old_dir = w.root.path().join("old-home/keys");
    fs::create_dir_all(&old_dir).unwrap();
    fs::copy(&vault_copy, old_dir.join("vault.json")).unwrap();
    let mut old = Vault::open(&old_dir, &Credentials::default(), &w.apart(), None).unwrap();
    assert!(old.existing_data_key(TENANT).unwrap().is_some());
}

#[test]
fn the_erasure_is_logged_signed_and_holds_no_memory_text() {
    let w = World::new();
    w.work(TENANT);
    let mut vault = w.vault();
    let erased = erase_tenant(&w.data(), TENANT, DIM, &w.keys(), &mut vault).unwrap();

    let log = fs::read(w.keys_dir().join(ERASURE_LOG)).unwrap();
    let text = String::from_utf8_lossy(&log);
    assert!(text.contains(TENANT));
    assert!(!holds(&log, SECRET_TEXT) && !holds(&log, "bravo record"));
    let entries = erasure_log(&w.keys()).unwrap();
    assert_eq!(entries.len(), 1);
    assert!(entries[0].verified);
    assert_eq!(entries[0].tenant, TENANT);
    assert_eq!(entries[0].epoch, erased.record.epoch);
    assert!(entries[0].epoch > 0, "the last write was not recorded");
    assert_eq!(entries[0].store.len(), 32);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(w.keys_dir().join(ERASURE_LOG))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    // Erasing again only finishes what is left: nothing is written twice.
    let again = erase_tenant(&w.data(), TENANT, DIM, &w.keys(), &mut vault).unwrap();
    assert!(again.resumed);
    assert!(!again.folder_removed);
    assert_eq!(erasure_log(&w.keys()).unwrap().len(), 1);
}

#[test]
fn a_crash_after_the_vault_commit_is_finished_by_running_erasure_again() {
    let w = World::new();
    w.work(TENANT);
    let mut vault = w.vault();
    // The crash: the vault was committed, the log line and the folder removal were not.
    let record = icarus_ledger::ErasureRecord {
        tenant: TENANT.into(),
        store: [7; 16],
        epoch: 2,
        head: [9; 48],
        at: 1,
    };
    vault
        .erase_tenant(TENANT, &encode_erasure(&record))
        .unwrap();
    assert!(w.dir(TENANT).exists());
    assert!(!w.keys_dir().join(ERASURE_LOG).exists());

    let done = erase_tenant(&w.data(), TENANT, DIM, &w.keys(), &mut vault).unwrap();
    assert!(done.resumed);
    assert!(done.folder_removed);
    assert!(!w.dir(TENANT).exists());
    let entries = erasure_log(&w.keys()).unwrap();
    assert_eq!(entries.len(), 1);
    assert!(entries[0].verified);
}

#[test]
fn a_store_held_open_by_another_process_holds_the_erasure_back() {
    let w = World::new();
    w.work(TENANT);
    let mut vault = w.vault();
    let held = w.open(TENANT);
    let before = files_of(&w.keys_dir());
    let result = erase_tenant(&w.data(), TENANT, DIM, &w.keys(), &mut vault);
    assert!(result.is_err(), "erased while a store held the key");
    assert!(w.dir(TENANT).exists());
    assert!(!w.keys_dir().join(ERASURE_LOG).exists());
    assert_eq!(files_of(&w.keys_dir()), before, "the vault changed");
    drop(held);
    // Once the holder lets go, the same erasure goes through.
    erase_tenant(&w.data(), TENANT, DIM, &w.keys(), &mut vault).unwrap();
    assert!(!w.dir(TENANT).exists());
}

#[test]
fn a_signer_that_cannot_erase_changes_nothing() {
    let w = World::new();
    w.work(TENANT);
    let before_vault = files_of(&w.keys_dir());
    let before_store = files_of(&w.dir(TENANT));
    let result = erase_tenant(&w.data(), TENANT, DIM, &w.keys(), &mut Refusing);
    assert!(result.is_err());
    assert_eq!(files_of(&w.keys_dir()), before_vault);
    assert_eq!(files_of(&w.dir(TENANT)), before_store);
    assert!(!w.keys_dir().join(ERASURE_LOG).exists());
}

#[test]
fn names_that_are_not_plain_tenant_names_are_refused() {
    let w = World::new();
    w.work(TENANT);
    let mut vault = w.vault();
    for bad in ["", "../acme", "a/b", "acme.x", "a b"] {
        assert!(
            erase_tenant(&w.data(), bad, DIM, &w.keys(), &mut vault).is_err(),
            "{bad:?}"
        );
    }
    assert!(w.dir(TENANT).exists());
}

#[test]
fn an_altered_erasure_log_line_is_reported_as_not_verified() {
    let w = World::new();
    w.work(TENANT);
    let mut vault = w.vault();
    erase_tenant(&w.data(), TENANT, DIM, &w.keys(), &mut vault).unwrap();
    let path = w.keys_dir().join(ERASURE_LOG);
    let text = fs::read_to_string(&path).unwrap();
    // Change one character of the signature (base64): the line still reads, but it is not signed.
    let line: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    let signature = line["signature"].as_str().unwrap();
    let flipped = if signature.starts_with('A') { "B" } else { "A" };
    let forged = format!("{flipped}{}", &signature[1..]);
    let edited = text.replace(signature, &forged);
    fs::write(&path, edited).unwrap();
    let entries = erasure_log(&w.keys()).unwrap();
    assert_eq!(entries.len(), 1);
    assert!(!entries[0].verified);
}

#[test]
fn an_erasure_with_no_store_still_records_and_removes_the_keys() {
    let w = World::new();
    let mut vault = w.vault();
    vault.ensure_tenant(TENANT).unwrap();
    let erased = erase_tenant(&w.data(), TENANT, DIM, &w.keys(), &mut vault).unwrap();
    assert!(!erased.folder_removed);
    assert_eq!(erased.record.epoch, 0);
    assert_eq!(erasure_log(&w.keys()).unwrap().len(), 1);
}

#[test]
fn a_store_that_was_never_made_here_cannot_be_erased_or_exported() {
    let w = World::new();
    let mut vault = w.vault();
    assert!(erase_tenant(&w.data(), "nobody", DIM, &w.keys(), &mut vault).is_err());
    let out = w.out("nobody.icbak");
    assert!(export_tenant(&w.data(), "nobody", DIM, &w.keys(), &mut vault, &out, false).is_err());
    assert!(!out.exists());
}
