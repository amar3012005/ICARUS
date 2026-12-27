//! Sealing what a store holds: AES-256-GCM-SIV (RFC 8452) under keys derived with HKDF-SHA-384
//! from the tenant's data key.
//!
//! A sealed blob is `ICSEAL1\0`, the format (2 bytes), the algorithm (1), the key id (16), a
//! random salt (32), a random nonce (12), then the ciphertext and its tag. Every blob gets its
//! own key, derived from the store key and its salt, so no key ever encrypts two messages and
//! there is no byte limit to count towards. Everything before the ciphertext, the store, the
//! tenant and the caller's context (which file, which chunk, which generation) are
//! authenticated: a blob moved to another place, another store or another tenant does not open.

use aes_gcm_siv::{
    aead::{inout::InOutBuf, AeadInOut, KeyInit},
    Aes256GcmSiv, Nonce, Tag,
};
use hkdf::HkdfExtract;
use sha2::{Digest, Sha384};
use zeroize::{Zeroize, Zeroizing};

use crate::sig::random;
use crate::vault::wrap::{derive, Key};

const MAGIC: &[u8; 8] = b"ICSEAL1\0";
const FORMAT: u16 = 1;
/// AES-256-GCM-SIV with keys from HKDF-SHA-384.
const ALG: u8 = 1;
const KEY_ID_AT: usize = 11;
const SALT_AT: usize = KEY_ID_AT + 16;
const NONCE_AT: usize = SALT_AT + 32;
const HEADER: usize = NONCE_AT + 12;
const TAG_LEN: usize = 16;

/// How many bytes sealing adds.
pub const OVERHEAD: usize = HEADER + TAG_LEN;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SealError {
    /// Not a sealed blob, or one of a format or algorithm this build does not know.
    Unknown,
    /// Sealed under another key.
    WrongKey,
    /// Changed, cut, or taken from somewhere else.
    Altered,
    /// No randomness, or a plaintext too long to seal.
    Failed,
}

impl std::fmt::Display for SealError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unknown => "unknown encryption format or algorithm",
            Self::WrongKey => "encrypted with another key",
            Self::Altered => "the encrypted data was altered",
            Self::Failed => "could not encrypt",
        })
    }
}

impl std::error::Error for SealError {}

/// The key of one store of one tenant.
pub struct StoreKey {
    root: Key,
    id: [u8; 16],
    store: [u8; 16],
    tenant: String,
}

impl std::fmt::Debug for StoreKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreKey")
            .field("tenant", &self.tenant)
            .finish_non_exhaustive()
    }
}

/// Length-prefixed, so that no two lists of parts encode to the same bytes.
fn encode<'a>(parts: impl IntoIterator<Item = &'a [u8]>, out: &mut Vec<u8>) {
    for part in parts {
        out.extend_from_slice(&(part.len() as u64).to_le_bytes());
        out.extend_from_slice(part);
    }
}

impl StoreKey {
    pub fn new(data_key: &[u8], store: &[u8; 16], tenant: &str) -> Self {
        let mut info = Vec::new();
        encode([&b"icarus.store.v1"[..], tenant.as_bytes()], &mut info);
        let root = derive(data_key, store, &info);
        let named = derive(root.as_ref(), store, b"icarus.store.v1.key-id");
        let mut id = [0; 16];
        id.copy_from_slice(&named[..16]);
        Self {
            root,
            id,
            store: *store,
            tenant: tenant.to_string(),
        }
    }

    fn cipher(&self, salt: &[u8]) -> Aes256GcmSiv {
        let key = derive(self.root.as_ref(), salt, b"icarus.seal.v1");
        Aes256GcmSiv::new_from_slice(key.as_ref()).expect("32-byte key")
    }

    fn aad(&self, header: &[u8], context: &[&[u8]]) -> Vec<u8> {
        let mut aad = Vec::with_capacity(160);
        encode(
            [header, &self.store[..], self.tenant.as_bytes()]
                .into_iter()
                .chain(context.iter().copied()),
            &mut aad,
        );
        aad
    }

    /// Encrypt `plaintext` for the place that `context` names.
    pub fn seal(&self, context: &[&[u8]], plaintext: &[u8]) -> Result<Vec<u8>, SealError> {
        let fresh = random(32 + 12).map_err(|_| SealError::Failed)?;
        let (salt, nonce) = fresh.split_at(32);
        let mut out = Vec::with_capacity(plaintext.len() + OVERHEAD);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&FORMAT.to_le_bytes());
        out.push(ALG);
        out.extend_from_slice(&self.id);
        out.extend_from_slice(salt);
        out.extend_from_slice(nonce);
        let aad = self.aad(&out, context);
        out.extend_from_slice(plaintext);
        let nonce = Nonce::try_from(nonce).expect("12-byte nonce");
        let tag = self
            .cipher(salt)
            .encrypt_inout_detached(&nonce, &aad, InOutBuf::from(&mut out[HEADER..]))
            .map_err(|_| {
                out[HEADER..].zeroize();
                SealError::Failed
            })?;
        out.extend_from_slice(&tag);
        Ok(out)
    }

    /// Decrypt into `out`, which must be exactly as long as the plaintext: the plaintext is
    /// written there and nowhere else. On failure `out` is left zeroed.
    pub fn open_into(
        &self,
        context: &[&[u8]],
        sealed: &[u8],
        out: &mut [u8],
    ) -> Result<(), SealError> {
        out.zeroize();
        if sealed.len() < OVERHEAD
            || &sealed[..8] != MAGIC
            || sealed[8..10] != FORMAT.to_le_bytes()
            || sealed[10] != ALG
        {
            return Err(SealError::Unknown);
        }
        if sealed[KEY_ID_AT..SALT_AT] != self.id {
            return Err(SealError::WrongKey);
        }
        if sealed.len() - OVERHEAD != out.len() {
            return Err(SealError::Altered);
        }
        let aad = self.aad(&sealed[..HEADER], context);
        let nonce = Nonce::try_from(&sealed[NONCE_AT..HEADER]).expect("12-byte nonce");
        let tag = Tag::try_from(&sealed[sealed.len() - TAG_LEN..]).expect("16-byte tag");
        out.copy_from_slice(&sealed[HEADER..sealed.len() - TAG_LEN]);
        self.cipher(&sealed[SALT_AT..NONCE_AT])
            .decrypt_inout_detached(&nonce, &aad, InOutBuf::from(&mut *out), &tag)
            .map_err(|_| {
                out.zeroize();
                SealError::Altered
            })
    }

    /// Decrypt into a buffer that is wiped when dropped.
    pub fn open(&self, context: &[&[u8]], sealed: &[u8]) -> Result<Zeroizing<Vec<u8>>, SealError> {
        let mut out = Zeroizing::new(vec![0; sealed.len().saturating_sub(OVERHEAD)]);
        self.open_into(context, sealed, &mut out)?;
        Ok(out)
    }
}

/// HMAC-SHA-384 of `parts`: a commitment to content that says nothing about it, not even
/// whether two are equal or what it might be, to someone without `key`.
pub fn commit(key: &[u8], parts: &[&[u8]]) -> [u8; 48] {
    // HKDF-Extract is HMAC with the salt as its key.
    let mut mac = HkdfExtract::<Sha384>::new(Some(key));
    for part in parts {
        mac.input_ikm(part);
    }
    let (out, _) = mac.finalize();
    out.into()
}

/// SHA-384, for the hashes of sealed files that a manifest lists.
pub fn sha384(data: &[u8]) -> [u8; 48] {
    Sha384::digest(data).into()
}

/// A new random key or id.
pub fn random_bytes<const N: usize>() -> Result<Zeroizing<[u8; N]>, SealError> {
    let fresh = random(N).map_err(|_| SealError::Failed)?;
    let mut out = Zeroizing::new([0; N]);
    out.copy_from_slice(&fresh);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> StoreKey {
        StoreKey::new(&[7; 32], &[1; 16], "alpha")
    }

    #[test]
    fn what_is_sealed_opens_again() {
        for len in [0, 1, 31, 4096, 300_000] {
            let plain: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            let sealed = key().seal(&[b"txt", &[0]], &plain).unwrap();
            assert_eq!(sealed.len(), len + OVERHEAD);
            assert_eq!(*key().open(&[b"txt", &[0]], &sealed).unwrap(), plain);
        }
    }

    #[test]
    fn the_same_plaintext_is_never_sealed_to_the_same_bytes() {
        let plain = [42; 64];
        let a = key().seal(&[b"a"], &plain).unwrap();
        let b = key().seal(&[b"a"], &plain).unwrap();
        assert_ne!(a[SALT_AT..], b[SALT_AT..]);
        assert!(!a.windows(16).any(|w| w == &plain[..16]));
    }

    #[test]
    fn every_changed_byte_and_every_cut_is_rejected() {
        let sealed = key().seal(&[b"txt"], b"a memory worth keeping").unwrap();
        for at in 0..sealed.len() {
            let mut bad = sealed.clone();
            bad[at] ^= 1;
            assert!(key().open(&[b"txt"], &bad).is_err(), "byte {at}");
            assert!(key().open(&[b"txt"], &sealed[..at]).is_err(), "cut at {at}");
        }
        let mut longer = sealed.clone();
        longer.push(0);
        assert_eq!(key().open(&[b"txt"], &longer), Err(SealError::Altered));
    }

    #[test]
    fn a_blob_does_not_open_anywhere_else() {
        let sealed = key().seal(&[b"txt", &[1]], b"here").unwrap();
        for context in [&[&b"vec"[..], &[1]][..], &[b"txt", &[2]], &[b"txt"], &[]] {
            assert_eq!(key().open(context, &sealed), Err(SealError::Altered));
        }
        for other in [
            StoreKey::new(&[8; 32], &[1; 16], "alpha"),
            StoreKey::new(&[7; 32], &[2; 16], "alpha"),
            StoreKey::new(&[7; 32], &[1; 16], "beta"),
        ] {
            assert_eq!(
                other.open(&[b"txt", &[1]], &sealed),
                Err(SealError::WrongKey)
            );
        }
    }

    #[test]
    fn a_format_or_algorithm_of_the_future_is_refused() {
        let sealed = key().seal(&[], b"x").unwrap();
        for at in [0, 8, 10] {
            let mut bad = sealed.clone();
            bad[at] = bad[at].wrapping_add(1);
            assert_eq!(key().open(&[], &bad), Err(SealError::Unknown));
        }
    }

    #[test]
    fn a_failed_open_leaves_nothing_behind() {
        let sealed = key().seal(&[b"a"], &[9; 32]).unwrap();
        let mut out = [1; 32];
        assert!(key().open_into(&[b"b"], &sealed, &mut out).is_err());
        assert_eq!(out, [0; 32]);
    }

    /// RFC 4231, test case 2.
    #[test]
    fn commit_is_hmac_sha384() {
        let mac = commit(b"Jefe", &[b"what do ya want ", b"for nothing?"]);
        let hex: String = mac.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "af45d2e376484031617f78d2b58a6b1b9c7ef464f5a01b47\
             e42ec3736322445e8e2240ca5e69e2c78b3239ecfab21649"
        );
    }
}
