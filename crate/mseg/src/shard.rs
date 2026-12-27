//! Multi-tenant shard (SPEC §4): one `.mseg`/`.vec`/`.txt` triple per org, under
//! `data_root/<org_id>/`, guarded by an advisory lock so two handles never write the same
//! files concurrently.
//!
//! Locking note (SPEC §4.3 specifies `fcntl F_SETLK`): POSIX `fcntl` record locks are owned
//! by the *process*, so a second open of the same shard within one process would not
//! conflict — defeating the guard for the common same-process double-open bug. We use
//! `flock(LOCK_EX|LOCK_NB)` instead, which gives the same cross-process exclusion **and**
//! detects a second open file description in the same process. This is a strictly stronger
//! guarantee; the on-disk format is unchanged.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use mseg_format::{MsegError, Result};

use crate::segment::Segment;

/// Fixed segment name within a shard directory.
const SEGMENT_NAME: &str = "shard";
/// Lock file name within a shard directory.
const LOCK_NAME: &str = "shard.lock";
/// Max org_id length (SPEC §4.2).
const MAX_ORG_ID: usize = 64;

/// Validate `org_id` against SPEC §4.2: `[a-zA-Z0-9_-]{1,64}`. The charset alone rejects
/// path traversal (`.`, `/`, `\`, `..` all contain disallowed bytes).
fn validate_org_id(org_id: &str) -> Result<()> {
    if org_id.is_empty() || org_id.len() > MAX_ORG_ID {
        return Err(MsegError::InvalidOrgId(org_id.to_string()));
    }
    if !org_id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(MsegError::InvalidOrgId(org_id.to_string()));
    }
    Ok(())
}

/// Acquire an exclusive, non-blocking advisory lock on `file`. Returns `Err(ShardLocked)`
/// if another file description (this or another process) already holds it.
#[cfg(unix)]
fn try_lock_exclusive(file: &File) -> Result<()> {
    use std::os::unix::io::AsRawFd;
    // SAFETY: `fd` is a valid open descriptor owned by `file` for the call's duration.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        Ok(())
    } else {
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN => {
                Err(MsegError::ShardLocked)
            }
            _ => Err(MsegError::Io(err)),
        }
    }
}

#[cfg(unix)]
fn unlock(file: &File) {
    use std::os::unix::io::AsRawFd;
    // SAFETY: valid fd; LOCK_UN cannot fail meaningfully and we ignore the result on drop.
    unsafe {
        libc::flock(file.as_raw_fd(), libc::LOCK_UN);
    }
}

/// Windows uses `LockFileEx` through `fs2`. It is non-blocking and non-reentrant across
/// independently opened handles, preserving the same double-open protection as Unix `flock`.
#[cfg(windows)]
fn try_lock_exclusive(file: &File) -> Result<()> {
    use fs2::FileExt;
    match file.try_lock_exclusive() {
        Ok(()) => Ok(()),
        Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
            Err(MsegError::ShardLocked)
        }
        Err(error) => Err(MsegError::Io(error)),
    }
}

#[cfg(windows)]
fn unlock(file: &File) {
    // Keep the call on fs2's cross-platform trait, matching `try_lock_exclusive` above: the
    // inherent `std::fs::File::unlock` would otherwise shadow the trait method.
    let _ = fs2::FileExt::unlock(file);
}

#[cfg(not(any(unix, windows)))]
fn try_lock_exclusive(_file: &File) -> Result<()> {
    Err(MsegError::Corrupt(
        "shard lock unsupported on this platform".into(),
    ))
}

#[cfg(not(any(unix, windows)))]
fn unlock(_file: &File) {}

/// Take the writer lock of a shard directory.
fn lock(dir: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false) // lock file content is irrelevant; never truncate
        .open(dir.join(LOCK_NAME))?;
    try_lock_exclusive(&file)?;
    Ok(file)
}

/// The writer lock of a shard folder, held until it is dropped.
pub struct DirLock(File);

impl Drop for DirLock {
    fn drop(&mut self) {
        unlock(&self.0);
    }
}

/// What a shard folder holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Form {
    /// No store yet.
    Empty,
    /// Plain files, as ICARUS wrote them before encryption.
    Plain,
    /// An encrypted store.
    Sealed,
    /// Both, which only an unfinished migration or someone outside can leave.
    Both,
}

/// One org's shard: an exclusive lock plus its [`Segment`]. CRUD is delegated to the
/// segment; the lock is held for the shard's lifetime and released on drop (SPEC §4.3).
pub struct Shard {
    org_id: String,
    dir: PathBuf,
    lock_file: File,
    segment: Segment,
}

impl Shard {
    /// Open the shard for `org_id` under `data_root`, creating an empty segment of dimension
    /// `dim` if none exists yet. `dim` is used only on first creation; for an existing shard
    /// the dimension comes from its file header.
    pub fn open(data_root: &Path, org_id: &str, dim: usize) -> Result<Shard> {
        validate_org_id(org_id)?;
        let dir = data_root.join(org_id);
        if crate::segment::is_sealed_shard(&dir) {
            return Err(MsegError::WrongKey(
                "this store is encrypted; open it with its key".into(),
            ));
        }
        std::fs::create_dir_all(&dir)?;

        // acquire the lock BEFORE touching the segment files.
        let lock_file = lock(&dir)?;

        let segment = if dir.join(format!("{SEGMENT_NAME}.amr")).exists() {
            Segment::open(&dir, SEGMENT_NAME)?
        } else {
            // `create` truncates its files. With the slot file gone and the rest still here,
            // creating would destroy what is left.
            for ext in ["vec", "txt", "edg"] {
                if dir.join(format!("{SEGMENT_NAME}.{ext}")).exists() {
                    return Err(MsegError::Corrupt(format!(
                        "{SEGMENT_NAME}.amr is missing but {SEGMENT_NAME}.{ext} is there; \
                         nothing was changed"
                    )));
                }
            }
            Segment::create(&dir, SEGMENT_NAME, dim)?
        };

        Ok(Shard {
            org_id: org_id.to_string(),
            dir,
            lock_file,
            segment,
        })
    }

    /// Lock the folder of `org_id` without opening what is in it. The folder must be there.
    pub fn lock(data_root: &Path, org_id: &str) -> Result<DirLock> {
        validate_org_id(org_id)?;
        lock(&data_root.join(org_id)).map(DirLock)
    }

    /// What the folder of `org_id` holds. Reads nothing and changes nothing.
    pub fn form(data_root: &Path, org_id: &str) -> Result<Form> {
        validate_org_id(org_id)?;
        let dir = data_root.join(org_id);
        let plain = ["amr", "vec", "txt", "edg"]
            .iter()
            .any(|ext| dir.join(format!("{SEGMENT_NAME}.{ext}")).exists());
        Ok(match (plain, crate::segment::is_sealed_shard(&dir)) {
            (false, false) => Form::Empty,
            (true, false) => Form::Plain,
            (false, true) => Form::Sealed,
            (true, true) => Form::Both,
        })
    }

    /// Open the encrypted shard of `org_id` with its data key. `new_store` is the id a store
    /// that does not exist yet is created under; with `None` nothing is ever created.
    pub fn open_sealed(
        data_root: &Path,
        org_id: &str,
        dim: usize,
        data_key: &[u8],
        new_store: Option<[u8; 16]>,
    ) -> Result<Shard> {
        validate_org_id(org_id)?;
        let dir = data_root.join(org_id);
        if !crate::segment::is_sealed_shard(&dir) {
            if ["amr", "vec", "txt", "edg"]
                .iter()
                .any(|ext| dir.join(format!("{SEGMENT_NAME}.{ext}")).exists())
            {
                return Err(MsegError::Corrupt(
                    "this store is not encrypted yet; migrate it first. Nothing was changed".into(),
                ));
            }
            if new_store.is_none() {
                return Err(MsegError::Corrupt(format!(
                    "there is no encrypted store for {org_id}; nothing was created"
                )));
            }
        }
        std::fs::create_dir_all(&dir)?;
        let lock_file = lock(&dir)?;

        // Looked at again now that the lock is held.
        let segment = match new_store {
            _ if crate::segment::is_sealed_shard(&dir) => {
                Segment::open_sealed(&dir, SEGMENT_NAME, data_key, org_id)?
            }
            Some(store) => {
                Segment::create_sealed(&dir, SEGMENT_NAME, dim, data_key, org_id, store)?
            }
            None => {
                return Err(MsegError::Corrupt(format!(
                    "there is no encrypted store for {org_id}; nothing was created"
                )))
            }
        };

        Ok(Shard {
            org_id: org_id.to_string(),
            dir,
            lock_file,
            segment,
        })
    }

    pub fn org_id(&self) -> &str {
        &self.org_id
    }
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Read access to the underlying segment.
    pub fn segment_ref(&self) -> &Segment {
        &self.segment
    }

    /// Mutable access to the underlying segment for CRUD (`insert`/`get`/`delete`/`recall`).
    pub fn segment(&mut self) -> &mut Segment {
        &mut self.segment
    }
}

impl Drop for Shard {
    fn drop(&mut self) {
        // flush data, then release the advisory lock (SPEC §4.3 Shard::drop).
        let _ = self.segment.close();
        unlock(&self.lock_file);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_bad_org_ids() {
        for bad in ["", "../etc", "a/b", "a.b", "with space", &"x".repeat(65)] {
            assert!(validate_org_id(bad).is_err(), "should reject {bad:?}");
        }
        for ok in ["org1", "ACME-Corp_42", "a", &"y".repeat(64)] {
            assert!(validate_org_id(ok).is_ok(), "should accept {ok:?}");
        }
    }
}
