//! The mmap-backed `.mseg` segment: the storage substrate CRUD (P2-4) builds on.
//!
//! Files in the shard directory (SPEC §4.1, with the §1.5 clarification):
//!   `<name>.mseg` — 64 B file header + 4 KiB-aligned fixed-stride slot array. mmap'd RW,
//!                   grown by file-extend + remap. Existing slots never move (SPEC §6.1).
//!   `<name>.vec`  — parallel raw-f32 vector array, entry `i` = slot `i` (SPEC §3.3 bootstrap
//!                   before PQ). mmap'd RW, grown in lockstep with the slot array.
//!   `<name>.txt`  — append-only LZ4 text region (SPEC §1.5 clarification). Plain file:
//!                   blocks appended on insert, pread+decompressed on read.
//!   `<name>.compaction` — present only while a compaction is being carried out.
//!
//! An encrypted shard has none of these files: the same four regions are sealed under
//! `sealed/` (see `sealed.rs`) and held decrypted in anonymous memory while the segment is
//! open. [`Segment::create_sealed`] and [`Segment::open_sealed`] make and read that form.
//!
//! SAFETY: both mmaps are `unsafe` (mutating a mapped file is UB if done out from under the
//! map). `Segment` owns the files and the maps together and is the sole writer; growth flushes
//! then remaps. Callers get only checked typed views.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use icarus_crypto::seal::StoreKey;
use memmap2::{Mmap, MmapMut};
use mseg_format::{
    read_text, FileHeader, MsegError, Result, SlotHeader, TextRef, FILE_HEADER_SIZE,
    MAX_TEXT_BYTES, SLOT_REGION_OFFSET, SLOT_SIZE,
};
use zerocopy::{FromBytes, IntoBytes};
use zeroize::Zeroizing;

mod compaction;
mod sealed;
mod secret;
mod store;

use sealed::{Region, Sealed};
use store::{FileStore, Store};

/// Slots the segment is grown by when capacity is exceeded (amortizes remap cost).
const GROW_SLOTS: usize = 4096;
/// Initial slot capacity on create.
const INITIAL_SLOTS: usize = 1024;

/// A stable slot identifier (SPEC §5.1). Here it equals the physical slot index.
pub type SlotId = u32;

/// A live record observed through the strictly read-only AMR scan. This deliberately omits
/// vectors and mutable metadata: callers that only need local evidence must not need a writer
/// handle (or trigger crash recovery) just to read text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadOnlyRecord {
    pub slot_id: SlotId,
    pub layer: u8,
    pub text: String,
}

/// A segment: the slot array, the vectors, the text and the typed edges of one shard.
pub struct Segment {
    dir: PathBuf,
    name: String,
    dim: usize,
    store: Store,
    txt_len: u64,
    edg_len: u64,
    capacity: usize,                          // slots the store can hold
    hnsw: Option<crate::index::AsyncIndexer>, // optional async HNSW overlay (P3)
    graph_on_disk: bool, // a `.mnsw` may be there that matches the files as they are
    pq_cache: Option<mpq::PqCodebook>, // lazily-loaded codebook (P4 ADC recall — pq.rs/crud.rs)
    /// A committed compaction is not finished: slots and files may disagree.
    interrupted: bool,
    /// [`Segment::close`] has run.
    closed: bool,
}

/// Is the shard in this directory encrypted?
pub(crate) fn is_sealed_shard(dir: &Path) -> bool {
    sealed::exists(dir)
}

/// Largest vector dimension a segment header may claim.
pub const MAX_DIM: usize = 65_536;

#[inline]
fn vec_bytes(dim: usize) -> usize {
    dim * 4
}

#[inline]
fn mseg_len_for(capacity: usize) -> u64 {
    (SLOT_REGION_OFFSET + capacity * SLOT_SIZE) as u64
}

impl Segment {
    fn paths(dir: &Path, name: &str) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
        (
            dir.join(format!("{name}.amr")),
            dir.join(format!("{name}.vec")),
            dir.join(format!("{name}.txt")),
            dir.join(format!("{name}.edg")),
        )
    }

    /// Create a fresh, empty segment of dimension `dim` in `dir`. Overwrites any existing
    /// files of the same name.
    pub fn create(dir: &Path, name: &str, dim: usize) -> Result<Segment> {
        std::fs::create_dir_all(dir)?;
        compaction::Files::of(dir, name).discard_all()?;
        let (mseg_path, vec_path, txt_path, edg_path) = Self::paths(dir, name);

        let now = unix_seconds();

        // .mseg: header + pad + INITIAL_SLOTS capacity, zero-filled.
        let mseg_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(true)
            .open(&mseg_path)?;
        mseg_file.set_len(mseg_len_for(INITIAL_SLOTS))?;
        let mut mmap = unsafe { MmapMut::map_mut(&mseg_file)? };
        {
            let hdr = FileHeader::new(dim as u32, now);
            write_header(&mut mmap, &hdr);
        }

        // .vec: parallel raw-f32 array, INITIAL_SLOTS capacity.
        let vec_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(true)
            .open(&vec_path)?;
        vec_file.set_len((INITIAL_SLOTS * vec_bytes(dim)) as u64)?;
        let vec_mmap = unsafe { MmapMut::map_mut(&vec_file)? };

        // .txt: empty append-only text file.
        let txt_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(true)
            .open(&txt_path)?;

        // .edg: empty append-only typed-edge overflow file.
        let edg_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(true)
            .open(&edg_path)?;

        let mut seg = Segment::assemble(
            dir,
            name,
            dim,
            Store::Files(FileStore {
                mseg_file,
                mmap,
                vec_file,
                vec_mmap,
                txt_file,
                edg_file,
            }),
            [0, 0],
            INITIAL_SLOTS,
        );
        seg.flush()?;
        Ok(seg)
    }

    /// Create a fresh, empty encrypted segment in `dir`, sealed with a key derived from
    /// `data_key` for this `store` and `tenant`. Nothing in clear is written.
    pub fn create_sealed(
        dir: &Path,
        name: &str,
        dim: usize,
        data_key: &[u8],
        tenant: &str,
        store: [u8; 16],
    ) -> Result<Segment> {
        if dim == 0 || dim > MAX_DIM {
            return Err(MsegError::Corrupt(format!(
                "an impossible vector dimension ({dim})"
            )));
        }
        std::fs::create_dir_all(dir)?;
        let mut sealed = Sealed::create(dir, data_key, tenant, store, dim)?;
        sealed.resize(Region::Slots, mseg_len_for(INITIAL_SLOTS) as usize)?;
        sealed.resize(Region::Vectors, INITIAL_SLOTS * vec_bytes(dim))?;
        let header = FileHeader::new(dim as u32, unix_seconds());
        sealed.write(Region::Slots, 0, header.as_bytes());
        let mut seg = Segment::assemble(
            dir,
            name,
            dim,
            Store::Sealed(Box::new(sealed)),
            [0, 0],
            INITIAL_SLOTS,
        );
        seg.flush()?;
        Ok(seg)
    }

    /// Open an encrypted segment. With a key other than its own this fails and writes nothing.
    pub fn open_sealed(dir: &Path, name: &str, data_key: &[u8], tenant: &str) -> Result<Segment> {
        let sealed = Sealed::open(dir, data_key, tenant)?;
        let dim = sealed.dim();
        let slots = sealed.bytes(Region::Slots);
        if dim == 0 || dim > MAX_DIM || (slots.len() as u64) < mseg_len_for(0) {
            return Err(MsegError::Corrupt("an impossible encrypted segment".into()));
        }
        let header = read_header(slots)?;
        if !header.is_valid() || header.dim() as usize != dim {
            return Err(MsegError::BadHeader);
        }
        let capacity = ((slots.len() - SLOT_REGION_OFFSET) / SLOT_SIZE)
            .min(sealed.bytes(Region::Vectors).len() / vec_bytes(dim));
        check_claimed(&header, capacity)?;
        let lengths = [
            sealed.bytes(Region::Text).len() as u64,
            sealed.bytes(Region::Edges).len() as u64,
        ];
        Ok(Segment::assemble(
            dir,
            name,
            dim,
            Store::Sealed(Box::new(sealed)),
            lengths,
            capacity,
        ))
    }

    fn assemble(
        dir: &Path,
        name: &str,
        dim: usize,
        store: Store,
        [txt_len, edg_len]: [u64; 2],
        capacity: usize,
    ) -> Segment {
        Segment {
            dir: dir.to_path_buf(),
            name: name.to_string(),
            dim,
            store,
            txt_len,
            edg_len,
            capacity,
            hnsw: None,
            graph_on_disk: true,
            pq_cache: None,
            interrupted: false,
            closed: false,
        }
    }

    /// For an encrypted segment: check that its files on disk are still what was read or
    /// written. A plain segment is mapped from its files and has nothing to compare.
    pub fn check_files(&self) -> Result<()> {
        match &self.store {
            Store::Sealed(sealed) => sealed.check_files(),
            Store::Files(_) => Ok(()),
        }
    }

    pub fn is_sealed(&self) -> bool {
        matches!(self.store, Store::Sealed(_))
    }

    /// Write an encrypted copy of this segment into the shard folder `dir`: the slots, vectors,
    /// text and links byte for byte, and the codebook if there is one. Nothing here changes.
    /// The search index is derived from the records and built again.
    pub fn seal_into(
        &self,
        dir: &Path,
        data_key: &[u8],
        tenant: &str,
        store: [u8; 16],
    ) -> Result<()> {
        self.check_not_interrupted()?;
        std::fs::create_dir_all(dir)?;
        let mut sealed = Sealed::create(dir, data_key, tenant, store, self.dim)?;
        sealed.replace(Region::Slots, self.store.slots())?;
        sealed.replace(Region::Vectors, self.store.vectors())?;
        let mut text = Zeroizing::new(vec![0; self.txt_len as usize]);
        self.store.read_text(0, &mut text)?;
        sealed.replace(Region::Text, &text)?;
        let mut edges = Zeroizing::new(vec![0; self.edg_len as usize]);
        self.store.read_edges(0, &mut edges)?;
        sealed.replace(Region::Edges, &edges)?;
        // Codes that cannot be read are derived data: they are trained again, not carried.
        if let Ok(codebook) = self.load_codebook() {
            sealed.replace(
                Region::Codebook,
                &Zeroizing::new(mpq::to_bytes(&codebook, 0)),
            )?;
        }
        sealed.flush()
    }

    fn sealed(&self) -> Option<&Sealed> {
        match &self.store {
            Store::Sealed(s) => Some(s),
            Store::Files(_) => None,
        }
    }

    /// The id of an encrypted store.
    pub fn sealed_store_id(&self) -> Option<[u8; 16]> {
        self.sealed().map(Sealed::store_id)
    }

    /// The key an encrypted store is sealed with, for what is written beside it.
    pub fn store_key(&self) -> Option<&StoreKey> {
        self.sealed().map(Sealed::store_key)
    }

    /// The secret that keys commitments to the content of an encrypted store.
    pub fn hash_key(&self) -> Option<&[u8; 32]> {
        self.sealed().map(Sealed::hash_key)
    }

    /// The last change the content of an encrypted store holds, as its writer recorded it.
    pub fn sealed_epoch(&self) -> Option<u64> {
        self.sealed().map(Sealed::epoch)
    }

    /// Record the last change the content holds. Saved with the next flush.
    pub fn set_sealed_epoch(&mut self, epoch: u64) {
        if let Store::Sealed(s) = &mut self.store {
            s.set_epoch(epoch);
        }
    }

    /// Open an existing segment, validating the file header.
    pub fn open(dir: &Path, name: &str) -> Result<Segment> {
        compaction::refuse_old_leftovers(dir, name)?;
        let (mseg_path, vec_path, txt_path, edg_path) = Self::paths(dir, name);
        let mseg_file = OpenOptions::new().read(true).write(true).open(&mseg_path)?;
        let mmap = unsafe { MmapMut::map_mut(&mseg_file)? };
        if mmap.len() < FILE_HEADER_SIZE {
            return Err(MsegError::Corrupt(format!(
                "{}.mseg shorter than file header",
                name
            )));
        }
        let hdr = read_header(&mmap)?;
        if !hdr.is_valid() {
            return Err(MsegError::BadHeader);
        }
        let dim = hdr.dim() as usize;
        if dim == 0 || dim > MAX_DIM {
            return Err(MsegError::Corrupt(format!(
                "header claims an impossible vector dimension ({dim})"
            )));
        }
        if sealed::exists(dir) {
            return Err(MsegError::Corrupt(
                "there is both a plain and an encrypted store here; nothing was changed".into(),
            ));
        }
        let file_len = mmap.len() as u64;
        if file_len < mseg_len_for(0) {
            return Err(MsegError::Corrupt("mseg shorter than slot region".into()));
        }
        let slots_in_file = ((file_len - SLOT_REGION_OFFSET as u64) / SLOT_SIZE as u64) as usize;

        let vec_file = OpenOptions::new().read(true).write(true).open(&vec_path)?;
        let vec_mmap = unsafe { MmapMut::map_mut(&vec_file)? };
        // A crash while growing can leave one file longer than the other, so only what both
        // hold is usable. A header claiming more than that was damaged: refuse it here rather
        // than read past the end of a map later.
        let capacity = slots_in_file.min(vec_mmap.len() / vec_bytes(dim));
        check_claimed(&hdr, capacity)?;

        let mut txt_file = OpenOptions::new().read(true).write(true).open(&txt_path)?;
        let txt_len = txt_file.seek(SeekFrom::End(0))?;

        // .edg may not exist on shards written before the memory-engine layer — create if absent.
        let mut edg_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false) // preserve existing edge overflow on reopen
            .open(&edg_path)?;
        let edg_len = edg_file.seek(SeekFrom::End(0))?;

        let mut seg = Segment::assemble(
            dir,
            name,
            dim,
            Store::Files(FileStore {
                mseg_file,
                mmap,
                vec_file,
                vec_mmap,
                txt_file,
                edg_file,
            }),
            [txt_len, edg_len],
            capacity,
        );
        // A committed compaction is finished first; an uncommitted one is thrown away.
        seg.finish_compaction()?;
        compaction::Files::of(dir, name).discard_staged()?;
        seg.recover_if_needed()?;
        Ok(seg)
    }

    /// Crash recovery (v1+): trust only `committed_count`. Any slots appended after the last
    /// `flush()` (in `[committed_count, slot_count)`) are discarded — at worst the last unflushed
    /// batch is lost, never corruption. v0 (pre-checkpoint) shards are trusted as fully committed.
    /// The free list is reset (orphaning any tombstones freed post-checkpoint) for safety; the next
    /// `compact()` reclaims that space. live_count is recomputed by scanning the survivors.
    fn recover_if_needed(&mut self) -> Result<()> {
        let hdr = read_header(self.store.slots())?;
        if hdr.format_version() < 1 {
            return Ok(()); // legacy: no checkpoint, trust slot_count as-is
        }
        let committed = hdr.committed_count();
        let slot_count = hdr.slot_count();
        if committed >= slot_count {
            return Ok(()); // clean shutdown — nothing to discard
        }
        let mut live = 0u32;
        for idx in 0..committed as usize {
            if !self.slot(idx)?.is_tombstoned() {
                live += 1;
            }
        }
        self.with_header_mut(|h| {
            h.set_slot_count(committed);
            h.set_live_count(live);
            h.set_free_list_head(mseg_format::SENTINEL_U32);
        });
        self.files()?.mmap.flush()?;
        Ok(())
    }

    /// The mapped files of a plain segment.
    fn files(&mut self) -> Result<&mut FileStore> {
        match &mut self.store {
            Store::Files(f) => Ok(f),
            Store::Sealed(_) => Err(MsegError::Corrupt(
                "an encrypted segment has no plain files".into(),
            )),
        }
    }

    pub fn dim(&self) -> usize {
        self.dim
    }
    /// Bytes in the edge overflow file.
    pub(crate) fn edge_len(&self) -> u64 {
        self.edg_len
    }
    pub fn dir(&self) -> &Path {
        &self.dir
    }
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Crate-internal accessors for the lazily-loaded PQ codebook cache (pq.rs/crud.rs).
    pub(crate) fn pq_cache_ref(&self) -> Option<&mpq::PqCodebook> {
        self.pq_cache.as_ref()
    }
    pub(crate) fn set_pq_cache(&mut self, cb: mpq::PqCodebook) {
        self.pq_cache = Some(cb);
    }

    /// Keep the PQ codebook beside the segment, or inside an encrypted one.
    pub(crate) fn save_codebook(&mut self, codebook: &mpq::PqCodebook) -> Result<()> {
        match &mut self.store {
            Store::Sealed(sealed) => sealed.replace(
                Region::Codebook,
                &Zeroizing::new(mpq::to_bytes(codebook, 0)),
            ),
            Store::Files(_) => {
                let path = self.dir.join(format!("{}.mpq", self.name));
                mpq::save(codebook, &path, 0).map_err(|e| MsegError::Index(e.to_string()))
            }
        }
    }

    pub(crate) fn load_codebook(&self) -> Result<mpq::PqCodebook> {
        let loaded = match &self.store {
            Store::Sealed(sealed) => mpq::from_bytes(sealed.bytes(Region::Codebook)),
            Store::Files(_) => mpq::load(&self.dir.join(format!("{}.mpq", self.name))),
        };
        loaded.map_err(|e| MsegError::Corrupt(format!("mpq load: {e}")))
    }

    /// Read-only view of the file header.
    pub fn header(&self) -> FileHeader {
        read_header(self.store.slots()).expect("header always valid once opened")
    }
    pub fn slot_count(&self) -> u32 {
        self.header().slot_count()
    }
    pub fn live_count(&self) -> u32 {
        self.header().live_count()
    }
    pub fn free_list_head(&self) -> u32 {
        self.header().free_list_head()
    }

    /// Apply `f` to a mutable view of the header and write the change back.
    pub(crate) fn with_header_mut<R>(&mut self, f: impl FnOnce(&mut FileHeader) -> R) -> R {
        let mut hdr = self.header();
        let r = f(&mut hdr);
        self.store.write_slots(0, hdr.as_bytes());
        r
    }

    /// Read slot `i` (physical index). Bounds-checked against capacity.
    pub fn slot(&self, i: usize) -> Result<SlotHeader> {
        if i >= self.capacity {
            return Err(MsegError::NoSuchSlot(i as u32));
        }
        let off = SLOT_REGION_OFFSET + i * SLOT_SIZE;
        SlotHeader::ref_from_bytes(&self.store.slots()[off..off + SLOT_SIZE])
            .copied()
            .map_err(|_| MsegError::Corrupt("slot cast failed".into()))
    }

    /// Write slot `i` (physical index). Caller must have ensured capacity.
    pub(crate) fn write_slot(&mut self, i: usize, slot: &SlotHeader) -> Result<()> {
        if i >= self.capacity {
            return Err(MsegError::NoSuchSlot(i as u32));
        }
        let off = SLOT_REGION_OFFSET + i * SLOT_SIZE;
        self.drop_saved_graph()?;
        self.store.write_slots(off, slot.as_bytes());
        Ok(())
    }

    /// Ensure the store can hold at least `needed` slots, growing it if not.
    pub(crate) fn ensure_capacity(&mut self, needed: usize) -> Result<()> {
        if needed <= self.capacity {
            return Ok(());
        }
        let new_cap = needed.max(self.capacity + GROW_SLOTS);
        self.store.grow(
            mseg_len_for(new_cap),
            (new_cap * vec_bytes(self.dim)) as u64,
        )?;
        self.capacity = new_cap;
        Ok(())
    }

    /// Read the raw f32 vector for slot index `i` from the `.vec` mmap.
    pub fn read_vector(&self, i: usize) -> Result<Vec<f32>> {
        if i >= self.capacity {
            return Err(MsegError::NoSuchSlot(i as u32));
        }
        let vb = vec_bytes(self.dim);
        let off = i * vb;
        let bytes = &self.store.vectors()[off..off + vb];
        let mut out = Vec::with_capacity(self.dim);
        for c in 0..self.dim {
            let o = c * 4;
            out.push(f32::from_le_bytes(bytes[o..o + 4].try_into().unwrap()));
        }
        Ok(out)
    }

    /// Write the raw f32 vector for slot index `i` into the `.vec` mmap.
    pub(crate) fn write_vector(&mut self, i: usize, v: &[f32]) -> Result<()> {
        if v.len() != self.dim {
            return Err(MsegError::DimMismatch {
                segment: self.dim,
                got: v.len(),
            });
        }
        if i >= self.capacity {
            return Err(MsegError::NoSuchSlot(i as u32));
        }
        self.drop_saved_graph()?;
        let vb = vec_bytes(self.dim);
        let off = i * vb;
        let mut bytes = Zeroizing::new(Vec::with_capacity(vb));
        for x in v {
            bytes.extend_from_slice(&x.to_le_bytes());
        }
        self.store.write_vectors(off, &bytes);
        Ok(())
    }

    /// Append an LZ4 text block to `.txt`, returning its `TextRef`. Append-only.
    pub(crate) fn append_text_block(&mut self, text: &[u8]) -> Result<TextRef> {
        self.check_not_interrupted()?;
        // Build the block in memory via the format crate, then append to the file.
        let mut region: Vec<u8> = Vec::new();
        let mut r = mseg_format::append_text(&mut region, text)?;
        if r.is_empty() {
            return Ok(TextRef::NONE);
        }
        // shift ptr to the file-global offset where we are about to append
        r.text_ptr = self.txt_len as u32;
        self.store.append_text(&region)?;
        self.txt_len += region.len() as u64;
        Ok(r)
    }

    /// Refuse a text reference that points outside `.txt` or claims more than a memory may
    /// hold, before anything is allocated for it.
    fn check_text_ref(&self, r: TextRef) -> Result<()> {
        self.check_not_interrupted()?;
        let start = r.text_ptr as u64;
        let end = start + r.text_len_lz4 as u64;
        if end > self.txt_len || r.text_len_raw as usize > MAX_TEXT_BYTES {
            return Err(MsegError::OutOfBounds {
                start: start as usize,
                end: end as usize,
                len: self.txt_len as usize,
            });
        }
        Ok(())
    }

    /// Read + decompress the text block referenced by `r` from `.txt`.
    pub fn read_text_block(&mut self, r: TextRef) -> Result<Vec<u8>> {
        if r.is_empty() {
            return Ok(Vec::new());
        }
        self.check_text_ref(r)?;
        let mut buf = vec![0u8; r.text_len_lz4 as usize];
        self.store.read_text(r.text_ptr as u64, &mut buf)?;
        // read_text expects the block at offset 0 of the slice we pass.
        let local = TextRef {
            text_ptr: 0,
            text_len_lz4: r.text_len_lz4,
            text_len_raw: r.text_len_raw,
        };
        read_text(&buf, local)
    }

    /// Make what was written durable. A plain segment syncs its files; an encrypted one seals
    /// what changed and commits it.
    pub fn flush(&mut self) -> Result<()> {
        let Store::Files(files) = &mut self.store else {
            self.checkpoint_header();
            let Store::Sealed(sealed) = &mut self.store else {
                unreachable!("just matched");
            };
            return sealed.flush();
        };
        // Crash-safe checkpoint. Ordering matters: data durable BEFORE the header records it as
        // committed, so a crash never leaves committed_count pointing at unwritten data. A crash
        // between flushes loses at most the last unflushed batch — never corruption.
        // 1) data files durable first
        files.vec_mmap.flush()?;
        files.vec_file.sync_all()?;
        files.txt_file.sync_all()?;
        files.edg_file.sync_all()?;
        // 2) slots durable while header.committed_count still holds the OLD value
        files.mmap.flush()?;
        files.mseg_file.sync_all()?;
        // 3) advance the checkpoint to cover every now-durable slot
        self.checkpoint_header();
        // 4) header durable — THIS is the commit point
        let files = self.files()?;
        files.mmap.flush()?;
        files.mseg_file.sync_all()?;
        // Persist the HNSW graph so a reopen loads it (ms) instead of rebuilding from scratch
        // (minutes at scale). Best-effort: a save failure must not fail the data flush.
        if let Some(ix) = &self.hnsw {
            let mnsw_path = self.dir.join(format!("{}.mnsw", self.name));
            let saved = ix.save(&mnsw_path);
            if let Err(e) = &saved {
                eprintln!("[mneme] warn: .mnsw save failed ({e}); will rebuild on next open");
            }
            self.graph_on_disk = true;
            if saved.is_err() || self.index_failures() > 0 {
                self.drop_saved_graph()?;
            }
        }
        Ok(())
    }

    /// Before a plain segment changes a slot or a vector, the saved graph goes: a later open
    /// must not take it for the graph of the new records. An encrypted segment drops its graph
    /// as part of its next commit.
    fn drop_saved_graph(&mut self) -> Result<()> {
        if !self.graph_on_disk || !matches!(self.store, Store::Files(_)) {
            return Ok(());
        }
        match std::fs::remove_file(self.dir.join(format!("{}.mnsw", self.name))) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => {
                self.graph_on_disk = false;
                Ok(())
            }
        }
    }

    /// Record every slot there is as committed, and stamp the current format.
    fn checkpoint_header(&mut self) {
        let committed = self.header().slot_count();
        self.with_header_mut(|h| {
            h.set_committed_count(committed);
            h.set_format_version(mseg_format::FORMAT_VERSION);
        });
    }

    /// Flush for the last time, while the owner still holds its lock. An encrypted segment
    /// keeps the HNSW graph inside its sealed form, and saves it only here: it is large, and
    /// every flush would otherwise seal all of it again.
    pub(crate) fn close(&mut self) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        self.flush()?;
        let failed = self.index_failures() > 0;
        let (Store::Sealed(sealed), Some(index)) = (&mut self.store, &self.hnsw) else {
            return Ok(());
        };
        if failed || sealed.has_graph() {
            return Ok(());
        }
        if let Err(e) = index.save_into(|len| sealed.graph_room(len)) {
            eprintln!("[mneme] warn: graph not saved ({e}); will rebuild on next open");
            sealed.resize(Region::Graph, 0)?;
        }
        sealed.flush()
    }

    /// Append raw typed-edge bytes to the `.edg` region; returns the byte offset. Append-only
    /// (old overflow blocks are orphaned on rewrite, reclaimed at compact — same as `.txt`).
    pub(crate) fn append_edge_bytes(&mut self, buf: &[u8]) -> Result<u32> {
        self.check_not_interrupted()?;
        let off = self.edg_len;
        self.store.append_edges(buf)?;
        self.edg_len += buf.len() as u64;
        Ok(off as u32)
    }

    /// Read `len` typed-edge bytes from the `.edg` region at `ptr`.
    pub(crate) fn read_edge_bytes(&self, ptr: u32, len: usize) -> Result<Vec<u8>> {
        self.check_not_interrupted()?;
        let end = (ptr as u64).saturating_add(len as u64);
        if end > self.edg_len {
            return Err(MsegError::OutOfBounds {
                start: ptr as usize,
                end: end as usize,
                len: self.edg_len as usize,
            });
        }
        let mut buf = vec![0u8; len];
        self.store.read_edges(ptr as u64, &mut buf)?;
        Ok(buf)
    }

    // --- HNSW overlay (P3) -------------------------------------------------------

    /// Give a loaded graph every live record it does not hold as the store has it: a graph can
    /// be older than the store (saved by an earlier release, or before a crash). False when so
    /// much is missing that building anew is the better way.
    fn bring_up_to_date(&self, index: &crate::index::AsyncIndexer) -> Result<bool> {
        let mut scratch = Zeroizing::new(vec![0.0f32; self.dim]);
        let mut behind: Vec<usize> = Vec::new();
        let mut live = 0usize;
        for idx in 0..self.slot_count() as usize {
            let slot = self.slot(idx)?;
            if slot.is_tombstoned() {
                continue;
            }
            live += 1;
            let vector = Zeroizing::new(self.read_vector(idx)?);
            if !index.holds(slot.id(), &vector, &mut scratch) {
                behind.push(idx);
            }
        }
        if behind.len() > live / 4 + 64 {
            return Ok(false);
        }
        for idx in behind {
            let id = self.slot(idx)?.id();
            index.put(id, &Zeroizing::new(self.read_vector(idx)?));
        }
        Ok(true)
    }

    /// Enable the async HNSW overlay, seeding it with every existing live slot. After this,
    /// `insert` enqueues new vectors for background indexing and `recall` uses HNSW candidates.
    /// Idempotent-ish: re-enabling rebuilds the overlay from the current segment.
    pub fn enable_hnsw(&mut self) -> Result<()> {
        // Fast path: a persisted graph exists → load it (ms) instead of rebuilding it.
        let saved = match &self.store {
            Store::Sealed(s) if s.has_graph() => Some(crate::index::AsyncIndexer::from_bytes(
                s.bytes(Region::Graph),
                self.dim,
            )),
            Store::Sealed(_) => None,
            // A plain store's saved graph is not loaded: nothing authenticates that file, and
            // usearch trusts a graph it loads, so a crafted one can crash the next search (F11).
            // The graph is rebuilt from the records instead.
            Store::Files(_) => None,
        };
        match saved {
            Some(Ok(index)) => {
                if self.bring_up_to_date(&index)? {
                    self.hnsw = Some(index);
                    return Ok(());
                }
            }
            Some(Err(e)) => eprintln!("[mneme] warn: saved graph not loaded ({e}); rebuilding"),
            None => {}
        }
        let n = self.slot_count() as usize;
        let indexer = crate::index::AsyncIndexer::new(self.dim, n.max(self.capacity))?;
        // Seed in parallel chunks: collect a chunk of live (id, vector) pairs, parallel-add it,
        // then drop it — bounds extra RAM to chunk_size·dim·4 while using all cores.
        const CHUNK: usize = 50_000;
        let mut batch: Vec<(u32, Vec<f32>)> = Vec::with_capacity(CHUNK.min(n));
        for idx in 0..n {
            let slot = self.slot(idx)?;
            if slot.is_tombstoned() {
                continue;
            }
            batch.push((slot.id(), self.read_vector(idx)?));
            if batch.len() >= CHUNK {
                indexer.bulk_add_sequential(&batch)?;
                batch.clear();
            }
        }
        if !batch.is_empty() {
            indexer.bulk_add_sequential(&batch)?;
        }
        self.hnsw = Some(indexer);
        Ok(())
    }

    /// True if the HNSW overlay is enabled.
    pub fn hnsw_enabled(&self) -> bool {
        self.hnsw.is_some()
    }

    /// Enqueue a vector for async indexing (no-op if the overlay is disabled). Never blocks,
    /// never rebuilds (SPEC §6.2) — called from the `insert` path in crud.rs.
    pub(crate) fn enqueue_index_add(&self, slot_id: u32, vector: &[f32]) {
        if let Some(ix) = &self.hnsw {
            ix.enqueue(slot_id, vector);
        }
    }

    /// Approximate HNSW candidate search (returns `None` if the overlay is disabled).
    pub(crate) fn hnsw_search(
        &self,
        query: &[f32],
        k: usize,
    ) -> Option<Result<Vec<mnsw_index::Candidate>>> {
        self.hnsw.as_ref().map(|ix| ix.search(query, k))
    }

    /// Block until all enqueued index adds are applied (test/flush helper).
    pub fn index_drain(&self) {
        if let Some(ix) = &self.hnsw {
            ix.drain();
        }
    }

    /// Number of vectors currently in the HNSW overlay (0 if disabled).
    pub fn hnsw_len(&self) -> usize {
        self.hnsw.as_ref().map(|ix| ix.len()).unwrap_or(0)
    }

    /// Adds queued but not yet applied to the HNSW graph. 0 = fully caught up.
    ///
    /// Indexing is asynchronous, so a vector can be written and durable while still being
    /// invisible to an HNSW-backed search. Without a way to observe that lag, "the write
    /// succeeded but recall does not find it" is indistinguishable from a recall bug.
    pub fn index_lag(&self) -> u64 {
        self.hnsw.as_ref().map(|ix| ix.index_lag()).unwrap_or(0)
    }

    /// Adds that ERRORED while being applied to the graph. Must always be 0.
    ///
    /// A non-zero value means the segment holds vectors the HNSW graph does not, so recall
    /// silently returns less than it should — no error surfaces at the call site. That is the
    /// failure mode this whole engine is most exposed to, so it is observable by design rather
    /// than inferable from a recall that "feels thin". Operators should alarm on `> 0`.
    pub fn index_failures(&self) -> u64 {
        self.hnsw.as_ref().map(|ix| ix.add_failures()).unwrap_or(0)
    }
}

/// Read all durably committed, live text records without opening any companion file for write.
///
/// This does not create missing files, acquire a writer lock, update a header, or run recovery.
/// The caller is responsible for holding an appropriate shard-level read lock if a writer may
/// exist concurrently. On a v1 shard, records after `committed_count` are intentionally ignored:
/// they are not durable evidence and a normal mutable open would discard them during recovery.
pub fn read_live_texts_read_only(dir: &Path, name: &str) -> Result<Vec<ReadOnlyRecord>> {
    if sealed::exists(dir) {
        return Err(MsegError::WrongKey(
            "this store is encrypted; its text cannot be read without its key".into(),
        ));
    }
    let (mseg_path, _vec_path, txt_path, _edg_path) = Segment::paths(dir, name);
    let mseg_file = File::open(&mseg_path)?;
    let mmap = unsafe { Mmap::map(&mseg_file)? };
    if mmap.len() < FILE_HEADER_SIZE {
        return Err(MsegError::Corrupt(format!(
            "{}.mseg shorter than file header",
            name
        )));
    }
    let header = read_header(&mmap)?;
    if !header.is_valid() {
        return Err(MsegError::BadHeader);
    }
    if mmap.len() < mseg_len_for(0) as usize {
        return Err(MsegError::Corrupt("mseg shorter than slot region".into()));
    }
    let capacity = (mmap.len() - SLOT_REGION_OFFSET) / SLOT_SIZE;
    let visible_slots = if header.format_version() >= 1 {
        header.committed_count()
    } else {
        header.slot_count()
    };
    if visible_slots as usize > capacity {
        return Err(MsegError::Corrupt(
            "committed slot count exceeds AMR slot capacity".into(),
        ));
    }
    // A committed compaction that is not finished is applied here in memory only: the text is
    // in the new file if that has not been renamed yet, at the offsets of the journal.
    let files = compaction::Files::of(dir, name);
    let moved: std::collections::HashMap<u32, u32> = match files.journal()? {
        Some(journal) => journal
            .moves
            .iter()
            .filter_map(|m| Some((m.slot, m.text_ptr?)))
            .collect(),
        None => Default::default(),
    };
    let mut text_file = if !moved.is_empty() && files.txt_next.exists() {
        File::open(&files.txt_next)?
    } else {
        File::open(txt_path)?
    };
    let mut records = Vec::new();
    for index in 0..visible_slots as usize {
        let offset = SLOT_REGION_OFFSET + index * SLOT_SIZE;
        let slot = SlotHeader::ref_from_bytes(&mmap[offset..offset + SLOT_SIZE])
            .copied()
            .map_err(|_| MsegError::Corrupt("slot cast failed".into()))?;
        if slot.is_tombstoned() || slot.is_superseded() || slot.text_len_lz4() == 0 {
            continue;
        }
        let mut block = vec![0u8; slot.text_len_lz4() as usize];
        let ptr = moved
            .get(&(index as u32))
            .copied()
            .unwrap_or_else(|| slot.text_ptr());
        text_file.seek(SeekFrom::Start(u64::from(ptr)))?;
        text_file.read_exact(&mut block)?;
        let raw = read_text(
            &block,
            TextRef {
                text_ptr: 0,
                text_len_lz4: slot.text_len_lz4(),
                text_len_raw: slot.text_len_raw(),
            },
        )?;
        let text = String::from_utf8(raw)
            .map_err(|error| MsegError::Corrupt(format!("slot text not utf8: {error}")))?;
        records.push(ReadOnlyRecord {
            slot_id: slot.id(),
            layer: slot.layer(),
            text,
        });
    }
    Ok(records)
}

/// The committed, live text records of an encrypted store, decrypted into memory with the data
/// key of its tenant. No content is written; as at every open, only what a stopped flush left
/// behind is removed. The caller holds a shard lock, as for [`read_live_texts_read_only`].
pub fn read_live_texts_sealed(
    dir: &Path,
    name: &str,
    data_key: &[u8],
    tenant: &str,
) -> Result<Vec<ReadOnlyRecord>> {
    let mut segment = Segment::open_sealed(dir, name, data_key, tenant)?;
    // Nothing was changed, so nothing is to be written when it is dropped.
    segment.closed = true;
    let header = segment.header();
    let visible = if header.format_version() >= 1 {
        header.committed_count()
    } else {
        header.slot_count()
    };
    let mut records = Vec::new();
    for index in 0..visible as usize {
        let slot = segment.slot(index)?;
        if slot.is_tombstoned() || slot.is_superseded() || slot.text_len_lz4() == 0 {
            continue;
        }
        let raw = segment.read_text_block(TextRef {
            text_ptr: slot.text_ptr(),
            text_len_lz4: slot.text_len_lz4(),
            text_len_raw: slot.text_len_raw(),
        })?;
        let text = String::from_utf8(raw)
            .map_err(|error| MsegError::Corrupt(format!("slot text not utf8: {error}")))?;
        records.push(ReadOnlyRecord {
            slot_id: slot.id(),
            layer: slot.layer(),
            text,
        });
    }
    Ok(records)
}

impl Drop for Segment {
    fn drop(&mut self) {
        // Best-effort flush on drop (SPEC §4.3 Shard::drop flushes). Errors are swallowed
        // here only because Drop cannot return them; explicit flush() is offered for callers
        // that must observe failure.
        match &mut self.store {
            Store::Files(files) => {
                let _ = files.mmap.flush();
                let _ = files.vec_mmap.flush();
            }
            Store::Sealed(_) => {
                let _ = self.close();
            }
        }
    }
}

fn unix_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// A header claiming more slots than the store holds was damaged: refuse it rather than read
/// past the end later.
fn check_claimed(header: &FileHeader, capacity: usize) -> Result<()> {
    let claimed = if header.format_version() < 1 {
        header.slot_count()
    } else {
        header.slot_count().max(header.committed_count())
    };
    if claimed as usize > capacity {
        return Err(MsegError::Corrupt(format!(
            "header claims {claimed} slots but the store holds {capacity}"
        )));
    }
    Ok(())
}

// --- header helpers (cast to/from the mmap prefix) ------------------------------

fn read_header(mmap: &[u8]) -> Result<FileHeader> {
    FileHeader::ref_from_bytes(&mmap[..FILE_HEADER_SIZE])
        .copied()
        .map_err(|_| MsegError::Corrupt("file header cast failed".into()))
}

fn write_header(mmap: &mut [u8], hdr: &FileHeader) {
    mmap[..FILE_HEADER_SIZE].copy_from_slice(hdr.as_bytes());
}

#[cfg(test)]
mod crash_tests {
    use crate::{Filter, MemoryInput, Segment};
    use tempfile::tempdir;

    /// Simulate a crash in the exact danger window: N slots flushed (committed), M more appended
    /// and their slots msync'd to disk, but the process dies BEFORE the checkpoint advances. On
    /// reopen, recovery must discard the M uncommitted slots — surviving count = N, no corruption.
    #[test]
    fn recovers_to_last_checkpoint_after_crash() {
        let dir = tempdir().unwrap();
        const N: usize = 100;
        const M: usize = 37;
        {
            let mut seg = Segment::create(dir.path(), "g", 4).unwrap();
            for i in 0..N {
                seg.insert(MemoryInput::new(
                    format!("c{i}"),
                    vec![i as f32, 1.0, 0.0, 0.0],
                ))
                .unwrap();
            }
            seg.flush().unwrap(); // checkpoint at N
            for i in 0..M {
                seg.insert(MemoryInput::new(
                    format!("u{i}"),
                    vec![1000.0 + i as f32, 1.0, 0.0, 0.0],
                ))
                .unwrap();
            }
            // crash window: slots durable on disk, but committed_count NOT advanced (no flush()).
            let files = seg.files().unwrap();
            files.mmap.flush().unwrap();
            files.vec_mmap.flush().unwrap();
            files.mseg_file.sync_all().unwrap();
            // (drop without flush = power loss here)
        }
        // reopen → recovery truncates the uncommitted tail.
        let mut seg = Segment::open(dir.path(), "g").unwrap();
        assert_eq!(
            seg.slot_count(),
            N as u32,
            "uncommitted tail must be discarded"
        );
        // a query for an uncommitted vector must NOT return one (it's gone, not corrupt).
        let hits = seg
            .recall(&[1000.0, 1.0, 0.0, 0.0], &Filter::default(), 5)
            .unwrap();
        assert!(
            hits.iter().all(|h| (h.slot_id as usize) < N),
            "no recovered hit may reference a discarded slot"
        );
        // committed data is intact + queryable.
        let ok = seg
            .recall(&[5.0, 1.0, 0.0, 0.0], &Filter::default(), 1)
            .unwrap();
        assert_eq!(seg.get(ok[0].slot_id).unwrap().text, "c5");
    }
}
