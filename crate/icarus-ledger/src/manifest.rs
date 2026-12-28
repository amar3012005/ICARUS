//! The signed manifest of a store: the audit log that chains every write, the SLH-DSA
//! checkpoints that attest it, and the anchor that remembers how far it got.

use std::collections::{BTreeMap, HashMap};
use std::io::{ErrorKind, Write};
use std::path::Path;

use icarus_crypto::vault::{self, Loaded};

use crate::anchor::{self, hex, Anchor, AnchorPlace, AnchorStatus, Seen};
use crate::audit::{self, AuditEntry, Checkpoint, Op, Touched};
use crate::message::{sha384, Hash, Record};
use crate::{fault, files, now_nanos, tampered, Error, RecordSigner, Result, SignedShard, State};

/// After this many writes without one, the head gets an SLH-DSA signature.
const ATTEST_EVERY: u64 = 1024;

/// What `verify` found in the audit log.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuditReport {
    pub entries: u64,
    /// The last write that an SLH-DSA checkpoint covers; 0 when there is none.
    pub checkpointed: u64,
    pub failures: Vec<String>,
}

pub(crate) fn touched(record: &Record) -> Touched {
    Touched {
        slot: record.slot,
        id: record.id,
        generation: record.generation,
        deleted: record.deleted,
        hash: sha384(&record.encode()),
    }
}

/// The chain as it is read: every entry must follow the one before it.
pub(crate) struct Replay {
    tenant: String,
    store: [u8; 16],
    pub head: Hash,
    pub seq: u64,
    /// The hash of the latest version the log names for each slot.
    pub slots: HashMap<u32, Hash>,
    /// The head at the sequences somebody wants to compare.
    marks: BTreeMap<u64, Option<Hash>>,
    /// The last entry read and its signature.
    pub last: Option<(AuditEntry, Vec<u8>)>,
}

impl Replay {
    pub fn new(store: [u8; 16], tenant: &str, wanted: impl IntoIterator<Item = u64>) -> Self {
        let head = audit::genesis(&store, tenant);
        let mut marks: BTreeMap<u64, Option<Hash>> =
            wanted.into_iter().map(|seq| (seq, None)).collect();
        if let Some(mark) = marks.get_mut(&0) {
            *mark = Some(head);
        }
        Self {
            tenant: tenant.to_string(),
            store,
            head,
            seq: 0,
            slots: HashMap::new(),
            marks,
            last: None,
        }
    }

    pub fn push(&mut self, bytes: &[u8]) -> Result<AuditEntry> {
        let next = self.seq + 1;
        let entry = AuditEntry::decode(bytes)
            .ok_or_else(|| tampered(format!("audit entry {next} cannot be read")))?;
        if entry.tenant != self.tenant || entry.store != self.store {
            return Err(tampered("an audit entry belongs to another store"));
        }
        if entry.seq != next || entry.prev != self.head {
            return Err(tampered(format!(
                "the audit log is broken at write {next}: an entry was removed, moved or altered"
            )));
        }
        self.seq = next;
        self.head = AuditEntry::head(bytes);
        for change in &entry.changes {
            self.slots.insert(change.slot, change.hash);
        }
        if let Some(mark) = self.marks.get_mut(&next) {
            *mark = Some(self.head);
        }
        Ok(entry)
    }

    pub fn head_at(&self, seq: u64) -> Option<Hash> {
        self.marks.get(&seq).copied().flatten()
    }
}

/// Forget the anchor of a store that is being deleted on purpose.
pub fn forget_anchor(data_root: &Path, tenant: &str, place: &AnchorPlace) -> Result<()> {
    anchor::Slot::of(place, data_root, tenant).remove()
}

impl SignedShard {
    /// The checkpoint signatures on disk, after checking the file belongs to this store.
    pub(crate) fn stored_checkpoints(&self) -> Result<(Vec<audit::SignedCheckpoint>, usize)> {
        let bytes = match files::read_all(&self.path(files::CHECKPOINTS)) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok((Vec::new(), 0)),
            Err(e) => return Err(e.into()),
        };
        let ours = files::read_log_header(files::CHECKPOINT_MAGIC, &bytes)
            .is_some_and(|(store, tenant, _)| store == self.store && tenant == self.tenant());
        if !ours {
            return Err(tampered("the audit checkpoints are of another store"));
        }
        audit::read_checkpoints(&bytes)
    }

    /// The length of the audit log's header, which must name this store.
    pub(crate) fn audit_header(&self) -> Result<u64> {
        let mut head = Vec::new();
        {
            use std::io::Read;
            let file = std::fs::File::open(self.path(files::AUDIT)).map_err(|e| {
                if e.kind() == ErrorKind::NotFound {
                    tampered("the audit log is missing")
                } else {
                    e.into()
                }
            })?;
            file.take(1024).read_to_end(&mut head)?;
        }
        match files::read_log_header(files::AUDIT_MAGIC, &head) {
            Some((store, tenant, len)) if store == self.store && tenant == self.tenant() => {
                Ok(len as u64)
            }
            _ => Err(tampered("the audit log header was altered")),
        }
    }

    /// What must hold once every write is in the ledger: the log names exactly the latest
    /// version of every slot, the checkpoints lie on this chain, and the head is signed.
    pub(crate) fn close_replay(
        &mut self,
        mut replay: Replay,
        checkpoints: &[audit::SignedCheckpoint],
    ) -> Result<()> {
        for signed in checkpoints {
            let c = &signed.checkpoint;
            if c.seq > replay.seq {
                return Err(tampered(format!(
                    "the audit log ends at write {}, but write {} has a checkpoint: it was cut",
                    replay.seq, c.seq
                )));
            }
            if c.tenant != self.tenant()
                || c.store != self.store
                || replay.head_at(c.seq) != Some(c.head)
            {
                return Err(tampered(format!(
                    "the audit log is not the one checkpointed at write {}",
                    c.seq
                )));
            }
            self.checkpointed = self.checkpointed.max(c.seq);
        }
        if let Some(why) = self.compare_with_ledger(&replay.slots) {
            return Err(tampered(why));
        }
        self.head = replay.head;
        if let Ok(Some(anchored)) = &self.anchored {
            self.head_then = replay.head_at(anchored.epoch);
        }
        if let Some((entry, signature)) = replay.last.take() {
            match self.audit_signature_is_valid(&entry, &entry.encode(), &signature) {
                Ok(true) => {}
                Ok(false) => return Err(tampered("the last audit entry is not validly signed")),
                // The keys cannot be read here: checked again before the next write.
                Err(_) => self.unchecked_head = Some((entry, signature)),
            }
        }
        Ok(())
    }

    fn compare_with_ledger(&self, logged: &HashMap<u32, Hash>) -> Option<String> {
        for (slot, entry) in &self.entries {
            if logged.get(slot) != Some(&sha384(&entry.record.encode())) {
                return Some(format!(
                    "the signature ledger and the audit log disagree on slot {slot}"
                ));
            }
        }
        logged
            .keys()
            .find(|slot| !self.entries.contains_key(slot))
            .map(|slot| format!("slot {slot} is in the audit log but was removed from the ledger"))
    }

    fn load_public(&mut self) -> Result<()> {
        if self.public.is_none() {
            self.public = Some(Loaded::read(&self.keys.dir, self.keys.pin.as_deref())?);
        }
        Ok(())
    }

    /// Root fingerprint and generation of the vault, if it can be read.
    fn vault_seen(&mut self) -> Option<(String, u64)> {
        self.load_public().ok()?;
        self.public
            .as_ref()
            .map(|p| (p.fingerprint(), p.bundle.generation))
    }

    pub(crate) fn audit_signature_is_valid(
        &mut self,
        entry: &AuditEntry,
        bytes: &[u8],
        signature: &[u8],
    ) -> Result<bool> {
        for reload in [false, true] {
            if reload {
                self.public = None;
            }
            self.load_public()?;
            if let Some(public) = &self.public {
                let same_alg = public.bundle.tenants.get(&entry.tenant).is_some_and(|t| {
                    t.signing_keys
                        .iter()
                        .any(|k| k.key_id == entry.key_id && k.alg == entry.alg)
                });
                if same_alg {
                    return Ok(public.verify_audit(&entry.tenant, &entry.key_id, bytes, signature));
                }
            }
        }
        Ok(false)
    }

    fn checkpoint_signature_is_valid(&mut self, signed: &audit::SignedCheckpoint) -> Result<bool> {
        for reload in [false, true] {
            if reload {
                self.public = None;
            }
            self.load_public()?;
            if let Some(public) = &self.public {
                if public
                    .bundle
                    .checkpoint_keys
                    .iter()
                    .any(|k| k.key_id == signed.key_id)
                {
                    return Ok(public.verify_checkpoint(
                        &signed.key_id,
                        &signed.message,
                        &signed.signature,
                    ));
                }
            }
        }
        Ok(false)
    }

    /// Before the chain is extended its head must be known to be signed.
    pub(crate) fn check_head(&mut self) -> Result<()> {
        let Some((entry, signature)) = self.unchecked_head.take() else {
            return Ok(());
        };
        match self.audit_signature_is_valid(&entry, &entry.encode(), &signature) {
            Ok(true) => Ok(()),
            Ok(false) => {
                let why = "the last audit entry is not validly signed";
                self.state = State::Damaged(why.into());
                Err(tampered(why))
            }
            Err(e) => {
                self.unchecked_head = Some((entry, signature));
                Err(e)
            }
        }
    }

    /// The signed audit entry of the write that is about to be committed.
    pub(crate) fn seal(
        &mut self,
        signer: &mut dyn RecordSigner,
        op: Op,
        seq: u64,
        changes: Vec<Touched>,
    ) -> Result<(Vec<u8>, Vec<u8>)> {
        let tenant = self.tenant().to_string();
        let at = now_nanos();
        // Twice: the key may be rotated between asking for it and signing with it.
        for _ in 0..2 {
            let (key_id, alg) = signer.signing_key(&tenant)?;
            let entry = AuditEntry {
                tenant: tenant.clone(),
                store: self.store,
                seq,
                prev: self.head,
                at,
                op,
                source: self.source.to_string(),
                alg,
                key_id,
                changes: changes.clone(),
            };
            let bytes = entry.encode();
            let signed = signer.sign_audit(&tenant, &bytes)?;
            if signed.key_id == entry.key_id {
                if !self.audit_signature_is_valid(&entry, &bytes, &signed.signature)? {
                    break;
                }
                return Ok((bytes, signed.signature));
            }
        }
        Err(Error::Vault(vault::Error::Tampered(
            "the new audit signature does not verify against this store's keys".into(),
        )))
    }

    /// Add a committed entry to the audit log.
    pub(crate) fn append_audit(&mut self, entry: &[u8], signature: &[u8]) -> Result<()> {
        let frame = audit::entry_frame(entry, signature);
        let log = self
            .audit
            .as_mut()
            .ok_or_else(|| Error::Io("the audit log is not open".into()))?;
        if fault::armed("audit-partial") {
            log.write_all(&frame[..frame.len() / 2])?;
            std::process::exit(86);
        }
        log.write_all(&frame)?;
        self.audit_len += frame.len() as u64;
        self.head = AuditEntry::head(entry);
        Ok(())
    }

    fn anchor_now(&self, root: String, vault_generation: u64) -> Anchor {
        Anchor {
            format: anchor::FORMAT.into(),
            tenant: self.tenant().into(),
            store: hex(&self.store),
            epoch: self.epoch,
            head: hex(&self.head),
            root,
            vault_generation,
        }
    }

    /// Tell the anchor how far the store has got. The write it follows is already committed,
    /// so a failure is a warning: rollback is then checked against the older anchor.
    pub(crate) fn write_anchor(&mut self, durable: bool) {
        if self.anchor.is_nowhere() {
            return;
        }
        let Some((root, generation)) = self.vault_seen() else {
            return;
        };
        let anchor = self.anchor_now(root, generation);
        match self.anchor.write(&anchor, durable) {
            Ok(()) => {
                self.rollback = AnchorStatus::Matches { epoch: self.epoch };
                self.head_then = Some(self.head);
                self.anchored = Ok(Some(anchor));
            }
            Err(e) => eprintln!("[icarus] warning: the rollback anchor was not updated: {e}"),
        }
    }

    /// Compare the store with what its anchor saw.
    pub(crate) fn judge_anchor(&mut self) {
        let status = match self.anchored.clone() {
            Err(unread) if unread.damaged => AnchorStatus::Damaged(format!(
                "the rollback anchor kept for this store is damaged ({})",
                unread.why
            )),
            Err(unread) => {
                AnchorStatus::NotChecked(format!("the anchor cannot be read: {}", unread.why))
            }
            Ok(None) => AnchorStatus::NotChecked("there is no anchor for this store yet".into()),
            Ok(Some(anchored)) => match &self.state {
                State::Ready => {
                    let vault = self.vault_seen();
                    anchored.judge(&Seen {
                        tenant: self.shard.org_id(),
                        store: &self.store,
                        epoch: self.epoch,
                        head_then: self.head_then,
                        vault,
                    })
                }
                State::Legacy => AnchorStatus::RolledBack(format!(
                    "the signature ledger and audit log are gone, but an anchor saw write {} here",
                    anchored.epoch
                )),
                State::Absent => AnchorStatus::RolledBack(format!(
                    "the store is gone, but an anchor saw write {} here",
                    anchored.epoch
                )),
                State::Damaged(_) => AnchorStatus::NotChecked(
                    "the store is damaged and cannot be compared with its anchor".into(),
                ),
            },
        };
        if let AnchorStatus::RolledBack(why) | AnchorStatus::Damaged(why) = &status {
            eprintln!("[icarus] warning: rollback: {why} ({})", self.tenant());
        }
        self.rollback = status;
    }

    /// What the anchor said about this store.
    pub fn rollback(&self) -> &AnchorStatus {
        &self.rollback
    }

    /// The number of the last write and the head of the audit chain.
    pub fn position(&self) -> (u64, String) {
        (self.epoch, hex(&self.head))
    }

    /// The writes from number `from` on, at most `limit` of them, as the audit log records
    /// them. Their signatures are checked by `verify_all`.
    pub fn audit_entries(&mut self, from: u64, limit: usize) -> Result<Vec<AuditEntry>> {
        let mut out = Vec::new();
        if self.audit.is_none() || limit == 0 {
            return Ok(out);
        }
        let mut replay = Replay::new(self.store, self.tenant(), []);
        audit::walk(
            &self.path(files::AUDIT),
            self.audit_header()?,
            self.audit_len,
            |bytes, _| {
                let entry = replay.push(bytes)?;
                if entry.seq >= from && out.len() < limit {
                    out.push(entry);
                }
                Ok(())
            },
        )?;
        Ok(out)
    }

    /// The anchor of the store as it is now, to be kept somewhere else.
    pub fn anchor_export(&mut self) -> Result<Anchor> {
        self.writable()?;
        self.check_head()?;
        self.public = None;
        self.load_public()?;
        let (root, generation) = self
            .vault_seen()
            .ok_or_else(|| Error::Io("the key vault cannot be read".into()))?;
        Ok(self.anchor_now(root, generation))
    }

    /// Compare the store with an anchor kept somewhere else.
    pub fn check_anchor(&mut self, anchored: &Anchor) -> Result<AnchorStatus> {
        let head_then = match &self.state {
            State::Damaged(why) => return Err(tampered(why.clone())),
            State::Legacy | State::Absent => {
                return Ok(AnchorStatus::RolledBack(format!(
                    "there is no signed store here, but the anchor saw write {}",
                    anchored.epoch
                )))
            }
            State::Ready if anchored.epoch > self.epoch => None,
            State::Ready => {
                let mut replay = Replay::new(self.store, self.tenant(), [anchored.epoch]);
                audit::walk(
                    &self.path(files::AUDIT),
                    self.audit_header()?,
                    self.audit_len,
                    |entry, _| replay.push(entry).map(|_| ()),
                )?;
                replay.head_at(anchored.epoch)
            }
        };
        let vault = self.vault_seen();
        Ok(anchored.judge(&Seen {
            tenant: self.shard.org_id(),
            store: &self.store,
            epoch: self.epoch,
            head_then,
            vault,
        }))
    }

    /// Accept the store as it is although the anchor had seen more, or something else. The
    /// decision is itself written to the audit log.
    pub fn anchor_accept(&mut self, signer: &mut dyn RecordSigner) -> Result<()> {
        if self.broken {
            return Err(Error::Io(
                "an earlier write failed part way; open the store again".into(),
            ));
        }
        match &self.state {
            State::Damaged(reason) => {
                return Err(tampered(format!("{reason}; nothing was written")))
            }
            State::Ready if self.is_sealed() => {}
            State::Absent if self.is_sealed() => {
                self.create()?;
                self.state = State::Ready;
            }
            // Nothing is written into a store that is not encrypted: the anchor's claim is
            // dropped, and migrating the store writes a new one.
            State::Ready | State::Legacy | State::Absent => {
                if self.state == State::Absent {
                    self.state = State::Legacy;
                }
                self.anchor.remove()?;
                self.anchored = Ok(None);
                self.judge_anchor();
                return Ok(());
            }
        }
        let epoch = self.epoch;
        let before = std::mem::replace(
            &mut self.rollback,
            AnchorStatus::NotChecked("being accepted".into()),
        );
        let done = self.commit(signer, Op::AnchorReset, Vec::new());
        if done.is_err() && self.epoch == epoch {
            self.rollback = before;
        }
        done
    }

    /// Sign the head of the audit chain with the SLH-DSA checkpoint key. Returns the number
    /// of the last write a checkpoint covers.
    pub fn audit_checkpoint(&mut self, signer: &mut dyn RecordSigner) -> Result<u64> {
        self.writable()?;
        self.check_head()?;
        if self.epoch > self.checkpointed {
            self.attest(signer)?;
        }
        Ok(self.checkpointed)
    }

    pub(crate) fn attest_if_due(&mut self, signer: &mut dyn RecordSigner) {
        if self.epoch >= self.checkpointed + ATTEST_EVERY {
            if let Err(e) = self.attest(signer) {
                eprintln!("[icarus] warning: no audit checkpoint was signed: {e}");
            }
        }
    }

    fn attest(&mut self, signer: &mut dyn RecordSigner) -> Result<()> {
        // What is attested must be on disk before the attestation is.
        if let Some(log) = &self.audit {
            log.sync_data()?;
        }
        let message = Checkpoint {
            tenant: self.tenant().into(),
            store: self.store,
            seq: self.epoch,
            head: self.head,
            at: now_nanos(),
        }
        .encode();
        let signed = signer.sign_checkpoint(&message)?;
        let stored = audit::SignedCheckpoint {
            checkpoint: Checkpoint::decode(&message)
                .ok_or_else(|| Error::Io("the checkpoint does not decode".into()))?,
            message,
            key_id: signed.key_id,
            signature: signed.signature,
        };
        if !self.checkpoint_signature_is_valid(&stored)? {
            return Err(Error::Vault(vault::Error::Tampered(
                "the new checkpoint signature does not verify".into(),
            )));
        }
        let frame = audit::checkpoint_frame(&stored.message, &stored.key_id, &stored.signature);
        // The file is replaced, never appended to: it is whole or it was altered.
        let (_, valid) = self.stored_checkpoints()?;
        let mut bytes = if valid == 0 {
            files::log_header(files::CHECKPOINT_MAGIC, &self.store, self.tenant())
        } else {
            files::read_all(&self.path(files::CHECKPOINTS))?
        };
        bytes.extend_from_slice(&frame);
        files::write_new(&self.path(files::CHECKPOINTS_NEW), &bytes)?;
        files::replace(self.dir(), files::CHECKPOINTS_NEW, files::CHECKPOINTS)?;
        self.checkpointed = self.epoch;
        Ok(())
    }

    /// Read the whole audit log again and check everything: the chain, every signature, the
    /// checkpoints, and that it names exactly what the ledger holds.
    pub(crate) fn verify_audit_log(&mut self) -> AuditReport {
        let mut report = AuditReport::default();
        if let Err(e) = self.walk_audit_log(&mut report) {
            report.failures.push(e.to_string());
        }
        report
    }

    fn walk_audit_log(&mut self, report: &mut AuditReport) -> Result<()> {
        let header = self.audit_header()?;
        let end = std::fs::metadata(self.path(files::AUDIT))?.len();
        let (checkpoints, _) = self.stored_checkpoints()?;
        let mut replay = Replay::new(
            self.store,
            self.tenant(),
            checkpoints.iter().map(|c| c.checkpoint.seq),
        );
        let path = self.path(files::AUDIT);
        audit::walk(&path, header, end, |bytes, signature| {
            let entry = replay.push(bytes)?;
            report.entries = entry.seq;
            if !self.audit_signature_is_valid(&entry, bytes, signature)? {
                report
                    .failures
                    .push(format!("audit entry {} is not validly signed", entry.seq));
            }
            Ok(())
        })?;
        for signed in &checkpoints {
            let seq = signed.checkpoint.seq;
            if seq > replay.seq {
                report.failures.push(format!(
                    "the audit log ends at write {}, but write {seq} has a checkpoint: it was cut",
                    replay.seq
                ));
            } else if signed.checkpoint.store != self.store
                || signed.checkpoint.tenant != self.tenant()
                || replay.head_at(seq) != Some(signed.checkpoint.head)
            {
                report.failures.push(format!(
                    "the checkpoint at write {seq} is of another history"
                ));
            } else if !self.checkpoint_signature_is_valid(signed)? {
                report.failures.push(format!(
                    "the checkpoint at write {seq} is not validly signed"
                ));
            } else {
                report.checkpointed = report.checkpointed.max(seq);
            }
        }
        if self.state == State::Ready {
            report
                .failures
                .extend(self.compare_with_ledger(&replay.slots));
        }
        Ok(())
    }
}
