//! Encrypting a store that is not encrypted, and signing what an earlier ICARUS wrote.
//!
//! A plain store is never written into. Migration copies it into an encrypted backup, builds
//! the encrypted store beside it, checks that the new store holds the same records, and only
//! then puts it in the old one's place and removes the plain files. The marker
//! `migration.commit` is the commit point: before it the plain store is as it was; after it,
//! opening the store finishes the swap. The marker is sealed with the store's key and lists
//! every new file, so nothing is removed for the sake of files that are not the ones checked.
//!
//! ICARUS 0.1.x kept its signatures in `signatures.jsonl` beside the data, over the slot
//! number and the text only. Migration signs again exactly the records whose old signature
//! still verifies. Everything else is listed, and signed only when somebody adopts it by name,
//! which marks the record as adopted for good.
//!
//! An old signature is honoured by the first migration of a store. On a store that is already
//! migrated only keys named by the caller are tried, so that an old signature cannot bring an
//! old text back. The one thing the vault's keys are still asked then is whether a record
//! differs from what they signed in the `is_latest` flag alone.

use std::collections::{BTreeSet, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Cursor as Bytes, ErrorKind, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};

use base64::{engine::general_purpose::STANDARD, Engine};
use icarus_crypto::seal::StoreKey;
use icarus_crypto::sig::{self, Algorithm};
use icarus_crypto::vault::Loaded;
use mseg::{Segment, Shard, SlotImage};
use zeroize::Zeroizing;

use crate::audit::Op;
use crate::{
    anchor, backup, fault, files, random_id, tampered, AnchorPlace, Change, Error, KeyLocation,
    RecordSigner, Result, SignedShard, SlotStatus, State,
};

pub(crate) const SIGNATURES: &str = "signatures.jsonl";
/// The same file in an encrypted store: an old signature would confirm a guessed text.
const SIGNATURES_SEALED: &str = "signatures.sealed";
/// The marker of a migration that has committed and not yet finished.
const COMMIT: &str = "migration.commit";
const COMMIT_NEW: &str = "migration.commit.new";
const COMMIT_MAGIC: &[u8; 8] = b"ICMIGR01";
/// Where the encrypted store is built.
const STAGE: &str = "migrate.stage";
/// The engine's name for a store's one segment.
const SEGMENT: &str = "shard";
/// An ML-DSA-65 signature line is about 4.5 KB. A longer line is not one.
const LINE_MAX: u64 = 64 * 1024;
const OLD_PUBLIC_KEY_LEN: usize = 1952;
/// One transaction signs at most this many records...
const BATCH_RECORDS: usize = 256;
/// ...or about this many bytes of content.
const BATCH_BYTES: usize = 4 * 1024 * 1024;

/// What to take over although no old signature proves it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Adopt {
    /// Every record that would otherwise be left out, except those that cannot be read.
    pub all: bool,
    /// The records that differ from what was signed only in the `is_latest` flag, which 0.1.x
    /// changed without signing again.
    pub superseded: bool,
    pub slots: BTreeSet<u32>,
}

/// What a migration did, or would do. The lists hold slot numbers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Migration {
    /// The old signature verified: signed again.
    pub verified: u32,
    /// Deletions of 0.1.x, recorded as signed tombstones.
    pub deleted: u32,
    /// Signed before this run.
    pub already: u32,
    /// Signed because the caller asked for it, and marked as adopted.
    pub adopted: Vec<u32>,
    /// Left out: there is no old signature, or none was looked at (a store already migrated).
    pub unsigned: Vec<u32>,
    /// Left out: the old signature does not match the record and the keys.
    pub invalid: Vec<u32>,
    /// Left out: only the `is_latest` flag differs from what was signed.
    pub superseded: Vec<u32>,
    /// Left out: the record cannot be read.
    pub unreadable: Vec<(u32, String)>,
    /// The encrypted copy of the store as it was, when this run encrypted it.
    pub backup: Option<PathBuf>,
    /// The git repository a plain store lies in. What was committed there stays readable.
    pub git_repository: Option<PathBuf>,
}

/// What a signed record keeps when it moves into the encrypted store.
#[derive(Clone, Copy)]
struct Carried {
    id: [u8; 16],
    generation: u64,
    adopted: bool,
}

type Sign = (u32, Option<Carried>);

#[derive(Default)]
struct Work {
    proven: Vec<Sign>,
    adopted: Vec<Sign>,
}

enum Old {
    Missing,
    Verified,
    Superseded,
    Invalid,
}

/// Where the last signature of each slot is in `signatures.jsonl`.
struct Signatures {
    from: Lines,
    at: HashMap<u32, (u64, u64)>,
}

enum Lines {
    File(PathBuf),
    /// The decrypted copy an encrypted store keeps.
    Memory(Zeroizing<Vec<u8>>),
}

struct Signature {
    bytes: Vec<u8>,
    key_id: Option<String>,
}

fn parse_line(line: &[u8]) -> Option<(u32, Signature)> {
    let value: serde_json::Value = serde_json::from_slice(line).ok()?;
    let slot = u32::try_from(value.get("slot_id")?.as_u64()?).ok()?;
    let bytes = STANDARD.decode(value.get("signature")?.as_str()?).ok()?;
    let key_id = value
        .get("key_id")
        .and_then(|k| k.as_str())
        .map(str::to_string);
    Some((slot, Signature { bytes, key_id }))
}

fn index_lines(mut reader: impl BufRead) -> Result<HashMap<u32, (u64, u64)>> {
    let mut found = HashMap::new();
    let mut at = 0u64;
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = (&mut reader).take(LINE_MAX).read_until(b'\n', &mut line)? as u64;
        if read == 0 {
            return Ok(found);
        }
        if read == LINE_MAX && !line.ends_with(b"\n") {
            at += read + reader.skip_until(b'\n')? as u64;
            continue;
        }
        // The last line of a slot is the one that describes what it holds.
        if let Some((slot, _)) = parse_line(&line) {
            found.insert(slot, (at, read));
        }
        at += read;
    }
}

impl Signatures {
    fn empty() -> Self {
        Self {
            from: Lines::Memory(Zeroizing::new(Vec::new())),
            at: HashMap::new(),
        }
    }

    fn read(path: &Path) -> Result<Self> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Self::empty()),
            Err(e) => return Err(e.into()),
        };
        Ok(Self {
            at: index_lines(BufReader::new(file))?,
            from: Lines::File(path.to_path_buf()),
        })
    }

    fn open(path: &Path, key: &StoreKey) -> Result<Self> {
        let sealed = match files::read_all(path) {
            Ok(sealed) => sealed,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Self::empty()),
            Err(e) => return Err(e.into()),
        };
        let lines = key
            .open(&[b"signatures"], &sealed)
            .map_err(|_| tampered(format!("{SIGNATURES_SEALED} was altered")))?;
        Ok(Self {
            at: index_lines(Bytes::new(&lines[..]))?,
            from: Lines::Memory(lines),
        })
    }

    fn get(&self, slot: u32) -> Result<Option<Signature>> {
        let Some(&(at, len)) = self.at.get(&slot) else {
            return Ok(None);
        };
        let line = match &self.from {
            Lines::Memory(lines) => lines[at as usize..(at + len) as usize].to_vec(),
            Lines::File(path) => {
                let mut file = File::open(path)?;
                file.seek(SeekFrom::Start(at))?;
                let mut line = vec![0; len as usize];
                file.read_exact(&mut line)?;
                line
            }
        };
        Ok(parse_line(&line).map(|(_, signature)| signature))
    }
}

/// The keys an old signature may be checked with.
struct OldKeys<'a> {
    /// The vault, on the first migration of a store.
    vault: Option<Loaded>,
    given: &'a [Vec<u8>],
}

impl OldKeys<'_> {
    fn verify(&self, tenant: &str, slot: u32, text: &[u8], signature: &Signature) -> bool {
        let mut payload = format!("slot:{slot}\n").into_bytes();
        payload.extend_from_slice(text);
        let bytes = &signature.bytes;
        if let Some(id) = &signature.key_id {
            return self
                .vault
                .as_ref()
                .is_some_and(|v| v.verify_record(tenant, id, &payload, bytes));
        }
        self.vault
            .as_ref()
            .is_some_and(|v| v.verify_legacy_record(&payload, bytes))
            || self
                .given
                .iter()
                .any(|key| sig::verify(Algorithm::MlDsa65, key, &payload, &[], bytes))
    }

    fn judge(&self, tenant: &str, slot: u32, text: &[u8], signature: Option<Signature>) -> Old {
        let Some(signature) = signature else {
            return Old::Missing;
        };
        if self.verify(tenant, slot, text, &signature) {
            return Old::Verified;
        }
        // 0.1.x marked a replaced record by rewriting its flag and did not sign it again.
        let replaced = std::str::from_utf8(text)
            .ok()
            .filter(|t| t.contains("\"is_latest\":false"))
            .map(|t| t.replacen("\"is_latest\":false", "\"is_latest\":true", 1));
        match replaced {
            Some(before) if self.verify(tenant, slot, before.as_bytes(), &signature) => {
                Old::Superseded
            }
            _ => Old::Invalid,
        }
    }
}

impl SignedShard {
    /// What [`SignedShard::migrate`] would do. Nothing is written.
    ///
    /// `old_keys` are ML-DSA-65 public keys of 0.1.x beside the one the vault holds.
    pub fn plan_migration(&mut self, old_keys: &[Vec<u8>], adopt: &Adopt) -> Result<Migration> {
        Ok(self.survey(old_keys, adopt)?.0)
    }

    /// Encrypt a plain store and sign what it holds; on a store that is encrypted already,
    /// sign records that were left out before. It can be stopped anywhere and run again.
    pub fn migrate(
        &mut self,
        signer: &mut dyn RecordSigner,
        old_keys: &[Vec<u8>],
        adopt: &Adopt,
    ) -> Result<Migration> {
        let (mut report, work) = self.survey(old_keys, adopt)?;
        if self.is_sealed() {
            self.sign_again(signer, Op::Migrate, &work.proven)?;
            self.sign_again(signer, Op::Adopt, &work.adopted)?;
            self.checkpoint()?;
            self.audit_checkpoint(signer)?;
        } else {
            report.backup = Some(self.encrypt(signer, &work)?);
        }
        Ok(report)
    }

    fn survey(&mut self, old_keys: &[Vec<u8>], adopt: &Adopt) -> Result<(Migration, Work)> {
        if self.broken {
            return Err(Error::Io(
                "an earlier write failed part way; open the store again".into(),
            ));
        }
        self.anchor_allows()?;
        match &self.state {
            State::Ready | State::Legacy => {}
            State::Damaged(reason) => {
                return Err(tampered(format!("{reason}; nothing was written")));
            }
            State::Absent => {
                return Err(Error::RolledBack(
                    "the store is gone; nothing was written".into(),
                ));
            }
        }
        if old_keys.iter().any(|k| k.len() != OLD_PUBLIC_KEY_LEN) {
            return Err(Error::Invalid(format!(
                "an old public key is an ML-DSA-65 key of {OLD_PUBLIC_KEY_LEN} bytes"
            )));
        }
        let first = self.unmigrated();
        // A plain store with a ledger of its own: what it signed is what counts.
        let ledgered = self.state == State::Ready && !self.is_sealed();
        let count = self.slot_count();
        for &slot in &adopt.slots {
            if slot >= count {
                return Err(Error::Invalid(format!("there is no slot {slot} to adopt")));
            }
            if self.slot(slot as usize)?.is_tombstoned() && !self.entries.contains_key(&slot) {
                return Err(Error::Invalid(format!(
                    "slot {slot} is deleted: there is nothing to adopt"
                )));
            }
        }

        let asks_again = !first
            && !ledgered
            && (!old_keys.is_empty() || adopt.superseded || !adopt.slots.is_empty() || adopt.all);
        let signatures = match self.store_key() {
            _ if first => Signatures::read(&self.path(SIGNATURES))?,
            Some(key) if asks_again => Signatures::open(&self.path(SIGNATURES_SEALED), key)?,
            _ => Signatures::empty(),
        };
        let vault = || Loaded::read(&self.keys.dir, self.keys.pin.as_deref());
        let keys = OldKeys {
            vault: if first { Some(vault()?) } else { None },
            given: old_keys,
        };
        // For the flag alone: never to honour an old signature a second time.
        let flag_only = OldKeys {
            vault: if asks_again && adopt.superseded {
                Some(vault()?)
            } else {
                None
            },
            given: &[],
        };
        let tenant = self.tenant().to_string();
        let mut report = Migration::default();
        if !self.is_sealed() {
            report.git_repository = git_repository(self.dir());
        }
        let mut work = Work::default();
        for slot in 0..count {
            let asked = adopt.all || adopt.slots.contains(&slot);
            if ledgered {
                self.survey_ledgered(slot, asked, &mut report, &mut work)?;
                continue;
            }
            if self.entries.contains_key(&slot) {
                report.already += 1;
                continue;
            }
            if self.slot(slot as usize)?.is_tombstoned() {
                // After the migration every deletion is signed: one that is not stays a
                // finding of `verify`.
                if first {
                    report.deleted += 1;
                    work.proven.push((slot, None));
                }
                continue;
            }
            let image = match self.shard.segment().image(slot) {
                Ok(image) => image,
                Err(e) => {
                    report.unreadable.push((slot, e.to_string()));
                    continue;
                }
            };
            let mut old = keys.judge(&tenant, slot, &image.text, signatures.get(slot)?);
            if flag_only.vault.is_some()
                && !matches!(old, Old::Verified)
                && matches!(
                    flag_only.judge(&tenant, slot, &image.text, signatures.get(slot)?),
                    Old::Superseded
                )
            {
                old = Old::Superseded;
            }
            match old {
                Old::Verified => {
                    report.verified += 1;
                    work.proven.push((slot, None));
                }
                Old::Superseded if asked || adopt.superseded => {
                    report.adopted.push(slot);
                    work.adopted.push((slot, None));
                }
                Old::Missing | Old::Invalid if asked => {
                    report.adopted.push(slot);
                    work.adopted.push((slot, None));
                }
                Old::Missing => report.unsigned.push(slot),
                Old::Invalid => report.invalid.push(slot),
                Old::Superseded => report.superseded.push(slot),
            }
        }
        Ok((report, work))
    }

    /// One slot of a plain store that has its own ledger.
    fn survey_ledgered(
        &mut self,
        slot: u32,
        asked: bool,
        report: &mut Migration,
        work: &mut Work,
    ) -> Result<()> {
        let tombstoned = self.slot(slot as usize)?.is_tombstoned();
        let status = self.check_slot(slot)?;
        if let SlotStatus::Verified { deleted, .. } = status {
            let record = &self.entries[&slot].record;
            work.proven.push((
                slot,
                Some(Carried {
                    id: record.id,
                    generation: record.generation,
                    adopted: record.adopted,
                }),
            ));
            if deleted {
                report.deleted += 1;
            } else {
                report.verified += 1;
            }
            return Ok(());
        }
        if !tombstoned {
            if let Err(e) = self.shard.segment().image(slot) {
                report.unreadable.push((slot, e.to_string()));
                return Ok(());
            }
            if asked {
                report.adopted.push(slot);
                work.adopted.push((slot, None));
                return Ok(());
            }
        }
        match status {
            SlotStatus::Unsigned if !tombstoned => report.unsigned.push(slot),
            SlotStatus::Unsigned => {}
            _ => report.invalid.push(slot),
        }
        Ok(())
    }

    /// Sign the records as they are, a batch to a transaction.
    fn sign_again(&mut self, signer: &mut dyn RecordSigner, op: Op, slots: &[Sign]) -> Result<()> {
        let mut batch = Vec::new();
        let mut bytes = 0;
        for (n, &(slot, carried)) in slots.iter().enumerate() {
            let tombstoned = self.slot(slot as usize)?.is_tombstoned();
            let image = if tombstoned {
                self.tombstone_image(slot)?
            } else {
                self.shard.segment().image(slot)?
            };
            bytes += image.text.len() + 4 * image.vector.len() + 6 * image.edges.len() + 4096;
            let carried = match carried {
                Some(carried) => carried,
                None => Carried {
                    id: random_id()?,
                    generation: 1,
                    adopted: op == Op::Adopt,
                },
            };
            batch.push(Change {
                slot,
                id: carried.id,
                generation: carried.generation,
                image,
                adopted: carried.adopted,
            });
            if batch.len() == BATCH_RECORDS || bytes >= BATCH_BYTES || n + 1 == slots.len() {
                self.commit(signer, op, std::mem::take(&mut batch))?;
                bytes = 0;
                fault::point("migrate-batch");
            }
        }
        Ok(())
    }

    /// Put an encrypted store in the place of this plain one. Returns the backup.
    fn encrypt(&mut self, signer: &mut dyn RecordSigner, work: &Work) -> Result<PathBuf> {
        let tenant = self.tenant().to_string();
        let dir = self.dir().to_path_buf();
        // Nothing is created when there is no key to sign or to encrypt with.
        signer.signing_key(&tenant)?;
        let key = signer.data_key(&tenant, true)?;
        // The plain store is made whole before it is copied.
        self.flush()?;
        let stage_root = dir.join(STAGE);
        remove_tree(&stage_root)?;
        let backup = backup::create(&dir, &tenant, &key, &|name| {
            ["shard.lock", backup::DIR, STAGE, COMMIT, COMMIT_NEW].contains(&name)
        })?;
        fault::point("migrate-backup-written");

        let store = random_id()?;
        let store_key = StoreKey::new(&key, &store, &tenant);
        let staged = stage_root.join(&tenant);
        self.shard
            .segment_ref()
            .seal_into(&staged, &key, &tenant, store)?;
        self.sign_staged(signer, &stage_root, &key, work)?;
        self.check_staged(&stage_root, &key, work)?;
        if let Ok(lines) = files::read_all(&self.path(SIGNATURES)) {
            let lines = Zeroizing::new(lines);
            let sealed = store_key
                .seal(&[b"signatures"], &lines)
                .map_err(|e| Error::Io(format!("sealing the old signatures: {e}")))?;
            files::write_new(&staged.join(SIGNATURES_SEALED), &sealed)?;
        }
        let pending = Pending::of(&staged, self.store)?;
        // Opened before the commit, so that a store that does not open changes nothing.
        let meanwhile = Segment::open_sealed(&staged, SEGMENT, &key, &tenant)?;
        fault::point("migrate-staged");
        pending.commit(&dir, store, &store_key)?;
        fault::point("migrate-committed");

        let indexed = self.hnsw_enabled();
        self.ledger = None;
        self.wal = None;
        self.audit = None;
        self.broken = true;
        // Lets go of the plain files, which Windows would not remove while they are mapped.
        // The lock of the folder stays held.
        drop(std::mem::replace(self.shard.segment(), meanwhile));
        pending.finish(&dir, &tenant, &self.anchor)?;
        *self.shard.segment() = Segment::open_sealed(&dir, SEGMENT, &key, &tenant)?;
        self.reset();
        self.start()?;
        if self.state == State::Ready {
            self.write_anchor(true);
        }
        if indexed {
            self.enable_hnsw()?;
        }
        Ok(backup)
    }

    /// A handle on the encrypted store being built, which keeps no anchor.
    fn staged(&self, stage_root: &Path, key: &[u8]) -> Result<SignedShard> {
        let shard = Shard::open_sealed(stage_root, self.tenant(), self.dim(), key, None)?;
        let keys = KeyLocation {
            anchors: AnchorPlace::Nowhere,
            ..self.keys.clone()
        };
        let mut staged = SignedShard::around(stage_root, self.tenant(), shard, keys);
        staged.source = self.source;
        Ok(staged)
    }

    fn sign_staged(
        &self,
        signer: &mut dyn RecordSigner,
        stage_root: &Path,
        key: &[u8],
        work: &Work,
    ) -> Result<()> {
        let mut staged = self.staged(stage_root, key)?;
        staged.create()?;
        staged.sign_again(signer, Op::Migrate, &work.proven)?;
        staged.sign_again(signer, Op::Adopt, &work.adopted)?;
        staged.checkpoint()?;
        staged.audit_checkpoint(signer)?;
        Ok(())
    }

    /// Before anything of the plain store is removed: the encrypted one opens from disk, holds
    /// the same records, and every record that was to be signed verifies.
    fn check_staged(&mut self, stage_root: &Path, key: &[u8], work: &Work) -> Result<()> {
        let differs = |what: String| {
            Error::Io(format!(
                "the encrypted copy {what}; the store was left as it was"
            ))
        };
        let mut staged = self.staged(stage_root, key)?;
        staged.start()?;
        if staged.state != State::Ready {
            return Err(differs("does not open".into()));
        }
        if staged.slot_count() != self.slot_count() {
            return Err(differs("holds another number of records".into()));
        }
        for slot in 0..self.slot_count() {
            let deleted = self.slot(slot as usize)?.is_tombstoned();
            if staged.slot(slot as usize)?.is_tombstoned() != deleted {
                return Err(differs(format!("differs at slot {slot}")));
            }
            if deleted {
                continue;
            }
            let before = self.shard.segment().image(slot).ok();
            let after = staged.shard.segment().image(slot).ok();
            if !same(before.as_ref(), after.as_ref()) {
                return Err(differs(format!("differs at slot {slot}")));
            }
        }
        for &(slot, _) in work.proven.iter().chain(&work.adopted) {
            if !matches!(staged.check_slot(slot)?, SlotStatus::Verified { .. }) {
                return Err(differs(format!("does not verify at slot {slot}")));
            }
        }
        Ok(())
    }
}

fn same(a: Option<&SlotImage>, b: Option<&SlotImage>) -> bool {
    let (Some(a), Some(b)) = (a, b) else {
        return a.is_none() && b.is_none();
    };
    // Vectors are compared bit for bit: an old store may hold a value equal to nothing.
    let bits = |v: &[f32]| v.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
    a.text == b.text
        && bits(&a.vector) == bits(&b.vector)
        && a.edges == b.edges
        && a.superseded == b.superseded
        && a.layer == b.layer
        && a.created_at == b.created_at
        && a.valid_from == b.valid_from
        && a.entity_bitmap == b.entity_bitmap
}

/// The git repository `dir` lies in.
fn git_repository(dir: &Path) -> Option<PathBuf> {
    let dir = std::fs::canonicalize(dir).ok()?;
    dir.ancestors()
        .find(|at| at.join(".git").exists())
        .map(Path::to_path_buf)
}

fn remove_tree(path: &Path) -> Result<()> {
    match std::fs::remove_dir_all(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// A file name inside the store folder, spelled once: non-empty, with no empty, `.` or `..` part.
fn canonical_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

/// A committed swap: the files of the new store and what they are.
struct Pending {
    /// The id of the ledger the plain store had, or zeros.
    replaced: [u8; 16],
    files: Vec<(String, u64, [u8; 48])>,
}

impl Pending {
    /// Everything in `staged`, made durable and measured.
    fn of(staged: &Path, replaced: [u8; 16]) -> Result<Self> {
        let mut files = Vec::new();
        for name in backup::walk(staged, &|name| name == "shard.lock")? {
            let path = staged.join(&name);
            OpenOptions::new().write(true).open(&path)?.sync_all()?;
            let (size, hash) = backup::measure(&path)?;
            files.push((name, size, hash));
        }
        for folder in ["sealed/chunks", "sealed", ""] {
            let path = staged.join(folder);
            if path.is_dir() {
                files::sync_dir(&path)?;
            }
        }
        Ok(Self { replaced, files })
    }

    /// Write the marker: from here on the swap is carried out, whatever happens.
    fn commit(&self, dir: &Path, store: [u8; 16], key: &StoreKey) -> Result<()> {
        let mut list = self.replaced.to_vec();
        list.extend_from_slice(&(self.files.len() as u32).to_le_bytes());
        for (name, size, hash) in &self.files {
            files::push_bytes(&mut list, name.as_bytes());
            list.extend_from_slice(&size.to_le_bytes());
            list.extend_from_slice(hash);
        }
        let sealed = key
            .seal(&[b"migration"], &list)
            .map_err(|e| Error::Io(format!("sealing the migration marker: {e}")))?;
        let mut marker = COMMIT_MAGIC.to_vec();
        marker.extend_from_slice(&store);
        marker.extend_from_slice(&sealed);
        files::write_new(&dir.join(COMMIT_NEW), &marker)?;
        files::replace(dir, COMMIT_NEW, COMMIT)?;
        Ok(())
    }

    fn read(dir: &Path, tenant: &str, signer: &mut dyn RecordSigner) -> Result<Self> {
        let broken = || tampered(format!("{COMMIT} was altered; nothing was changed"));
        let marker = files::read_all(&dir.join(COMMIT))?;
        if marker.len() < 24 || &marker[..8] != COMMIT_MAGIC {
            return Err(broken());
        }
        let mut store = [0; 16];
        store.copy_from_slice(&marker[8..24]);
        let key = signer.data_key(tenant, false)?;
        let list = StoreKey::new(&key, &store, tenant)
            .open(&[b"migration"], &marker[24..])
            .map_err(|_| broken())?;
        let mut c = files::Cursor(&list);
        let mut replaced = [0; 16];
        replaced.copy_from_slice(c.take(16).ok_or_else(broken)?);
        let mut files = Vec::new();
        for _ in 0..c.u32().ok_or_else(broken)? {
            let name = c.bytes().ok_or_else(broken)?;
            let name = String::from_utf8(name.to_vec()).map_err(|_| broken())?;
            // An empty name has no components at all, so it passes a check of components alone.
            if !canonical_name(&name)
                || !Path::new(&name)
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)))
            {
                return Err(broken());
            }
            let size = c.u64().ok_or_else(broken)?;
            let mut hash = [0; 48];
            hash.copy_from_slice(c.take(48).ok_or_else(broken)?);
            files.push((name, size, hash));
        }
        if !c.is_empty() {
            return Err(broken());
        }
        Ok(Self { replaced, files })
    }

    /// Move the new files into place and remove the plain ones. Every step can be repeated.
    fn finish(&self, dir: &Path, tenant: &str, anchor: &anchor::Slot) -> Result<()> {
        let staged = dir.join(STAGE).join(tenant);
        // Every new file is where it was or where it goes, and is the one that was checked.
        for (name, size, hash) in &self.files {
            let waiting = staged.join(name);
            let path = if waiting.exists() {
                waiting
            } else {
                dir.join(name)
            };
            if backup::measure(&path).ok() != Some((*size, *hash)) {
                return Err(tampered(format!(
                    "the migration cannot be finished: {name} is not what it was; the \
                     backup in {} holds the store as it was",
                    dir.join(backup::DIR).display()
                )));
            }
        }
        if staged.join("sealed").exists() {
            std::fs::rename(staged.join("sealed"), dir.join("sealed"))?;
            files::sync_dir(dir)?;
        }
        fault::point("migrate-moved-data");
        for (name, ..) in &self.files {
            if !name.starts_with("sealed/") && staged.join(name).exists() {
                std::fs::rename(staged.join(name), dir.join(name))?;
                fault::point("migrate-moved-log");
            }
        }
        files::sync_dir(dir)?;

        // What held content, or a hash of it that anyone could compute.
        let mut plain = vec![
            SIGNATURES.to_string(),
            "audit.log.new".to_string(),
            "audit.checkpoints.new".to_string(),
            "migration.pending".to_string(),
        ];
        if !self
            .files
            .iter()
            .any(|(name, ..)| name == files::CHECKPOINTS)
        {
            plain.push(files::CHECKPOINTS.to_string());
        }
        for entry in std::fs::read_dir(dir)? {
            if let Ok(name) = entry?.file_name().into_string() {
                if name.starts_with("shard.")
                    && !["shard.lock", files::LEDGER, files::WAL].contains(&name.as_str())
                {
                    plain.push(name);
                }
            }
        }
        for name in plain {
            match std::fs::remove_file(dir.join(name)) {
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
                _ => fault::point("migrate-removed-one"),
            }
        }
        files::sync_dir(dir)?;
        remove_tree(&dir.join(STAGE))?;

        // The anchor saw the plain store's ledger, which is gone on purpose. One that already
        // saw the new store stays, so that an older copy of it is still noticed.
        if let Ok(Some(seen)) = anchor.read() {
            if seen.store == anchor::hex(&self.replaced) {
                anchor.remove()?;
            }
        }
        std::fs::remove_file(dir.join(COMMIT))?;
        files::sync_dir(dir)?;
        Ok(())
    }
}

/// Finish a migration that committed and was stopped. Says whether there was one.
pub(crate) fn finish_interrupted(
    data_root: &Path,
    tenant: &str,
    signer: &mut dyn RecordSigner,
    keys: &KeyLocation,
) -> Result<bool> {
    let dir = data_root.join(tenant);
    if !dir.join(COMMIT).exists() {
        return Ok(false);
    }
    let _lock = Shard::lock(data_root, tenant)?;
    if !dir.join(COMMIT).exists() {
        return Ok(false);
    }
    let pending = Pending::read(&dir, tenant, signer)?;
    let anchor = anchor::Slot::of(&keys.anchors, data_root, tenant);
    pending.finish(&dir, tenant, &anchor)?;
    Ok(true)
}

#[cfg(test)]
mod f11_tests;

#[cfg(test)]
mod fuzz_signature_index {
    //! Seeded mutation fuzzing of the legacy `signatures.jsonl` index (F11). The file is read
    //! line by line and each slot's last line is indexed by byte offset; the offsets are then
    //! used to read the signature back. A malformed line is skipped, an over-long one is passed
    //! over. Every indexed offset must hold a line that parses to the slot it is listed under,
    //! within the file. A panic or a hang is a failure. `ICARUS_FUZZ_ITERATIONS=n` multiplies
    //! the count.

    use super::*;
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::time::{Duration, Instant};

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

    /// Lines for nine slots, and one line longer than the line limit between them.
    fn sample() -> Vec<u8> {
        let mut out = Vec::new();
        for i in 0..24u32 {
            out.extend_from_slice(
                format!(
                    "{{\"slot_id\":{},\"signature\":\"c2lnAAEC\",\"key_id\":\"k{}\"}}\n",
                    i % 9,
                    i % 3
                )
                .as_bytes(),
            );
            if i == 11 {
                out.extend(std::iter::repeat_n(b'x', 70_000));
                out.push(b'\n');
            }
        }
        out
    }

    fn mutate(rng: &mut Rng, base: &[u8]) -> Vec<u8> {
        let mut out = base.to_vec();
        for _ in 0..1 + rng.below(4) {
            let at = rng.below(out.len().max(1));
            match rng.below(9) {
                0 if !out.is_empty() => out[at] ^= 1 << rng.below(8),
                1 if !out.is_empty() => out[at] = rng.next() as u8,
                2 if !out.is_empty() => {
                    const SYNTAX: &[u8] = b"{}[]:,\"\\\n 0-9";
                    out[at] = SYNTAX[rng.below(SYNTAX.len())];
                }
                3 => out.truncate(at),
                4 => out.extend((0..1 + rng.below(48)).map(|_| b' ' + rng.below(90) as u8)),
                5 if !out.is_empty() => {
                    let len = 1 + rng.below(out.len() - at);
                    out.drain(at..at + len);
                }
                6 if !out.is_empty() => {
                    let end = (at + 1 + rng.below(200)).min(out.len());
                    let copy = out[at..end].to_vec();
                    out.splice(at..at, copy);
                }
                7 => out.insert(at, b'\n'),
                _ => {}
            }
        }
        out
    }

    #[test]
    fn fuzz_signature_index_offsets() {
        let pristine = sample();
        let index = index_lines(&pristine[..]).expect("the pristine file indexes");
        assert_eq!(index.len(), 9, "one indexed line per slot");
        let count = 2_000
            * std::env::var("ICARUS_FUZZ_ITERATIONS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(1);
        let mut rng = Rng(0x51_6E);
        let mut indexed = 0;
        for i in 0..count {
            let input = if i == 0 {
                pristine.clone()
            } else {
                mutate(&mut rng, &pristine)
            };
            let started = Instant::now();
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                index_lines(&input[..]).map(|found| {
                    found
                        .into_iter()
                        .map(|(slot, (at, len))| (slot, at, len))
                        .collect::<Vec<_>>()
                })
            }));
            let took = started.elapsed();
            let fail = |what: &str| -> ! {
                let saved =
                    std::env::temp_dir().join(format!("icarus-fuzz-signature-index-{i}.bin"));
                let _ = std::fs::write(&saved, &input);
                panic!(
                    "signature index {what} at iteration {i}, input saved to {}",
                    saved.display()
                )
            };
            if outcome.is_err() {
                fail("panic");
            }
            if took > Duration::from_secs(2) {
                fail("hang");
            }
            let Ok(Ok(entries)) = outcome else {
                continue;
            };
            for (slot, at, len) in entries {
                let (at, len) = (at as usize, len as usize);
                if at + len > input.len() {
                    fail("offset past the end of the file");
                }
                let parsed = parse_line(&input[at..at + len]).map(|(s, _)| s);
                if parsed != Some(slot) {
                    fail("offset that does not hold a line for its slot");
                }
                indexed += 1;
            }
        }
        eprintln!(
            "[fuzz] signature index: {count} iterations, {indexed} offsets checked, no panic, no hang"
        );
    }
}
