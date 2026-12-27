//! Compaction that a crash cannot leave half done.
//!
//! The text and edge regions are rewritten beside the old ones (`<name>.txt.next`,
//! `<name>.edg.next`) without touching a slot. A journal of the new offsets is then renamed into
//! place (`<name>.compaction`): that is the commit point. Only after it are the slots pointed at
//! their new offsets and the new files renamed over the old ones. Opening the segment finishes a
//! committed compaction and throws away an uncommitted one, so every memory reads either as it
//! did before or as it does after.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use mseg_format::{flags, MsegError, Result, TextRef, EDGE_WIRE_BYTES};
use zeroize::Zeroizing;

use super::sealed::Region;
use super::store::Store;
use super::Segment;

const MAGIC: &[u8; 8] = b"ICRSCMP1";
const HAS_TEXT: u8 = 1;
const HAS_EDGES: u8 = 2;
const HEADER_BYTES: usize = 8 + 8 + 8 + 4;
const MOVE_BYTES: usize = 4 + 1 + 4 + 4;

/// Where one slot's blocks are once the compaction is done.
#[derive(Debug, Clone, Copy)]
pub(super) struct Move {
    pub(super) slot: u32,
    pub(super) text_ptr: Option<u32>,
    pub(super) edge_ptr: Option<u32>,
}

#[derive(Debug)]
pub(super) struct Journal {
    text_len: u64,
    edge_len: u64,
    pub(super) moves: Vec<Move>,
}

/// FNV-1a: tells a damaged journal from a whole one. It is not a defence against tampering;
/// the signatures over the content are.
fn checksum(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

impl Journal {
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER_BYTES + self.moves.len() * MOVE_BYTES + 8);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&self.text_len.to_le_bytes());
        out.extend_from_slice(&self.edge_len.to_le_bytes());
        out.extend_from_slice(&(self.moves.len() as u32).to_le_bytes());
        for m in &self.moves {
            let kinds = u8::from(m.text_ptr.is_some()) * HAS_TEXT
                + u8::from(m.edge_ptr.is_some()) * HAS_EDGES;
            out.extend_from_slice(&m.slot.to_le_bytes());
            out.push(kinds);
            out.extend_from_slice(&m.text_ptr.unwrap_or(0).to_le_bytes());
            out.extend_from_slice(&m.edge_ptr.unwrap_or(0).to_le_bytes());
        }
        let sum = checksum(&out);
        out.extend_from_slice(&sum.to_le_bytes());
        out
    }

    fn decode(bytes: &[u8]) -> Option<Journal> {
        let body = bytes.len().checked_sub(8)?;
        let (body, sum) = bytes.split_at(body);
        if body.len() < HEADER_BYTES || &body[..8] != MAGIC || checksum(body).to_le_bytes() != sum {
            return None;
        }
        let u64_at = |at: usize| u64::from_le_bytes(body[at..at + 8].try_into().unwrap());
        let u32_at =
            |bytes: &[u8], at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        let entries = &body[HEADER_BYTES..];
        let count = u32_at(body, 24) as usize;
        if count.checked_mul(MOVE_BYTES)? != entries.len() {
            return None;
        }
        let moves = entries
            .as_chunks::<MOVE_BYTES>()
            .0
            .iter()
            .map(|e| Move {
                slot: u32_at(e, 0),
                text_ptr: (e[4] & HAS_TEXT != 0).then(|| u32_at(e, 5)),
                edge_ptr: (e[4] & HAS_EDGES != 0).then(|| u32_at(e, 9)),
            })
            .collect();
        Some(Journal {
            text_len: u64_at(8),
            edge_len: u64_at(16),
            moves,
        })
    }
}

/// The files of one segment's compaction.
pub(super) struct Files {
    pub(super) txt: PathBuf,
    pub(super) txt_next: PathBuf,
    pub(super) edg: PathBuf,
    pub(super) edg_next: PathBuf,
    journal: PathBuf,
    journal_tmp: PathBuf,
}

impl Files {
    pub(super) fn of(dir: &Path, name: &str) -> Files {
        let path = |suffix: &str| dir.join(format!("{name}.{suffix}"));
        Files {
            txt: path("txt"),
            txt_next: path("txt.next"),
            edg: path("edg"),
            edg_next: path("edg.next"),
            journal: path("compaction"),
            journal_tmp: path("compaction.tmp"),
        }
    }

    /// The committed compaction that is not finished yet, if there is one.
    pub(super) fn journal(&self) -> Result<Option<Journal>> {
        let mut bytes = Vec::new();
        match File::open(&self.journal) {
            Ok(mut file) => file.read_to_end(&mut bytes)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        match Journal::decode(&bytes) {
            Some(journal) => Ok(Some(journal)),
            None => Err(MsegError::Corrupt(format!(
                "the compaction journal {} is damaged; nothing was changed",
                self.journal.display()
            ))),
        }
    }

    /// Remove what a compaction that never committed left behind.
    pub(super) fn discard_staged(&self) -> Result<()> {
        for path in [&self.txt_next, &self.edg_next, &self.journal_tmp] {
            remove_if_there(path)?;
        }
        Ok(())
    }

    /// A new segment has nothing to finish.
    pub(super) fn discard_all(&self) -> Result<()> {
        remove_if_there(&self.journal)?;
        self.discard_staged()
    }
}

/// Earlier builds rewrote the slot offsets before the new files were in place. What one of
/// them left when it was stopped cannot be finished from here, and opening it for writing
/// could destroy the only good copy of a block.
pub(super) fn refuse_old_leftovers(dir: &Path, name: &str) -> Result<()> {
    for suffix in ["txt.compact", "edg.compact"] {
        let file = format!("{name}.{suffix}");
        if dir.join(&file).exists() {
            return Err(MsegError::Corrupt(format!(
                "a compaction by an earlier ICARUS was interrupted and left {file} in {}; \
                 nothing was changed. Copy the whole directory somewhere safe before anything \
                 else: restore it from a backup, or see SECURITY.md, \"Interrupted compaction\"",
                dir.display()
            )));
        }
    }
    Ok(())
}

fn remove_if_there(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// Write a new file and make it durable.
fn create_synced(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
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

impl Segment {
    /// Compact the variable regions (SPEC §5.5): keep only the text and edge blocks of live
    /// slots, reclaiming what deleted and replaced memories held (§6.4). Slot ids are not
    /// renumbered (§6.3) and the vectors are untouched. Returns the bytes reclaimed.
    ///
    /// A crash at any point leaves every memory readable: the next [`Segment::open`] finishes
    /// or discards the compaction. After an error past the commit point, text and edges are
    /// refused until the segment is opened again (or this is called again).
    ///
    /// An encrypted segment is rewritten in memory and committed by one flush.
    pub fn compact(&mut self) -> Result<u64> {
        if self.is_sealed() {
            return self.compact_sealed();
        }
        self.finish_compaction()?;
        self.flush()?;
        let files = Files::of(&self.dir, &self.name);
        let before = self.txt_len + self.edg_len;
        files.discard_staged()?;
        let journal = match self.stage_compaction(&files) {
            Ok(journal) => journal,
            Err(error) => {
                // Nothing committed: the segment is as it was. A leftover is harmless.
                let _ = files.discard_staged();
                return Err(error);
            }
        };
        let after = journal.text_len + journal.edge_len;
        create_synced(&files.journal_tmp, &journal.encode())?;
        crash_point("compact-staged");

        self.interrupted = true;
        if let Err(error) = std::fs::rename(&files.journal_tmp, &files.journal) {
            self.interrupted = false;
            let _ = files.discard_staged();
            return Err(error.into());
        }
        sync_dir(&self.dir)?;
        crash_point("compact-committed");
        self.finish_compaction()?;
        Ok(before.saturating_sub(after))
    }

    /// Write the live blocks to the new files. No slot changes.
    fn stage_compaction(&mut self, files: &Files) -> Result<Journal> {
        let (text, edges, moves) = self.live_blocks()?;
        create_synced(&files.txt_next, &text)?;
        crash_point("compact-staged-text");
        create_synced(&files.edg_next, &edges)?;
        Ok(Journal {
            text_len: text.len() as u64,
            edge_len: edges.len() as u64,
            moves,
        })
    }

    /// The text and edge blocks of the live slots, packed, and where each slot's block goes.
    #[allow(clippy::type_complexity)]
    fn live_blocks(&self) -> Result<(Zeroizing<Vec<u8>>, Vec<u8>, Vec<Move>)> {
        // Sized once: a buffer that grows would leave copies of the text behind.
        let mut text = Zeroizing::new(Vec::with_capacity(self.txt_len as usize));
        let mut edges = Vec::new();
        let mut moves = Vec::new();
        for i in 0..self.slot_count() as usize {
            let slot = self.slot(i)?;
            if slot.is_tombstoned() {
                continue;
            }
            let mut m = Move {
                slot: i as u32,
                text_ptr: None,
                edge_ptr: None,
            };
            if slot.text_len_lz4() != 0 {
                self.check_text_ref(TextRef {
                    text_ptr: slot.text_ptr(),
                    text_len_lz4: slot.text_len_lz4(),
                    text_len_raw: slot.text_len_raw(),
                })?;
                m.text_ptr = Some(text.len() as u32);
                let start = text.len();
                text.resize(start + slot.text_len_lz4() as usize, 0);
                self.store
                    .read_text(u64::from(slot.text_ptr()), &mut text[start..])?;
            }
            if slot.has_flag(flags::EDGE_OVERFLOW) {
                let (ptr, count) = slot.edge_overflow();
                m.edge_ptr = Some(edges.len() as u32);
                let block = self.read_edge_bytes(ptr, count as usize * EDGE_WIRE_BYTES)?;
                edges.extend_from_slice(&block);
            }
            if m.text_ptr.is_some() || m.edge_ptr.is_some() {
                moves.push(m);
            }
        }
        Ok((text, edges, moves))
    }

    /// Point every slot at its block's new place.
    fn move_slots(&mut self, moves: &[Move]) -> Result<()> {
        for (n, m) in moves.iter().enumerate() {
            if n == moves.len() / 2 {
                crash_point("compact-mid-apply");
            }
            let mut slot = self.slot(m.slot as usize)?;
            if let Some(ptr) = m.text_ptr {
                slot.set_text_ptr(ptr);
            }
            if let Some(ptr) = m.edge_ptr {
                let (_, count) = slot.edge_overflow();
                slot.set_edge_overflow(ptr, count);
            }
            self.write_slot(m.slot as usize, &slot)?;
        }
        Ok(())
    }

    fn mark_compacted(&mut self, text_len: u64) {
        let compacted_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as i64)
            .unwrap_or(0);
        self.with_header_mut(|h| {
            h.set_var_region_len(text_len as u32);
            h.set_last_compact_at(compacted_at);
        });
    }

    /// Nothing of this is on disk before the flush, and the flush commits it whole.
    fn compact_sealed(&mut self) -> Result<u64> {
        self.flush()?;
        let before = self.txt_len + self.edg_len;
        let (text, edges, moves) = self.live_blocks()?;
        let after = (text.len() + edges.len()) as u64;
        self.move_slots(&moves)?;
        if let Store::Sealed(sealed) = &mut self.store {
            sealed.replace(Region::Text, &text)?;
            sealed.replace(Region::Edges, &edges)?;
        }
        self.txt_len = text.len() as u64;
        self.edg_len = edges.len() as u64;
        self.mark_compacted(self.txt_len);
        self.flush()?;
        Ok(before.saturating_sub(after))
    }

    /// Carry out a committed compaction. Every step can be repeated, so this also finishes one
    /// that stopped anywhere after the commit. Does nothing when there is none.
    pub(super) fn finish_compaction(&mut self) -> Result<()> {
        let files = Files::of(&self.dir, &self.name);
        let Some(journal) = files.journal()? else {
            return Ok(());
        };
        self.interrupted = true;
        self.check_journal(&files, &journal)?;

        self.move_slots(&journal.moves)?;
        let store = self.files()?;
        store.mmap.flush()?;
        store.mseg_file.sync_all()?;
        crash_point("compact-slots-moved");

        if files.txt_next.exists() {
            std::fs::rename(&files.txt_next, &files.txt)?;
        }
        crash_point("compact-text-replaced");
        if files.edg_next.exists() {
            std::fs::rename(&files.edg_next, &files.edg)?;
        }
        sync_dir(&self.dir)?;
        crash_point("compact-edges-replaced");

        let store = self.files()?;
        store.txt_file = OpenOptions::new().read(true).write(true).open(&files.txt)?;
        store.edg_file = OpenOptions::new().read(true).write(true).open(&files.edg)?;
        self.txt_len = journal.text_len;
        self.edg_len = journal.edge_len;
        self.mark_compacted(journal.text_len);
        let store = self.files()?;
        store.mmap.flush()?;
        store.mseg_file.sync_all()?;
        remove_if_there(&files.journal)?;
        sync_dir(&self.dir)?;
        self.interrupted = false;
        Ok(())
    }

    /// Before anything is changed: the new files are the ones the journal describes, and every
    /// move stays inside them.
    fn check_journal(&self, files: &Files, journal: &Journal) -> Result<()> {
        let wrong = || {
            MsegError::Corrupt(
                "the compaction journal does not match the segment; nothing was changed".into(),
            )
        };
        let length = |next: &Path, done: &Path| -> Result<u64> {
            let path = if next.exists() { next } else { done };
            Ok(std::fs::metadata(path)?.len())
        };
        if length(&files.txt_next, &files.txt)? != journal.text_len
            || length(&files.edg_next, &files.edg)? != journal.edge_len
        {
            return Err(wrong());
        }
        for m in &journal.moves {
            let slot = self.slot(m.slot as usize).map_err(|_| wrong())?;
            let text_fits = m.text_ptr.is_none_or(|ptr| {
                u64::from(ptr) + u64::from(slot.text_len_lz4()) <= journal.text_len
            });
            let edges_fit = m.edge_ptr.is_none_or(|ptr| {
                let (_, count) = slot.edge_overflow();
                u64::from(ptr) + u64::from(count) * EDGE_WIRE_BYTES as u64 <= journal.edge_len
            });
            if !text_fits || !edges_fit {
                return Err(wrong());
            }
        }
        Ok(())
    }

    /// Text and edges cannot be read or written while the slots and the files may disagree.
    pub(super) fn check_not_interrupted(&self) -> Result<()> {
        if self.interrupted {
            return Err(MsegError::Corrupt(
                "a compaction stopped before it finished; open the store again to finish it".into(),
            ));
        }
        Ok(())
    }
}
