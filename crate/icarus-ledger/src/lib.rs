//! Every write to a store goes through here, and is signed before it is committed.
//!
//! [`SignedShard`] wraps the engine's shard. A write is built as a value (the state the slot
//! will have), signed, appended to the write log and made durable, and only then applied to the
//! segment. The fsync of the log is the commit point: before it, nothing happened; after it,
//! opening the store finishes the write. There is no switch that turns signing off.
//!
//! Reading goes through `Deref` to the segment, which gives `&Segment` only: the engine's write
//! methods all need `&mut` and cannot be reached from outside this crate.
#![forbid(unsafe_code)]

mod error;
mod fault;
mod files;
mod message;
mod signer;

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use icarus_crypto::sig::Algorithm;
use icarus_crypto::vault::{self, Loaded};
use mseg::{Filter, Hit, MemoryInput, Segment, Shard, SlotImage, MAX_LAYER, MAX_TEXT_BYTES};
use mseg_format::{EDGE_NONE, EDGE_UPDATES, SENTINEL_U32};

pub use error::{Error, Result};
pub use message::{edges_hash, text_hash, vector_hash, Record, TAG};
pub use signer::{EnvSigner, KeyLocation, RecordSigner};

use files::{Cursor, Next};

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
}

/// One record version on its way into the store.
struct Change {
    slot: u32,
    id: [u8; 16],
    generation: u64,
    image: SlotImage,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlotStatus {
    Verified {
        key_id: String,
        alg: Algorithm,
        generation: u64,
        deleted: bool,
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
    pub unsigned: Vec<u32>,
    pub failures: Vec<(u32, String)>,
    pub store_error: Option<String>,
    pub legacy: bool,
}

impl Report {
    pub fn ok(&self) -> bool {
        !self.legacy
            && self.store_error.is_none()
            && self.unsigned.is_empty()
            && self.failures.is_empty()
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

impl SignedShard {
    /// Open the store of `tenant` under `data_root`, finishing any write that was interrupted
    /// after it was committed. Needs no passphrase: verifying uses public keys only.
    pub fn open(data_root: &Path, tenant: &str, dim: usize, keys: KeyLocation) -> Result<Self> {
        let shard = Shard::open(data_root, tenant, dim)?;
        let mut this = Self {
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
            broken: false,
        };
        match this.load() {
            Ok(()) => {}
            // What cannot be trusted is kept as it is and reported; it is never repaired or
            // deleted by guessing.
            Err(Error::StoreTampered(reason)) => {
                eprintln!("[icarus] warning: {} ({tenant})", reason);
                this.state = State::Damaged(reason);
                this.ledger = None;
                this.wal = None;
            }
            Err(e) => return Err(e),
        }
        Ok(this)
    }

    pub fn tenant(&self) -> &str {
        self.shard.org_id()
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
        match (has_ledger, has_wal) {
            (false, false) if self.slot_count() == 0 => return self.create(),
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
        self.store = store;

        if !has_wal {
            if ledger.len() != header_len {
                return Err(tampered("the write log is missing"));
            }
            // Creation stopped between the two files.
            self.ledger_len = header_len as u64;
            self.new_wal()?;
            self.ledger = Some(files::open_append(&self.path(files::LEDGER))?);
            return Ok(());
        }

        let mut wal = files::read_all(&self.path(files::WAL))?;
        let (mut checkpoint_len, mut checkpoint_epoch) =
            files::read_wal_header(&wal).ok_or_else(|| tampered("the write log was altered"))?;

        // A compaction that stopped between replacing the ledger and replacing the log.
        if wal.len() == files::WAL_HEADER_LEN && checkpoint_len != ledger.len() as u64 {
            if let Ok(next) = files::read_all(&self.path(files::WAL_TMP)) {
                if let Some((len, epoch)) = files::read_wal_header(&next) {
                    if len == ledger.len() as u64 && epoch == checkpoint_epoch {
                        files::replace(self.dir(), files::WAL_TMP, files::WAL)?;
                        (checkpoint_len, checkpoint_epoch) = (len, epoch);
                        wal = next;
                    }
                }
            }
        }

        let logged = read_log(&wal[files::WAL_HEADER_LEN..], checkpoint_epoch)?;
        let trusted = usize::try_from(checkpoint_len)
            .ok()
            .filter(|&n| n >= header_len && n <= ledger.len())
            .ok_or_else(|| tampered("the signature ledger is shorter than its checkpoint"))?;
        self.read_entries(&ledger, header_len, trusted)?;
        if self.epoch != checkpoint_epoch {
            return Err(tampered(
                "the signature ledger does not reach the epoch of its checkpoint",
            ));
        }
        self.ledger_len = checkpoint_len;

        if logged.is_empty() {
            if ledger.len() != trusted {
                return Err(tampered(
                    "the write log does not account for the end of the signature ledger",
                ));
            }
            self.ledger = Some(files::open_append(&self.path(files::LEDGER))?);
            self.wal = Some(files::open_append(&self.path(files::WAL))?);
            self.wal_len = wal.len() as u64;
            return Ok(());
        }

        // Entries already copied to the ledger must be ones this log knows about.
        let last_epoch = checkpoint_epoch + logged.len() as u64;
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
        self.recover(logged)
    }

    /// Finish the writes of the log: verify them, apply them, and copy them to the ledger.
    fn recover(&mut self, logged: Vec<Vec<Logged>>) -> Result<()> {
        for change in logged.iter().flatten() {
            if change.record.tenant != self.tenant() || change.record.store != self.store {
                return Err(tampered("the write log belongs to another store"));
            }
            if change.record.mismatch(&change.image).is_some()
                || !self.signature_is_valid(&change.record, &change.signature)?
            {
                return Err(tampered(
                    "the write log holds an entry that does not verify",
                ));
            }
        }
        // The saved search index does not know what is about to be applied: build it again.
        remove_if_there(&self.path("shard.mnsw"))?;
        let ledger = files::open_append(&self.path(files::LEDGER))?;
        ledger.set_len(self.ledger_len)?;
        self.ledger = Some(ledger);
        let segment = self.shard.segment();
        for change in logged.iter().flatten() {
            segment.apply(change.record.slot, &change.image)?;
        }
        segment.rebuild_free_list()?;
        for tx in logged {
            self.epoch += 1;
            for change in tx {
                self.append_entry(change.record, &change.signature)?;
            }
        }
        self.commits = 1;
        self.wal = Some(files::open_append(&self.path(files::WAL))?);
        self.wal_len = self.path(files::WAL).metadata()?.len();
        self.checkpoint()
    }

    fn create(&mut self) -> Result<()> {
        self.store = random_id()?;
        let header = files::ledger_header(&self.store, self.tenant());
        files::write_new(&self.path(files::LEDGER_NEW), &header)?;
        // The segment first, so that a ledger never describes a segment that is not on disk.
        self.shard.segment().flush()?;
        files::replace(self.dir(), files::LEDGER_NEW, files::LEDGER)?;
        self.ledger_len = header.len() as u64;
        self.new_wal()?;
        self.ledger = Some(files::open_append(&self.path(files::LEDGER))?);
        Ok(())
    }

    /// Replace the write log with an empty one that starts at the current ledger.
    fn new_wal(&mut self) -> Result<()> {
        let header = files::wal_header(self.ledger_len, self.epoch);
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

    fn writable(&self) -> Result<()> {
        if self.broken {
            return Err(Error::Io(
                "an earlier write failed part way; open the store again".into(),
            ));
        }
        match &self.state {
            State::Ready => Ok(()),
            State::Legacy => Err(Error::NeedsMigration),
            State::Damaged(reason) => Err(tampered(format!("{reason}; nothing was written"))),
        }
    }

    /// Sign the changes, log them durably, then apply them: all of them or none.
    fn commit(&mut self, signer: &mut dyn RecordSigner, changes: Vec<Change>) -> Result<()> {
        let epoch = self.epoch + 1;
        let tenant = self.tenant().to_string();
        let mut signed = Vec::with_capacity(changes.len());
        for change in &changes {
            let (mut key_id, mut alg) = signer.signing_key(&tenant)?;
            let image = &change.image;
            let mut record = Record {
                tenant: tenant.clone(),
                store: self.store,
                id: change.id,
                generation: change.generation,
                layer: image.layer,
                created_at: image.created_at,
                valid_from: image.valid_from,
                text_hash: text_hash(&image.text),
                vector_hash: vector_hash(&image.vector),
                edges_hash: edges_hash(&image.edges),
                epoch,
                alg,
                key_id: key_id.clone(),
                deleted: image.deleted,
                slot: change.slot,
                superseded: image.superseded,
                entity_bitmap: image.entity_bitmap,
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

        let mut body = epoch.to_le_bytes().to_vec();
        body.extend_from_slice(&(changes.len() as u16).to_le_bytes());
        for ((record, signature), change) in signed.iter().zip(&changes) {
            files::push_bytes(&mut body, &record.encode());
            files::push_bytes(&mut body, signature);
            files::push_content(&mut body, &change.image);
        }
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
        fault::point("after-apply");
        for (record, signature) in signed {
            self.append_entry(record, &signature)?;
        }
        fault::point("after-ledger");
        self.broken = false;
        self.commits += 1;
        if self.commits >= CHECKPOINT_COMMITS || self.wal_len >= CHECKPOINT_BYTES {
            self.checkpoint()?;
        }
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
        fault::point("checkpoint-ledger-synced");
        self.new_wal()?;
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
            &files::wal_header(out.len() as u64, self.epoch),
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
        };
        self.commit(signer, vec![change])?;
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
        self.commit(signer, vec![change])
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
        self.commit(signer, vec![change])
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
        };
        self.commit(signer, vec![next, previous])?;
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
        let (id, generation) = match entry {
            Some(r) if !r.deleted => (r.id, r.generation + 1),
            _ => (random_id()?, 1),
        };
        self.commit(
            signer,
            vec![Change {
                slot,
                id,
                generation,
                image,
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
        let reclaimed = self.shard.segment().compact()?;
        self.compact_ledger()?;
        Ok(reclaimed)
    }

    // --- reads that need `&mut` -------------------------------------------------------------

    pub fn get(&mut self, slot: u32) -> mseg::Result<Hit> {
        self.shard.segment().get(slot)
    }

    pub fn recall(&mut self, query: &[f32], filter: &Filter, k: usize) -> mseg::Result<Vec<Hit>> {
        self.shard.segment().recall(query, filter, k)
    }

    pub fn recall_pq(
        &mut self,
        query: &[f32],
        filter: &Filter,
        k: usize,
    ) -> mseg::Result<Vec<Hit>> {
        self.shard.segment().recall_pq(query, filter, k)
    }

    pub fn recall_with_hops(
        &mut self,
        query: &[f32],
        filter: &Filter,
        k: usize,
        hops: u8,
    ) -> mseg::Result<Vec<Hit>> {
        self.shard
            .segment()
            .recall_with_hops(query, filter, k, hops)
    }

    /// Build the search index. It is derived from the records and not signed.
    pub fn enable_hnsw(&mut self) -> mseg::Result<()> {
        self.shard.segment().enable_hnsw()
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
            } else if self.slot(slot as usize)?.is_tombstoned() && self.state != State::Legacy {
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
        if let Some(what) = record.mismatch(&image) {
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
        })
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
            legacy: self.state == State::Legacy,
            ..Report::default()
        };
        if let State::Damaged(reason) = &self.state {
            report.store_error = Some(reason.clone());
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
                        None => report.verified += 1,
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
fn read_log(mut bytes: &[u8], checkpoint_epoch: u64) -> Result<Vec<Vec<Logged>>> {
    let altered = || tampered("the write log was altered");
    let mut out = Vec::new();
    loop {
        let (body, used) = match files::next(bytes) {
            Next::Frame(body, used) => (body, used),
            Next::End | Next::Torn => return Ok(out),
            Next::Corrupt => return Err(altered()),
        };
        let mut c = Cursor(body);
        let epoch = c.u64().ok_or_else(altered)?;
        if epoch != checkpoint_epoch + out.len() as u64 + 1 {
            return Err(tampered("the write log is out of order"));
        }
        let mut tx = Vec::new();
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
            tx.push(Logged {
                record,
                signature,
                image,
            });
        }
        if !c.is_empty() {
            return Err(altered());
        }
        out.push(tx);
        bytes = &bytes[used..];
    }
}
