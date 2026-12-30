//! Every write to a store goes through here, and is signed before it is committed.
//!
//! [`SignedShard`] wraps the engine's shard. A write is built as a value (the state the slot
//! will have), signed, appended to the write log and made durable, and only then applied to the
//! segment. The fsync of the log is the commit point: before it, nothing happened; after it,
//! opening the store finishes the write. There is no switch that turns signing off.
//!
//! Each write is also one signed entry in a hash-chained audit log, which is the store's
//! manifest: nothing can be removed, altered or put back to an older version without the chain,
//! the ledger or the rollback anchor kept outside the store showing it.
//!
//! Reading goes through `Deref` to the segment, which gives `&Segment` only: the engine's write
//! methods all need `&mut` and cannot be reached from outside this crate.
#![forbid(unsafe_code)]

pub mod anchor;
pub mod audit;
mod backup;
mod erase;
mod error;
mod fault;
mod files;
#[cfg(test)]
mod fuzz;
mod manifest;
mod message;
mod migrate;
mod signer;

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use icarus_crypto::seal::StoreKey;
use icarus_crypto::sig::Algorithm;
use icarus_crypto::vault::{self, Loaded};
use mseg::{Filter, Form, Hit, MemoryInput, Segment, Shard, SlotImage, MAX_LAYER, MAX_TEXT_BYTES};
use mseg_format::{EDGE_NONE, EDGE_UPDATES, SENTINEL_U32};
use zeroize::Zeroizing;

pub use anchor::hex as anchor_hex;
use anchor::Unread;
pub use anchor::{Anchor, AnchorPlace, AnchorStatus};
pub use backup::restore_backup;
pub use erase::{
    encode as encode_erasure, erase_tenant, erasure_log, export_tenant, Erased, Exported, LogEntry,
    Record as ErasureRecord, LOG as ERASURE_LOG,
};
pub use error::{Error, Result};
pub use manifest::{forget_anchor, AuditReport};
pub use message::{content_hashes, edges_hash, text_hash, vector_hash, Record, TAG};
pub use migrate::{Adopt, Migration};
pub use signer::{EnvSigner, KeyLocation, RecordSigner};

use audit::Op;
use files::{Checkpointed, Cursor, Next};
use manifest::Replay;
use message::Hash;

/// A checkpoint follows this many commits...
const CHECKPOINT_COMMITS: u32 = 64;
/// ...or this many bytes of write log.
const CHECKPOINT_BYTES: u64 = 4 * 1024 * 1024;
const MAX_EDGES: usize = 65_536;

/// What the ledger says about a slot: the latest signed version in it.
struct Entry {
    record: Record,
    /// Where the signature is in the ledger file.
    signature_at: u64,
    signature_len: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum State {
    Ready,
    /// Written by 0.1.x: no ledger.
    Legacy,
    /// The ledger or the log cannot be trusted. Reads work; writes do not.
    Damaged(String),
    /// The store's files are gone although an anchor saw them: nothing is created in their
    /// place until someone accepts that.
    Absent,
}

/// One record version on its way into the store.
struct Change {
    slot: u32,
    id: [u8; 16],
    generation: u64,
    image: SlotImage,
    adopted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlotStatus {
    Verified {
        key_id: String,
        alg: Algorithm,
        generation: u64,
        deleted: bool,
        /// Taken over from a 0.1.x store by [`SignedShard::migrate`] without proof of who
        /// wrote it.
        adopted: bool,
    },
    /// The store has no signature for it (only in a store not yet migrated, or if one was
    /// put there from outside).
    Unsigned,
    Failed(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    /// Live records whose signature and content agree.
    pub verified: u32,
    /// Deletions with a valid signed tombstone.
    pub deleted: u32,
    /// How many of the verified records were adopted, not proven.
    pub adopted: u32,
    pub unsigned: Vec<u32>,
    pub failures: Vec<(u32, String)>,
    pub store_error: Option<String>,
    pub legacy: bool,
    /// `None` for a store that has no audit log.
    pub audit: Option<AuditReport>,
    /// Whether the store is at least what its anchor saw.
    pub rollback: AnchorStatus,
    /// Whether the store's files are encrypted. One that is not can only be read.
    pub encrypted: bool,
}

impl Report {
    pub fn ok(&self) -> bool {
        !self.legacy
            && self.store_error.is_none()
            && self.unsigned.is_empty()
            && self.failures.is_empty()
            && self.audit.as_ref().is_none_or(|a| a.failures.is_empty())
            && !matches!(
                self.rollback,
                AnchorStatus::RolledBack(_) | AnchorStatus::Damaged(_)
            )
    }
}

pub struct SignedShard {
    shard: Shard,
    keys: KeyLocation,
    public: Option<Loaded>,
    state: State,
    store: [u8; 16],
    epoch: u64,
    entries: HashMap<u32, Entry>,
    /// Entries in the ledger file, superseded ones included.
    ledger_entries: usize,
    ledger_len: u64,
    ledger: Option<File>,
    wal: Option<File>,
    wal_len: u64,
    commits: u32,
    audit: Option<File>,
    audit_len: u64,
    /// The hash of the last audit entry.
    head: Hash,
    /// The head as it was after the write the anchor saw last.
    head_then: Option<Hash>,
    /// The last audit entry, while its signature could not be checked.
    unchecked_head: Option<(audit::AuditEntry, Vec<u8>)>,
    /// The last write an SLH-DSA checkpoint covers.
    checkpointed: u64,
    /// Who asks for the writes of this handle, as the audit log records it.
    source: &'static str,
    anchor: anchor::Slot,
    anchored: std::result::Result<Option<Anchor>, Unread>,
    rollback: AnchorStatus,
    /// Set when a failed write left memory and disk apart; only reopening helps.
    broken: bool,
}

impl Deref for SignedShard {
    type Target = Segment;
    fn deref(&self) -> &Segment {
        self.shard.segment_ref()
    }
}

fn random_id() -> Result<[u8; 16]> {
    let mut id = [0; 16];
    getrandom::fill(&mut id).map_err(|e| Error::Io(format!("no randomness: {e}")))?;
    Ok(id)
}

fn now_nanos() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i64)
}

fn tampered(what: impl Into<String>) -> Error {
    Error::StoreTampered(what.into())
}

/// A frame body of the ledger: the signed message and its signature.
fn entry_body(msg: &[u8], signature: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(msg.len() + signature.len() + 8);
    files::push_bytes(&mut body, msg);
    files::push_bytes(&mut body, signature);
    body
}

struct Logged {
    record: Record,
    signature: Vec<u8>,
    image: SlotImage,
}

/// A transaction of the write log: its audit entry and the record versions it wrote.
struct LoggedTx {
    entry: Vec<u8>,
    entry_signature: Vec<u8>,
    changes: Vec<Logged>,
}

impl SignedShard {
    /// Open the store of `tenant` under `data_root`, finishing any write that was interrupted
    /// after it was committed. A new store is encrypted under a key `signer` holds; an
    /// encrypted one opens only with that key. A store of an earlier ICARUS that is not
    /// encrypted opens for reading and verifying only.
    pub fn open(
        data_root: &Path,
        tenant: &str,
        dim: usize,
        keys: KeyLocation,
        signer: &mut dyn RecordSigner,
    ) -> Result<Self> {
        let migrated = migrate::finish_interrupted(data_root, tenant, signer, &keys)?;
        let shard = Self::open_shard(data_root, tenant, dim, signer)?;
        let mut this = Self::around(data_root, tenant, shard, keys);
        this.start()?;
        if migrated && this.state == State::Ready {
            this.write_anchor(true);
        }
        Ok(this)
    }

    /// The data files of `tenant`, in the one form they are in. Only a store that does not
    /// exist yet is created, and always encrypted.
    fn open_shard(
        data_root: &Path,
        tenant: &str,
        dim: usize,
        signer: &mut dyn RecordSigner,
    ) -> Result<Shard> {
        let form = Shard::form(data_root, tenant)?;
        let dir = data_root.join(tenant);
        let has_log = [files::LEDGER, files::WAL, files::AUDIT]
            .iter()
            .any(|name| dir.join(name).exists());
        Ok(match form {
            Form::Both => {
                return Err(tampered(
                    "the store is there both encrypted and not; nothing was changed",
                ))
            }
            Form::Sealed => {
                let key = signer.data_key(tenant, false)?;
                Shard::open_sealed(data_root, tenant, dim, &key, None)?
            }
            Form::Plain => Shard::open(data_root, tenant, dim)?,
            Form::Empty if has_log => {
                return Err(tampered(
                    "the store's data files are gone and its logs are here; nothing was changed",
                ))
            }
            Form::Empty => {
                let key = signer.data_key(tenant, true)?;
                Shard::open_sealed(data_root, tenant, dim, &key, Some(random_id()?))?
            }
        })
    }

    /// A handle on the shard of which nothing has been read yet.
    fn around(data_root: &Path, tenant: &str, shard: Shard, keys: KeyLocation) -> Self {
        let anchor = anchor::Slot::of(&keys.anchors, data_root, tenant);
        let anchored = anchor.read().map_err(Unread::from);
        Self {
            shard,
            keys,
            public: None,
            state: State::Ready,
            store: [0; 16],
            epoch: 0,
            entries: HashMap::new(),
            ledger_entries: 0,
            ledger_len: 0,
            ledger: None,
            wal: None,
            wal_len: 0,
            commits: 0,
            audit: None,
            audit_len: 0,
            head: [0; 48],
            head_then: None,
            unchecked_head: None,
            checkpointed: 0,
            source: "api",
            anchor,
            anchored,
            rollback: AnchorStatus::default(),
            broken: false,
        }
    }

    /// Forget what was read of the store, to read it again. The shard, the keys and the lock
    /// stay.
    fn reset(&mut self) {
        self.state = State::Ready;
        self.store = [0; 16];
        self.epoch = 0;
        self.entries.clear();
        self.ledger_entries = 0;
        self.ledger_len = 0;
        self.ledger = None;
        self.wal = None;
        self.wal_len = 0;
        self.commits = 0;
        self.audit = None;
        self.audit_len = 0;
        self.head = [0; 48];
        self.head_then = None;
        self.unchecked_head = None;
        self.checkpointed = 0;
        self.anchored = self.anchor.read().map_err(Unread::from);
        self.rollback = AnchorStatus::default();
        self.broken = false;
    }

    /// Read the logs and compare the store with its anchor.
    fn start(&mut self) -> Result<()> {
        match self.load() {
            Ok(()) => {}
            // What cannot be trusted is kept as it is and reported; it is never repaired or
            // deleted by guessing.
            Err(Error::StoreTampered(reason)) => {
                eprintln!("[icarus] warning: {} ({})", reason, self.tenant());
                self.state = State::Damaged(reason);
                self.ledger = None;
                self.wal = None;
                self.audit = None;
            }
            Err(e) => return Err(e),
        }
        self.judge_anchor();
        Ok(())
    }

    /// Name who asks for the writes that follow: one of [`audit::SOURCES`].
    pub fn set_source(&mut self, source: &str) -> Result<()> {
        self.source = audit::SOURCES
            .into_iter()
            .find(|&s| s == source)
            .ok_or_else(|| Error::Invalid(format!("unknown source of a write: {source}")))?;
        Ok(())
    }

    pub fn tenant(&self) -> &str {
        self.shard.org_id()
    }

    /// The store's id, the number of its last write and the head of its audit chain: what an
    /// erasure record says about the store.
    pub(crate) fn erasure_position(&self) -> ([u8; 16], u64, [u8; 48]) {
        (self.store, self.epoch, self.head)
    }

    fn dir(&self) -> &Path {
        self.shard.dir()
    }

    fn path(&self, name: &str) -> PathBuf {
        self.shard.dir().join(name)
    }

    fn load(&mut self) -> Result<()> {
        let has_ledger = self.path(files::LEDGER).exists();
        let has_wal = self.path(files::WAL).exists();
        let has_audit = self.path(files::AUDIT).exists();
        match (has_ledger, has_wal) {
            // Nothing signed here: a new store, one whose creation was interrupted, or one of
            // an earlier ICARUS.
            (false, false) if self.slot_count() == 0 => {
                if matches!(
                    self.anchored,
                    Ok(Some(_)) | Err(Unread { damaged: true, .. })
                ) {
                    self.state = State::Absent;
                    return Ok(());
                }
                // Nothing is ever written into a store that is not encrypted.
                if !self.is_sealed() {
                    self.state = State::Legacy;
                    return Ok(());
                }
                return self.create();
            }
            (false, false) if has_audit || self.is_sealed() => {
                return Err(tampered(
                    "the signature ledger and the write log are missing",
                ))
            }
            (false, false) => {
                self.state = State::Legacy;
                return Ok(());
            }
            (false, true) => return Err(tampered("the signature ledger is missing")),
            _ => {}
        }

        let ledger = files::read_all(&self.path(files::LEDGER))?;
        let (store, tenant, header_len) = files::read_ledger_header(&ledger)
            .ok_or_else(|| tampered("the signature ledger header was altered"))?;
        if tenant != self.tenant() {
            return Err(tampered("this signature ledger belongs to another tenant"));
        }
        if self.sealed_store_id().is_some_and(|id| id != store) {
            return Err(tampered("the logs are not those of this store's data"));
        }
        self.store = store;
        let audit_header = self.audit_header()?;
        let audit_end = std::fs::metadata(self.path(files::AUDIT))?.len();

        if !has_wal {
            if ledger.len() != header_len
                || audit_end != audit_header
                || self.sealed_epoch().is_some_and(|epoch| epoch != 0)
            {
                return Err(tampered("the write log is missing"));
            }
            // Creation stopped between the two files.
            self.ledger_len = header_len as u64;
            self.audit_len = audit_header;
            self.head = audit::genesis(&self.store, self.tenant());
            self.new_wal()?;
            self.ledger = Some(files::open_append(&self.path(files::LEDGER))?);
            self.audit = Some(files::open_append(&self.path(files::AUDIT))?);
            return Ok(());
        }

        let mut wal = files::read_all(&self.path(files::WAL))?;
        let sealed = self.is_sealed();
        let mut at = files::read_wal_header(&wal, sealed)
            .ok_or_else(|| tampered("the write log was altered"))?;

        // A compaction that stopped between replacing the ledger and replacing the log.
        if wal.len() == files::WAL_HEADER_LEN && at.ledger_len != ledger.len() as u64 {
            if let Ok(next) = files::read_all(&self.path(files::WAL_TMP)) {
                if let Some(to) = files::read_wal_header(&next, sealed) {
                    let expected = Checkpointed {
                        ledger_len: ledger.len() as u64,
                        ..at
                    };
                    if to == expected {
                        files::replace(self.dir(), files::WAL_TMP, files::WAL)?;
                        (at, wal) = (to, next);
                    }
                }
            }
        }

        let logged = read_log(&wal[files::WAL_HEADER_LEN..], at.epoch, self.store_key())?;
        // The data says which write it was last saved at: an older copy of it, put back
        // under newer logs, is not this store.
        if let Some(saved) = self.sealed_epoch() {
            if saved < at.epoch || saved > at.epoch + logged.len() as u64 {
                return Err(tampered("the store's data is not as new as its logs"));
            }
        }
        let trusted = usize::try_from(at.ledger_len)
            .ok()
            .filter(|&n| n >= header_len && n <= ledger.len())
            .ok_or_else(|| tampered("the signature ledger is shorter than its checkpoint"))?;
        self.read_entries(&ledger, header_len, trusted)?;
        if self.epoch > at.epoch {
            return Err(tampered("the write log is older than the signature ledger"));
        }
        self.epoch = at.epoch;
        self.ledger_len = at.ledger_len;

        if at.audit_len < audit_header || at.audit_len > audit_end {
            return Err(tampered("the audit log is shorter than its checkpoint"));
        }
        self.audit_len = at.audit_len;
        let (checkpoints, _) = self.stored_checkpoints()?;
        let anchored_epoch = match &self.anchored {
            Ok(Some(anchored)) => Some(anchored.epoch),
            _ => None,
        };
        let mut replay = Replay::new(
            self.store,
            self.tenant(),
            checkpoints
                .iter()
                .map(|c| c.checkpoint.seq)
                .chain(anchored_epoch),
        );
        audit::walk(
            &self.path(files::AUDIT),
            audit_header,
            at.audit_len,
            |entry, signature| {
                let entry = replay.push(entry)?;
                replay.last = Some((entry, signature.to_vec()));
                Ok(())
            },
        )?;
        if replay.seq != at.epoch {
            return Err(tampered(
                "the audit log does not reach the last checkpoint: it was cut",
            ));
        }

        if logged.is_empty() {
            if ledger.len() != trusted {
                return Err(tampered(
                    "the write log does not account for the end of the signature ledger",
                ));
            }
            if audit_end != at.audit_len {
                return Err(tampered(
                    "the write log does not account for the end of the audit log",
                ));
            }
            self.close_replay(replay, &checkpoints)?;
            self.ledger = Some(files::open_append(&self.path(files::LEDGER))?);
            self.wal = Some(files::open_append(&self.path(files::WAL))?);
            self.audit = Some(files::open_append(&self.path(files::AUDIT))?);
            self.wal_len = wal.len() as u64;
            return Ok(());
        }

        // Entries already copied to the ledger and the audit log must be ones this log knows.
        let last_epoch = at.epoch + logged.len() as u64;
        let mut tail = &ledger[trusted..];
        while let Next::Frame(body, used) = files::next(tail) {
            let record = Cursor(body)
                .bytes()
                .and_then(Record::decode)
                .ok_or_else(|| tampered("the signature ledger was altered"))?;
            if record.epoch > last_epoch {
                return Err(tampered("the write log is older than the signature ledger"));
            }
            tail = &tail[used..];
        }
        let audit_bytes = files::read_from(&self.path(files::AUDIT), at.audit_len)?;
        let mut tail = &audit_bytes[..];
        while let Next::Frame(body, used) = files::next(tail) {
            let entry = Cursor(body)
                .bytes()
                .and_then(audit::AuditEntry::decode)
                .ok_or_else(|| tampered("the audit log was altered"))?;
            if entry.seq > last_epoch {
                return Err(tampered("the write log is older than the audit log"));
            }
            tail = &tail[used..];
        }
        self.recover(logged, replay, &checkpoints)
    }

    /// Finish the writes of the log: verify them, apply them, and copy them to the ledger and
    /// the audit log.
    fn recover(
        &mut self,
        logged: Vec<LoggedTx>,
        mut replay: Replay,
        checkpoints: &[audit::SignedCheckpoint],
    ) -> Result<()> {
        let unverified = || tampered("the write log holds an entry that does not verify");
        for tx in &logged {
            for change in &tx.changes {
                if change.record.tenant != self.tenant() || change.record.store != self.store {
                    return Err(tampered("the write log belongs to another store"));
                }
                if change
                    .record
                    .mismatch(&change.image, self.hash_key())
                    .is_some()
                    || !self.signature_is_valid(&change.record, &change.signature)?
                {
                    return Err(unverified());
                }
            }
            let entry = replay.push(&tx.entry)?;
            let wrote = tx.changes.iter().map(|c| manifest::touched(&c.record));
            if !entry.changes.iter().cloned().eq(wrote)
                || !self.audit_signature_is_valid(&entry, &tx.entry, &tx.entry_signature)?
            {
                return Err(unverified());
            }
        }
        // The saved search index does not know what is about to be applied: build it again.
        remove_if_there(&self.path("shard.mnsw"))?;
        let ledger = files::open_append(&self.path(files::LEDGER))?;
        ledger.set_len(self.ledger_len)?;
        self.ledger = Some(ledger);
        let log = files::open_append(&self.path(files::AUDIT))?;
        log.set_len(self.audit_len)?;
        self.audit = Some(log);
        let segment = self.shard.segment();
        for change in logged.iter().flat_map(|tx| &tx.changes) {
            segment.apply(change.record.slot, &change.image)?;
        }
        segment.rebuild_free_list()?;
        for tx in logged {
            self.epoch += 1;
            for change in tx.changes {
                self.append_entry(change.record, &change.signature)?;
            }
            self.append_audit(&tx.entry, &tx.entry_signature)?;
        }
        self.shard.segment().set_sealed_epoch(self.epoch);
        self.commits = 1;
        self.wal = Some(files::open_append(&self.path(files::WAL))?);
        self.wal_len = self.path(files::WAL).metadata()?.len();
        self.close_replay(replay, checkpoints)?;
        self.checkpoint()
    }

    fn create(&mut self) -> Result<()> {
        // The data was sealed under its id; logs of another id would not be its logs.
        self.store = self.sealed_store_id().ok_or(Error::NeedsMigration)?;
        self.epoch = 0;
        self.shard.segment().set_sealed_epoch(0);
        let header = files::ledger_header(&self.store, self.tenant());
        files::write_new(&self.path(files::LEDGER_NEW), &header)?;
        // The segment first, so that a ledger never describes a segment that is not on disk.
        self.shard.segment().flush()?;
        // The audit log next: a ledger is never there without one.
        let audit_header = files::log_header(files::AUDIT_MAGIC, &self.store, self.tenant());
        files::write_new(&self.path(files::AUDIT_NEW), &audit_header)?;
        files::replace(self.dir(), files::AUDIT_NEW, files::AUDIT)?;
        remove_if_there(&self.path(files::CHECKPOINTS))?;
        files::replace(self.dir(), files::LEDGER_NEW, files::LEDGER)?;
        self.ledger_len = header.len() as u64;
        self.audit_len = audit_header.len() as u64;
        self.head = audit::genesis(&self.store, self.tenant());
        self.new_wal()?;
        self.ledger = Some(files::open_append(&self.path(files::LEDGER))?);
        self.audit = Some(files::open_append(&self.path(files::AUDIT))?);
        Ok(())
    }

    /// How far the ledger and the audit log have got, for the header of the write log.
    fn position_on_disk(&self, ledger_len: u64) -> Checkpointed {
        Checkpointed {
            ledger_len,
            audit_len: self.audit_len,
            epoch: self.epoch,
        }
    }

    /// Replace the write log with an empty one that starts at the current ledger.
    fn new_wal(&mut self) -> Result<()> {
        let header = files::wal_header(self.position_on_disk(self.ledger_len), self.is_sealed());
        files::write_new(&self.path(files::WAL_TMP), &header)?;
        fault::point("checkpoint-wal-tmp");
        // Closed before the rename: Windows will not replace an open file.
        self.wal = None;
        files::replace(self.dir(), files::WAL_TMP, files::WAL)?;
        self.wal = Some(files::open_append(&self.path(files::WAL))?);
        self.wal_len = header.len() as u64;
        self.commits = 0;
        Ok(())
    }

    /// Read `ledger[from..to]`, which must be whole, unaltered entries in order.
    fn read_entries(&mut self, ledger: &[u8], from: usize, to: usize) -> Result<()> {
        let mut at = from;
        loop {
            let (body, used) = match files::next(&ledger[at..to]) {
                Next::Frame(body, used) => (body, used),
                Next::End => return Ok(()),
                Next::Torn | Next::Corrupt => {
                    return Err(tampered(format!(
                        "the signature ledger was altered at byte {at}"
                    )))
                }
            };
            let mut c = Cursor(body);
            let (record, signature) = c
                .bytes()
                .and_then(Record::decode)
                .zip(c.bytes())
                .filter(|_| c.is_empty())
                .ok_or_else(|| tampered(format!("unreadable ledger entry at byte {at}")))?;
            if record.tenant != self.tenant() || record.store != self.store {
                return Err(tampered("a ledger entry belongs to another store"));
            }
            if record.epoch < self.epoch {
                return Err(tampered("the signature ledger is out of order"));
            }
            if let Some(before) = self.entries.get(&record.slot) {
                if before.record.id == record.id && before.record.generation >= record.generation {
                    return Err(tampered("the signature ledger repeats an older version"));
                }
            }
            self.epoch = record.epoch;
            self.ledger_entries += 1;
            // The signature ends where the body ends, before the frame's 8-byte checksum.
            let signature_len = signature.len();
            self.entries.insert(
                record.slot,
                Entry {
                    record,
                    signature_at: (at + used - 8 - signature_len) as u64,
                    signature_len,
                },
            );
            at += used;
        }
    }

    fn append_entry(&mut self, record: Record, signature: &[u8]) -> Result<()> {
        let body = entry_body(&record.encode(), signature);
        let frame = files::frame(&body);
        let ledger = self
            .ledger
            .as_mut()
            .ok_or_else(|| Error::Io("the signature ledger is not open".into()))?;
        if fault::armed("ledger-partial") {
            ledger.write_all(&frame[..frame.len() / 2])?;
            std::process::exit(86);
        }
        ledger.write_all(&frame)?;
        let signature_at = self.ledger_len + (frame.len() - 8 - signature.len()) as u64;
        self.ledger_len += frame.len() as u64;
        self.ledger_entries += 1;
        self.entries.insert(
            record.slot,
            Entry {
                record,
                signature_at,
                signature_len: signature.len(),
            },
        );
        Ok(())
    }

    fn signature_of(&self, entry: &Entry) -> Result<Vec<u8>> {
        let mut file = File::open(self.path(files::LEDGER))?;
        file.seek(SeekFrom::Start(entry.signature_at))?;
        let mut out = vec![0; entry.signature_len];
        file.read_exact(&mut out)?;
        Ok(out)
    }

    /// Whether `signature` is a signature of `record` by a key this tenant has or had.
    fn signature_is_valid(&mut self, record: &Record, signature: &[u8]) -> Result<bool> {
        let message = record.encode();
        for reload in [false, true] {
            if reload || self.public.is_none() {
                self.public = Some(Loaded::read(&self.keys.dir, self.keys.pin.as_deref())?);
            }
            if let Some(public) = &self.public {
                let same_alg = public.bundle.tenants.get(&record.tenant).is_some_and(|t| {
                    t.signing_keys
                        .iter()
                        .any(|k| k.key_id == record.key_id && k.alg == record.alg)
                });
                if same_alg {
                    return Ok(public.verify_record(
                        &record.tenant,
                        &record.key_id,
                        &message,
                        signature,
                    ));
                }
            }
        }
        Ok(false)
    }

    /// Nothing is written over a store its anchor speaks against.
    pub(crate) fn anchor_allows(&self) -> Result<()> {
        match &self.rollback {
            AnchorStatus::RolledBack(why) => Err(Error::RolledBack(format!(
                "{why}; nothing was written. If this copy was put back on purpose, run: \
                 icarus anchor accept"
            ))),
            AnchorStatus::Damaged(why) => Err(tampered(format!(
                "{why}; nothing was written. If this copy of the store is right, run: \
                 icarus anchor accept"
            ))),
            AnchorStatus::Matches { .. } | AnchorStatus::NotChecked(_) => Ok(()),
        }
    }

    /// Why what this store returns is not to be taken as it is, as far as that can be told
    /// without reading every record again (`verify_all` does that). It starts with the code
    /// of the error a write would get. `None` when nothing is known to be wrong.
    pub fn integrity_warning(&mut self) -> Option<String> {
        if let Err(e) = self.check_head() {
            return Some(e.to_string());
        }
        if let State::Damaged(why) = &self.state {
            return Some(tampered(why.clone()).to_string());
        }
        match &self.rollback {
            AnchorStatus::RolledBack(why) => Some(Error::RolledBack(why.clone()).to_string()),
            AnchorStatus::Damaged(why) => Some(tampered(why.clone()).to_string()),
            AnchorStatus::Matches { .. } | AnchorStatus::NotChecked(_) => None,
        }
    }

    fn writable(&self) -> Result<()> {
        if self.broken {
            return Err(Error::Io(
                "an earlier write failed part way; open the store again".into(),
            ));
        }
        self.anchor_allows()?;
        match &self.state {
            State::Ready if !self.is_sealed() => Err(Error::NeedsMigration),
            State::Ready => Ok(()),
            State::Legacy => Err(Error::NeedsMigration),
            State::Damaged(reason) => Err(tampered(format!("{reason}; nothing was written"))),
            State::Absent => Err(Error::RolledBack(
                "the store is gone; nothing was written".into(),
            )),
        }
    }

    /// Sign the changes, log them durably, then apply them: all of them or none.
    fn commit(
        &mut self,
        signer: &mut dyn RecordSigner,
        op: Op,
        changes: Vec<Change>,
    ) -> Result<()> {
        self.check_head()?;
        let epoch = self.epoch + 1;
        let tenant = self.tenant().to_string();
        let hash_key = self.hash_key().map(|key| Zeroizing::new(*key));
        let mut signed = Vec::with_capacity(changes.len());
        for change in &changes {
            let (mut key_id, mut alg) = signer.signing_key(&tenant)?;
            let image = &change.image;
            let [text_hash, vector_hash, edges_hash] = content_hashes(
                hash_key.as_deref(),
                &change.id,
                change.generation,
                &image.text,
                &image.vector,
                &image.edges,
            );
            let mut record = Record {
                tenant: tenant.clone(),
                store: self.store,
                id: change.id,
                generation: change.generation,
                layer: image.layer,
                created_at: image.created_at,
                valid_from: image.valid_from,
                text_hash,
                vector_hash,
                edges_hash,
                epoch,
                alg,
                key_id: key_id.clone(),
                deleted: image.deleted,
                slot: change.slot,
                superseded: image.superseded,
                entity_bitmap: image.entity_bitmap,
                adopted: change.adopted,
                keyed: hash_key.is_some(),
            };
            let mut signature = signer.sign(&tenant, &record.encode())?;
            if signature.key_id != record.key_id {
                // The key was rotated between the two calls.
                (key_id, alg) = signer.signing_key(&tenant)?;
                record.key_id = key_id;
                record.alg = alg;
                signature = signer.sign(&tenant, &record.encode())?;
            }
            // Never store a signature that would not verify.
            if signature.key_id != record.key_id
                || !self.signature_is_valid(&record, &signature.signature)?
            {
                return Err(Error::Vault(vault::Error::Tampered(
                    "the new signature does not verify against this store's keys".into(),
                )));
            }
            signed.push((record, signature.signature));
        }

        let wrote = signed.iter().map(|(r, _)| manifest::touched(r)).collect();
        let (entry, entry_signature) = self.seal(signer, op, epoch, wrote)?;

        // Sized once, so that no copy of the content is left behind by growing.
        let size = entry.len()
            + entry_signature.len()
            + changes
                .iter()
                .map(|c| {
                    c.image.text.len() + 4 * c.image.vector.len() + 6 * c.image.edges.len() + 8192
                })
                .sum::<usize>();
        let mut content = Zeroizing::new(Vec::with_capacity(size));
        files::push_bytes(&mut content, &entry);
        files::push_bytes(&mut content, &entry_signature);
        content.extend_from_slice(&(changes.len() as u16).to_le_bytes());
        for ((record, signature), change) in signed.iter().zip(&changes) {
            files::push_bytes(&mut content, &record.encode());
            files::push_bytes(&mut content, signature);
            files::push_content(&mut content, &change.image);
        }
        // The write log holds content, so it is never written unsealed.
        let number = epoch.to_le_bytes();
        let sealed = self
            .store_key()
            .ok_or(Error::NeedsMigration)?
            .seal(&[b"wal", &number], &content)
            .map_err(|e| Error::Io(format!("sealing the write log: {e}")))?;
        let mut body = number.to_vec();
        body.extend_from_slice(&sealed);
        self.log(&files::frame(&body))?;

        // Committed. From here a failure is finished by the next open, not undone.
        self.broken = true;
        self.epoch = epoch;
        // A saved search index that this process is not keeping up to date would miss this
        // write: remove it, so that it is built again.
        if !self.hnsw_enabled() {
            remove_if_there(&self.path("shard.mnsw"))?;
        }
        for (n, change) in changes.iter().enumerate() {
            if n == 1 {
                fault::point("mid-apply");
            }
            self.shard.segment().apply(change.slot, &change.image)?;
        }
        self.shard.segment().set_sealed_epoch(epoch);
        fault::point("after-apply");
        for (record, signature) in signed {
            self.append_entry(record, &signature)?;
        }
        fault::point("after-ledger");
        self.append_audit(&entry, &entry_signature)?;
        fault::point("after-audit");
        self.broken = false;
        self.commits += 1;
        self.write_anchor(false);
        if self.commits >= CHECKPOINT_COMMITS || self.wal_len >= CHECKPOINT_BYTES {
            self.checkpoint()?;
        }
        self.attest_if_due(signer);
        Ok(())
    }

    /// Append to the write log and make it durable: the commit point.
    fn log(&mut self, frame: &[u8]) -> Result<()> {
        fault::point("before-wal");
        let wal = self
            .wal
            .as_mut()
            .ok_or_else(|| Error::Io("the write log is not open".into()))?;
        if fault::armed("wal-partial") {
            wal.write_all(&frame[..frame.len() / 2])?;
            wal.sync_data()?;
            std::process::exit(86);
        }
        if let Err(e) = wal.write_all(frame).and_then(|()| wal.sync_data()) {
            // Take back what may have been written: this write did not happen.
            if wal
                .set_len(self.wal_len)
                .and_then(|()| wal.sync_data())
                .is_err()
            {
                self.broken = true;
            }
            return Err(e.into());
        }
        self.wal_len += frame.len() as u64;
        fault::point("wal-synced");
        Ok(())
    }

    /// Make the segment and the ledger durable, then empty the write log.
    fn checkpoint(&mut self) -> Result<()> {
        if self.commits == 0 {
            return Ok(());
        }
        self.shard.segment().flush()?;
        fault::point("checkpoint-engine-flushed");
        if let Some(ledger) = &self.ledger {
            ledger.sync_data()?;
        }
        if let Some(log) = &self.audit {
            log.sync_data()?;
        }
        fault::point("checkpoint-ledger-synced");
        self.new_wal()?;
        if matches!(self.rollback, AnchorStatus::Matches { .. }) {
            self.write_anchor(true);
        }
        // Old versions pile up with every rewrite; keep the file in proportion to the store.
        if self.ledger_entries > 2 * self.entries.len() + 1024 {
            self.compact_ledger()?;
        }
        Ok(())
    }

    /// Rewrite the ledger with only the latest version of each slot. The write log is empty.
    fn compact_ledger(&mut self) -> Result<()> {
        let mut latest: BTreeMap<(u64, u32), Record> = BTreeMap::new();
        for (slot, entry) in &self.entries {
            latest.insert((entry.record.epoch, *slot), entry.record.clone());
        }
        let mut out = files::ledger_header(&self.store, self.tenant());
        let mut places = Vec::with_capacity(latest.len());
        for ((_, slot), record) in latest {
            let signature = self.signature_of(&self.entries[&slot])?;
            let frame = files::frame(&entry_body(&record.encode(), &signature));
            let at = out.len() + frame.len() - 8 - signature.len();
            places.push((slot, at as u64));
            out.extend_from_slice(&frame);
        }
        files::write_new(&self.path(files::LEDGER_NEW), &out)?;
        files::write_new(
            &self.path(files::WAL_TMP),
            &files::wal_header(self.position_on_disk(out.len() as u64), self.is_sealed()),
        )?;
        self.ledger = None;
        self.wal = None;
        files::replace(self.dir(), files::LEDGER_NEW, files::LEDGER)?;
        fault::point("compact-ledger-replaced");
        files::replace(self.dir(), files::WAL_TMP, files::WAL)?;
        self.ledger = Some(files::open_append(&self.path(files::LEDGER))?);
        self.wal = Some(files::open_append(&self.path(files::WAL))?);
        self.wal_len = files::WAL_HEADER_LEN as u64;
        self.ledger_len = out.len() as u64;
        self.ledger_entries = places.len();
        for (slot, at) in places {
            if let Some(entry) = self.entries.get_mut(&slot) {
                entry.signature_at = at;
            }
        }
        Ok(())
    }

    // --- writes ---------------------------------------------------------------------------

    fn new_image(&self, mem: &MemoryInput) -> Result<SlotImage> {
        check_text(mem.text.as_bytes())?;
        if mem.vector.len() != self.dim() {
            return Err(Error::Engine(mseg::MsegError::DimMismatch {
                segment: self.dim(),
                got: mem.vector.len(),
            }));
        }
        if mem.vector.iter().any(|x| !x.is_finite()) {
            return Err(Error::Invalid(
                "a vector holds a value that is not a number".into(),
            ));
        }
        if mem.layer > MAX_LAYER {
            return Err(Error::Invalid(format!(
                "layer {} is out of range",
                mem.layer
            )));
        }
        if mem.adjacency.iter().any(|&a| a != SENTINEL_U32) {
            return Err(Error::Invalid("links are added with add_edge".into()));
        }
        Ok(SlotImage {
            deleted: false,
            superseded: false,
            layer: mem.layer,
            created_at: mem.created_at.unwrap_or_else(now_nanos),
            valid_from: mem.valid_from,
            entity_bitmap: mem.entity_bitmap,
            text: mem.text.as_bytes().to_vec(),
            vector: mem.vector.clone(),
            edges: Vec::new(),
        })
    }

    /// The slot a new record takes. A slot the ledger says is in use is never written over.
    fn free_slot(&self) -> Result<u32> {
        let slot = self.next_slot_id()?;
        if self.entries.get(&slot).is_some_and(|e| !e.record.deleted) {
            return Err(tampered(format!(
                "slot {slot} was freed without a signed deletion"
            )));
        }
        Ok(slot)
    }

    pub fn insert(&mut self, signer: &mut dyn RecordSigner, mem: MemoryInput) -> Result<u32> {
        self.writable()?;
        let image = self.new_image(&mem)?;
        let slot = self.free_slot()?;
        let change = Change {
            slot,
            id: random_id()?,
            generation: 1,
            image,
            adopted: false,
        };
        self.commit(signer, Op::Insert, vec![change])?;
        Ok(slot)
    }

    /// The signed state of a live slot. What is changed and signed again is first shown to be
    /// what was signed before, so a rewrite never gives a new signature to altered content.
    fn current(&mut self, slot: u32) -> Result<Change> {
        let header = self.slot(slot as usize)?;
        if slot >= self.slot_count() {
            return Err(Error::Engine(mseg::MsegError::NoSuchSlot(slot)));
        }
        if header.is_tombstoned() {
            return Err(Error::Engine(mseg::MsegError::TombstonedSlot(slot)));
        }
        match self.check_slot(slot)? {
            SlotStatus::Verified { .. } => {}
            SlotStatus::Unsigned => {
                return Err(Error::RecordTampered(format!(
                    "slot {slot} has no signature"
                )))
            }
            SlotStatus::Failed(why) => {
                return Err(Error::RecordTampered(format!("slot {slot}: {why}")))
            }
        }
        let image = self.shard.segment().image(slot)?;
        let entry = &self.entries[&slot].record;
        Ok(Change {
            slot,
            id: entry.id,
            generation: entry.generation + 1,
            image,
            adopted: entry.adopted,
        })
    }

    pub fn rewrite_text(
        &mut self,
        signer: &mut dyn RecordSigner,
        slot: u32,
        text: &str,
    ) -> Result<()> {
        self.writable()?;
        check_text(text.as_bytes())?;
        let mut change = self.current(slot)?;
        change.image.text = text.as_bytes().to_vec();
        self.commit(signer, Op::Rewrite, vec![change])
    }

    pub fn add_edge(
        &mut self,
        signer: &mut dyn RecordSigner,
        slot: u32,
        target: u32,
        kind: u8,
        weight: u8,
    ) -> Result<()> {
        self.writable()?;
        if kind == EDGE_NONE || target == SENTINEL_U32 {
            return Err(Error::Invalid("not a link".into()));
        }
        let mut change = self.current(slot)?;
        if change.image.edges.len() >= MAX_EDGES {
            return Err(Error::Invalid("this record has too many links".into()));
        }
        change.image.edges.push((target, kind, weight));
        self.commit(signer, Op::Link, vec![change])
    }

    /// A new version of the record in `old`: a new slot that links to it, and the old slot
    /// marked superseded, committed together.
    pub fn update(
        &mut self,
        signer: &mut dyn RecordSigner,
        old: u32,
        mem: MemoryInput,
    ) -> Result<u32> {
        self.writable()?;
        let mut image = self.new_image(&mem)?;
        image.edges.push((old, EDGE_UPDATES, 0));
        let mut previous = self.current(old)?;
        previous.image.superseded = true;
        let slot = self.free_slot()?;
        let next = Change {
            slot,
            id: random_id()?,
            generation: 1,
            image,
            adopted: false,
        };
        self.commit(signer, Op::Update, vec![next, previous])?;
        Ok(slot)
    }

    /// Delete, leaving a signed tombstone. Deleting what is already deleted does nothing. An
    /// altered record can still be deleted.
    pub fn delete(&mut self, signer: &mut dyn RecordSigner, slot: u32) -> Result<()> {
        self.writable()?;
        let image = self.tombstone_image(slot)?;
        let live = !self.slot(slot as usize)?.is_tombstoned();
        let entry = self.entries.get(&slot).map(|e| &e.record);
        if !live && entry.is_none_or(|r| r.deleted) {
            return Ok(());
        }
        let (id, generation, adopted) = match entry {
            Some(r) if !r.deleted => (r.id, r.generation + 1, r.adopted),
            _ => (random_id()?, 1, false),
        };
        self.commit(
            signer,
            Op::Delete,
            vec![Change {
                slot,
                id,
                generation,
                image,
                adopted,
            }],
        )
    }

    /// Make everything durable and empty the write log.
    pub fn flush(&mut self) -> Result<()> {
        if self.state == State::Ready && !self.broken {
            self.checkpoint()?;
        }
        Ok(self.shard.segment().flush()?)
    }

    /// Reclaim the space of deleted and replaced content.
    pub fn compact(&mut self) -> Result<u64> {
        self.writable()?;
        self.checkpoint()?;
        let reclaimed = match self.shard.segment().compact() {
            Ok(reclaimed) => reclaimed,
            Err(error) => {
                // Opening again finishes or discards it; until then nothing more is written.
                self.broken = true;
                return Err(error.into());
            }
        };
        self.compact_ledger()?;
        Ok(reclaimed)
    }

    // --- reads that need `&mut` -------------------------------------------------------------

    /// Read one record. One without a signature in a signed store is held back:
    /// [`SignedShard::inspect`] shows it to a person who decides about it.
    pub fn get(&mut self, slot: u32) -> mseg::Result<Hit> {
        let hit = self.shard.segment().get(slot)?;
        if self.quarantines() && !self.entries.contains_key(&slot) {
            return Err(mseg::MsegError::Unsigned(slot));
        }
        Ok(hit)
    }

    /// Read one record whether it is signed or not. Only for showing it to the person who
    /// decides whether to adopt it: nothing read this way is to be treated as a memory.
    pub fn inspect(&mut self, slot: u32) -> mseg::Result<Hit> {
        self.shard.segment().get(slot)
    }

    pub fn recall(&mut self, query: &[f32], filter: &Filter, k: usize) -> mseg::Result<Vec<Hit>> {
        let fetch = self.fetch(k);
        let hits = self.shard.segment().recall(query, filter, fetch)?;
        Ok(self.signed_only(hits, k))
    }

    pub fn recall_pq(
        &mut self,
        query: &[f32],
        filter: &Filter,
        k: usize,
    ) -> mseg::Result<Vec<Hit>> {
        let fetch = self.fetch(k);
        let hits = self.shard.segment().recall_pq(query, filter, fetch)?;
        Ok(self.signed_only(hits, k))
    }

    pub fn recall_with_hops(
        &mut self,
        query: &[f32],
        filter: &Filter,
        k: usize,
        hops: u8,
    ) -> mseg::Result<Vec<Hit>> {
        let fetch = self.fetch(k);
        let hits = self
            .shard
            .segment()
            .recall_with_hops(query, filter, fetch, hops)?;
        Ok(self.signed_only(hits, k))
    }

    /// In a signed store a record without a signature (left out by a migration, or put there
    /// from outside) is held back from recall and reading. A store of 0.1.x has none and reads as before.
    fn quarantines(&self) -> bool {
        self.state == State::Ready
    }

    /// How many hits to ask the engine for, so that `k` remain after holding some back.
    fn fetch(&self, k: usize) -> usize {
        if !self.quarantines() || k == 0 {
            return k;
        }
        k.saturating_add((self.slot_count() as usize).saturating_sub(self.entries.len()))
    }

    fn signed_only(&self, mut hits: Vec<Hit>, k: usize) -> Vec<Hit> {
        if self.quarantines() {
            hits.retain(|hit| self.entries.contains_key(&hit.slot_id));
            hits.truncate(k);
        }
        hits
    }

    /// Build the search index in the background. It is derived from the records and not signed.
    /// Returns once the vectors are copied; [`SignedShard::hnsw_ready`] says when the graph is
    /// complete. Until then recall is an exact scan, which gives the same answers.
    pub fn enable_hnsw(&mut self) -> mseg::Result<()> {
        self.shard.segment().enable_hnsw()
    }

    /// True once the graph enabled by [`SignedShard::enable_hnsw`] is complete.
    pub fn hnsw_ready(&self) -> bool {
        self.shard.segment_ref().hnsw_ready()
    }

    /// Wait until the graph has every add made so far (for tests and benchmarks: it waits for
    /// the build to finish when one is running).
    pub fn index_drain(&self) {
        self.shard.segment_ref().index_drain();
    }

    /// Train the compressed codes. They are derived from the vectors and not signed.
    pub fn train_pq(&mut self, seed: u64) -> mseg::Result<()> {
        self.shard.segment().train_pq(seed).map(|_| ())
    }

    // --- verification ----------------------------------------------------------------------

    fn check_slot(&mut self, slot: u32) -> Result<SlotStatus> {
        let failed = |why: &str| Ok(SlotStatus::Failed(why.to_string()));
        let in_store = slot < self.slot_count();
        let Some(entry) = self.entries.get(&slot) else {
            return if !in_store {
                Err(Error::Engine(mseg::MsegError::NoSuchSlot(slot)))
            } else if self.slot(slot as usize)?.is_tombstoned() && !self.unmigrated() {
                failed("deleted without a signed tombstone")
            } else {
                Ok(SlotStatus::Unsigned)
            };
        };
        if !in_store {
            return failed("the record was removed from the store");
        }
        let record = entry.record.clone();
        let signature = self.signature_of(entry)?;
        let tombstoned = self.slot(slot as usize)?.is_tombstoned();
        let image = if tombstoned {
            if !record.deleted {
                return failed("deleted without a signed tombstone");
            }
            match self.tombstone_image(slot) {
                Ok(image) => image,
                Err(e) => return failed(&format!("cannot be read: {e}")),
            }
        } else {
            if record.deleted {
                return failed("a deleted record reappeared");
            }
            match self.shard.segment().image(slot) {
                Ok(image) => image,
                Err(e) => return failed(&format!("cannot be read: {e}")),
            }
        };
        if let Some(what) = record.mismatch(&image, self.hash_key()) {
            return failed(&format!("the {what} is not what was signed"));
        }
        if !self.signature_is_valid(&record, &signature)? {
            return failed("the signature is not valid");
        }
        Ok(SlotStatus::Verified {
            key_id: record.key_id,
            alg: record.alg,
            generation: record.generation,
            deleted: record.deleted,
            adopted: record.adopted,
        })
    }

    /// A store of 0.1.x that has not been migrated: nothing of it is signed.
    fn unmigrated(&self) -> bool {
        self.state == State::Legacy
    }

    /// True for a store that is not encrypted: it can be read, and written only once
    /// `migrate` has encrypted it.
    pub fn needs_migration(&self) -> bool {
        self.state == State::Legacy || (self.state == State::Ready && !self.is_sealed())
    }

    /// True for a store written by 0.1.x: it has no signed ledger, so it opens for reading only.
    pub fn is_legacy(&self) -> bool {
        self.state == State::Legacy
    }

    pub fn verify_slot(&mut self, slot: u32) -> Result<SlotStatus> {
        if let State::Damaged(reason) = &self.state {
            return Ok(SlotStatus::Failed(reason.clone()));
        }
        self.check_slot(slot)
    }

    /// Check every slot of the store against the ledger.
    pub fn verify_all(&mut self) -> Result<Report> {
        let mut report = Report {
            legacy: self.unmigrated(),
            rollback: self.rollback.clone(),
            encrypted: self.is_sealed(),
            ..Report::default()
        };
        if matches!(self.state, State::Ready | State::Damaged(_))
            && self.path(files::LEDGER).exists()
        {
            report.audit = Some(self.verify_audit_log());
        }
        if let State::Damaged(reason) = &self.state {
            report.store_error = Some(reason.clone());
        }
        if let Err(changed) = self.shard.segment().check_files() {
            report.store_error.get_or_insert(changed.to_string());
        }
        let in_ledger = self.entries.keys().max().map_or(0, |&s| s + 1);
        let mut ids = HashMap::new();
        for slot in 0..self.slot_count().max(in_ledger) {
            if slot >= self.slot_count() && !self.entries.contains_key(&slot) {
                continue;
            }
            match self.check_slot(slot)? {
                SlotStatus::Verified { deleted: true, .. } => report.deleted += 1,
                SlotStatus::Verified { .. } => {
                    let id = self.entries[&slot].record.id;
                    match ids.insert(id, slot) {
                        Some(other) => report
                            .failures
                            .push((slot, format!("carries the same record id as slot {other}"))),
                        None => {
                            report.verified += 1;
                            report.adopted += u32::from(self.entries[&slot].record.adopted);
                        }
                    }
                }
                SlotStatus::Unsigned => {
                    if !self.slot(slot as usize)?.is_tombstoned() {
                        report.unsigned.push(slot);
                    }
                }
                SlotStatus::Failed(why) => report.failures.push((slot, why)),
            }
        }
        Ok(report)
    }
}

impl Drop for SignedShard {
    fn drop(&mut self) {
        // Best effort: what is not checkpointed here is replayed on the next open.
        if let Err(e) = self.flush() {
            eprintln!("[icarus] warning: could not close the store cleanly: {e}");
        }
    }
}

fn check_text(text: &[u8]) -> Result<()> {
    if text.len() > MAX_TEXT_BYTES {
        return Err(Error::Invalid(format!(
            "text is {} bytes; the limit is {MAX_TEXT_BYTES}",
            text.len()
        )));
    }
    Ok(())
}

fn remove_if_there(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// The committed transactions of a write log. A last one that was not finished never happened.
/// `key` is the key of an encrypted store; the log of one that is not holds nothing sealed.
fn read_log(
    mut bytes: &[u8],
    checkpoint_epoch: u64,
    key: Option<&StoreKey>,
) -> Result<Vec<LoggedTx>> {
    let altered = || tampered("the write log was altered");
    let mut out = Vec::new();
    loop {
        let (body, used) = match files::next(bytes) {
            Next::Frame(body, used) => (body, used),
            Next::End | Next::Torn => return Ok(out),
            Next::Corrupt => return Err(altered()),
        };
        let opened;
        let mut c = Cursor(body);
        let epoch = c.u64().ok_or_else(altered)?;
        if epoch != checkpoint_epoch + out.len() as u64 + 1 {
            return Err(tampered("the write log is out of order"));
        }
        if let Some(key) = key {
            opened = key
                .open(&[b"wal", &epoch.to_le_bytes()], c.0)
                .map_err(|_| altered())?;
            c = Cursor(&opened);
        }
        let entry = c.bytes().ok_or_else(altered)?.to_vec();
        let entry_signature = c.bytes().ok_or_else(altered)?.to_vec();
        let mut changes = Vec::new();
        for _ in 0..c.u16().ok_or_else(altered)? {
            let record = c.bytes().and_then(Record::decode).ok_or_else(altered)?;
            let signature = c.bytes().ok_or_else(altered)?.to_vec();
            let (text, vector, edges) = files::read_content(&mut c).ok_or_else(altered)?;
            if record.epoch != epoch {
                return Err(altered());
            }
            let image = SlotImage {
                deleted: record.deleted,
                superseded: record.superseded,
                layer: record.layer,
                created_at: record.created_at,
                valid_from: record.valid_from,
                entity_bitmap: record.entity_bitmap,
                text,
                vector,
                edges,
            };
            changes.push(Logged {
                record,
                signature,
                image,
            });
        }
        if !c.is_empty() {
            return Err(altered());
        }
        out.push(LoggedTx {
            entry,
            entry_signature,
            changes,
        });
        bytes = &bytes[used..];
    }
}
