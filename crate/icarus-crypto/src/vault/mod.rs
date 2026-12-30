//! The key vault: `<dir>/vault.json`.
//!
//! * A key-encryption key (passphrase, key file or OS key store) wraps every secret.
//! * An SLH-DSA root key signs the public half, so keys cannot be swapped unnoticed.
//! * Each tenant has its own ML-DSA signing key and data key.
//! * Secrets are unwrapped in this process only and are never returned to a caller.
//!
//! Every change takes a file lock, re-reads the file, and replaces it atomically.

mod error;
mod format;
mod source;
pub(crate) mod wrap;

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::STANDARD, Engine};
use sha2::{Digest, Sha384};
use zeroize::Zeroizing;

pub use error::{Error, Result};
use format::{fields, Legacy, Secrets, Transition};
pub use format::{Bundle, Erasure, PublicKey, Source, Tenant, VaultFile, FORMAT};
use format::{CTX_AUDIT, CTX_BUNDLE, CTX_CHECKPOINT, CTX_ERASURE, CTX_RECORD, CTX_TRANSITION};
pub use source::{
    keychain_supported, note_delete, note_get, note_set, Credentials, NewSource, ARGON_M_KIB,
    ARGON_P, ARGON_T, MIN_PASSPHRASE_CHARS,
};
use wrap::{wrap, Key, Label};

use crate::sig::{self, Algorithm};

const FILE: &str = "vault.json";
const LOCK: &str = "vault.lock";
const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;

const PURPOSE_ROOT: &str = "root";
const PURPOSE_SIGNING: &str = "signing";
const PURPOSE_DATA: &str = "data";

/// Key files of ICARUS 0.1.x, found in the same folder.
const LEGACY_RECORD_SECRET: &str = "ml-dsa-sk";
const LEGACY_RECORD_PUBLIC: &str = "ml-dsa-pk";
const LEGACY_AUDIT_SECRET: &str = "slh-dsa-sk";
const LEGACY_AUDIT_PUBLIC: &str = "slh-dsa-pk";

fn b64(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

fn unb64(text: &str) -> Result<Vec<u8>> {
    STANDARD
        .decode(text)
        .map_err(|_| Error::Tampered("a value in the key vault is not valid base64".into()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The name of a public key: the first 16 bytes of SHA-384(algorithm, key).
pub fn key_id(alg: Algorithm, public: &[u8]) -> String {
    let digest = Sha384::digest(fields(&[alg.name().as_bytes(), public]));
    hex(&digest[..16])
}

/// SHA-384 of the root public key. Pin it outside the store to detect a replaced vault.
fn fingerprint_of(root_public: &[u8]) -> String {
    hex(&Sha384::digest(root_public))
}

/// Accepts a fingerprint typed with colons, spaces or capitals.
fn normalise_fingerprint(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_ascii_hexdigit())
        .collect::<String>()
        .to_ascii_lowercase()
}

fn public_key(alg: Algorithm, public: &[u8]) -> PublicKey {
    PublicKey {
        key_id: key_id(alg, public),
        alg,
        public: b64(public),
        active: true,
        created_at: now(),
    }
}

pub fn exists(dir: &Path) -> bool {
    dir.join(FILE).exists()
}

fn set_var(name: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(name).filter(|v| !v.is_empty())
}

/// Where the vault lives unless the caller says otherwise: `$ICARUS_HOME/keys` (or
/// `$MNEME_HOME/keys`), else `.icarus/keys` in the home folder.
pub fn default_dir() -> Option<PathBuf> {
    let home = set_var("ICARUS_HOME")
        .or_else(|| set_var("MNEME_HOME"))
        .map(PathBuf::from)
        .or_else(|| {
            set_var("HOME")
                .or_else(|| set_var("USERPROFILE"))
                .map(|h| PathBuf::from(h).join(".icarus"))
        })?;
    Some(home.join("keys"))
}

/// The root fingerprint the caller expects (`ICARUS_ROOT_FINGERPRINT`).
pub fn pin_from_env() -> Option<String> {
    set_var("ICARUS_ROOT_FINGERPRINT").and_then(|v| v.into_string().ok())
}

/// A signature and the key that made it.
#[derive(Debug, Clone)]
pub struct Signed {
    pub key_id: String,
    pub alg: Algorithm,
    pub signature: Vec<u8>,
}

/// The public half of a vault, checked against the root signature. Enough to verify.
pub struct Loaded {
    raw: Vec<u8>,
    file: VaultFile,
    pub bundle: Bundle,
}

impl Loaded {
    fn parse(raw: Vec<u8>, pin: Option<&str>) -> Result<Self> {
        let file: VaultFile = serde_json::from_slice(&raw)
            .map_err(|e| Error::Tampered(format!("the key vault cannot be read: {e}")))?;
        if file.format != FORMAT {
            return Err(Error::Unsupported(format!(
                "key vault format {} is not supported by this version",
                file.format
            )));
        }
        let bundle: Bundle = serde_json::from_str(&file.bundle)
            .map_err(|e| Error::Tampered(format!("the public key bundle cannot be read: {e}")))?;
        let root_public = unb64(&bundle.root.public)?;
        let signature = unb64(&file.bundle_signature)?;
        // The root algorithm is fixed by the format, never taken from the file.
        if !sig::verify(
            Algorithm::SlhDsa256s,
            &root_public,
            file.bundle.as_bytes(),
            CTX_BUNDLE,
            &signature,
        ) {
            return Err(Error::Tampered(
                "the public key bundle does not match its root signature".into(),
            ));
        }
        if let Some(pin) = pin {
            if normalise_fingerprint(pin) != fingerprint_of(&root_public) {
                return Err(Error::Tampered(
                    "the root key is not the pinned one: this vault was replaced".into(),
                ));
            }
        }
        Ok(Self { raw, file, bundle })
    }

    pub fn read(dir: &Path, pin: Option<&str>) -> Result<Self> {
        Self::parse(read_raw(dir)?, pin)
    }

    pub fn fingerprint(&self) -> String {
        fingerprint_of(&unb64(&self.bundle.root.public).unwrap_or_default())
    }

    pub fn source(&self) -> &Source {
        &self.bundle.source
    }

    fn check(key: &PublicKey, msg: &[u8], ctx: &[u8], signature: &[u8]) -> bool {
        unb64(&key.public).is_ok_and(|public| {
            key_id(key.alg, &public) == key.key_id
                && sig::verify(key.alg, &public, msg, ctx, signature)
        })
    }

    /// Verify a record signature of `tenant`. A key of another tenant never verifies.
    pub fn verify_record(&self, tenant: &str, id: &str, msg: &[u8], signature: &[u8]) -> bool {
        self.bundle
            .tenants
            .get(tenant)
            .and_then(|t| t.signing_keys.iter().find(|k| k.key_id == id))
            .is_some_and(|k| Self::check(k, msg, CTX_RECORD, signature))
    }

    /// Verify the signature of an audit entry of `tenant`, made with its record key under a
    /// context of its own, so that neither signature can stand in for the other.
    pub fn verify_audit(&self, tenant: &str, id: &str, msg: &[u8], signature: &[u8]) -> bool {
        self.bundle
            .tenants
            .get(tenant)
            .and_then(|t| t.signing_keys.iter().find(|k| k.key_id == id))
            .is_some_and(|k| Self::check(k, msg, CTX_AUDIT, signature))
    }

    pub fn verify_checkpoint(&self, id: &str, msg: &[u8], signature: &[u8]) -> bool {
        self.bundle
            .checkpoint_keys
            .iter()
            .find(|k| k.key_id == id)
            .is_some_and(|k| Self::check(k, msg, CTX_CHECKPOINT, signature))
    }

    /// A record signature written by ICARUS 0.1.x (no key id, no context).
    pub fn verify_legacy_record(&self, msg: &[u8], signature: &[u8]) -> bool {
        self.bundle
            .legacy
            .record_public
            .as_deref()
            .and_then(|p| unb64(p).ok())
            .is_some_and(|public| sig::verify(Algorithm::MlDsa65, &public, msg, &[], signature))
    }

    pub fn verify_legacy_checkpoint(&self, msg: &[u8], signature: &[u8]) -> bool {
        self.bundle
            .legacy
            .audit_public
            .as_deref()
            .and_then(|p| unb64(p).ok())
            .is_some_and(|public| sig::verify(Algorithm::SlhDsa128s, &public, msg, &[], signature))
    }

    /// Verify an erasure record of `tenant` against the tenant's own public keys. The key stays
    /// in the bundle after erasure, so the record stays verifiable.
    pub fn verify_erasure(&self, tenant: &str, msg: &[u8], signature: &[u8]) -> bool {
        let Some(entry) = self.bundle.tenants.get(tenant) else {
            return false;
        };
        let Some(record) = &entry.erasure else {
            return false;
        };
        entry
            .signing_keys
            .iter()
            .find(|k| k.key_id == record.key_id)
            .is_some_and(|k| Self::check(k, msg, CTX_ERASURE, signature))
    }

    /// The erasure record of `tenant`, if it was erased.
    pub fn erasure(&self, tenant: &str) -> Option<&Erasure> {
        self.bundle.tenants.get(tenant)?.erasure.as_ref()
    }

    fn check_transitions(&self) -> Result<()> {
        for (name, tenant) in &self.bundle.tenants {
            if let Some(e) = &tenant.erasure {
                let ok = match (unb64(&e.message), unb64(&e.signature)) {
                    (Ok(msg), Ok(sig)) => self.verify_erasure(name, &msg, &sig),
                    _ => false,
                };
                if !ok {
                    return Err(Error::Tampered(format!(
                        "tenant {name}: the erasure record is not signed by the tenant's key"
                    )));
                }
            }
            for t in &tenant.transitions {
                let msg = transition_message(&self.bundle.vault_id, name, t);
                let ok = tenant
                    .signing_keys
                    .iter()
                    .find(|k| k.key_id == t.old_key_id)
                    .is_some_and(|k| {
                        unb64(&t.signature).is_ok_and(|s| Self::check(k, &msg, CTX_TRANSITION, &s))
                    });
                if !ok {
                    return Err(Error::Tampered(format!(
                        "tenant {name}: a key change is not signed by the key it replaced"
                    )));
                }
            }
        }
        Ok(())
    }
}

/// Legacy (0.1.x) public key files, for verifying before a vault exists.
pub fn verify_legacy_files(dir: &Path, checkpoint: bool, msg: &[u8], signature: &[u8]) -> bool {
    let (name, alg) = if checkpoint {
        (LEGACY_AUDIT_PUBLIC, Algorithm::SlhDsa128s)
    } else {
        (LEGACY_RECORD_PUBLIC, Algorithm::MlDsa65)
    };
    fs::read(dir.join(name)).is_ok_and(|public| sig::verify(alg, &public, msg, &[], signature))
}

fn erased(tenant: &str) -> Error {
    Error::Erased(format!(
        "tenant {tenant} was erased: its keys are destroyed and it cannot be made again"
    ))
}

fn transition_message(vault_id: &str, tenant: &str, t: &Transition) -> Vec<u8> {
    fields(&[
        vault_id.as_bytes(),
        tenant.as_bytes(),
        t.old_key_id.as_bytes(),
        t.new_key_id.as_bytes(),
        &t.at.to_le_bytes(),
    ])
}

fn read_raw(dir: &Path) -> Result<Vec<u8>> {
    let path = dir.join(FILE);
    match fs::metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(Error::NotInitialised),
        Err(e) => Err(e.into()),
        Ok(m) if m.len() > MAX_FILE_BYTES => Err(Error::Tampered(
            "the key vault file is far too large".into(),
        )),
        Ok(_) => Ok(fs::read(path)?),
    }
}

pub(crate) fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

/// Held for the whole of a read-modify-write.
fn lock(dir: &Path) -> Result<fs::File> {
    create_private_dir(dir)?;
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(LOCK))?;
    file.lock()?;
    Ok(file)
}

/// Replace the vault file: write beside it, flush, rename, flush the folder.
fn store(dir: &Path, file: &VaultFile) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(file)
        .map_err(|e| Error::Invalid(format!("could not encode the key vault: {e}")))?;
    let tmp = dir.join(format!(".{FILE}.{}.tmp", hex(&sig::random(8)?)));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = (|| -> std::io::Result<()> {
        let mut f = options.open(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        fs::rename(&tmp, dir.join(FILE))?;
        #[cfg(unix)]
        fs::File::open(dir)?.sync_all()?;
        Ok(())
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    Ok(written?)
}

fn root_secret(kek: &Key, bundle: &Bundle, secrets: &Secrets) -> Result<Zeroizing<Vec<u8>>> {
    let label = Label {
        vault_id: &bundle.vault_id,
        purpose: PURPOSE_ROOT,
        owner: &bundle.root.key_id,
    };
    let secret = wrap::unwrap(kek, &label, &secrets.root).ok_or(Error::WrongSecret)?;
    // Without this, a vault with another root and a matching bundle signature would be accepted.
    let public = sig::public_of(Algorithm::SlhDsa256s, &secret);
    if public.map(|p| b64(&p)).as_deref() != Some(bundle.root.public.as_str()) {
        return Err(Error::Tampered(
            "the root public key does not belong to the wrapped root key".into(),
        ));
    }
    Ok(secret)
}

/// Sign the new bundle and assemble the file.
fn seal(root: &[u8], mut bundle: Bundle, secrets: Secrets) -> Result<VaultFile> {
    bundle.generation += 1;
    let text = serde_json::to_string(&bundle)
        .map_err(|e| Error::Invalid(format!("could not encode the key bundle: {e}")))?;
    let signature = sig::sign(Algorithm::SlhDsa256s, root, text.as_bytes(), CTX_BUNDLE)?;
    Ok(VaultFile {
        format: FORMAT.into(),
        bundle: text,
        bundle_signature: b64(&signature),
        secrets,
    })
}

fn new_signing_key(
    kek: &Key,
    vault_id: &str,
    tenant: &str,
    alg: Algorithm,
    secrets: &mut Secrets,
) -> Result<PublicKey> {
    let pair = sig::generate(alg)?;
    let public = public_key(alg, &pair.public);
    let owner = format!("{tenant}\n{}", public.key_id);
    let label = Label {
        vault_id,
        purpose: PURPOSE_SIGNING,
        owner: &owner,
    };
    secrets
        .keys
        .insert(public.key_id.clone(), wrap(kek, &label, &pair.secret)?);
    Ok(public)
}

fn signing_secret(
    kek: &Key,
    loaded: &Loaded,
    tenant: &str,
    key: &PublicKey,
) -> Result<Zeroizing<Vec<u8>>> {
    let owner = format!("{tenant}\n{}", key.key_id);
    let label = Label {
        vault_id: &loaded.bundle.vault_id,
        purpose: PURPOSE_SIGNING,
        owner: &owner,
    };
    let secret = loaded
        .file
        .secrets
        .keys
        .get(&key.key_id)
        .and_then(|w| wrap::unwrap(kek, &label, w))
        .ok_or_else(|| Error::Tampered(format!("tenant {tenant}: the signing key was altered")))?;
    if sig::public_of(key.alg, &secret).map(|p| b64(&p)).as_deref() != Some(key.public.as_str()) {
        return Err(Error::Tampered(format!(
            "tenant {tenant}: the public key does not belong to the signing key"
        )));
    }
    Ok(secret)
}

fn add_tenant(
    kek: &Key,
    vault_id: &str,
    tenant: &str,
    alg: Algorithm,
    bundle: &mut Bundle,
    secrets: &mut Secrets,
) -> Result<()> {
    if tenant.is_empty() || tenant.len() > 256 || tenant.contains('\n') {
        return Err(Error::Invalid("not a valid tenant name".into()));
    }
    let key = new_signing_key(kek, vault_id, tenant, alg, secrets)?;
    let data = sig::random(32)?;
    let label = Label {
        vault_id,
        purpose: PURPOSE_DATA,
        owner: tenant,
    };
    secrets
        .data_keys
        .insert(tenant.into(), wrap(kek, &label, &data)?);
    bundle.tenants.insert(
        tenant.into(),
        Tenant {
            signing_keys: vec![key],
            transitions: Vec::new(),
            erasure: None,
        },
    );
    Ok(())
}

pub struct InitReport {
    pub fingerprint: String,
    pub source: Source,
    /// Names of 0.1.x plaintext secret key files that were destroyed.
    pub removed_legacy_secrets: Vec<String>,
}

/// Create the vault. `apart_from` lists folders a key file must not live in.
pub fn init(dir: &Path, new: &NewSource, apart_from: &[PathBuf]) -> Result<InitReport> {
    let _lock = lock(dir)?;
    if exists(dir) {
        return Err(Error::AlreadyInitialised);
    }
    let vault_id = hex(&sig::random(16)?);
    let mut apart = apart_from.to_vec();
    apart.push(dir.to_path_buf());

    let legacy = read_legacy(dir)?;
    let (source, kek) = source::create(new, &vault_id, &apart)?;

    let root = sig::generate(Algorithm::SlhDsa256s)?;
    let checkpoint = sig::generate(Algorithm::SlhDsa256s)?;
    let root_key = public_key(Algorithm::SlhDsa256s, &root.public);
    let checkpoint_key = public_key(Algorithm::SlhDsa256s, &checkpoint.public);

    let mut secrets = Secrets {
        root: wrap(
            &kek,
            &Label {
                vault_id: &vault_id,
                purpose: PURPOSE_ROOT,
                owner: &root_key.key_id,
            },
            &root.secret,
        )?,
        keys: BTreeMap::new(),
        data_keys: BTreeMap::new(),
    };
    secrets.keys.insert(
        checkpoint_key.key_id.clone(),
        wrap(
            &kek,
            &Label {
                vault_id: &vault_id,
                purpose: PURPOSE_SIGNING,
                owner: &format!("\n{}", checkpoint_key.key_id),
            },
            &checkpoint.secret,
        )?,
    );

    let bundle = Bundle {
        vault_id,
        source: source.clone(),
        generation: 0,
        root: root_key,
        checkpoint_keys: vec![checkpoint_key],
        tenants: BTreeMap::new(),
        legacy,
    };
    let file = seal(&root.secret, bundle.clone(), secrets)?;
    store(dir, &file)?;

    // Only now that the vault is durable: destroy the plaintext keys of 0.1.x.
    let removed = destroy_legacy_secrets(dir, &bundle.legacy)?;
    Ok(InitReport {
        fingerprint: fingerprint_of(&root.public),
        source,
        removed_legacy_secrets: removed,
    })
}

fn read_legacy(dir: &Path) -> Result<Legacy> {
    let read = |public: &str, secret: &str, alg: Algorithm| -> Result<Option<String>> {
        match fs::read(dir.join(secret)) {
            Ok(bytes) => {
                let bytes = Zeroizing::new(bytes);
                sig::public_of(alg, &bytes)
                    .map(|p| Some(b64(&p)))
                    .ok_or_else(|| {
                        Error::Invalid(format!("{secret} is not a key; move it away first"))
                    })
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                match fs::read(dir.join(public)) {
                    Ok(bytes) => Ok(Some(b64(&bytes))),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                    Err(e) => Err(e.into()),
                }
            }
            Err(e) => Err(e.into()),
        }
    };
    Ok(Legacy {
        record_public: read(
            LEGACY_RECORD_PUBLIC,
            LEGACY_RECORD_SECRET,
            Algorithm::MlDsa65,
        )?,
        audit_public: read(
            LEGACY_AUDIT_PUBLIC,
            LEGACY_AUDIT_SECRET,
            Algorithm::SlhDsa128s,
        )?,
    })
}

/// Destroy each 0.1.x plaintext secret whose public key the vault holds. A file that belongs
/// to another key is left alone.
fn destroy_legacy_secrets(dir: &Path, legacy: &Legacy) -> Result<Vec<String>> {
    let mut removed = Vec::new();
    for (name, alg, public) in [
        (
            LEGACY_RECORD_SECRET,
            Algorithm::MlDsa65,
            &legacy.record_public,
        ),
        (
            LEGACY_AUDIT_SECRET,
            Algorithm::SlhDsa128s,
            &legacy.audit_public,
        ),
    ] {
        let path = dir.join(name);
        let Ok(secret) = fs::read(&path).map(Zeroizing::new) else {
            continue;
        };
        let derived = sig::public_of(alg, &secret).map(|p| b64(&p));
        if derived.is_some() && derived == *public && destroy(&path)? {
            removed.push(name.to_string());
        }
    }
    Ok(removed)
}

/// Overwrite and delete. Overwriting is best effort: flash storage and snapshots keep copies.
fn destroy(path: &Path) -> Result<bool> {
    let len = match fs::metadata(path) {
        Ok(m) => m.len(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    if let Ok(mut file) = fs::OpenOptions::new().write(true).open(path) {
        let zeros = vec![0u8; usize::try_from(len.min(1 << 20)).unwrap_or(0)];
        file.write_all(&zeros)?;
        file.sync_all()?;
    }
    fs::remove_file(path)?;
    Ok(true)
}

/// An opened vault. Holds the key-encryption key; every operation re-reads the file, so changes
/// made by another process are seen.
pub struct Vault {
    dir: PathBuf,
    pin: Option<String>,
    kek: Key,
    cache: Loaded,
}

impl Vault {
    pub fn open(
        dir: &Path,
        creds: &Credentials,
        apart_from: &[PathBuf],
        pin: Option<&str>,
    ) -> Result<Self> {
        let loaded = Loaded::read(dir, pin)?;
        loaded.check_transitions()?;
        let mut apart = apart_from.to_vec();
        apart.push(dir.to_path_buf());
        let kek = source::open(
            &loaded.bundle.source,
            &loaded.bundle.vault_id,
            creds,
            &apart,
        )?;
        root_secret(&kek, &loaded.bundle, &loaded.file.secrets)?;
        // Finishes an `init` that stopped between writing the vault and removing the old keys.
        destroy_legacy_secrets(dir, &loaded.bundle.legacy)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            pin: pin.map(str::to_string),
            kek,
            cache: loaded,
        })
    }

    pub fn public(&self) -> &Loaded {
        &self.cache
    }

    /// The erasure record of `tenant` as the file now holds it, if the tenant was erased.
    pub fn erasure_of(&mut self, tenant: &str) -> Result<Option<Erasure>> {
        self.refresh()?;
        Ok(self.cache.erasure(tenant).cloned())
    }

    /// Re-read the file; verify it again only when its bytes changed.
    fn refresh(&mut self) -> Result<()> {
        let raw = read_raw(&self.dir)?;
        if raw != self.cache.raw {
            let loaded = Loaded::parse(raw, self.pin.as_deref())?;
            loaded.check_transitions()?;
            // Fails with WrongSecret when the vault was re-wrapped since it was opened.
            root_secret(&self.kek, &loaded.bundle, &loaded.file.secrets)?;
            if loaded.bundle.root.public != self.cache.bundle.root.public {
                return Err(Error::Tampered("the root key changed while running".into()));
            }
            self.cache = loaded;
        }
        Ok(())
    }

    /// Run a change under the file lock and write the result.
    fn change(
        &mut self,
        edit: impl FnOnce(&Key, &Loaded, &[u8], &mut Bundle, &mut Secrets) -> Result<()>,
    ) -> Result<()> {
        let _lock = lock(&self.dir)?;
        self.refresh()?;
        let root = root_secret(&self.kek, &self.cache.bundle, &self.cache.file.secrets)?;
        let mut bundle = self.cache.bundle.clone();
        let mut secrets = self.cache.file.secrets.clone();
        edit(&self.kek, &self.cache, &root, &mut bundle, &mut secrets)?;
        let file = seal(&root, bundle, secrets)?;
        store(&self.dir, &file)?;
        self.refresh()
    }

    /// Make sure `tenant` has keys (ML-DSA-65 unless it already has others). An erased tenant
    /// is refused: its old keys are gone, and a new one under the same name would be a silent
    /// second life for the data.
    pub fn ensure_tenant(&mut self, tenant: &str) -> Result<()> {
        self.refresh()?;
        if self
            .cache
            .bundle
            .tenants
            .get(tenant)
            .is_some_and(|t| t.erasure.is_some())
        {
            return Err(erased(tenant));
        }
        if self.cache.bundle.tenants.contains_key(tenant) {
            return Ok(());
        }
        self.change(|kek, loaded, _, bundle, secrets| {
            if bundle.tenants.contains_key(tenant) {
                return Ok(());
            }
            let id = &loaded.bundle.vault_id;
            add_tenant(kek, id, tenant, Algorithm::MlDsa65, bundle, secrets)
        })
    }

    /// The id and algorithm of the key that signs `tenant`'s next record, creating the tenant's
    /// keys on first use. A writer needs both before it can build the bytes to be signed.
    pub fn signing_key(&mut self, tenant: &str) -> Result<(String, Algorithm)> {
        self.ensure_tenant(tenant)?;
        self.cache
            .bundle
            .tenants
            .get(tenant)
            .and_then(|t| t.signing_keys.iter().rev().find(|k| k.active))
            .map(|k| (k.key_id.clone(), k.alg))
            .ok_or_else(|| Error::Tampered(format!("tenant {tenant}: no active signing key")))
    }

    pub fn sign_record(&mut self, tenant: &str, msg: &[u8]) -> Result<Signed> {
        self.sign_as_tenant(tenant, msg, CTX_RECORD)
    }

    pub fn sign_audit(&mut self, tenant: &str, msg: &[u8]) -> Result<Signed> {
        self.sign_as_tenant(tenant, msg, CTX_AUDIT)
    }

    fn sign_as_tenant(&mut self, tenant: &str, msg: &[u8], context: &[u8]) -> Result<Signed> {
        self.ensure_tenant(tenant)?;
        let key = self
            .cache
            .bundle
            .tenants
            .get(tenant)
            .and_then(|t| t.signing_keys.iter().rev().find(|k| k.active))
            .ok_or_else(|| Error::Tampered(format!("tenant {tenant}: no active signing key")))?;
        let secret = signing_secret(&self.kek, &self.cache, tenant, key)?;
        Ok(Signed {
            key_id: key.key_id.clone(),
            alg: key.alg,
            signature: sig::sign(key.alg, &secret, msg, context)?,
        })
    }

    pub fn sign_checkpoint(&mut self, msg: &[u8]) -> Result<Signed> {
        self.refresh()?;
        let key = self
            .cache
            .bundle
            .checkpoint_keys
            .iter()
            .rev()
            .find(|k| k.active)
            .ok_or_else(|| Error::Tampered("no active checkpoint key".into()))?;
        let secret = signing_secret(&self.kek, &self.cache, "", key)?;
        Ok(Signed {
            key_id: key.key_id.clone(),
            alg: key.alg,
            signature: sig::sign(key.alg, &secret, msg, CTX_CHECKPOINT)?,
        })
    }

    /// Retire the tenant's signing key and start a new one. The old public key stays for
    /// verification, the old secret is dropped, and the change is signed by the old key.
    pub fn rotate_signing_key(&mut self, tenant: &str, alg: Option<Algorithm>) -> Result<String> {
        if matches!(alg, Some(Algorithm::SlhDsa128s | Algorithm::SlhDsa256s)) {
            return Err(Error::Invalid(
                "records are signed with ML-DSA-65 or -87".into(),
            ));
        }
        self.ensure_tenant(tenant)?;
        let mut new_id = String::new();
        self.change(|kek, loaded, _, bundle, secrets| {
            let entry = bundle
                .tenants
                .get_mut(tenant)
                .ok_or(Error::NotInitialised)?;
            let old = entry
                .signing_keys
                .iter_mut()
                .rev()
                .find(|k| k.active)
                .ok_or_else(|| Error::Tampered(format!("tenant {tenant}: no active key")))?;
            let old_secret = signing_secret(kek, loaded, tenant, old)?;
            let vault_id = &loaded.bundle.vault_id;
            let next = new_signing_key(kek, vault_id, tenant, alg.unwrap_or(old.alg), secrets)?;
            old.active = false;
            let mut transition = Transition {
                old_key_id: old.key_id.clone(),
                new_key_id: next.key_id.clone(),
                at: now(),
                signature: String::new(),
            };
            let msg = transition_message(vault_id, tenant, &transition);
            transition.signature = b64(&sig::sign(old.alg, &old_secret, &msg, CTX_TRANSITION)?);
            secrets.keys.remove(&old.key_id);
            new_id.clone_from(&next.key_id);
            entry.signing_keys.push(next);
            entry.transitions.push(transition);
            Ok(())
        })?;
        Ok(new_id)
    }

    /// Wrap every secret under a new key-encryption key (new passphrase, key file or key
    /// store). Keys and signatures stay as they are.
    pub fn rewrap(&mut self, new: &NewSource, apart_from: &[PathBuf]) -> Result<Source> {
        let _lock = lock(&self.dir)?;
        self.refresh()?;
        let mut apart = apart_from.to_vec();
        apart.push(self.dir.clone());
        let vault_id = self.cache.bundle.vault_id.clone();
        let (source, kek) = source::create(new, &vault_id, &apart)?;

        let old = &self.cache.file.secrets;
        let root = root_secret(&self.kek, &self.cache.bundle, old)?;
        let move_over = |purpose: &str, owner: &str, wrapped: &format::Wrapped| {
            let label = Label {
                vault_id: &vault_id,
                purpose,
                owner,
            };
            let secret = wrap::unwrap(&self.kek, &label, wrapped)
                .ok_or_else(|| Error::Tampered("a wrapped key was altered".into()))?;
            wrap(&kek, &label, &secret)
        };
        let mut secrets = Secrets {
            root: move_over(PURPOSE_ROOT, &self.cache.bundle.root.key_id, &old.root)?,
            keys: BTreeMap::new(),
            data_keys: BTreeMap::new(),
        };
        let owners =
            self.cache
                .bundle
                .checkpoint_keys
                .iter()
                .map(|k| (String::new(), k))
                .chain(
                    self.cache.bundle.tenants.iter().flat_map(|(name, t)| {
                        t.signing_keys.iter().map(move |k| (name.clone(), k))
                    }),
                );
        for (tenant, key) in owners.filter(|(_, k)| k.active) {
            let owner = format!("{tenant}\n{}", key.key_id);
            let wrapped = old
                .keys
                .get(&key.key_id)
                .ok_or_else(|| Error::Tampered("an active key has no secret".into()))?;
            secrets.keys.insert(
                key.key_id.clone(),
                move_over(PURPOSE_SIGNING, &owner, wrapped)?,
            );
        }
        for (tenant, wrapped) in &old.data_keys {
            secrets
                .data_keys
                .insert(tenant.clone(), move_over(PURPOSE_DATA, tenant, wrapped)?);
        }

        let mut bundle = self.cache.bundle.clone();
        bundle.source = source.clone();
        let file = seal(&root, bundle, secrets)?;
        store(&self.dir, &file)?;
        self.kek = kek;
        self.refresh()?;
        Ok(source)
    }

    /// The tenant's data-encryption key, for encryption inside this process only. Creates the
    /// tenant's keys on first use: only for making a new store.
    pub fn data_key(&mut self, tenant: &str) -> Result<Zeroizing<Vec<u8>>> {
        self.ensure_tenant(tenant)?;
        self.unwrap_data_key(tenant)
    }

    /// The data key of a tenant that already has keys, else `None`. Writes nothing: opening a
    /// store must never make a key that could not be the one it was encrypted with.
    pub fn existing_data_key(&mut self, tenant: &str) -> Result<Option<Zeroizing<Vec<u8>>>> {
        self.refresh()?;
        if self
            .cache
            .bundle
            .tenants
            .get(tenant)
            .is_some_and(|t| t.erasure.is_some())
        {
            return Err(erased(tenant));
        }
        if !self.cache.bundle.tenants.contains_key(tenant) {
            return Ok(None);
        }
        self.unwrap_data_key(tenant).map(Some)
    }

    /// Erase `tenant` (crypto-shredding). `message` is the erasure record to sign: it must not
    /// hold memory content. The record is signed by the tenant's active signing key, then in one
    /// committed write that key's secret and the tenant's data key are dropped, every key of the
    /// tenant is marked inactive, and the signed record is stored in the bundle. Public keys stay.
    ///
    /// Erasing an erased tenant returns the record it already has (so a crash can be finished by
    /// running the erasure again). Copies of `vault.json` made earlier still wrap the keys: see
    /// SECURITY.md.
    pub fn erase_tenant(&mut self, tenant: &str, message: &[u8]) -> Result<Erasure> {
        self.refresh()?;
        if let Some(done) = self
            .cache
            .bundle
            .tenants
            .get(tenant)
            .and_then(|t| t.erasure.clone())
        {
            return Ok(done);
        }
        if !self.cache.bundle.tenants.contains_key(tenant) {
            return Err(Error::Invalid(format!(
                "tenant {tenant} has no keys to erase"
            )));
        }
        let mut made = None;
        self.change(|kek, loaded, _, bundle, secrets| {
            let entry = bundle
                .tenants
                .get_mut(tenant)
                .ok_or(Error::NotInitialised)?;
            let key = entry
                .signing_keys
                .iter()
                .rev()
                .find(|k| k.active)
                .cloned()
                .ok_or_else(|| Error::Tampered(format!("tenant {tenant}: no active key")))?;
            let secret = signing_secret(kek, loaded, tenant, &key)?;
            let signature = sig::sign(key.alg, &secret, message, CTX_ERASURE)?;
            let record = Erasure {
                key_id: key.key_id.clone(),
                alg: key.alg,
                message: b64(message),
                signature: b64(&signature),
            };
            for k in &mut entry.signing_keys {
                k.active = false;
                secrets.keys.remove(&k.key_id);
            }
            secrets.data_keys.remove(tenant);
            entry.erasure = Some(record.clone());
            made = Some(record);
            Ok(())
        })?;
        made.ok_or_else(|| Error::Tampered(format!("tenant {tenant}: erasure was not recorded")))
    }

    fn unwrap_data_key(&self, tenant: &str) -> Result<Zeroizing<Vec<u8>>> {
        let label = Label {
            vault_id: &self.cache.bundle.vault_id,
            purpose: PURPOSE_DATA,
            owner: tenant,
        };
        self.cache
            .file
            .secrets
            .data_keys
            .get(tenant)
            .and_then(|w| wrap::unwrap(&self.kek, &label, w))
            .ok_or_else(|| Error::Tampered(format!("tenant {tenant}: the data key was altered")))
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod f11_parse;
