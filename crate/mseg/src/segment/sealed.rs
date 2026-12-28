//! The encrypted form of a segment: what is on disk is sealed, what is decrypted stays in
//! anonymous memory.
//!
//! `<shard>/sealed/` holds chunk files and an `index`. The content is six regions (slots,
//! vectors, text, edges, PQ codebook, HNSW graph), each cut into chunks of [`CHUNK`] bytes.
//! A chunk file is named `<region>-<chunk>-<generation>` and sealed for exactly that place, so
//! it opens nowhere else. The index, sealed too, lists the length of every region and the
//! generation and SHA-384 of every chunk file.
//!
//! A flush writes the chunks that changed into new files and then replaces the index by a
//! rename: that is the commit point. Before it the store reads as it did, after it as it does
//! now. Files the index does not list are what a stopped flush left, and are removed on open.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use icarus_crypto::seal::{self, SealError, StoreKey};
use mseg_format::{MsegError, Result};
use rayon::prelude::*;
use zeroize::Zeroizing;

use super::secret::Secret;

/// The directory of a shard that holds its sealed form.
pub(super) const DIR: &str = "sealed";
const INDEX: &str = "index";
const INDEX_NEW: &str = "index.new";
const MAGIC: &[u8; 8] = b"ICIDX1\0\0";
const FORMAT: u16 = 1;
/// Bytes of content in one chunk file.
const CHUNK: usize = 256 * 1024;
/// No region of one store is longer than this; an index that says so is wrong.
const REGION_MAX: u64 = 1 << 38;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Region {
    Slots,
    Vectors,
    Text,
    Edges,
    Codebook,
    Graph,
}

const REGIONS: [Region; 6] = [
    Region::Slots,
    Region::Vectors,
    Region::Text,
    Region::Edges,
    Region::Codebook,
    Region::Graph,
];

#[derive(Clone, Copy)]
struct Chunk {
    /// The flush that wrote it. 0 = all zeros, and there is no file.
    generation: u64,
    hash: [u8; 48],
}

const ZERO: Chunk = Chunk {
    generation: 0,
    hash: [0; 48],
};

struct Part {
    buf: Secret,
    chunks: Vec<Chunk>,
    /// Chunks that differ from what the index lists.
    dirty: BTreeSet<usize>,
    /// The generation of each chunk in the index on disk.
    listed: Vec<u64>,
}

pub(super) struct Sealed {
    dir: PathBuf,
    key: StoreKey,
    store: [u8; 16],
    dim: usize,
    generation: u64,
    /// The last ledger change the content holds.
    epoch: u64,
    /// Keys the commitments the ledger makes to the content of this store.
    hash_key: Zeroizing<[u8; 32]>,
    parts: [Part; 6],
    /// A length or the epoch changed since the index was written.
    changed: bool,
    /// The graph region was built from the slots and vectors as they are.
    graph_current: bool,
}

fn corrupt(what: impl Into<String>) -> MsegError {
    MsegError::Corrupt(what.into())
}

fn refused(what: &str, error: SealError) -> MsegError {
    corrupt(format!("{what}: {error}; nothing was changed"))
}

fn file_name(region: Region, chunk: usize, generation: u64) -> String {
    format!("{}-{chunk:06}-{generation:010}", region as u8)
}

fn is_chunk_name(name: &str) -> bool {
    let mut parts = name.split('-');
    let digits = |p: Option<&str>, n: usize| {
        p.is_some_and(|p| p.len() >= n && p.bytes().all(|b| b.is_ascii_digit()))
    };
    digits(parts.next(), 1)
        && digits(parts.next(), 6)
        && digits(parts.next(), 10)
        && parts.next().is_none()
}

fn context<'a>(region: &'a [u8; 1], chunk: &'a [u8; 4], generation: &'a [u8; 8]) -> [&'a [u8]; 4] {
    [b"chunk", region, chunk, generation]
}

fn write_synced(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).write(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

fn remove_if_there(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// With the `fault-injection` feature a test process dies here when `ICARUS_CRASH_AT` names
/// this point; without it the call is nothing.
#[inline]
fn crash_point(_name: &str) {
    #[cfg(feature = "fault-injection")]
    if std::env::var("ICARUS_CRASH_AT").is_ok_and(|v| v == _name) {
        std::process::exit(86);
    }
}

/// At most `max` bytes of a file, and an error if it is longer.
fn read_at_most(path: &Path, max: usize) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    File::open(path)?
        .take(max as u64 + 1)
        .read_to_end(&mut out)?;
    if out.len() > max {
        return Err(corrupt(format!(
            "{} is longer than it can be; nothing was changed",
            path.display()
        )));
    }
    Ok(out)
}

/// A chunk the index lists. That it is gone is damage to the store, not an error of the disk.
fn read_chunk(dir: &Path, name: &str) -> Result<Vec<u8>> {
    let path = dir.join(name);
    if !path.try_exists()? {
        return Err(corrupt(format!(
            "{DIR}/{name} is missing; nothing was changed"
        )));
    }
    read_at_most(&path, CHUNK + seal::OVERHEAD)
}

/// Is there a sealed store in this shard directory?
pub(super) fn exists(shard: &Path) -> bool {
    shard.join(DIR).join(INDEX).exists()
}

impl Part {
    fn new(len: usize) -> Result<Part> {
        Ok(Part {
            buf: Secret::new(len)?,
            chunks: vec![ZERO; len.div_ceil(CHUNK)],
            dirty: BTreeSet::new(),
            listed: Vec::new(),
        })
    }

    fn mark(&mut self, from: usize, to: usize) {
        if from < to {
            self.dirty.extend(from / CHUNK..=(to - 1) / CHUNK);
        }
    }

    /// True if anything changed.
    fn resize(&mut self, len: usize) -> Result<bool> {
        let old = self.buf.len();
        if len == old {
            return Ok(false);
        }
        self.buf.resize(len)?;
        let count = len.div_ceil(CHUNK);
        self.chunks.resize(count, ZERO);
        self.dirty.retain(|&chunk| chunk < count);
        // The chunk that was or becomes the last partial one is sealed at its new length.
        let edge = old.min(len);
        if !edge.is_multiple_of(CHUNK) {
            self.dirty.insert(edge / CHUNK);
        }
        if len > old {
            self.mark(old, len);
        }
        Ok(true)
    }
}

impl Sealed {
    /// A new, empty sealed store. Nothing of it can be opened before the first [`flush`].
    ///
    /// [`flush`]: Sealed::flush
    pub(super) fn create(
        shard: &Path,
        data_key: &[u8],
        tenant: &str,
        store: [u8; 16],
        dim: usize,
    ) -> Result<Sealed> {
        super::secret::no_core_dumps();
        let dir = shard.join(DIR);
        std::fs::create_dir_all(&dir)?;
        remove_if_there(&dir.join(INDEX))?;
        let hash_key = seal::random_bytes::<32>().map_err(|e| refused("new store", e))?;
        let sealed = Sealed {
            dir,
            key: StoreKey::new(data_key, &store, tenant),
            store,
            dim,
            generation: 0,
            epoch: 0,
            hash_key,
            parts: [
                Part::new(0)?,
                Part::new(0)?,
                Part::new(0)?,
                Part::new(0)?,
                Part::new(0)?,
                Part::new(0)?,
            ],
            changed: true,
            graph_current: false,
        };
        sealed.remove_unlisted()?;
        Ok(sealed)
    }

    /// Decrypt a sealed store into memory. With another key than its own nothing is read past
    /// the index, and nothing on disk is written.
    pub(super) fn open(shard: &Path, data_key: &[u8], tenant: &str) -> Result<Sealed> {
        super::secret::no_core_dumps();
        let dir = shard.join(DIR);
        let index = read_at_most(&dir.join(INDEX), 64 << 20)?;
        if index.len() < 24 || &index[..8] != MAGIC {
            return Err(corrupt(
                "not an index of an encrypted store, or one of an unknown format",
            ));
        }
        let store: [u8; 16] = index[8..24].try_into().expect("16 bytes");
        let key = StoreKey::new(data_key, &store, tenant);
        let manifest = key.open(&[b"index"], &index[24..]).map_err(|e| match e {
            SealError::WrongKey => MsegError::WrongKey(
                "this store was encrypted with another key; nothing was changed".into(),
            ),
            other => refused("the index of the encrypted store", other),
        })?;

        let mut at = Reader(&manifest);
        if at.u16()? != FORMAT {
            return Err(corrupt("an encrypted store of an unknown format"));
        }
        let dim = at.u32()? as usize;
        let generation = at.u64()?;
        let epoch = at.u64()?;
        if at.u32()? as usize != CHUNK {
            return Err(corrupt("an encrypted store of an unknown chunk size"));
        }
        let hash_key = Zeroizing::new(at.array::<32>()?);
        let graph_current = at.u8()? == 1;
        let mut parts = Vec::with_capacity(REGIONS.len());
        for region in REGIONS {
            let len = at.u64()?;
            if len > REGION_MAX {
                return Err(corrupt("an impossible region length"));
            }
            let len = len as usize;
            let count = at.u32()? as usize;
            if count != len.div_ceil(CHUNK) {
                return Err(corrupt("the chunks do not add up to the region"));
            }
            let mut chunks = Vec::with_capacity(count);
            for _ in 0..count {
                chunks.push(Chunk {
                    generation: at.u64()?,
                    hash: at.array::<48>()?,
                });
            }
            let mut buf = Secret::new(len)?;
            buf.par_chunks_mut(CHUNK)
                .zip(chunks.par_iter())
                .enumerate()
                .try_for_each(|(n, (out, chunk))| -> Result<()> {
                    if chunk.generation == 0 {
                        return Ok(());
                    }
                    let name = file_name(region, n, chunk.generation);
                    let file = read_chunk(&dir, &name)?;
                    if seal::sha384(&file) != chunk.hash {
                        return Err(corrupt(format!(
                            "{DIR}/{name} is not what was written; nothing was changed"
                        )));
                    }
                    let (r, n, g) = (
                        [region as u8],
                        (n as u32).to_le_bytes(),
                        chunk.generation.to_le_bytes(),
                    );
                    key.open_into(&context(&r, &n, &g), &file, out)
                        .map_err(|e| refused(&name, e))
                })?;
            let listed = chunks.iter().map(|c| c.generation).collect();
            parts.push(Part {
                buf,
                chunks,
                dirty: BTreeSet::new(),
                listed,
            });
        }
        at.end()?;
        let Ok(parts) = <[Part; 6]>::try_from(parts) else {
            unreachable!("one part per region");
        };
        let sealed = Sealed {
            dir,
            key,
            store,
            dim,
            generation,
            epoch,
            hash_key,
            parts,
            changed: false,
            graph_current,
        };
        // Only now that the store has been read whole.
        sealed.remove_unlisted()?;
        Ok(sealed)
    }

    /// Remove chunk files and a staged index that the index does not list.
    fn remove_unlisted(&self) -> Result<()> {
        let listed: std::collections::HashSet<String> = REGIONS
            .iter()
            .flat_map(|&region| {
                self.parts[region as usize]
                    .listed
                    .iter()
                    .enumerate()
                    .filter(|(_, &g)| g != 0)
                    .map(move |(n, &g)| file_name(region, n, g))
            })
            .collect();
        for entry in std::fs::read_dir(&self.dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name == INDEX_NEW || (is_chunk_name(name) && !listed.contains(name)) {
                remove_if_there(&entry.path())?;
            }
        }
        Ok(())
    }

    pub(super) fn store_id(&self) -> [u8; 16] {
        self.store
    }

    pub(super) fn dim(&self) -> usize {
        self.dim
    }

    pub(super) fn store_key(&self) -> &StoreKey {
        &self.key
    }

    pub(super) fn hash_key(&self) -> &[u8; 32] {
        &self.hash_key
    }

    pub(super) fn epoch(&self) -> u64 {
        self.epoch
    }

    pub(super) fn set_epoch(&mut self, epoch: u64) {
        if epoch != self.epoch {
            self.epoch = epoch;
            self.changed = true;
        }
    }

    pub(super) fn bytes(&self, region: Region) -> &[u8] {
        &self.parts[region as usize].buf
    }

    fn touched(&mut self, region: Region) {
        if matches!(region, Region::Slots | Region::Vectors) {
            self.graph_current = false;
        }
    }

    /// Write `data` at `at`, which must lie inside the region. Writing what is already there
    /// changes nothing.
    pub(super) fn write(&mut self, region: Region, at: usize, data: &[u8]) {
        let part = &mut self.parts[region as usize];
        let end = at + data.len();
        if part.buf[at..end] != *data {
            part.buf[at..end].copy_from_slice(data);
            part.mark(at, end);
            self.touched(region);
        }
    }

    pub(super) fn resize(&mut self, region: Region, len: usize) -> Result<()> {
        if self.parts[region as usize].resize(len)? {
            self.changed = true;
            self.touched(region);
        }
        Ok(())
    }

    pub(super) fn append(&mut self, region: Region, data: &[u8]) -> Result<()> {
        let at = self.parts[region as usize].buf.len();
        self.resize(region, at + data.len())?;
        self.write(region, at, data);
        Ok(())
    }

    /// Give the region exactly this content.
    pub(super) fn replace(&mut self, region: Region, data: &[u8]) -> Result<()> {
        self.resize(region, data.len())?;
        self.write(region, 0, data);
        Ok(())
    }

    pub(super) fn has_graph(&self) -> bool {
        self.graph_current && !self.parts[Region::Graph as usize].buf.is_empty()
    }

    /// Room for a graph of `len` bytes, built from the slots and vectors as they are now.
    pub(super) fn graph_room(&mut self, len: usize) -> Result<&mut [u8]> {
        self.resize(Region::Graph, len)?;
        self.graph_current = true;
        self.changed = true;
        let part = &mut self.parts[Region::Graph as usize];
        part.mark(0, len);
        Ok(&mut part.buf)
    }

    /// Check that the files on disk are still what this handle read or last committed: what it
    /// holds in memory says nothing about a file that was changed since.
    pub(super) fn check_files(&self) -> Result<()> {
        let index = read_at_most(&self.dir.join(INDEX), 64 << 20)?;
        if index.len() < 24 || &index[..8] != MAGIC || index[8..24] != self.store {
            return Err(corrupt("the index of the encrypted store was replaced"));
        }
        let manifest = self
            .key
            .open(&[b"index"], &index[24..])
            .map_err(|e| refused("the index of the encrypted store", e))?;
        let mut at = Reader(&manifest);
        let (_format, _dim, generation) = (at.u16()?, at.u32()?, at.u64()?);
        if generation != self.generation {
            return Err(corrupt(
                "the index of the encrypted store is of another time",
            ));
        }
        for (region, part) in REGIONS.iter().zip(&self.parts) {
            for (n, chunk) in part.chunks.iter().enumerate() {
                if chunk.generation == 0 {
                    continue;
                }
                let name = file_name(*region, n, chunk.generation);
                let file = read_chunk(&self.dir, &name)?;
                if seal::sha384(&file) != chunk.hash {
                    return Err(corrupt(format!("{DIR}/{name} is not what was written")));
                }
            }
        }
        Ok(())
    }

    /// Seal what changed and commit it. A flush with nothing changed writes nothing; after an
    /// error the store on disk is as it was and the next flush tries again.
    pub(super) fn flush(&mut self) -> Result<()> {
        if !self.changed && self.parts.iter().all(|p| p.dirty.is_empty()) {
            return Ok(());
        }
        // A graph of other slots and vectors is of no use: the next open builds one.
        if !self.graph_current {
            self.resize(Region::Graph, 0)?;
        }
        let generation = self.generation + 1;
        let jobs: Vec<(Region, usize)> = REGIONS
            .iter()
            .flat_map(|&r| self.parts[r as usize].dirty.iter().map(move |&n| (r, n)))
            .collect();
        let written: Vec<(Region, usize, Chunk)> = jobs
            .par_iter()
            .map(|&(region, n)| -> Result<(Region, usize, Chunk)> {
                let buf = &self.parts[region as usize].buf;
                let data = &buf[n * CHUNK..buf.len().min((n + 1) * CHUNK)];
                if data.iter().all(|&b| b == 0) {
                    return Ok((region, n, ZERO));
                }
                let (r, i, g) = (
                    [region as u8],
                    (n as u32).to_le_bytes(),
                    generation.to_le_bytes(),
                );
                let sealed = self
                    .key
                    .seal(&context(&r, &i, &g), data)
                    .map_err(|e| refused("sealing", e))?;
                write_synced(&self.dir.join(file_name(region, n, generation)), &sealed)?;
                let hash = seal::sha384(&sealed);
                Ok((region, n, Chunk { generation, hash }))
            })
            .collect::<Result<_>>()?;
        sync_dir(&self.dir)?;
        crash_point("seal-chunks-written");

        let mut tables: Vec<Vec<Chunk>> = self.parts.iter().map(|p| p.chunks.clone()).collect();
        for &(region, n, chunk) in &written {
            tables[region as usize][n] = chunk;
        }
        let index = self.index(generation, &tables)?;
        write_synced(&self.dir.join(INDEX_NEW), &index)?;
        crash_point("seal-index-staged");
        std::fs::rename(self.dir.join(INDEX_NEW), self.dir.join(INDEX))?;
        sync_dir(&self.dir)?;
        crash_point("seal-committed");

        self.generation = generation;
        self.changed = false;
        let mut old = Vec::new();
        for (region, (part, table)) in REGIONS.iter().zip(self.parts.iter_mut().zip(tables)) {
            let listed: Vec<u64> = table.iter().map(|c| c.generation).collect();
            for (n, &g) in part.listed.iter().enumerate() {
                if g != 0 && listed.get(n) != Some(&g) {
                    old.push(file_name(*region, n, g));
                }
            }
            part.chunks = table;
            part.listed = listed;
            part.dirty.clear();
        }
        // The commit has happened: a file that will not go away is removed on the next open.
        for name in old {
            let _ = std::fs::remove_file(self.dir.join(name));
        }
        Ok(())
    }

    fn index(&self, generation: u64, tables: &[Vec<Chunk>]) -> Result<Vec<u8>> {
        let chunks: usize = tables.iter().map(Vec::len).sum();
        // Sized once: a buffer that grows would leave copies of the hash key behind.
        let mut m = Zeroizing::new(Vec::with_capacity(128 + chunks * 56));
        m.extend_from_slice(&FORMAT.to_le_bytes());
        m.extend_from_slice(&(self.dim as u32).to_le_bytes());
        m.extend_from_slice(&generation.to_le_bytes());
        m.extend_from_slice(&self.epoch.to_le_bytes());
        m.extend_from_slice(&(CHUNK as u32).to_le_bytes());
        m.extend_from_slice(self.hash_key.as_ref());
        m.push(u8::from(self.graph_current));
        for (part, table) in self.parts.iter().zip(tables) {
            m.extend_from_slice(&(part.buf.len() as u64).to_le_bytes());
            m.extend_from_slice(&(table.len() as u32).to_le_bytes());
            for chunk in table {
                m.extend_from_slice(&chunk.generation.to_le_bytes());
                m.extend_from_slice(&chunk.hash);
            }
        }
        let sealed = self
            .key
            .seal(&[b"index"], &m)
            .map_err(|e| refused("sealing the index", e))?;
        let mut out = Vec::with_capacity(24 + sealed.len());
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&self.store);
        out.extend_from_slice(&sealed);
        Ok(out)
    }
}

/// A strict reader of the manifest.
struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let (head, rest) = self
            .0
            .split_at_checked(N)
            .ok_or_else(|| corrupt("the index is cut short"))?;
        self.0 = rest;
        Ok(head.try_into().expect("N bytes"))
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.array::<1>()?[0])
    }
    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.array()?))
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.array()?))
    }
    fn end(&self) -> Result<()> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(corrupt("the index holds more than it should"))
        }
    }
}
