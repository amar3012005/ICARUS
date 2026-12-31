//! The key vault for Node: a thin layer over `icarus_crypto::vault`.
//!
//! No secret crosses this boundary. JavaScript passes what to sign and gets a signature back;
//! passphrases are read here (environment or terminal), never as JavaScript strings, and key
//! files and OS key store entries are read here too.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use icarus_crypto::sig::Algorithm;
use icarus_crypto::vault::{self, Credentials, Error as VaultError, Loaded, NewSource, Vault};
use napi::bindgen_prelude::*;
use napi_derive::napi;
use serde_json::json;
use zeroize::Zeroizing;

const PASSPHRASE: &str = "ICARUS_PASSPHRASE";
const NEW_PASSPHRASE: &str = "ICARUS_NEW_PASSPHRASE";
const KEY_FILE: &str = "ICARUS_KEY_FILE";
const PIN: &str = "ICARUS_ROOT_FINGERPRINT";

/// The message starts with the stable code, e.g. `ICARUS_VAULT_WRONG_SECRET: ...`.
fn fail(e: VaultError) -> Error {
    Error::from_reason(e.to_string())
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn pin() -> Option<String> {
    env(PIN)
}

fn paths(list: Vec<String>) -> Vec<PathBuf> {
    list.into_iter().map(PathBuf::from).collect()
}

fn prompt(text: &str) -> Result<Zeroizing<String>> {
    rpassword::prompt_password(text)
        .map(Zeroizing::new)
        .map_err(|e| {
            fail(VaultError::Locked(format!(
                "no terminal to ask for the passphrase ({e}). Set {PASSPHRASE}"
            )))
        })
}

/// A new passphrase: from `variable`, else asked twice.
fn new_passphrase(variable: &str, interactive: bool) -> Result<Zeroizing<String>> {
    if let Some(value) = env(variable) {
        return Ok(Zeroizing::new(value));
    }
    if !interactive {
        return Err(fail(VaultError::Locked(format!(
            "set {variable}, or run in a terminal to be asked for the passphrase"
        ))));
    }
    let first = prompt("New passphrase (12 characters or more): ")?;
    let second = prompt("Again: ")?;
    if *first != *second {
        return Err(fail(VaultError::Invalid("the two entries differ".into())));
    }
    Ok(first)
}

fn credentials(dir: &Path, interactive: bool) -> Result<Credentials> {
    let loaded = Loaded::read(dir, pin().as_deref()).map_err(fail)?;
    let passphrase = if loaded.source().kind() == "passphrase" {
        match env(PASSPHRASE) {
            Some(value) => Some(Zeroizing::new(value)),
            None if interactive => Some(prompt("ICARUS passphrase: ")?),
            None => None,
        }
    } else {
        None
    };
    Ok(Credentials {
        passphrase,
        key_file: env(KEY_FILE).map(PathBuf::from),
    })
}

fn new_source(
    kind: &str,
    key_file: Option<String>,
    variable: &str,
    interactive: bool,
) -> Result<NewSource> {
    match kind {
        "passphrase" => Ok(NewSource::Passphrase(new_passphrase(
            variable,
            interactive,
        )?)),
        "keyfile" => key_file
            .map(|p| NewSource::Keyfile(PathBuf::from(p)))
            .ok_or_else(|| fail(VaultError::Invalid("no key file path given".into()))),
        "keychain" => Ok(NewSource::Keychain),
        other => Err(fail(VaultError::Invalid(format!(
            "unknown key source {other}: use passphrase, keyfile or keychain"
        )))),
    }
}

/// Whether the OS key store can be used here (macOS and Windows).
#[napi]
pub fn vault_keychain_supported() -> bool {
    vault::keychain_supported()
}

#[napi]
pub fn vault_exists(dir: String) -> bool {
    vault::exists(Path::new(&dir))
}

/// Create the vault. `apart_from` lists folders a key file must not live in.
/// Returns JSON: `{fingerprint, source, keyFile, removedLegacySecrets}`.
#[napi]
pub fn vault_init(
    dir: String,
    source: String,
    key_file: Option<String>,
    apart_from: Vec<String>,
    interactive: bool,
) -> Result<String> {
    let dir = PathBuf::from(dir);
    if vault::exists(&dir) {
        return Err(fail(VaultError::AlreadyInitialised));
    }
    let new = new_source(&source, key_file, PASSPHRASE, interactive)?;
    let report = vault::init(&dir, &new, &paths(apart_from)).map_err(fail)?;
    let key_file = match &report.source {
        vault::Source::Keyfile { path } => Some(path.clone()),
        _ => None,
    };
    Ok(json!({
        "fingerprint": report.fingerprint,
        "source": report.source.kind(),
        "keyFile": key_file,
        "removedLegacySecrets": report.removed_legacy_secrets,
    })
    .to_string())
}

/// The public half of the vault, without opening it. Returns JSON:
/// `{fingerprint, source, keyFile, pinned, tenants: {name: [{keyId, alg, active, createdAt}]}}`.
#[napi]
pub fn vault_status(dir: String) -> Result<String> {
    let loaded = Loaded::read(Path::new(&dir), pin().as_deref()).map_err(fail)?;
    let tenants: serde_json::Map<String, serde_json::Value> = loaded
        .bundle
        .tenants
        .iter()
        .map(|(name, tenant)| {
            let keys: Vec<_> = tenant
                .signing_keys
                .iter()
                .map(|k| {
                    json!({"keyId": k.key_id, "alg": k.alg.name(), "active": k.active, "createdAt": k.created_at})
                })
                .collect();
            (name.clone(), json!(keys))
        })
        .collect();
    let key_file = match loaded.source() {
        vault::Source::Keyfile { path } => Some(env(KEY_FILE).unwrap_or_else(|| path.clone())),
        _ => None,
    };
    Ok(json!({
        "fingerprint": loaded.fingerprint(),
        "source": loaded.source().kind(),
        "keyFile": key_file,
        "pinned": pin().is_some(),
        "tenants": tenants,
    })
    .to_string())
}

/// What a signature is checked against: the vault, or the public key files of ICARUS 0.1.x
/// when there is no vault yet. A vault that fails its own checks is an error, never a
/// "false": tampered keys must not look like one bad record.
fn public_half(dir: &str) -> Result<Option<Loaded>> {
    match Loaded::read(Path::new(dir), pin().as_deref()) {
        Ok(loaded) => Ok(Some(loaded)),
        Err(VaultError::NotInitialised) if pin().is_none() => Ok(None),
        Err(e) => Err(fail(e)),
    }
}

/// Verify a record signature. `key_id` is absent on signatures written by ICARUS 0.1.x.
#[napi]
pub fn vault_verify_record(
    dir: String,
    tenant: String,
    key_id: Option<String>,
    payload: Buffer,
    signature: Buffer,
) -> Result<bool> {
    Ok(match (public_half(&dir)?, key_id) {
        (Some(v), Some(id)) => v.verify_record(&tenant, &id, &payload, &signature),
        (Some(v), None) => v.verify_legacy_record(&payload, &signature),
        (None, None) => vault::verify_legacy_files(Path::new(&dir), false, &payload, &signature),
        (None, Some(_)) => false,
    })
}

/// Verify an audit checkpoint signature.
#[napi]
pub fn vault_verify_checkpoint(
    dir: String,
    key_id: Option<String>,
    payload: Buffer,
    signature: Buffer,
) -> Result<bool> {
    Ok(match (public_half(&dir)?, key_id) {
        (Some(v), Some(id)) => v.verify_checkpoint(&id, &payload, &signature),
        (Some(v), None) => v.verify_legacy_checkpoint(&payload, &signature),
        (None, None) => vault::verify_legacy_files(Path::new(&dir), true, &payload, &signature),
        (None, Some(_)) => false,
    })
}

#[napi(object)]
pub struct SignedRecord {
    pub key_id: String,
    pub alg: String,
    pub signature: Buffer,
}

impl From<vault::Signed> for SignedRecord {
    fn from(s: vault::Signed) -> Self {
        Self {
            key_id: s.key_id,
            alg: s.alg.name().into(),
            signature: s.signature.into(),
        }
    }
}

/// An opened vault. Signs; never gives out a key.
#[napi]
pub struct KeyVault {
    inner: Arc<Mutex<Vault>>,
    apart_from: Vec<PathBuf>,
}

impl KeyVault {
    /// The same opened vault, for a store to sign with.
    pub(crate) fn shared(&self) -> Arc<Mutex<Vault>> {
        Arc::clone(&self.inner)
    }

    fn opened(path: &Path, creds: Credentials, apart_from: Vec<PathBuf>) -> Result<Self> {
        let inner = Vault::open(path, &creds, &apart_from, pin().as_deref()).map_err(fail)?;
        Ok(Self {
            inner: Arc::new(Mutex::new(inner)),
            apart_from,
        })
    }

    fn lock(&self) -> Result<MutexGuard<'_, Vault>> {
        self.inner
            .lock()
            .map_err(|_| Error::from_reason("the vault is unusable: open it again"))
    }
}

#[napi]
impl KeyVault {
    /// Open with the passphrase from ICARUS_PASSPHRASE (or asked for when `interactive`), the
    /// key file, or the OS key store, whichever the vault uses.
    #[napi(factory)]
    pub fn open(dir: String, apart_from: Vec<String>, interactive: bool) -> Result<Self> {
        let path = PathBuf::from(dir);
        let apart_from = paths(apart_from);
        let creds = credentials(&path, interactive)?;
        Self::opened(&path, creds, apart_from)
    }

    /// Open with a passphrase a caller presented. It is passed as an argument, not through the
    /// environment: a runtime such as Bun keeps `process.env` writes to itself, so native code
    /// never sees them.
    #[napi(factory)]
    pub fn open_with_passphrase(
        dir: String,
        apart_from: Vec<String>,
        passphrase: String,
    ) -> Result<Self> {
        let creds = Credentials {
            passphrase: Some(Zeroizing::new(passphrase)),
            key_file: env(KEY_FILE).map(PathBuf::from),
        };
        Self::opened(&PathBuf::from(dir), creds, paths(apart_from))
    }

    /// Create the tenant's keys now if it has none.
    #[napi]
    pub fn ensure_tenant(&mut self, tenant: String) -> Result<()> {
        self.lock()?.ensure_tenant(&tenant).map_err(fail)
    }

    #[napi]
    pub fn sign_record(&mut self, tenant: String, payload: Buffer) -> Result<SignedRecord> {
        self.lock()?
            .sign_record(&tenant, &payload)
            .map(Into::into)
            .map_err(fail)
    }

    #[napi]
    pub fn sign_checkpoint(&mut self, payload: Buffer) -> Result<SignedRecord> {
        self.lock()?
            .sign_checkpoint(&payload)
            .map(Into::into)
            .map_err(fail)
    }

    /// Returns the id of the new key.
    #[napi]
    pub fn rotate_signing_key(&mut self, tenant: String, alg: Option<String>) -> Result<String> {
        let alg = match alg {
            None => None,
            Some(name) => Some(Algorithm::parse_record(&name).ok_or_else(|| {
                fail(VaultError::Invalid(format!(
                    "unknown algorithm {name}: use ML-DSA-65 or ML-DSA-87"
                )))
            })?),
        };
        self.lock()?.rotate_signing_key(&tenant, alg).map_err(fail)
    }

    /// Change where the key-encryption key comes from (or the passphrase, read from
    /// ICARUS_NEW_PASSPHRASE or asked twice). Returns the new source kind.
    #[napi]
    pub fn rewrap(
        &mut self,
        source: String,
        key_file: Option<String>,
        interactive: bool,
    ) -> Result<String> {
        let new = new_source(&source, key_file, NEW_PASSPHRASE, interactive)?;
        self.lock()?
            .rewrap(&new, &self.apart_from)
            .map(|s| s.kind().to_string())
            .map_err(fail)
    }
}
