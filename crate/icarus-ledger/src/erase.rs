//! Erasure and export of one tenant (`icarus erase`, `icarus export`).
//!
//! Erasure is crypto-shredding, in three steps that can each be repeated:
//!
//! 1. The key vault writes one commit: the tenant's data key and signing secrets are destroyed,
//!    and an erasure record, signed by the tenant's last signing key, is stored in the vault.
//!    Public keys stay, so the record and every old record still verify.
//! 2. The erasure is appended to `erasures.jsonl`, beside the vault. That file is in no store
//!    folder, so it outlives the erasure: it is the audit trail of erasures.
//! 3. The store's folder is removed and its rollback anchor forgotten.
//!
//! A crash after step 1 is finished by running the erasure again: the record is read back from
//! the vault, and nothing is signed twice. The record holds the store's id, the number of its
//! last write and the head of its audit chain. It holds no memory text, vector, edge or
//! memory name.
//!
//! Export verifies the whole store first and refuses one that does not verify. Its default
//! output is the sealed backup format, which only the tenant's data key opens. Plaintext is
//! written only when asked for: one JSON line per live memory, mode 0600.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use base64::{engine::general_purpose::STANDARD, Engine};
use icarus_crypto::vault::{Erasure, Loaded};
use mseg::MsegError;
use mseg_format::SENTINEL_U32;
use serde_json::{json, Value};

use crate::anchor::hex;
use crate::backup;
use crate::files::{self, Cursor};
use crate::{forget_anchor, Error, KeyLocation, RecordSigner, Result, SignedShard};

/// The erasure log, beside the vault. Not part of any store.
pub const LOG: &str = "erasures.jsonl";
const RECORD_TAG: &[u8] = b"icarus.erasure.record.v1";

/// What an erasure record says. Read from the signed message, never from the log line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub tenant: String,
    /// The store's id; all zeros for a tenant that never had a store folder here.
    pub store: [u8; 16],
    /// The number of the last write of the store (0 if none).
    pub epoch: u64,
    /// The head of the store's audit chain at erasure (zeros if none).
    pub head: [u8; 48],
    /// Seconds since the Unix epoch, when the erasure was made.
    pub at: u64,
}

/// The signed message of an erasure record: what the vault signs, and what the log holds.
pub fn encode(record: &Record) -> Vec<u8> {
    let mut out = Vec::new();
    files::push_bytes(&mut out, RECORD_TAG);
    files::push_bytes(&mut out, record.tenant.as_bytes());
    files::push_bytes(&mut out, &record.store);
    files::push_bytes(&mut out, &record.epoch.to_le_bytes());
    files::push_bytes(&mut out, &record.head);
    files::push_bytes(&mut out, &record.at.to_le_bytes());
    out
}

fn decode(bytes: &[u8]) -> Option<Record> {
    let mut c = Cursor(bytes);
    if c.bytes()? != RECORD_TAG {
        return None;
    }
    let tenant = String::from_utf8(c.bytes()?.to_vec()).ok()?;
    let store: [u8; 16] = c.bytes()?.try_into().ok()?;
    let epoch = u64::from_le_bytes(c.bytes()?.try_into().ok()?);
    let head: [u8; 48] = c.bytes()?.try_into().ok()?;
    let at = u64::from_le_bytes(c.bytes()?.try_into().ok()?);
    if !c.is_empty() {
        return None;
    }
    Some(Record {
        tenant,
        store,
        epoch,
        head,
        at,
    })
}

fn record_of(erasure: &Erasure) -> Result<Record> {
    let bytes = STANDARD
        .decode(&erasure.message)
        .map_err(|_| Error::StoreTampered("the erasure record is not base64".into()))?;
    decode(&bytes).ok_or_else(|| Error::StoreTampered("the erasure record cannot be read".into()))
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// A tenant name that can be a folder name and nothing else.
fn check_tenant(tenant: &str) -> Result<()> {
    let plain = !tenant.is_empty()
        && tenant.len() <= 64
        && tenant
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if plain {
        Ok(())
    } else {
        Err(Error::Invalid(format!(
            "{tenant:?} is not a tenant name that can be erased: use letters, digits, _ and -"
        )))
    }
}

fn has_store(data_root: &Path, tenant: &str) -> Result<bool> {
    match fs::read_dir(data_root.join(tenant)) {
        Ok(mut entries) => Ok(entries.next().is_some()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// The outcome of an erasure.
#[derive(Debug, Clone)]
pub struct Erased {
    pub record: Record,
    /// An earlier run made the erasure and stopped before it finished; this run finished it.
    pub resumed: bool,
    /// The store's folder was there and is gone now.
    pub folder_removed: bool,
    pub log: PathBuf,
}

/// Erase `tenant`: destroy its keys, log the signed record, remove its store. `dim` is the
/// store's vector size, needed only to read its last write before the erasure is recorded.
///
/// Refused when another process holds the store open (a running daemon or server holds the key
/// in memory): stop it first. Erasing an erased tenant only finishes what is left.
pub fn erase_tenant(
    data_root: &Path,
    tenant: &str,
    dim: usize,
    keys: &KeyLocation,
    signer: &mut dyn RecordSigner,
) -> Result<Erased> {
    check_tenant(tenant)?;
    let (erasure, resumed) = match signer.erasure(tenant)? {
        Some(done) => (done, true),
        None => {
            let (store, epoch, head) = if has_store(data_root, tenant)? {
                let shard = SignedShard::open(data_root, tenant, dim, keys.clone(), signer)?;
                let position = shard.erasure_position();
                drop(shard);
                position
            } else {
                ([0; 16], 0, [0; 48])
            };
            let record = Record {
                tenant: tenant.to_string(),
                store,
                epoch,
                head,
                at: now(),
            };
            (signer.erase(tenant, &encode(&record))?, false)
        }
    };
    let record = record_of(&erasure)?;
    if record.tenant != tenant {
        return Err(Error::StoreTampered(format!(
            "the erasure record is of tenant {}, not {tenant}",
            record.tenant
        )));
    }
    let log = append_log(&keys.dir, &erasure)?;
    let folder_removed = remove_store(data_root, tenant, keys)?;
    Ok(Erased {
        record,
        resumed,
        folder_removed,
        log,
    })
}

fn append_log(dir: &Path, erasure: &Erasure) -> Result<PathBuf> {
    let path = dir.join(LOG);
    let existing = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    let known = existing
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .any(|v| v["message"] == erasure.message);
    if known {
        return Ok(path);
    }
    let line = json!({
        "tenant": record_of(erasure)?.tenant,
        "message": erasure.message,
        "keyId": erasure.key_id,
        "alg": erasure.alg.name(),
        "signature": erasure.signature,
    })
    .to_string();
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&path)?;
    // A line that was never finished (a write that stopped) must not take the new one with it:
    // the new erasure goes on a line of its own (F11).
    if !existing.is_empty() && !existing.ends_with('\n') {
        writeln!(file)?;
    }
    writeln!(file, "{line}")?;
    file.sync_all()?;
    files::sync_dir(dir)?;
    Ok(path)
}

/// Remove the store's folder and forget its anchor. A link where the folder should be is
/// refused: removing through it would remove something else.
fn remove_store(data_root: &Path, tenant: &str, keys: &KeyLocation) -> Result<bool> {
    let dir = data_root.join(tenant);
    let removed = match fs::symlink_metadata(&dir) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(Error::Invalid(format!(
                "{} is a link: nothing was removed",
                dir.display()
            )));
        }
        Ok(meta) if meta.is_dir() => {
            fs::remove_dir_all(&dir)?;
            files::sync_dir(data_root)?;
            true
        }
        Ok(_) => {
            return Err(Error::Invalid(format!(
                "{} is not a store folder: nothing was removed",
                dir.display()
            )));
        }
        Err(e) if e.kind() == ErrorKind::NotFound => false,
        Err(e) => return Err(e.into()),
    };
    forget_anchor(data_root, tenant, &keys.anchors)?;
    Ok(removed)
}

/// One line of the erasure log, checked against the vault's public keys.
#[derive(Debug, Clone)]
pub struct LogEntry {
    pub tenant: String,
    pub at: u64,
    pub epoch: u64,
    pub store: String,
    pub head: String,
    pub key_id: String,
    /// Whether the record's signature verifies under the tenant's own public key.
    pub verified: bool,
}

/// The erasure log, every line verified. A line that cannot be read is an error: the log is
/// then reported as damaged rather than shortened.
pub fn erasure_log(keys: &KeyLocation) -> Result<Vec<LogEntry>> {
    let text = match fs::read_to_string(keys.dir.join(LOG)) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let public = Loaded::read(&keys.dir, keys.pin.as_deref())?;
    let mut out = Vec::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let v: Value = serde_json::from_str(line).map_err(|_| {
            Error::StoreTampered("the erasure log has a line that is not JSON".into())
        })?;
        let damaged = || Error::StoreTampered("the erasure log has a damaged line".into());
        let message = STANDARD
            .decode(v["message"].as_str().ok_or_else(damaged)?)
            .map_err(|_| damaged())?;
        let signature = STANDARD
            .decode(v["signature"].as_str().ok_or_else(damaged)?)
            .map_err(|_| damaged())?;
        let record = decode(&message).ok_or_else(damaged)?;
        let key_id = v["keyId"].as_str().unwrap_or_default().to_string();
        // The key id on the line is not signed. It counts only when it is the key the vault's
        // erasure record of this tenant names, and the signature verifies under that key (F11).
        let named = public
            .erasure(&record.tenant)
            .is_some_and(|e| e.key_id == key_id);
        out.push(LogEntry {
            verified: named && public.verify_erasure(&record.tenant, &message, &signature),
            tenant: record.tenant,
            at: record.at,
            epoch: record.epoch,
            store: hex(&record.store),
            head: hex(&record.head),
            key_id,
        });
    }
    Ok(out)
}

/// What an export wrote.
#[derive(Debug, Clone)]
pub struct Exported {
    pub path: PathBuf,
    pub plaintext: bool,
    /// Live memories verified before the export.
    pub verified: u32,
    pub bytes: u64,
}

/// Export the store of `tenant` to the new file `out`. The store is verified first; one that
/// does not verify is refused and nothing is written. Plaintext only when `plaintext` is set.
pub fn export_tenant(
    data_root: &Path,
    tenant: &str,
    dim: usize,
    keys: &KeyLocation,
    signer: &mut dyn RecordSigner,
    out: &Path,
    plaintext: bool,
) -> Result<Exported> {
    check_tenant(tenant)?;
    if signer.erasure(tenant)?.is_some() {
        return Err(Error::Invalid(format!(
            "tenant {tenant} was erased: there is nothing to export"
        )));
    }
    if !has_store(data_root, tenant)? {
        return Err(Error::Invalid(format!(
            "no store of tenant {tenant} here: nothing to export"
        )));
    }
    if fs::symlink_metadata(out).is_ok() {
        return Err(Error::Invalid(format!(
            "{} exists: an export is never written over",
            out.display()
        )));
    }
    let mut shard = SignedShard::open(data_root, tenant, dim, keys.clone(), signer)?;
    let report = shard.verify_all()?;
    if !report.ok() {
        return Err(Error::StoreTampered(format!(
            "the store does not verify, nothing was exported: {} failing record(s), {} unsigned, \
             store error: {}, rollback: {:?}, legacy: {}",
            report.failures.len(),
            report.unsigned.len(),
            report.store_error.as_deref().unwrap_or("none"),
            report.rollback,
            report.legacy
        )));
    }
    shard.flush()?;
    let verified = report.verified;
    let store = shard.erasure_position().0;
    if plaintext {
        let mut rows = Vec::new();
        for slot in 0..shard.slot_count() {
            match shard.get(slot) {
                Ok(hit) => {
                    let links: Vec<u32> = hit
                        .adjacency
                        .iter()
                        .copied()
                        .filter(|&s| s != SENTINEL_U32)
                        .collect();
                    rows.push(json!({
                        "slot": slot,
                        "text": hit.text,
                        "createdAt": hit.created_at,
                        "validFrom": hit.valid_from,
                        "entityBitmap": hit.entity_bitmap,
                        "links": links,
                    }));
                }
                Err(MsegError::TombstonedSlot(_)) => {}
                Err(e) => return Err(e.into()),
            }
        }
        let header = json!({
            "icarusExport": 1,
            "tenant": tenant,
            "store": hex(&store),
            "plaintext": true,
            "memories": rows.len(),
            "contents": "text, times, entity bits and links of each live memory; vectors are not exported",
        });
        write_plaintext(out, &header, &rows)?;
    } else {
        let key = signer.data_key(tenant, false)?;
        let folder = data_root.join(tenant);
        drop(shard);
        backup::export(
            &folder,
            tenant,
            &key,
            &|name| ["shard.lock", backup::DIR].contains(&name),
            out,
        )?;
    }
    let bytes = fs::metadata(out)?.len();
    Ok(Exported {
        path: out.to_path_buf(),
        plaintext,
        verified,
        bytes,
    })
}

/// Write the plaintext export: a header line, then one JSON line per memory. The file is new,
/// private (mode 0600) and appears under its name only when it is complete.
fn write_plaintext(out: &Path, header: &Value, rows: &[Value]) -> Result<()> {
    let mut part_name = out.as_os_str().to_owned();
    part_name.push(".part");
    let part = PathBuf::from(part_name);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = (|| -> Result<()> {
        let mut file = options.open(&part)?;
        writeln!(file, "{header}")?;
        for row in rows {
            writeln!(file, "{row}")?;
        }
        file.sync_all()?;
        drop(file);
        fs::rename(&part, out)?;
        if let Some(parent) = out.parent().filter(|p| !p.as_os_str().is_empty()) {
            files::sync_dir(parent)?;
        }
        Ok(())
    })();
    if written.is_err() {
        let _ = fs::remove_file(&part);
    }
    written
}

#[cfg(test)]
mod f11_tests;

#[cfg(test)]
mod fuzz_erase_record {
    //! Seeded mutation fuzzing of the erasure record decoder (F11). A record is mutated as bytes;
    //! a refusal is an ordinary answer, a panic or a hang is a failure. Whatever decodes must
    //! encode back to the same bytes, so the record kept is the one on disk.
    //! `ICARUS_FUZZ_ITERATIONS=n` multiplies the count.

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

    fn mutate(rng: &mut Rng, base: &[u8]) -> Vec<u8> {
        let mut out = base.to_vec();
        for _ in 0..1 + rng.below(4) {
            let at = rng.below(out.len().max(1));
            match rng.below(8) {
                0 if !out.is_empty() => out[at] ^= 1 << rng.below(8),
                1 if !out.is_empty() => out[at] = rng.next() as u8,
                2 if !out.is_empty() => {
                    // A length prefix is four bytes: set one to a claimed size.
                    let claim = [0u32, 1, 0xff, 0x7fff_ffff, u32::MAX][rng.below(5)];
                    for (n, slot) in out.iter_mut().skip(at).take(4).enumerate() {
                        *slot = claim.to_le_bytes()[n];
                    }
                }
                3 => out.truncate(at),
                4 => out.extend((0..1 + rng.below(32)).map(|_| rng.next() as u8)),
                5 if !out.is_empty() => {
                    let len = 1 + rng.below(out.len() - at);
                    out.drain(at..at + len);
                }
                6 if !out.is_empty() => {
                    let len = 1 + rng.below(out.len() - at);
                    let copy = out[at..at + len].to_vec();
                    out.splice(at..at, copy);
                }
                _ => {}
            }
        }
        out
    }

    #[test]
    fn fuzz_erasure_record_decode() {
        let pristine = encode(&Record {
            tenant: "acme-corp".into(),
            store: [7; 16],
            epoch: 42,
            head: [9; 48],
            at: 1_800_000_000,
        });
        assert!(decode(&pristine).is_some(), "the pristine record decodes");
        let mut rng = Rng(0xE7A5E);
        let count = 2_000
            * std::env::var("ICARUS_FUZZ_ITERATIONS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(1);
        let mut accepted = 0;
        for i in 0..count {
            let input = if i == 0 {
                pristine.clone()
            } else {
                mutate(&mut rng, &pristine)
            };
            let started = Instant::now();
            let outcome = catch_unwind(AssertUnwindSafe(|| decode(&input).map(|r| encode(&r))));
            let took = started.elapsed();
            let fail = |what: &str| -> ! {
                let saved = std::env::temp_dir().join(format!("icarus-fuzz-erase-{i}.bin"));
                let _ = std::fs::write(&saved, &input);
                panic!(
                    "erasure record {what} at iteration {i}, input saved to {}",
                    saved.display()
                )
            };
            if outcome.is_err() {
                fail("panic");
            }
            if took > Duration::from_secs(2) {
                fail("hang");
            }
            if let Ok(Some(encoded)) = outcome {
                accepted += 1;
                if encoded != input {
                    fail("wrong acceptance (it decodes to other bytes)");
                }
            }
        }
        eprintln!(
            "[fuzz] erasure record: {count} iterations, {accepted} accepted, no panic, no hang"
        );
    }
}
