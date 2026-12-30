//! `vault.json`, format `icarus.vault.v1`.
//!
//! `bundle` is the public half, stored as the exact string the root key signed, so a verifier
//! never has to rebuild or re-serialise anything: check the signature over those bytes, then
//! parse them. `secrets` holds only AEAD-wrapped keys.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::sig::Algorithm;

pub const FORMAT: &str = "icarus.vault.v1";

/// Domain-separation context strings, one per kind of signed message.
pub const CTX_BUNDLE: &[u8] = b"icarus.bundle.v1";
pub const CTX_TRANSITION: &[u8] = b"icarus.transition.v1";
pub const CTX_RECORD: &[u8] = b"icarus.record.v1";
pub const CTX_CHECKPOINT: &[u8] = b"icarus.checkpoint.v1";
pub const CTX_AUDIT: &[u8] = b"icarus.audit.v1";
/// Signs the erasure record of a tenant, made by the tenant's last signing key.
pub const CTX_ERASURE: &[u8] = b"icarus.erasure.v1";

#[derive(Clone, Serialize, Deserialize)]
pub struct VaultFile {
    pub format: String,
    pub bundle: String,
    pub bundle_signature: String,
    pub secrets: Secrets,
}

/// Where the key-encryption key comes from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Source {
    Passphrase {
        m_kib: u32,
        t: u32,
        p: u32,
        salt: String,
    },
    Keyfile {
        path: String,
    },
    Keychain {
        service: String,
        account: String,
    },
}

impl Source {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Passphrase { .. } => "passphrase",
            Self::Keyfile { .. } => "keyfile",
            Self::Keychain { .. } => "keychain",
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Wrapped {
    pub nonce: String,
    pub ct: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Secrets {
    pub root: Wrapped,
    /// Active signing keys by key id. A retired key's secret is dropped.
    pub keys: BTreeMap<String, Wrapped>,
    /// Data-encryption key per tenant.
    pub data_keys: BTreeMap<String, Wrapped>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Bundle {
    pub vault_id: String,
    /// Signed with the rest, so that the source and its parameters cannot be edited.
    pub source: Source,
    /// Rises by one on every change.
    pub generation: u64,
    pub root: PublicKey,
    pub checkpoint_keys: Vec<PublicKey>,
    pub tenants: BTreeMap<String, Tenant>,
    /// Public keys of ICARUS 0.1.x, kept so its signatures can still be checked.
    pub legacy: Legacy,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct PublicKey {
    pub key_id: String,
    pub alg: Algorithm,
    pub public: String,
    pub active: bool,
    pub created_at: u64,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Tenant {
    pub signing_keys: Vec<PublicKey>,
    pub transitions: Vec<Transition>,
    /// Set by erasure. The tenant's data key and signing secrets are gone from `secrets`;
    /// the public keys stay, so the erasure record and old records can still be verified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub erasure: Option<Erasure>,
}

/// The signed erasure record of a tenant: the message (no memory content), its signature and
/// the key that made it. Stored in the root-signed bundle, so it survives a crash.
#[derive(Clone, Serialize, Deserialize)]
pub struct Erasure {
    pub key_id: String,
    pub alg: Algorithm,
    /// Base64 of the signed message.
    pub message: String,
    /// Base64 of the signature over `message` under `CTX_ERASURE`.
    pub signature: String,
}

/// A rotation, signed by the key being retired.
#[derive(Clone, Serialize, Deserialize)]
pub struct Transition {
    pub old_key_id: String,
    pub new_key_id: String,
    pub at: u64,
    pub signature: String,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Legacy {
    pub record_public: Option<String>,
    pub audit_public: Option<String>,
}

/// Append `field` with its length, so that field boundaries cannot be moved.
pub fn put(out: &mut Vec<u8>, field: &[u8]) {
    let len = u32::try_from(field.len()).expect("field longer than 4 GiB");
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(field);
}

pub fn fields(parts: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for part in parts {
        put(&mut out, part);
    }
    out
}
