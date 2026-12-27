//! The audit log: one signed, hash-chained entry per committed transaction.
//!
//! An entry names every record version the transaction wrote, by the hash of the bytes that
//! record's signature covers, and the hash of the entry before it. So the hash of the last
//! entry (the head) stands for every record and tombstone of the store: it is the store's
//! manifest. `audit.checkpoints` holds SLH-DSA signatures over a head now and then.
//!
//! Entries use the same encoding as records: the ASCII tag, then every field prefixed with its
//! length as 4 bytes, little-endian. There is one encoding of an entry, and no memory text,
//! file name or personal data in it.

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use icarus_crypto::sig::Algorithm;

use crate::error::{Error, Result};
use crate::files::{self, Cursor, Next};
use crate::message::{sha384, Hash};

pub const TAG: &[u8] = b"icarus.audit.v1";
pub const CHECKPOINT_TAG: &[u8] = b"icarus.audit.checkpoint.v1";
const GENESIS: &[u8] = b"icarus.audit.genesis";
/// The bytes of one changed record inside an entry: slot, id, generation, kind, hash.
const TOUCHED_LEN: usize = 4 + 16 + 8 + 1 + 48;

/// What a transaction did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Insert = 1,
    Update = 2,
    Rewrite = 3,
    Link = 4,
    Delete = 5,
    /// Someone accepted the store as it is although an anchor had seen a later state.
    AnchorReset = 6,
    /// Records of a 0.1.x store whose old signature verified, signed again.
    Migrate = 7,
    /// Records somebody took over although nothing proves who wrote them.
    Adopt = 8,
}

impl Op {
    pub fn name(self) -> &'static str {
        match self {
            Self::Insert => "insert",
            Self::Update => "update",
            Self::Rewrite => "rewrite",
            Self::Link => "link",
            Self::Delete => "delete",
            Self::AnchorReset => "anchor-reset",
            Self::Migrate => "migrate",
            Self::Adopt => "adopt",
        }
    }

    fn from_byte(byte: u8) -> Option<Self> {
        [
            Self::Insert,
            Self::Update,
            Self::Rewrite,
            Self::Link,
            Self::Delete,
            Self::AnchorReset,
            Self::Migrate,
            Self::Adopt,
        ]
        .into_iter()
        .find(|&op| op as u8 == byte)
    }
}

/// Who asked for a write. A short fixed list, so that nothing personal gets into the log.
pub const SOURCES: [&str; 8] = [
    "api",
    "cli",
    "daemon",
    "mcp",
    "migration",
    "node",
    "python",
    "tui",
];

/// One record version a transaction wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Touched {
    pub slot: u32,
    pub id: [u8; 16],
    pub generation: u64,
    pub deleted: bool,
    /// SHA-384 of the bytes the record's signature covers.
    pub hash: Hash,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditEntry {
    pub tenant: String,
    pub store: [u8; 16],
    /// The epoch of the transaction: 1 for the first, then one more each time.
    pub seq: u64,
    /// The head before this entry.
    pub prev: Hash,
    /// Nanoseconds since 1970, by the clock of the writer.
    pub at: i64,
    pub op: Op,
    pub source: String,
    /// The key this entry is signed with.
    pub alg: Algorithm,
    pub key_id: String,
    pub changes: Vec<Touched>,
}

/// The head of a log with no entry yet.
pub fn genesis(store: &[u8; 16], tenant: &str) -> Hash {
    let mut bytes = GENESIS.to_vec();
    files::push_bytes(&mut bytes, store);
    files::push_bytes(&mut bytes, tenant.as_bytes());
    sha384(&bytes)
}

fn field<'a>(c: &mut Cursor<'a>) -> Option<&'a [u8]> {
    c.bytes()
}

impl AuditEntry {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = TAG.to_vec();
        files::push_bytes(&mut out, self.tenant.as_bytes());
        files::push_bytes(&mut out, &self.store);
        files::push_bytes(&mut out, &self.seq.to_le_bytes());
        files::push_bytes(&mut out, &self.prev);
        files::push_bytes(&mut out, &self.at.to_le_bytes());
        files::push_bytes(&mut out, &[self.op as u8]);
        files::push_bytes(&mut out, self.source.as_bytes());
        files::push_bytes(&mut out, self.alg.name().as_bytes());
        files::push_bytes(&mut out, self.key_id.as_bytes());
        let mut changes = Vec::with_capacity(self.changes.len() * TOUCHED_LEN);
        for t in &self.changes {
            changes.extend_from_slice(&t.slot.to_le_bytes());
            changes.extend_from_slice(&t.id);
            changes.extend_from_slice(&t.generation.to_le_bytes());
            changes.push(if t.deleted { 2 } else { 1 });
            changes.extend_from_slice(&t.hash);
        }
        files::push_bytes(&mut out, &changes);
        out
    }

    /// `None` for anything that is not exactly what [`AuditEntry::encode`] writes.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let mut c = Cursor(bytes.strip_prefix(TAG)?);
        let tenant = String::from_utf8(field(&mut c)?.to_vec()).ok()?;
        let store = field(&mut c)?.try_into().ok()?;
        let seq = u64::from_le_bytes(field(&mut c)?.try_into().ok()?);
        let prev = field(&mut c)?.try_into().ok()?;
        let at = i64::from_le_bytes(field(&mut c)?.try_into().ok()?);
        let [op] = field(&mut c)?.try_into().ok()?;
        let source = String::from_utf8(field(&mut c)?.to_vec()).ok()?;
        let alg = Algorithm::parse_record(std::str::from_utf8(field(&mut c)?).ok()?)?;
        let key_id = String::from_utf8(field(&mut c)?.to_vec()).ok()?;
        let changes = field(&mut c)?;
        let (chunks, rest) = changes.as_chunks::<TOUCHED_LEN>();
        if !rest.is_empty() || !SOURCES.contains(&source.as_str()) {
            return None;
        }
        let changes = chunks
            .iter()
            .map(|chunk| {
                let mut c = Cursor(chunk);
                Some(Touched {
                    slot: c.u32()?,
                    id: c.take(16)?.try_into().ok()?,
                    generation: c.u64()?,
                    deleted: match c.take(1)? {
                        [1] => false,
                        [2] => true,
                        _ => return None,
                    },
                    hash: c.take(48)?.try_into().ok()?,
                })
            })
            .collect::<Option<Vec<_>>>()?;
        let entry = Self {
            tenant,
            store,
            seq,
            prev,
            at,
            op: Op::from_byte(op)?,
            source,
            alg,
            key_id,
            changes,
        };
        (entry.encode() == bytes).then_some(entry)
    }

    pub fn head(bytes: &[u8]) -> Hash {
        sha384(bytes)
    }
}

/// What an SLH-DSA checkpoint signature covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkpoint {
    pub tenant: String,
    pub store: [u8; 16],
    pub seq: u64,
    pub head: Hash,
    pub at: i64,
}

impl Checkpoint {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = CHECKPOINT_TAG.to_vec();
        files::push_bytes(&mut out, self.tenant.as_bytes());
        files::push_bytes(&mut out, &self.store);
        files::push_bytes(&mut out, &self.seq.to_le_bytes());
        files::push_bytes(&mut out, &self.head);
        files::push_bytes(&mut out, &self.at.to_le_bytes());
        out
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let mut c = Cursor(bytes.strip_prefix(CHECKPOINT_TAG)?);
        let checkpoint = Self {
            tenant: String::from_utf8(field(&mut c)?.to_vec()).ok()?,
            store: field(&mut c)?.try_into().ok()?,
            seq: u64::from_le_bytes(field(&mut c)?.try_into().ok()?),
            head: field(&mut c)?.try_into().ok()?,
            at: i64::from_le_bytes(field(&mut c)?.try_into().ok()?),
        };
        (checkpoint.encode() == bytes).then_some(checkpoint)
    }
}

/// A checkpoint as stored: the signed bytes, the key and the signature.
pub struct SignedCheckpoint {
    pub message: Vec<u8>,
    pub checkpoint: Checkpoint,
    pub key_id: String,
    pub signature: Vec<u8>,
}

/// The frame of one checkpoint.
pub fn checkpoint_frame(message: &[u8], key_id: &str, signature: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    files::push_bytes(&mut body, message);
    files::push_bytes(&mut body, key_id.as_bytes());
    files::push_bytes(&mut body, signature);
    files::frame(&body)
}

/// Every checkpoint in the file, and how many bytes they take. The file is written whole and
/// renamed into place, so anything in it that does not read is tampering, the last frame too.
pub fn read_checkpoints(bytes: &[u8]) -> Result<(Vec<SignedCheckpoint>, usize)> {
    let altered = || Error::StoreTampered("the audit checkpoints were altered".into());
    let (_, _, header) =
        files::read_log_header(files::CHECKPOINT_MAGIC, bytes).ok_or_else(altered)?;
    let mut out = Vec::new();
    let mut at = header;
    loop {
        let (body, used) = match files::next(&bytes[at..]) {
            Next::Frame(body, used) => (body, used),
            Next::End => return Ok((out, at)),
            Next::Torn | Next::Corrupt => return Err(altered()),
        };
        let mut c = Cursor(body);
        let message = c.bytes().ok_or_else(altered)?.to_vec();
        let key_id = c.bytes().ok_or_else(altered)?.to_vec();
        let signature = c.bytes().ok_or_else(altered)?.to_vec();
        if !c.is_empty() {
            return Err(altered());
        }
        out.push(SignedCheckpoint {
            checkpoint: Checkpoint::decode(&message).ok_or_else(altered)?,
            message,
            key_id: String::from_utf8(key_id).map_err(|_| altered())?,
            signature,
        });
        at += used;
    }
}

/// The frame of one audit entry.
pub fn entry_frame(entry: &[u8], signature: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(entry.len() + signature.len() + 8);
    files::push_bytes(&mut body, entry);
    files::push_bytes(&mut body, signature);
    files::frame(&body)
}

/// Read the frames between two offsets of the log, one at a time (the log can be large).
/// Every byte of the range must belong to a whole, unaltered entry.
pub fn walk(
    path: &Path,
    from: u64,
    to: u64,
    mut each: impl FnMut(&[u8], &[u8]) -> Result<()>,
) -> Result<()> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(from))?;
    let mut reader = BufReader::new(file);
    let mut at = from;
    let mut frame = Vec::new();
    while at < to {
        let altered = || Error::StoreTampered(format!("the audit log was altered at byte {at}"));
        let mut head = [0; 8];
        reader.read_exact(&mut head).map_err(|_| altered())?;
        let len = u64::from(u32::from_le_bytes([head[0], head[1], head[2], head[3]]));
        let whole = 8 + len + files::CHECK as u64;
        if whole > to - at || len > files::FRAME_MAX as u64 {
            return Err(altered());
        }
        frame.clear();
        frame.extend_from_slice(&head);
        frame.resize(whole as usize, 0);
        reader.read_exact(&mut frame[8..]).map_err(|_| altered())?;
        let Next::Frame(body, _) = files::next(&frame) else {
            return Err(altered());
        };
        let mut c = Cursor(body);
        let (entry, signature) = c
            .bytes()
            .zip(c.bytes())
            .filter(|_| c.is_empty())
            .ok_or_else(altered)?;
        each(entry, signature)?;
        at += whole;
    }
    Ok(())
}
