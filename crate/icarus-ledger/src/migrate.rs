//! Signing a store written by ICARUS 0.1.x (SPEC, "Migration").
//!
//! 0.1.x kept its signatures in `signatures.jsonl` beside the data, over the slot number and
//! the text only. Migration signs again exactly the records whose old signature still verifies.
//! Everything else is listed, and signed only when somebody adopts it by name, which marks the
//! record as adopted for good.
//!
//! Nothing of the old store is removed or rewritten: the records keep their content, and
//! `signatures.jsonl` and `audit.jsonl` stay as they were.
//!
//! An old signature is honoured by the first migration of a store. On a store that is already
//! migrated only keys named by the caller are tried, so that an old signature cannot bring an
//! old text back.

use std::collections::{BTreeSet, HashMap};
use std::fs::File;
use std::io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use base64::{engine::general_purpose::STANDARD, Engine};
use icarus_crypto::sig::{self, Algorithm};
use icarus_crypto::vault::Loaded;

use crate::audit::Op;
use crate::{
    fault, files, random_id, tampered, AnchorStatus, Change, Error, RecordSigner, Result,
    SignedShard, State,
};

pub(crate) const SIGNATURES: &str = "signatures.jsonl";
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
}

#[derive(Default)]
struct Work {
    proven: Vec<u32>,
    adopted: Vec<u32>,
}

enum Old {
    Missing,
    Verified,
    Superseded,
    Invalid,
}

/// Where the last signature of each slot is in `signatures.jsonl`.
struct Signatures {
    path: PathBuf,
    at: HashMap<u32, (u64, u64)>,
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

impl Signatures {
    fn empty() -> Self {
        Self {
            path: PathBuf::new(),
            at: HashMap::new(),
        }
    }

    fn read(path: &Path) -> Result<Self> {
        let mut this = Self {
            path: path.to_path_buf(),
            at: HashMap::new(),
        };
        let file = match File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(this),
            Err(e) => return Err(e.into()),
        };
        let mut reader = BufReader::new(file);
        let mut at = 0u64;
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = (&mut reader).take(LINE_MAX).read_until(b'\n', &mut line)? as u64;
            if read == 0 {
                return Ok(this);
            }
            if read == LINE_MAX && !line.ends_with(b"\n") {
                at += read + reader.skip_until(b'\n')? as u64;
                continue;
            }
            // The last line of a slot is the one that describes what it holds.
            if let Some((slot, _)) = parse_line(&line) {
                this.at.insert(slot, (at, read));
            }
            at += read;
        }
    }

    fn get(&self, slot: u32) -> Result<Option<Signature>> {
        let Some(&(at, len)) = self.at.get(&slot) else {
            return Ok(None);
        };
        let mut file = File::open(&self.path)?;
        file.seek(SeekFrom::Start(at))?;
        let mut line = vec![0; len as usize];
        file.read_exact(&mut line)?;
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

    /// Sign what a store written by 0.1.x holds. It can be interrupted anywhere and run again:
    /// what was signed stays signed, and the store is not writable otherwise until it is done.
    pub fn migrate(
        &mut self,
        signer: &mut dyn RecordSigner,
        old_keys: &[Vec<u8>],
        adopt: &Adopt,
    ) -> Result<Migration> {
        let (report, work) = self.survey(old_keys, adopt)?;
        if self.state == State::Legacy {
            // Nothing is created when there is no key to sign with.
            signer.signing_key(self.tenant())?;
            files::write_new(&self.path(files::MIGRATING), b"")?;
            files::sync_dir(self.dir())?;
            fault::point("migrate-marked");
            self.create()?;
            self.state = State::Ready;
            self.migrating = true;
            self.judge_anchor();
        }
        self.sign_again(signer, Op::Migrate, &work.proven)?;
        self.sign_again(signer, Op::Adopt, &work.adopted)?;
        if self.migrating {
            std::fs::remove_file(self.path(files::MIGRATING))?;
            files::sync_dir(self.dir())?;
            self.migrating = false;
        }
        self.checkpoint()?;
        self.audit_checkpoint(signer)?;
        Ok(report)
    }

    fn survey(&mut self, old_keys: &[Vec<u8>], adopt: &Adopt) -> Result<(Migration, Work)> {
        if self.broken {
            return Err(Error::Io(
                "an earlier write failed part way; open the store again".into(),
            ));
        }
        if let AnchorStatus::RolledBack(why) = &self.rollback {
            return Err(Error::RolledBack(format!(
                "{why}; nothing was written. If this copy was put back on purpose, run: \
                 icarus anchor accept"
            )));
        }
        match &self.state {
            State::Ready | State::Legacy => {}
            State::Damaged(reason) => {
                return Err(tampered(format!("{reason}; nothing was written")))
            }
            State::Absent => {
                return Err(Error::RolledBack(
                    "the store is gone; nothing was written".into(),
                ))
            }
        }
        if old_keys.iter().any(|k| k.len() != OLD_PUBLIC_KEY_LEN) {
            return Err(Error::Invalid(format!(
                "an old public key is an ML-DSA-65 key of {OLD_PUBLIC_KEY_LEN} bytes"
            )));
        }
        let first = self.unmigrated();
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

        let signatures = if first || !old_keys.is_empty() {
            Signatures::read(&self.path(SIGNATURES))?
        } else {
            Signatures::empty()
        };
        let keys = OldKeys {
            vault: if first {
                Some(Loaded::read(&self.keys.dir, self.keys.pin.as_deref())?)
            } else {
                None
            },
            given: old_keys,
        };
        let tenant = self.tenant().to_string();
        let mut report = Migration::default();
        let mut work = Work::default();
        for slot in 0..count {
            if self.entries.contains_key(&slot) {
                report.already += 1;
                continue;
            }
            if self.slot(slot as usize)?.is_tombstoned() {
                // After the migration every deletion is signed: one that is not stays a
                // finding of `verify`.
                if first {
                    report.deleted += 1;
                    work.proven.push(slot);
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
            let old = keys.judge(&tenant, slot, &image.text, signatures.get(slot)?);
            let asked = adopt.all || adopt.slots.contains(&slot);
            match old {
                Old::Verified => {
                    report.verified += 1;
                    work.proven.push(slot);
                }
                Old::Superseded if asked || adopt.superseded => {
                    report.adopted.push(slot);
                    work.adopted.push(slot);
                }
                Old::Missing | Old::Invalid if asked => {
                    report.adopted.push(slot);
                    work.adopted.push(slot);
                }
                Old::Missing => report.unsigned.push(slot),
                Old::Invalid => report.invalid.push(slot),
                Old::Superseded => report.superseded.push(slot),
            }
        }
        Ok((report, work))
    }

    /// Sign the records of `slots` as they are, a batch to a transaction.
    fn sign_again(&mut self, signer: &mut dyn RecordSigner, op: Op, slots: &[u32]) -> Result<()> {
        let mut batch = Vec::new();
        let mut bytes = 0;
        for (n, &slot) in slots.iter().enumerate() {
            let tombstoned = self.slot(slot as usize)?.is_tombstoned();
            let image = if tombstoned {
                self.tombstone_image(slot)?
            } else {
                self.shard.segment().image(slot)?
            };
            bytes += image.text.len() + 4 * image.vector.len() + 6 * image.edges.len() + 4096;
            batch.push(Change {
                slot,
                id: random_id()?,
                generation: 1,
                image,
                adopted: op == Op::Adopt,
            });
            if batch.len() == BATCH_RECORDS || bytes >= BATCH_BYTES || n + 1 == slots.len() {
                self.commit(signer, op, std::mem::take(&mut batch))?;
                bytes = 0;
                fault::point("migrate-batch");
            }
        }
        Ok(())
    }
}
