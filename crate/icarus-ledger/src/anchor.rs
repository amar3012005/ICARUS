//! The rollback anchor: the latest (epoch, head) of a store, kept outside the store.
//!
//! The files of a store can all be replaced by an older, perfectly signed copy of themselves.
//! Only something that is not in the store can tell. The anchor is not signed: whoever can
//! write it can also delete it, and a missing anchor is reported as "rollback not checked".

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use icarus_crypto::vault;
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::message::{sha384, Hash};

pub const FORMAT: &str = "icarus.anchor.v1";

/// Where the anchors of this process are kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnchorPlace {
    /// Nowhere: rollback is not checked.
    Nowhere,
    /// One file per store in this folder.
    Folder(PathBuf),
    /// The OS key store (macOS and Windows), with the folder as a second copy for when the
    /// key store does not answer.
    Keychain(PathBuf),
}

fn var(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

impl AnchorPlace {
    /// `ICARUS_ANCHOR_DIR` if set. Else the OS key store on macOS and Windows, and elsewhere a
    /// folder in the user's state directory: outside the store and outside the ICARUS home.
    pub fn from_env() -> Self {
        if let Some(dir) = var("ICARUS_ANCHOR_DIR") {
            return Self::Folder(dir);
        }
        let state = if cfg!(windows) {
            var("LOCALAPPDATA")
        } else {
            var("XDG_STATE_HOME")
                .filter(|p| p.is_absolute())
                .or_else(|| var("HOME").map(|home| home.join(".local/state")))
        };
        match state {
            Some(state) if vault::keychain_supported() => {
                Self::Keychain(state.join("icarus/anchors"))
            }
            Some(state) => Self::Folder(state.join("icarus/anchors")),
            None => Self::Nowhere,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Anchor {
    pub format: String,
    pub tenant: String,
    /// The store's UUID, in hex.
    pub store: String,
    pub epoch: u64,
    /// The audit head after write number `epoch`, in hex.
    pub head: String,
    /// The fingerprint of the vault's root key.
    pub root: String,
    pub vault_generation: u64,
}

/// What the anchor says about a store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnchorStatus {
    /// There is no anchor to compare with, or it cannot be read.
    NotChecked(String),
    /// The store has everything the anchor has seen. `epoch` is the anchor's.
    Matches { epoch: u64 },
    /// The store, or its vault, is older than or different from what the anchor saw.
    RolledBack(String),
    /// An anchor is kept for this store but it is not one ICARUS wrote, so a rollback cannot
    /// be ruled out.
    Damaged(String),
}

/// A kept anchor that could not be used.
#[derive(Debug, Clone)]
pub struct Unread {
    /// The anchor was read and is not an anchor. Otherwise it could not be read at all.
    pub damaged: bool,
    pub why: String,
}

impl From<Error> for Unread {
    fn from(e: Error) -> Self {
        match e {
            Error::Invalid(why) => Self { damaged: true, why },
            other => Self {
                damaged: false,
                why: other.to_string(),
            },
        }
    }
}

impl Default for AnchorStatus {
    fn default() -> Self {
        Self::NotChecked("the anchor has not been read".into())
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// What is true of the store being judged.
pub struct Seen<'a> {
    pub tenant: &'a str,
    pub store: &'a [u8; 16],
    pub epoch: u64,
    /// The head after write number `anchor.epoch`, if the store gets that far.
    pub head_then: Option<Hash>,
    /// Root fingerprint and generation of the vault, if it can be read.
    pub vault: Option<(String, u64)>,
}

impl Anchor {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let anchor: Self = serde_json::from_slice(bytes)
            .map_err(|e| Error::Invalid(format!("not an ICARUS anchor: {e}")))?;
        if anchor.format != FORMAT {
            return Err(Error::Invalid(format!(
                "anchor format {} is not supported by this version",
                anchor.format
            )));
        }
        Ok(anchor)
    }

    pub fn to_json(&self) -> String {
        // A struct of strings and numbers always serializes.
        serde_json::to_string_pretty(self).unwrap_or_default() + "\n"
    }

    pub fn judge(&self, seen: &Seen<'_>) -> AnchorStatus {
        let rolled = |why: String| AnchorStatus::RolledBack(why);
        if self.tenant != seen.tenant {
            return rolled(format!("the anchor is of tenant {}", self.tenant));
        }
        if self.store != hex(seen.store) {
            return rolled("the anchor saw another store here: this one replaced it".into());
        }
        if let Some((root, generation)) = &seen.vault {
            if self.root != *root {
                return rolled("the key vault is not the one the anchor saw".into());
            }
            if *generation < self.vault_generation {
                return rolled("the key vault is older than the one the anchor saw".into());
            }
        }
        if seen.epoch < self.epoch {
            return rolled(format!(
                "the store is at write {}, the anchor has seen write {}: an older copy was put \
                 back",
                seen.epoch, self.epoch
            ));
        }
        if seen.head_then.map(|h| hex(&h)) != Some(self.head.clone()) {
            return rolled(format!(
                "the store's history differs from what the anchor saw at write {}",
                self.epoch
            ));
        }
        AnchorStatus::Matches { epoch: self.epoch }
    }
}

/// The anchor of one store.
#[derive(Debug, Clone)]
pub struct Slot {
    file: Option<PathBuf>,
    account: Option<String>,
}

impl Slot {
    /// Anchors are found by where the store is, so that a new store put in its place is noticed.
    pub fn of(place: &AnchorPlace, data_root: &Path, tenant: &str) -> Self {
        let root = fs::canonicalize(data_root).unwrap_or_else(|_| data_root.to_path_buf());
        let mut key = root.as_os_str().as_encoded_bytes().to_vec();
        key.push(0);
        key.extend_from_slice(tenant.as_bytes());
        let name = hex(&sha384(&key)[..16]);
        let in_folder = |dir: &Path| Some(dir.join(format!("{name}.json")));
        match place {
            AnchorPlace::Nowhere => Self {
                file: None,
                account: None,
            },
            AnchorPlace::Folder(dir) => Self {
                file: in_folder(dir),
                account: None,
            },
            AnchorPlace::Keychain(dir) => Self {
                file: in_folder(dir),
                account: Some(format!("anchor-{name}")),
            },
        }
    }

    pub fn is_nowhere(&self) -> bool {
        self.file.is_none() && self.account.is_none()
    }

    /// The stored anchor. `Ok(None)` when there is none, `Err` when there is one that cannot
    /// be read. Of two copies the one that has seen more counts.
    pub fn read(&self) -> Result<Option<Anchor>> {
        let mut found: Option<Anchor> = None;
        let mut broken = None;
        let mut take = |bytes: &[u8]| {
            // An empty or zeroed file is not "no anchor": a missing anchor is never made by
            // reading, and an emptied one would switch the rollback check off. It is damaged,
            // which writes refuse until `anchor accept` replaces it (F11 finding).
            if bytes.iter().all(|b| *b == 0 || b.is_ascii_whitespace()) {
                broken = Some(Error::Invalid("the rollback anchor is empty".into()));
                return;
            }
            match Anchor::parse(bytes) {
                Ok(anchor) => {
                    if found.as_ref().is_none_or(|f| anchor.epoch > f.epoch) {
                        found = Some(anchor);
                    }
                }
                Err(e) => broken = Some(e),
            }
        };
        if let Some(account) = &self.account {
            if let Ok(bytes) = vault::note_get(account) {
                take(&bytes);
            }
        }
        if let Some(file) = &self.file {
            match fs::read(file) {
                Ok(bytes) => take(&bytes),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        match (found, broken) {
            (Some(anchor), _) => Ok(Some(anchor)),
            (None, Some(e)) => Err(e),
            (None, None) => Ok(None),
        }
    }

    /// Replace the stored anchor. `durable` waits until it is on disk.
    pub fn write(&self, anchor: &Anchor, durable: bool) -> Result<()> {
        let bytes = anchor.to_json();
        let in_key_store = self
            .account
            .as_ref()
            .map(|account| vault::note_set(account, bytes.as_bytes()));
        if let Some(file) = &self.file {
            let dir = file
                .parent()
                .ok_or_else(|| Error::Io("the anchor has no folder".into()))?;
            private_dir(dir)?;
            let next = file.with_extension(format!("tmp-{}", std::process::id()));
            let mut options = fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut out = options.open(&next)?;
            out.write_all(bytes.as_bytes())?;
            if durable {
                out.sync_all()?;
            }
            drop(out);
            fs::rename(&next, file)?;
            if durable {
                crate::files::sync_dir(dir)?;
            }
        } else if let Some(written) = in_key_store {
            written?;
        }
        Ok(())
    }

    /// Forget the anchor: for a store that is deleted on purpose.
    pub fn remove(&self) -> Result<()> {
        if let Some(account) = &self.account {
            // Nothing there is as good as removed.
            let _ = vault::note_delete(account);
        }
        if let Some(file) = &self.file {
            match fs::remove_file(file) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
        Ok(())
    }
}

fn private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}
