//! Where the bytes of a segment are: in mapped files, or decrypted in memory from a sealed
//! store. The segment reads and writes four regions and does not care which.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};

use memmap2::MmapMut;
use mseg_format::{MsegError, Result};

use super::sealed::{Region, Sealed};

pub(super) struct FileStore {
    pub(super) mseg_file: File,
    pub(super) mmap: MmapMut, // [header | pad | slot array]
    pub(super) vec_file: File,
    pub(super) vec_mmap: MmapMut, // parallel f32 vectors, entry i = slot i
    pub(super) txt_file: File,    // append-only text region
    pub(super) edg_file: File,    // append-only typed-edge overflow region
}

pub(super) enum Store {
    Files(FileStore),
    Sealed(Box<Sealed>),
}

fn read_file_at(mut file: &File, at: u64, out: &mut [u8]) -> Result<()> {
    file.seek(SeekFrom::Start(at))?;
    file.read_exact(out)?;
    Ok(())
}

fn append_file(mut file: &File, data: &[u8]) -> Result<()> {
    file.seek(SeekFrom::End(0))?;
    file.write_all(data)?;
    Ok(())
}

fn read_region(sealed: &Sealed, region: Region, at: u64, out: &mut [u8]) -> Result<()> {
    let bytes = sealed.bytes(region);
    let from = bytes.get(at as usize..).and_then(|b| b.get(..out.len()));
    let from = from.ok_or(MsegError::OutOfBounds {
        start: at as usize,
        end: at as usize + out.len(),
        len: bytes.len(),
    })?;
    out.copy_from_slice(from);
    Ok(())
}

impl Store {
    /// The header, padding and slot array.
    pub(super) fn slots(&self) -> &[u8] {
        match self {
            Store::Files(f) => &f.mmap,
            Store::Sealed(s) => s.bytes(Region::Slots),
        }
    }

    pub(super) fn write_slots(&mut self, at: usize, data: &[u8]) {
        match self {
            Store::Files(f) => f.mmap[at..at + data.len()].copy_from_slice(data),
            Store::Sealed(s) => s.write(Region::Slots, at, data),
        }
    }

    pub(super) fn vectors(&self) -> &[u8] {
        match self {
            Store::Files(f) => &f.vec_mmap,
            Store::Sealed(s) => s.bytes(Region::Vectors),
        }
    }

    pub(super) fn write_vectors(&mut self, at: usize, data: &[u8]) {
        match self {
            Store::Files(f) => f.vec_mmap[at..at + data.len()].copy_from_slice(data),
            Store::Sealed(s) => s.write(Region::Vectors, at, data),
        }
    }

    pub(super) fn read_text(&self, at: u64, out: &mut [u8]) -> Result<()> {
        match self {
            Store::Files(f) => read_file_at(&f.txt_file, at, out),
            Store::Sealed(s) => read_region(s, Region::Text, at, out),
        }
    }

    pub(super) fn append_text(&mut self, data: &[u8]) -> Result<()> {
        match self {
            Store::Files(f) => append_file(&f.txt_file, data),
            Store::Sealed(s) => s.append(Region::Text, data),
        }
    }

    pub(super) fn read_edges(&self, at: u64, out: &mut [u8]) -> Result<()> {
        match self {
            Store::Files(f) => read_file_at(&f.edg_file, at, out),
            Store::Sealed(s) => read_region(s, Region::Edges, at, out),
        }
    }

    pub(super) fn append_edges(&mut self, data: &[u8]) -> Result<()> {
        match self {
            Store::Files(f) => append_file(&f.edg_file, data),
            Store::Sealed(s) => s.append(Region::Edges, data),
        }
    }

    /// Make room for `slots_len` bytes of slots and `vectors_len` bytes of vectors.
    pub(super) fn grow(&mut self, slots_len: u64, vectors_len: u64) -> Result<()> {
        match self {
            Store::Files(f) => {
                f.mmap.flush()?;
                f.mseg_file.set_len(slots_len)?;
                // SAFETY: the segment owns the file and is its only writer.
                f.mmap = unsafe { MmapMut::map_mut(&f.mseg_file)? };
                f.vec_mmap.flush()?;
                f.vec_file.set_len(vectors_len)?;
                // SAFETY: as above.
                f.vec_mmap = unsafe { MmapMut::map_mut(&f.vec_file)? };
            }
            Store::Sealed(s) => {
                s.resize(Region::Slots, slots_len as usize)?;
                s.resize(Region::Vectors, vectors_len as usize)?;
            }
        }
        Ok(())
    }
}
