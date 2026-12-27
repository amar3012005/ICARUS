//! The files beside a segment.
//!
//! * `shard.ledger`: the store's id and tenant, then one signed entry per record version.
//! * `shard.wal`: what has been committed since the last checkpoint, with the content, so a
//!   write interrupted anywhere can be finished.
//! * `audit.log`: one signed, hash-chained entry per transaction, never rewritten.
//! * `audit.checkpoints`: SLH-DSA signatures over the head of that chain.
//!
//! All are sequences of frames: `len | !len | body | SHA-384(len || body)[..8]`.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

use mseg::SlotImage;

use crate::message::sha384;

pub const LEDGER: &str = "shard.ledger";
pub const LEDGER_NEW: &str = "shard.ledger.new";
pub const WAL: &str = "shard.wal";
pub const WAL_TMP: &str = "shard.wal.tmp";
pub const AUDIT: &str = "audit.log";
pub const AUDIT_NEW: &str = "audit.log.new";
pub const CHECKPOINTS: &str = "audit.checkpoints";
pub const CHECKPOINTS_NEW: &str = "audit.checkpoints.new";

const LEDGER_MAGIC: &[u8; 8] = b"ICLEDGR2";
const WAL_MAGIC: &[u8; 8] = b"ICWAL003";
/// The write log of an encrypted store: everything after the epoch of a frame is sealed.
const WAL_SEALED_MAGIC: &[u8; 8] = b"ICWAL004";
pub const AUDIT_MAGIC: &[u8; 8] = b"ICAUDIT1";
pub const CHECKPOINT_MAGIC: &[u8; 8] = b"ICACKPT1";
const VERSION: u16 = 1;
pub const CHECK: usize = 8;
/// No frame is larger than this; a longer length is damage, not data.
pub const FRAME_MAX: usize = 64 * 1024 * 1024;
pub const WAL_HEADER_LEN: usize = 8 + 2 + 2 + 8 + 8 + 8 + CHECK;

fn check(bytes: &[u8]) -> [u8; CHECK] {
    let mut out = [0; CHECK];
    out.copy_from_slice(&sha384(bytes)[..CHECK]);
    out
}

pub fn frame(body: &[u8]) -> Vec<u8> {
    let len = body.len() as u32;
    let mut summed = len.to_le_bytes().to_vec();
    summed.extend_from_slice(body);
    let mut out = Vec::with_capacity(body.len() + 8 + CHECK);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&(!len).to_le_bytes());
    out.extend_from_slice(body);
    out.extend_from_slice(&check(&summed));
    out
}

#[derive(Debug, PartialEq, Eq)]
pub enum Next<'a> {
    Frame(&'a [u8], usize),
    End,
    /// The last write never finished.
    Torn,
    /// Bytes that were once complete have changed.
    Corrupt,
}

/// The frame at the start of `bytes`; the second value is how many bytes it takes.
pub fn next(bytes: &[u8]) -> Next<'_> {
    if bytes.is_empty() {
        return Next::End;
    }
    let zeros = |b: &[u8]| b.iter().all(|&x| x == 0);
    if bytes.len() < 8 {
        return Next::Torn;
    }
    let len = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let inverse = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if inverse != !len || len as usize > FRAME_MAX {
        return if zeros(bytes) {
            Next::Torn
        } else {
            Next::Corrupt
        };
    }
    let body_end = 8 + len as usize;
    let end = body_end + CHECK;
    if bytes.len() < end {
        return Next::Torn;
    }
    let mut summed = len.to_le_bytes().to_vec();
    summed.extend_from_slice(&bytes[8..body_end]);
    if check(&summed) != bytes[body_end..end] {
        return if zeros(&bytes[end..]) {
            Next::Torn
        } else {
            Next::Corrupt
        };
    }
    Next::Frame(&bytes[8..body_end], end)
}

/// Reads the pieces of a frame body. Every length is checked against what is there.
pub struct Cursor<'a>(pub &'a [u8]);

impl<'a> Cursor<'a> {
    pub fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(n)?;
        self.0 = tail;
        Some(head)
    }
    pub fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.take(2)?.try_into().ok()?))
    }
    pub fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    pub fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    pub fn bytes(&mut self) -> Option<&'a [u8]> {
        let n = self.u32()? as usize;
        self.take(n)
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

pub fn push_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
}

/// The content of a version, as the write log carries it. A tombstone carries none.
pub fn push_content(out: &mut Vec<u8>, image: &SlotImage) {
    push_bytes(out, &image.text);
    out.extend_from_slice(&(image.vector.len() as u32).to_le_bytes());
    for x in &image.vector {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out.extend_from_slice(&(image.edges.len() as u32).to_le_bytes());
    for &(target, kind, weight) in &image.edges {
        out.extend_from_slice(&target.to_le_bytes());
        out.extend_from_slice(&[kind, weight]);
    }
}

pub type Content = (Vec<u8>, Vec<f32>, Vec<(u32, u8, u8)>);

pub fn read_content(c: &mut Cursor<'_>) -> Option<Content> {
    let text = c.bytes()?.to_vec();
    let n = c.u32()? as usize;
    let vector = c
        .take(n.checked_mul(4)?)?
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&b| f32::from_le_bytes(b))
        .collect();
    let n = c.u32()? as usize;
    let edges = c
        .take(n.checked_mul(6)?)?
        .as_chunks::<6>()
        .0
        .iter()
        .map(|b| (u32::from_le_bytes([b[0], b[1], b[2], b[3]]), b[4], b[5]))
        .collect();
    Some((text, vector, edges))
}

pub fn ledger_header(store: &[u8; 16], tenant: &str) -> Vec<u8> {
    log_header(LEDGER_MAGIC, store, tenant)
}

/// The header of a file of one store: what it is, the store's id and its tenant.
pub fn log_header(magic: &[u8; 8], store: &[u8; 16], tenant: &str) -> Vec<u8> {
    let mut out = magic.to_vec();
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&(tenant.len() as u16).to_le_bytes());
    out.extend_from_slice(store);
    out.extend_from_slice(tenant.as_bytes());
    let sum = check(&out);
    out.extend_from_slice(&sum);
    out
}

/// `(store id, tenant, header length)`.
pub fn read_ledger_header(bytes: &[u8]) -> Option<([u8; 16], String, usize)> {
    read_log_header(LEDGER_MAGIC, bytes)
}

/// `(store id, tenant, header length)` of a file written with [`log_header`].
pub fn read_log_header(magic: &[u8; 8], bytes: &[u8]) -> Option<([u8; 16], String, usize)> {
    let mut c = Cursor(bytes);
    if c.take(8)? != magic || c.u16()? != VERSION {
        return None;
    }
    let tenant_len = c.u16()? as usize;
    let store: [u8; 16] = c.take(16)?.try_into().ok()?;
    let tenant = String::from_utf8(c.take(tenant_len)?.to_vec()).ok()?;
    let body = bytes.len() - c.0.len();
    if c.take(CHECK)? != check(&bytes[..body]) {
        return None;
    }
    Some((store, tenant, body + CHECK))
}

/// How far each log had got at the last checkpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Checkpointed {
    pub ledger_len: u64,
    pub audit_len: u64,
    pub epoch: u64,
}

fn wal_magic(sealed: bool) -> &'static [u8; 8] {
    if sealed {
        WAL_SEALED_MAGIC
    } else {
        WAL_MAGIC
    }
}

pub fn wal_header(at: Checkpointed, sealed: bool) -> Vec<u8> {
    let mut out = wal_magic(sealed).to_vec();
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&at.ledger_len.to_le_bytes());
    out.extend_from_slice(&at.audit_len.to_le_bytes());
    out.extend_from_slice(&at.epoch.to_le_bytes());
    let sum = check(&out);
    out.extend_from_slice(&sum);
    out
}

/// `None` also for the log of the other kind of store: an encrypted one is never read as plain.
pub fn read_wal_header(bytes: &[u8], sealed: bool) -> Option<Checkpointed> {
    let mut c = Cursor(bytes);
    if c.take(8)? != wal_magic(sealed) || c.u16()? != VERSION {
        return None;
    }
    c.u16()?;
    let at = Checkpointed {
        ledger_len: c.u64()?,
        audit_len: c.u64()?,
        epoch: c.u64()?,
    };
    let body = bytes.len() - c.0.len();
    (c.take(CHECK)? == check(&bytes[..body])).then_some(at)
}

/// Readable by the owner only: the write log holds record content.
fn private(options: &mut OpenOptions) -> &mut OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

/// Write a whole file and make it durable. The caller renames it into place.
pub fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file =
        private(OpenOptions::new().write(true).create(true).truncate(true)).open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

pub fn open_append(path: &Path) -> io::Result<File> {
    private(OpenOptions::new().read(true).append(true)).open(path)
}

/// Make a rename in `dir` durable.
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

pub fn replace(dir: &Path, from: &str, to: &str) -> io::Result<()> {
    std::fs::rename(dir.join(from), dir.join(to))?;
    sync_dir(dir)
}

/// The bytes from `from` to the end of the file.
pub fn read_from(path: &Path, from: u64) -> io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(from))?;
    let mut out = Vec::new();
    file.read_to_end(&mut out)?;
    Ok(out)
}

pub fn read_all(path: &Path) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    File::open(path)?.read_to_end(&mut out)?;
    Ok(out)
}
