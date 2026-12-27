//! Wrapping secrets under the key-encryption key: AES-256-GCM-SIV (RFC 8452) under a subkey
//! derived with HKDF-SHA-384, with the purpose and owner of each secret as associated data.

use aes_gcm_siv::{
    aead::{Aead, KeyInit, Payload},
    Aes256GcmSiv, Nonce,
};
use hkdf::Hkdf;
use sha2::Sha384;
use zeroize::Zeroizing;

use super::error::{Error, Result};
use super::format::{fields, Wrapped, FORMAT};
use super::{b64, unb64};
use crate::sig::random;

pub type Key = Zeroizing<[u8; 32]>;

pub fn derive(ikm: &[u8], salt: &[u8], info: &[u8]) -> Key {
    let mut out = Zeroizing::new([0u8; 32]);
    Hkdf::<Sha384>::new(Some(salt), ikm)
        .expand(info, out.as_mut())
        .expect("32 bytes is a valid HKDF output length");
    out
}

/// What a wrapped secret is: it can only be unwrapped as the same thing.
pub struct Label<'a> {
    pub vault_id: &'a str,
    pub purpose: &'a str,
    pub owner: &'a str,
}

impl Label<'_> {
    fn aad(&self) -> Vec<u8> {
        fields(&[
            FORMAT.as_bytes(),
            self.vault_id.as_bytes(),
            self.purpose.as_bytes(),
            self.owner.as_bytes(),
        ])
    }
}

fn cipher(kek: &Key, vault_id: &str) -> Aes256GcmSiv {
    let key = derive(kek.as_ref(), vault_id.as_bytes(), b"icarus.wrap.v1");
    Aes256GcmSiv::new_from_slice(key.as_ref()).expect("32-byte key")
}

pub fn wrap(kek: &Key, label: &Label, secret: &[u8]) -> Result<Wrapped> {
    let nonce_bytes = random(12)?;
    let nonce = Nonce::try_from(nonce_bytes.as_slice()).expect("12-byte nonce");
    let ct = cipher(kek, label.vault_id)
        .encrypt(
            &nonce,
            Payload {
                msg: secret,
                aad: &label.aad(),
            },
        )
        .map_err(|_| Error::Invalid("could not wrap a key".into()))?;
    Ok(Wrapped {
        nonce: b64(&nonce_bytes),
        ct: b64(&ct),
    })
}

/// `None` when the key-encryption key is wrong or the wrapped value or its label was changed.
pub fn unwrap(kek: &Key, label: &Label, wrapped: &Wrapped) -> Option<Zeroizing<Vec<u8>>> {
    let nonce = Nonce::try_from(unb64(&wrapped.nonce).ok()?.as_slice()).ok()?;
    let ct = unb64(&wrapped.ct).ok()?;
    cipher(kek, label.vault_id)
        .decrypt(
            &nonce,
            Payload {
                msg: &ct,
                aad: &label.aad(),
            },
        )
        .ok()
        .map(Zeroizing::new)
}
