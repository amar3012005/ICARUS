//! Who signs, and where the public keys are.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use icarus_crypto::sig::Algorithm;
use icarus_crypto::vault::{self, Credentials, Erasure, Signed, Vault};
use zeroize::Zeroizing;

use crate::anchor::AnchorPlace;
use crate::error::{Error, Result};

pub trait RecordSigner {
    /// The key the next signature of `tenant` is made with. It is part of what is signed.
    fn signing_key(&mut self, tenant: &str) -> Result<(String, Algorithm)>;
    fn sign(&mut self, tenant: &str, msg: &[u8]) -> Result<Signed>;
    /// Sign an audit entry of `tenant`.
    fn sign_audit(&mut self, tenant: &str, msg: &[u8]) -> Result<Signed>;
    /// Sign an audit checkpoint with the vault's checkpoint key.
    fn sign_checkpoint(&mut self, msg: &[u8]) -> Result<Signed>;
    /// The key `tenant`'s store is encrypted with. `create` makes the tenant's keys if there
    /// are none, which only a new store may ask for; otherwise their absence is a wrong key.
    fn data_key(&mut self, tenant: &str, create: bool) -> Result<Zeroizing<Vec<u8>>>;
    /// Erase `tenant`: sign `msg` as its erasure record, then destroy its keys. Signers that
    /// cannot do it refuse.
    fn erase(&mut self, _tenant: &str, _msg: &[u8]) -> Result<Erasure> {
        Err(Error::Io("this signer cannot erase a tenant".into()))
    }
    /// The erasure record of `tenant`, if it was erased.
    fn erasure(&mut self, _tenant: &str) -> Result<Option<Erasure>> {
        Err(Error::Io("this signer cannot read erasure records".into()))
    }
}

fn no_key(tenant: &str) -> Error {
    Error::WrongKey(format!(
        "this vault holds no key for tenant {tenant}: it is not the vault this store was made with"
    ))
}

impl RecordSigner for Vault {
    fn signing_key(&mut self, tenant: &str) -> Result<(String, Algorithm)> {
        Ok(Vault::signing_key(self, tenant)?)
    }
    fn sign(&mut self, tenant: &str, msg: &[u8]) -> Result<Signed> {
        Ok(self.sign_record(tenant, msg)?)
    }
    fn sign_audit(&mut self, tenant: &str, msg: &[u8]) -> Result<Signed> {
        Ok(Vault::sign_audit(self, tenant, msg)?)
    }
    fn sign_checkpoint(&mut self, msg: &[u8]) -> Result<Signed> {
        Ok(Vault::sign_checkpoint(self, msg)?)
    }
    fn data_key(&mut self, tenant: &str, create: bool) -> Result<Zeroizing<Vec<u8>>> {
        if create {
            return Ok(Vault::data_key(self, tenant)?);
        }
        self.existing_data_key(tenant)?
            .ok_or_else(|| no_key(tenant))
    }
    fn erase(&mut self, tenant: &str, msg: &[u8]) -> Result<Erasure> {
        Ok(Vault::erase_tenant(self, tenant, msg)?)
    }
    fn erasure(&mut self, tenant: &str) -> Result<Option<Erasure>> {
        Ok(Vault::erasure_of(self, tenant)?)
    }
}

impl RecordSigner for Arc<Mutex<Vault>> {
    fn signing_key(&mut self, tenant: &str) -> Result<(String, Algorithm)> {
        let mut vault = self
            .lock()
            .map_err(|_| Error::Io("the vault is unusable".into()))?;
        RecordSigner::signing_key(&mut *vault, tenant)
    }
    fn sign(&mut self, tenant: &str, msg: &[u8]) -> Result<Signed> {
        let mut vault = self
            .lock()
            .map_err(|_| Error::Io("the vault is unusable".into()))?;
        RecordSigner::sign(&mut *vault, tenant, msg)
    }
    fn sign_audit(&mut self, tenant: &str, msg: &[u8]) -> Result<Signed> {
        let mut vault = self
            .lock()
            .map_err(|_| Error::Io("the vault is unusable".into()))?;
        RecordSigner::sign_audit(&mut *vault, tenant, msg)
    }
    fn sign_checkpoint(&mut self, msg: &[u8]) -> Result<Signed> {
        let mut vault = self
            .lock()
            .map_err(|_| Error::Io("the vault is unusable".into()))?;
        RecordSigner::sign_checkpoint(&mut *vault, msg)
    }
    fn data_key(&mut self, tenant: &str, create: bool) -> Result<Zeroizing<Vec<u8>>> {
        let mut vault = self
            .lock()
            .map_err(|_| Error::Io("the vault is unusable".into()))?;
        RecordSigner::data_key(&mut *vault, tenant, create)
    }
    fn erase(&mut self, tenant: &str, msg: &[u8]) -> Result<Erasure> {
        let mut vault = self
            .lock()
            .map_err(|_| Error::Io("the vault is unusable".into()))?;
        RecordSigner::erase(&mut *vault, tenant, msg)
    }
    fn erasure(&mut self, tenant: &str) -> Result<Option<Erasure>> {
        let mut vault = self
            .lock()
            .map_err(|_| Error::Io("the vault is unusable".into()))?;
        RecordSigner::erasure(&mut *vault, tenant)
    }
}

/// Where the vault of a store is, the root key it must have, and where rollback anchors are.
#[derive(Debug, Clone)]
pub struct KeyLocation {
    pub dir: PathBuf,
    pub pin: Option<String>,
    pub anchors: AnchorPlace,
}

impl KeyLocation {
    /// `$ICARUS_HOME/keys` (else `~/.icarus/keys`), pinned by `ICARUS_ROOT_FINGERPRINT`, with
    /// anchors where [`AnchorPlace::from_env`] says.
    pub fn from_env() -> Result<Self> {
        Ok(Self {
            dir: vault::default_dir()
                .ok_or_else(|| Error::Invalid("no home folder: set ICARUS_HOME".into()))?,
            pin: vault::pin_from_env(),
            anchors: AnchorPlace::from_env(),
        })
    }
}

/// The vault of `keys`, opened when something first has to be signed, with the passphrase or
/// key file from the environment. It never asks anyone.
pub struct EnvSigner {
    keys: KeyLocation,
    apart_from: Vec<PathBuf>,
    vault: Option<Vault>,
}

impl EnvSigner {
    pub fn new(keys: KeyLocation, data_root: &Path) -> Self {
        let mut apart_from = vec![data_root.to_path_buf()];
        apart_from.extend(keys.dir.parent().map(Path::to_path_buf));
        Self {
            keys,
            apart_from,
            vault: None,
        }
    }

    fn with<T>(&mut self, op: impl Fn(&mut Vault) -> vault::Result<T>) -> Result<T> {
        if let Some(open) = &mut self.vault {
            match op(open) {
                // Re-wrapped by another process since it was opened: open it again.
                Err(vault::Error::WrongSecret | vault::Error::Locked(_)) => self.vault = None,
                other => return Ok(other?),
            }
        }
        let open = Vault::open(
            &self.keys.dir,
            &Credentials::from_env(),
            &self.apart_from,
            self.keys.pin.as_deref(),
        )?;
        Ok(op(self.vault.insert(open))?)
    }
}

impl RecordSigner for EnvSigner {
    fn signing_key(&mut self, tenant: &str) -> Result<(String, Algorithm)> {
        self.with(|v| v.signing_key(tenant))
    }
    fn sign(&mut self, tenant: &str, msg: &[u8]) -> Result<Signed> {
        self.with(|v| v.sign_record(tenant, msg))
    }
    fn sign_audit(&mut self, tenant: &str, msg: &[u8]) -> Result<Signed> {
        self.with(|v| v.sign_audit(tenant, msg))
    }
    fn sign_checkpoint(&mut self, msg: &[u8]) -> Result<Signed> {
        self.with(|v| v.sign_checkpoint(msg))
    }
    fn data_key(&mut self, tenant: &str, create: bool) -> Result<Zeroizing<Vec<u8>>> {
        if create {
            return self.with(|v| v.data_key(tenant));
        }
        self.with(|v| v.existing_data_key(tenant))?
            .ok_or_else(|| no_key(tenant))
    }
    fn erase(&mut self, tenant: &str, msg: &[u8]) -> Result<Erasure> {
        self.with(|v| v.erase_tenant(tenant, msg))
    }
    fn erasure(&mut self, tenant: &str) -> Result<Option<Erasure>> {
        self.with(|v| v.erasure_of(tenant))
    }
}
