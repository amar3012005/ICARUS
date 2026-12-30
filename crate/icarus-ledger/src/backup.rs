//! The encrypted copy of a store that a migration leaves behind, and putting it back.
//!
//! ```text
//! "ICBACK1\0" | id[16] | u16 tenant length | tenant
//! chunk*      u32 length | sealed chunk           (files in manifest order, 1 MiB a chunk)
//! manifest    sealed: u32 count, then per file: name, u64 size, SHA-384
//! u64 offset of the manifest | "ICBACK1\0"
//! ```
//!
//! Every chunk is sealed under the tenant's data key and this backup's id, and bound to its
//! file and position. The manifest is sealed too, so file names are not readable either.

use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

use icarus_crypto::seal::{SealError, StoreKey, OVERHEAD};
use sha2::{Digest, Sha384};
use zeroize::Zeroizing;

use crate::{files, random_id, Error, RecordSigner, Result};

pub(crate) const DIR: &str = "backup";
const MAGIC: &[u8; 8] = b"ICBACK1\0";
const CHUNK: usize = 1 << 20;
const MANIFEST_MAX: u64 = 64 << 20;
const TRAILER: u64 = 16;

struct Entry {
    /// Path inside the store's folder, with `/` between its parts.
    name: String,
    size: u64,
    hash: [u8; 48],
}

fn altered(what: &str) -> Error {
    Error::StoreTampered(format!("the backup {what}"))
}

fn refused(e: SealError) -> Error {
    match e {
        SealError::WrongKey => Error::WrongKey("this backup was made under another key".into()),
        SealError::Failed => Error::Io("encryption failed".into()),
        SealError::Unknown | SealError::Altered => altered("was altered"),
    }
}

/// The files below `dir` as paths relative to it, sorted. `skip` leaves out entries of `dir`
/// itself. A link is refused: copying or removing it would not do what it seems to.
pub(crate) fn walk(dir: &Path, skip: &dyn Fn(&str) -> bool) -> Result<Vec<String>> {
    fn visit(
        dir: &Path,
        prefix: &str,
        skip: &dyn Fn(&str) -> bool,
        out: &mut Vec<String>,
    ) -> Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_str().ok_or_else(|| {
                Error::Invalid("the store's folder holds a name that is not text".into())
            })?;
            if prefix.is_empty() && skip(name) {
                continue;
            }
            let path = format!("{prefix}{name}");
            let kind = entry.file_type()?;
            if kind.is_dir() {
                visit(&entry.path(), &format!("{path}/"), skip, out)?;
            } else if kind.is_file() {
                out.push(path);
            } else {
                return Err(Error::Invalid(format!(
                    "{path} in the store's folder is a link or a device; nothing was changed"
                )));
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    visit(dir, "", skip, &mut out)?;
    out.sort();
    Ok(out)
}

/// Read until `buf` is full or the file ends.
fn fill(file: &mut File, buf: &mut [u8]) -> Result<usize> {
    let mut at = 0;
    while at < buf.len() {
        match file.read(&mut buf[at..]) {
            Ok(0) => break,
            Ok(n) => at += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(at)
}

/// Size and SHA-384 of a file.
pub(crate) fn measure(path: &Path) -> Result<(u64, [u8; 48])> {
    let mut file = File::open(path)?;
    let mut hash = Sha384::new();
    let mut buf = Zeroizing::new(vec![0; CHUNK]);
    let mut size = 0;
    loop {
        let n = fill(&mut file, &mut buf)?;
        if n == 0 {
            return Ok((size, hash.finalize().into()));
        }
        hash.update(&buf[..n]);
        size += n as u64;
    }
}

fn private() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

fn private_dir(path: &Path) -> Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)?;
    Ok(())
}

/// Copy the files of `dir` that `skip` does not leave out into one encrypted file in
/// `dir/backup`, and read it back before saying it is there.
pub(crate) fn create(
    dir: &Path,
    tenant: &str,
    data_key: &[u8],
    skip: &dyn Fn(&str) -> bool,
) -> Result<PathBuf> {
    let folder = dir.join(DIR);
    private_dir(&folder)?;
    let id = random_id()?;
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let tag: String = id[..4].iter().map(|b| format!("{b:02x}")).collect();
    let path = folder.join(format!("{seconds}-{tag}.icbak"));
    let part = folder.join(format!("{seconds}-{tag}.part"));
    write_to(dir, tenant, data_key, skip, &id, &part)?;
    // A backup that cannot be read back is no backup.
    read(&part, data_key, tenant, None)?;
    std::fs::rename(&part, &path)?;
    files::sync_dir(&folder)?;
    files::sync_dir(dir)?;
    Ok(path)
}

/// Write the store of `dir` as an encrypted backup to the new file `out`, read it back, and only
/// then give it its name. For `icarus export`: the file is never written over, and a partial one
/// never carries the name.
pub(crate) fn export(
    dir: &Path,
    tenant: &str,
    data_key: &[u8],
    skip: &dyn Fn(&str) -> bool,
    out: &Path,
) -> Result<()> {
    let mut part_name = out.as_os_str().to_owned();
    part_name.push(".part");
    let part = PathBuf::from(part_name);
    let id = random_id()?;
    write_to(dir, tenant, data_key, skip, &id, &part)?;
    read(&part, data_key, tenant, None)?;
    std::fs::rename(&part, out)?;
    if let Some(parent) = out.parent().filter(|p| !p.as_os_str().is_empty()) {
        files::sync_dir(parent)?;
    }
    Ok(())
}

/// Seal every file of `dir` that `skip` does not leave out into `part`, and sync it.
fn write_to(
    dir: &Path,
    tenant: &str,
    data_key: &[u8],
    skip: &dyn Fn(&str) -> bool,
    id: &[u8; 16],
    part: &Path,
) -> Result<()> {
    let names = walk(dir, skip)?;
    let key = StoreKey::new(data_key, id, tenant);

    let mut out = private().open(part)?;
    let mut header = MAGIC.to_vec();
    header.extend_from_slice(id);
    header.extend_from_slice(&(tenant.len() as u16).to_le_bytes());
    header.extend_from_slice(tenant.as_bytes());
    out.write_all(&header)?;
    let mut at = header.len() as u64;

    let mut entries = Vec::with_capacity(names.len());
    let mut buf = Zeroizing::new(vec![0; CHUNK]);
    for (n, name) in names.into_iter().enumerate() {
        let mut file = File::open(dir.join(&name))?;
        let mut hash = Sha384::new();
        let mut size = 0u64;
        for chunk in 0u32.. {
            let read = fill(&mut file, &mut buf)?;
            if read == 0 {
                break;
            }
            hash.update(&buf[..read]);
            size += read as u64;
            let sealed = key
                .seal(
                    &[b"backup", &(n as u32).to_le_bytes(), &chunk.to_le_bytes()],
                    &buf[..read],
                )
                .map_err(refused)?;
            out.write_all(&(sealed.len() as u32).to_le_bytes())?;
            out.write_all(&sealed)?;
            at += 4 + sealed.len() as u64;
            if read < CHUNK {
                break;
            }
        }
        entries.push(Entry {
            name,
            size,
            hash: hash.finalize().into(),
        });
    }

    let mut manifest = Zeroizing::new((entries.len() as u32).to_le_bytes().to_vec());
    for entry in &entries {
        files::push_bytes(&mut manifest, entry.name.as_bytes());
        manifest.extend_from_slice(&entry.size.to_le_bytes());
        manifest.extend_from_slice(&entry.hash);
    }
    let sealed = key
        .seal(&[b"backup-manifest"], &manifest)
        .map_err(refused)?;
    out.write_all(&sealed)?;
    out.write_all(&at.to_le_bytes())?;
    out.write_all(MAGIC)?;
    out.sync_all()?;
    drop(out);
    Ok(())
}

/// The tenant a backup says it is of. Proven only when it opens with that tenant's key.
fn header(file: &mut File) -> Result<([u8; 16], String, u64)> {
    let mut fixed = [0; 26];
    if fill(file, &mut fixed)? != fixed.len() || &fixed[..8] != MAGIC {
        return Err(altered(
            "is not one, or of a format this build does not know",
        ));
    }
    let mut id = [0; 16];
    id.copy_from_slice(&fixed[8..24]);
    let length = u16::from_le_bytes([fixed[24], fixed[25]]) as usize;
    let mut tenant = vec![0; length.min(64)];
    if length > 64 || fill(file, &mut tenant)? != length {
        return Err(altered("has a broken header"));
    }
    let tenant = String::from_utf8(tenant).map_err(|_| altered("has a broken header"))?;
    Ok((id, tenant, (fixed.len() + length) as u64))
}

/// Check every byte of a backup, writing the files below `into` when it is given.
pub(crate) fn read(path: &Path, data_key: &[u8], tenant: &str, into: Option<&Path>) -> Result<()> {
    let mut file = File::open(path)?;
    let (id, named, start) = header(&mut file)?;
    if named != tenant {
        return Err(altered("is of another tenant"));
    }
    let key = StoreKey::new(data_key, &id, tenant);

    let end = file.seek(SeekFrom::End(0))?;
    let cut = || altered("was cut short");
    let trailer_at = end.checked_sub(TRAILER).ok_or_else(cut)?;
    file.seek(SeekFrom::Start(trailer_at))?;
    let mut trailer = [0; TRAILER as usize];
    if fill(&mut file, &mut trailer)? != trailer.len() || &trailer[8..] != MAGIC {
        return Err(cut());
    }
    let mut offset = [0; 8];
    offset.copy_from_slice(&trailer[..8]);
    let manifest_at = u64::from_le_bytes(offset);
    if manifest_at < start || manifest_at > trailer_at || trailer_at - manifest_at > MANIFEST_MAX {
        return Err(altered("was altered"));
    }
    file.seek(SeekFrom::Start(manifest_at))?;
    let mut sealed = vec![0; (trailer_at - manifest_at) as usize];
    if fill(&mut file, &mut sealed)? != sealed.len() {
        return Err(cut());
    }
    let manifest = key.open(&[b"backup-manifest"], &sealed).map_err(refused)?;
    let mut c = files::Cursor(&manifest);
    let broken = || altered("has a broken list of files");
    let count = c.u32().ok_or_else(broken)?;
    let mut entries = Vec::new();
    for _ in 0..count {
        let name = c.bytes().ok_or_else(broken)?;
        let name = String::from_utf8(name.to_vec()).map_err(|_| broken())?;
        let size = c.u64().ok_or_else(broken)?;
        let mut hash = [0; 48];
        hash.copy_from_slice(c.take(48).ok_or_else(broken)?);
        if name.is_empty()
            || !Path::new(&name)
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
        {
            return Err(broken());
        }
        entries.push(Entry { name, size, hash });
    }
    if !c.is_empty() {
        return Err(broken());
    }

    file.seek(SeekFrom::Start(start))?;
    let mut at = start;
    for (n, entry) in entries.iter().enumerate() {
        let mut out = match into {
            None => None,
            Some(root) => {
                let target = root.join(&entry.name);
                if let Some(parent) = target.parent() {
                    private_dir(parent)?;
                }
                Some(private().open(target)?)
            }
        };
        let mut hash = Sha384::new();
        let mut left = entry.size;
        let mut chunk = 0u32;
        while left > 0 {
            let plain = left.min(CHUNK as u64) as usize;
            let mut length = [0; 4];
            if fill(&mut file, &mut length)? != 4
                || u32::from_le_bytes(length) as usize != plain + OVERHEAD
            {
                return Err(altered("was altered"));
            }
            let mut sealed = vec![0; plain + OVERHEAD];
            if fill(&mut file, &mut sealed)? != sealed.len() {
                return Err(cut());
            }
            let data = key
                .open(
                    &[b"backup", &(n as u32).to_le_bytes(), &chunk.to_le_bytes()],
                    &sealed,
                )
                .map_err(refused)?;
            hash.update(&data[..]);
            if let Some(out) = &mut out {
                out.write_all(&data)?;
            }
            at += 4 + sealed.len() as u64;
            left -= plain as u64;
            chunk += 1;
        }
        let found: [u8; 48] = hash.finalize().into();
        if found != entry.hash {
            return Err(altered("does not hold what it lists"));
        }
        if let Some(out) = out {
            out.sync_all()?;
        }
    }
    if at != manifest_at {
        return Err(altered("holds bytes its list does not account for"));
    }
    Ok(())
}

/// Put the store a backup holds back, as it was, into `into/<tenant>`. `into` must be empty or
/// not there: nothing is ever written over. Returns the tenant.
///
/// What comes back is the store before the migration, so it is **not encrypted**.
pub fn restore_backup(signer: &mut dyn RecordSigner, backup: &Path, into: &Path) -> Result<String> {
    let (_, tenant, _) = header(&mut File::open(backup)?)?;
    if tenant.is_empty()
        || !tenant
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(altered("names an impossible tenant"));
    }
    match std::fs::read_dir(into) {
        Ok(mut entries) => {
            if entries.next().is_some() {
                return Err(Error::Invalid(format!(
                    "{} is not empty; a backup is restored into a new folder",
                    into.display()
                )));
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let key = signer.data_key(&tenant, false)?;
    // Everything is checked before anything is written.
    read(backup, &key, &tenant, None)?;
    let target = into.join(&tenant);
    private_dir(&target)?;
    if let Err(e) = read(backup, &key, &tenant, Some(&target)) {
        let _ = std::fs::remove_dir_all(&target);
        return Err(e);
    }
    Ok(tenant)
}
