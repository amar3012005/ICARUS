//! The three places a key-encryption key can come from: a passphrase (Argon2id), a key file
//! kept apart from the store, or the operating system's key store.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use argon2::{Algorithm as Argon, Argon2, Params, Version};
use zeroize::Zeroizing;

use super::error::{Error, Result};
use super::format::Source;
use super::wrap::{derive, Key};
use super::{b64, unb64};
use crate::sig::random;

/// RFC 9106, second recommended set. Also the floor: a vault asking for less is refused.
pub const ARGON_M_KIB: u32 = 64 * 1024;
pub const ARGON_T: u32 = 3;
pub const ARGON_P: u32 = 4;
/// Ceilings, so an edited file cannot make unlocking exhaust the machine.
const ARGON_MAX_M_KIB: u32 = 4 * 1024 * 1024;
const ARGON_MAX_T: u32 = 64;
const ARGON_MAX_P: u32 = 64;

pub const MIN_PASSPHRASE_CHARS: usize = 12;

#[cfg(any(target_os = "macos", target_os = "windows"))]
const KEYCHAIN_SERVICE: &str = "icarus";

/// Where the key-encryption key of a new (or re-wrapped) vault shall come from.
pub enum NewSource {
    Passphrase(Zeroizing<String>),
    /// Created with 32 random bytes if it does not exist yet.
    Keyfile(PathBuf),
    Keychain,
}

/// What the caller can offer to open a vault.
#[derive(Default)]
pub struct Credentials {
    pub passphrase: Option<Zeroizing<String>>,
    /// Used instead of the recorded path, for a key file that is mounted elsewhere.
    pub key_file: Option<PathBuf>,
}

impl Credentials {
    /// What the environment offers: `ICARUS_PASSPHRASE` and `ICARUS_KEY_FILE`. Never asks.
    pub fn from_env() -> Self {
        let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
        Self {
            passphrase: var("ICARUS_PASSPHRASE")
                .and_then(|v| v.into_string().ok())
                .map(Zeroizing::new),
            key_file: var("ICARUS_KEY_FILE").map(PathBuf::from),
        }
    }
}

pub fn keychain_supported() -> bool {
    cfg!(any(target_os = "macos", target_os = "windows"))
}

/// Keep a small value that is no secret in the OS key store (macOS and Windows), under a name
/// of its own: the store's rollback anchor.
pub fn note_set(account: &str, value: &[u8]) -> Result<()> {
    keychain_set(account, value).map(|_| ())
}

/// The value [`note_set`] kept, or an error when there is none or the key store does not answer.
pub fn note_get(account: &str) -> Result<Vec<u8>> {
    keychain_get("icarus", account).map(|v| v.to_vec())
}

pub fn note_delete(account: &str) -> Result<()> {
    keychain_delete(account)
}

fn argon(passphrase: &str, m_kib: u32, t: u32, p: u32, salt: &[u8]) -> Result<Key> {
    let weak = m_kib < ARGON_M_KIB || t < ARGON_T || p < 1 || salt.len() < 16;
    let excessive = m_kib > ARGON_MAX_M_KIB || t > ARGON_MAX_T || p > ARGON_MAX_P;
    if weak || excessive {
        return Err(Error::Invalid(format!(
            "refused Argon2id parameters m={m_kib} KiB, t={t}, p={p}: outside the accepted range"
        )));
    }
    let params = Params::new(m_kib, t, p, Some(32))
        .map_err(|e| Error::Invalid(format!("Argon2id parameters: {e}")))?;
    let mut out = Zeroizing::new([0u8; 32]);
    Argon2::new(Argon::Argon2id, Version::V0x13, params)
        .hash_password_into(passphrase.as_bytes(), salt, out.as_mut())
        .map_err(|e| Error::Invalid(format!("Argon2id: {e}")))?;
    Ok(out)
}

/// The key-encryption key of an existing vault.
pub fn open(
    source: &Source,
    vault_id: &str,
    creds: &Credentials,
    apart_from: &[PathBuf],
) -> Result<Key> {
    match source {
        Source::Passphrase { m_kib, t, p, salt } => {
            let passphrase = creds.passphrase.as_ref().ok_or_else(|| {
                Error::Locked(
                    "the key vault needs its passphrase: set ICARUS_PASSPHRASE or run in a terminal"
                        .into(),
                )
            })?;
            argon(passphrase, *m_kib, *t, *p, &unb64(salt)?)
        }
        Source::Keyfile { path } => {
            let path = creds
                .key_file
                .clone()
                .unwrap_or_else(|| PathBuf::from(path));
            let bytes = read_key_file(&path, apart_from)?;
            Ok(derive(
                &bytes,
                vault_id.as_bytes(),
                b"icarus.kek.keyfile.v1",
            ))
        }
        Source::Keychain { service, account } => {
            let secret = keychain_get(service, account)?;
            Ok(derive(
                &secret,
                vault_id.as_bytes(),
                b"icarus.kek.keychain.v1",
            ))
        }
    }
}

#[cfg(test)]
mod f11_key_file;

/// Set up a new source and return its description with the key-encryption key.
pub fn create(new: &NewSource, vault_id: &str, apart_from: &[PathBuf]) -> Result<(Source, Key)> {
    match new {
        NewSource::Passphrase(passphrase) => {
            if passphrase.chars().count() < MIN_PASSPHRASE_CHARS {
                return Err(Error::Invalid(format!(
                    "the passphrase needs at least {MIN_PASSPHRASE_CHARS} characters"
                )));
            }
            let salt = random(16)?;
            let kek = argon(passphrase, ARGON_M_KIB, ARGON_T, ARGON_P, &salt)?;
            let source = Source::Passphrase {
                m_kib: ARGON_M_KIB,
                t: ARGON_T,
                p: ARGON_P,
                salt: b64(&salt),
            };
            Ok((source, kek))
        }
        NewSource::Keyfile(path) => {
            let path = std::path::absolute(path)?;
            if !path.exists() {
                write_key_file(&path, apart_from)?;
            }
            let bytes = read_key_file(&path, apart_from)?;
            let text = path
                .to_str()
                .ok_or_else(|| Error::Invalid("the key file path is not valid UTF-8".into()))?;
            let source = Source::Keyfile { path: text.into() };
            Ok((
                source,
                derive(&bytes, vault_id.as_bytes(), b"icarus.kek.keyfile.v1"),
            ))
        }
        NewSource::Keychain => {
            let secret = random(32)?;
            // A fresh account per wrapping, so a failed change never overwrites the entry that
            // still opens the vault on disk.
            let account = format!("{vault_id}.{}", super::hex(&random(4)?));
            let service = keychain_set(&account, &secret)?;
            let kek = derive(&secret, vault_id.as_bytes(), b"icarus.kek.keychain.v1");
            Ok((Source::Keychain { service, account }, kek))
        }
    }
}

/// Resolve symlinks for as much of `path` as exists, so "inside the store" cannot be hidden.
fn resolved(path: &Path) -> PathBuf {
    let mut existing = path.to_path_buf();
    let mut rest = Vec::new();
    loop {
        if let Ok(real) = existing.canonicalize() {
            return rest.iter().rev().fold(real, |acc, part| acc.join(part));
        }
        match (
            existing.file_name().map(|n| n.to_owned()),
            existing.parent(),
        ) {
            (Some(name), Some(parent)) => {
                rest.push(name);
                existing = parent.to_path_buf();
            }
            _ => return path.to_path_buf(),
        }
    }
}

fn check_apart(path: &Path, apart_from: &[PathBuf]) -> Result<()> {
    let real = resolved(path);
    for dir in apart_from {
        if real.starts_with(resolved(dir)) {
            return Err(Error::Invalid(format!(
                "the key file {} is inside {}. Keep it apart from the data it protects",
                path.display(),
                dir.display()
            )));
        }
    }
    Ok(())
}

fn read_key_file(path: &Path, apart_from: &[PathBuf]) -> Result<Zeroizing<Vec<u8>>> {
    check_apart(path, apart_from)?;
    let meta = fs::metadata(path).map_err(|e| {
        Error::Locked(format!(
            "the key file {} cannot be read: {e}",
            path.display()
        ))
    })?;
    if !meta.is_file() || meta.len() < 32 || meta.len() > 4096 {
        return Err(Error::Invalid(format!(
            "{} is not a key file (32 to 4096 bytes)",
            path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(Error::Invalid(format!(
                "the key file {} is open to other users. Run: chmod 600 {}",
                path.display(),
                path.display()
            )));
        }
    }
    Ok(Zeroizing::new(fs::read(path)?))
}

fn write_key_file(path: &Path, apart_from: &[PathBuf]) -> Result<()> {
    check_apart(path, apart_from)?;
    if let Some(parent) = path.parent() {
        super::create_private_dir(parent)?;
    }
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(&random(32)?)?;
    file.sync_all()?;
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn keychain_set(account: &str, secret: &[u8]) -> Result<String> {
    let entry = keyring::Entry::new(KEYCHAIN_SERVICE, account)
        .map_err(|e| Error::Unsupported(format!("the OS key store is not available: {e}")))?;
    entry
        .set_secret(secret)
        .map_err(|e| Error::Unsupported(format!("the OS key store refused the key: {e}")))?;
    Ok(KEYCHAIN_SERVICE.into())
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn keychain_get(service: &str, account: &str) -> Result<Zeroizing<Vec<u8>>> {
    keyring::Entry::new(service, account)
        .and_then(|e| e.get_secret())
        .map(Zeroizing::new)
        .map_err(|e| Error::Locked(format!("the OS key store did not give the vault key: {e}")))
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn keychain_delete(account: &str) -> Result<()> {
    keyring::Entry::new(KEYCHAIN_SERVICE, account)
        .and_then(|e| e.delete_credential())
        .map_err(|e| Error::Unsupported(format!("the OS key store did not delete: {e}")))
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn keychain_delete(_account: &str) -> Result<()> {
    Err(no_keychain())
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn keychain_set(_account: &str, _secret: &[u8]) -> Result<String> {
    Err(no_keychain())
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn keychain_get(_service: &str, _account: &str) -> Result<Zeroizing<Vec<u8>>> {
    Err(no_keychain())
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn no_keychain() -> Error {
    Error::Unsupported(
        "the OS key store is supported on macOS and Windows. Use a key file or a passphrase".into(),
    )
}
