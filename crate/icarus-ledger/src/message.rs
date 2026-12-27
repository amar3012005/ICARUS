//! The bytes a record signature covers (SPEC, "Record identity and signature v2").
//!
//! The ASCII tag `icarus.record.v2`, then every field prefixed with its length as 4 bytes,
//! little-endian. Numbers are little-endian at a fixed width. There is exactly one encoding of
//! a record: [`Record::decode`] refuses anything else.

use icarus_crypto::seal;
use icarus_crypto::sig::Algorithm;
use mseg::SlotImage;
use sha2::{Digest, Sha384};
use zeroize::Zeroizing;

pub const TAG: &[u8] = b"icarus.record.v2";

const KIND_RECORD: u8 = 1;
const KIND_TOMBSTONE: u8 = 2;
const STATE_SUPERSEDED: u8 = 1;
const STATE_ADOPTED: u8 = 2;
const STATE_KEYED: u8 = 4;

pub type Hash = [u8; 48];

/// Everything one signature covers: one version of one record in one slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub tenant: String,
    pub store: [u8; 16],
    pub id: [u8; 16],
    pub generation: u64,
    pub layer: u8,
    pub created_at: i64,
    pub valid_from: i64,
    pub text_hash: Hash,
    pub vector_hash: Hash,
    pub edges_hash: Hash,
    pub epoch: u64,
    pub alg: Algorithm,
    pub key_id: String,
    pub deleted: bool,
    pub slot: u32,
    pub superseded: bool,
    pub entity_bitmap: u64,
    /// Taken over from a 0.1.x store without proof of who wrote it. Stays with every later
    /// version of the record.
    pub adopted: bool,
    /// The content hashes are keyed with a secret of the store, so that the ledger of an
    /// encrypted store does not let anyone confirm a guess of what a record says.
    pub keyed: bool,
}

pub fn sha384(bytes: &[u8]) -> Hash {
    Sha384::digest(bytes).into()
}

pub fn text_hash(text: &[u8]) -> Hash {
    sha384(text)
}

pub fn vector_hash(vector: &[f32]) -> Hash {
    let mut h = Sha384::new();
    for x in vector {
        h.update(x.to_le_bytes());
    }
    h.finalize().into()
}

pub fn edges_hash(edges: &[(u32, u8, u8)]) -> Hash {
    let mut h = Sha384::new();
    h.update((edges.len() as u32).to_le_bytes());
    for &(target, kind, weight) in edges {
        h.update(target.to_le_bytes());
        h.update([kind, weight]);
    }
    h.finalize().into()
}

/// The hashes of text, vector and edges that a record signs.
///
/// Without a key they are plain SHA-384, as a plain store has them. With the key of an
/// encrypted store each is HMAC-SHA-384 over what it is, the record, its generation and the
/// content.
pub fn content_hashes(
    key: Option<&[u8; 32]>,
    id: &[u8; 16],
    generation: u64,
    text: &[u8],
    vector: &[f32],
    edges: &[(u32, u8, u8)],
) -> [Hash; 3] {
    let Some(key) = key else {
        return [text_hash(text), vector_hash(vector), edges_hash(edges)];
    };
    let generation = generation.to_le_bytes();
    let commit = |what: &[u8], data: &[u8]| seal::commit(key, &[what, id, &generation, data]);
    // Copies of the content, sized once and wiped.
    let mut floats = Zeroizing::new(Vec::with_capacity(vector.len() * 4));
    for x in vector {
        floats.extend_from_slice(&x.to_le_bytes());
    }
    let mut links = Zeroizing::new(Vec::with_capacity(4 + edges.len() * 6));
    links.extend_from_slice(&(edges.len() as u32).to_le_bytes());
    for &(target, kind, weight) in edges {
        links.extend_from_slice(&target.to_le_bytes());
        links.extend_from_slice(&[kind, weight]);
    }
    [
        commit(b"text", text),
        commit(b"vector", &floats),
        commit(b"edges", &links),
    ]
}

impl Record {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(400 + self.tenant.len());
        out.extend_from_slice(TAG);
        let mut field = |bytes: &[u8]| {
            out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            out.extend_from_slice(bytes);
        };
        field(self.tenant.as_bytes());
        field(&self.store);
        field(&self.id);
        field(&self.generation.to_le_bytes());
        field(&[self.layer]);
        field(&self.created_at.to_le_bytes());
        field(&self.valid_from.to_le_bytes());
        field(&self.text_hash);
        field(&self.vector_hash);
        field(&self.edges_hash);
        field(&self.epoch.to_le_bytes());
        field(self.alg.name().as_bytes());
        field(self.key_id.as_bytes());
        field(&[if self.deleted {
            KIND_TOMBSTONE
        } else {
            KIND_RECORD
        }]);
        field(&self.slot.to_le_bytes());
        let state = (u8::from(self.superseded) * STATE_SUPERSEDED)
            | (u8::from(self.adopted) * STATE_ADOPTED)
            | (u8::from(self.keyed) * STATE_KEYED);
        field(&[state]);
        field(&self.entity_bitmap.to_le_bytes());
        out
    }

    /// `None` for anything that is not exactly what [`Record::encode`] writes.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let mut rest = bytes.strip_prefix(TAG)?;
        let mut field = || -> Option<&[u8]> {
            let (len, tail) = rest.split_at_checked(4)?;
            let len = u32::from_le_bytes(len.try_into().ok()?) as usize;
            let (value, tail) = tail.split_at_checked(len)?;
            rest = tail;
            Some(value)
        };
        let tenant = String::from_utf8(field()?.to_vec()).ok()?;
        let store = field()?.try_into().ok()?;
        let id = field()?.try_into().ok()?;
        let generation = u64::from_le_bytes(field()?.try_into().ok()?);
        let [layer] = field()?.try_into().ok()?;
        let created_at = i64::from_le_bytes(field()?.try_into().ok()?);
        let valid_from = i64::from_le_bytes(field()?.try_into().ok()?);
        let text_hash = field()?.try_into().ok()?;
        let vector_hash = field()?.try_into().ok()?;
        let edges_hash = field()?.try_into().ok()?;
        let epoch = u64::from_le_bytes(field()?.try_into().ok()?);
        let alg = Algorithm::parse_record(std::str::from_utf8(field()?).ok()?)?;
        let key_id = String::from_utf8(field()?.to_vec()).ok()?;
        let [kind] = field()?.try_into().ok()?;
        let slot = u32::from_le_bytes(field()?.try_into().ok()?);
        let [state] = field()?.try_into().ok()?;
        let entity_bitmap = u64::from_le_bytes(field()?.try_into().ok()?);
        let record = Self {
            tenant,
            store,
            id,
            generation,
            layer,
            created_at,
            valid_from,
            text_hash,
            vector_hash,
            edges_hash,
            epoch,
            alg,
            key_id,
            deleted: match kind {
                KIND_RECORD => false,
                KIND_TOMBSTONE => true,
                _ => return None,
            },
            slot,
            superseded: state & STATE_SUPERSEDED != 0,
            entity_bitmap,
            adopted: state & STATE_ADOPTED != 0,
            keyed: state & STATE_KEYED != 0,
        };
        // One record, one encoding: trailing bytes, an unknown state bit or an alias of the
        // algorithm name fail here.
        (record.encode() == bytes).then_some(record)
    }

    /// The first thing about `image` that is not what was signed. `hash_key` is that of the
    /// store the image comes from: none for a plain store.
    pub fn mismatch(&self, image: &SlotImage, hash_key: Option<&[u8; 32]>) -> Option<&'static str> {
        let [text, vector, edges] = content_hashes(
            hash_key,
            &self.id,
            self.generation,
            &image.text,
            &image.vector,
            &image.edges,
        );
        if self.keyed != hash_key.is_some() {
            Some("kind of content hashes")
        } else if self.deleted != image.deleted {
            Some("deletion state")
        } else if self.superseded != image.superseded {
            Some("superseded state")
        } else if self.layer != image.layer {
            Some("layer")
        } else if self.created_at != image.created_at {
            Some("creation time")
        } else if self.valid_from != image.valid_from {
            Some("valid-from time")
        } else if self.entity_bitmap != image.entity_bitmap {
            Some("entity bitmap")
        } else if self.text_hash != text {
            Some("text")
        } else if self.vector_hash != vector {
            Some("vector")
        } else if self.edges_hash != edges {
            Some("edges")
        } else {
            None
        }
    }
}
