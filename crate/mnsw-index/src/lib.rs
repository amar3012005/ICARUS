//! `.mnsw` HNSW index — a thin wrapper over `usearch` (reference/OPENSOURCE_RECON.md).
//!
//! mneme does NOT implement HNSW (recon denylist). This crate only owns the mapping
//! `usearch label == mneme slot id` and a save/load lifecycle for the `.mnsw` file. The
//! append-only `.mseg` write path stays physically separate (SPEC §6.1/§6.2): callers add
//! to this index from a *background* indexer, never inline on insert.
//!
//! F11: the file holds the slot vectors, not the usearch graph. usearch's loader is not hardened
//! against damaged or crafted input (a crafted graph with a valid digest crashed `search` with
//! SIGSEGV), so a saved index is loaded by validating every entry here and then rebuilding the
//! graph with `add`. usearch never reads bytes that came from a file.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use sha2::{Digest, Sha384};
use usearch::{Index, IndexOptions, MetricKind, ScalarKind};

/// Magic, dimension, entry count and SHA-384 of the body: the frame of a saved index.
const FRAME_MAGIC: &[u8; 8] = b"MNSWIDX2";
const FRAME_HEADER_LEN: usize = 8 + 4 + 8 + 48;

/// Errors from the HNSW overlay. usearch errors are stringified (it returns its own type).
#[derive(Debug)]
pub enum MnswError {
    Usearch(String),
    DimMismatch { index: usize, got: usize },
}

impl std::fmt::Display for MnswError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MnswError::Usearch(m) => write!(f, "usearch: {m}"),
            MnswError::DimMismatch { index, got } => {
                write!(f, "dim mismatch: index={index} got={got}")
            }
        }
    }
}
impl std::error::Error for MnswError {}

pub type Result<T> = std::result::Result<T, MnswError>;

/// One HNSW search hit: a mneme slot id and its distance (lower = closer for Cos).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Candidate {
    pub slot_id: u32,
    pub distance: f32,
}

/// HNSW index over mneme slot vectors. `label == slot_id` (u64-widened). `labels` lists the slots
/// the index holds, so that the saved file can carry their vectors.
pub struct MnswIndex {
    index: Index,
    dim: usize,
    labels: Mutex<BTreeSet<u32>>,
}

fn envn(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn opts(dim: usize) -> IndexOptions {
    IndexOptions {
        dimensions: dim,
        metric: MetricKind::Cos,
        // Graph connectivity + build/search expansion. Defaults (M=48/efc=256/efs=400) maximize
        // recall (== float32 baseline) for small/medium orgs. At millions of vectors the high M
        // makes the build expensive, so MNEME_HNSW_M / _EFC / _EFS tune it down (e.g. M=16) for a
        // fast build + lower RAM, trading a little recall — the standard scale knob.
        connectivity: envn("MNEME_HNSW_M", 48),
        expansion_add: envn("MNEME_HNSW_EFC", 256),
        expansion_search: envn("MNEME_HNSW_EFS", 400),
        // HNSW graph quantization. Default f32 for recall parity with a float32 baseline (small/
        // medium orgs). At scale the f32 graph is the RAM bottleneck (~dim*4 B/vec); set
        // MNEME_HNSW_QUANT=i8 for a 4×-smaller index (~0.5% recall@5 cost) so millions of vectors
        // fit in RAM. The exact-rerank over the raw .vec keeps final recall high either way.
        quantization: match std::env::var("MNEME_HNSW_QUANT").as_deref() {
            Ok("i8") | Ok("int8") => ScalarKind::I8,
            _ => ScalarKind::F32,
        },
        ..Default::default()
    }
}

/// T1-5 (ICARUS ROADMAP.md) — usearch's own `expansion_search` (query-time HNSW graph
/// traversal width) was a flat 400 regardless of corpus size. That default was tuned and
/// gate-proven at 1M scale (P3: recall@10=99.25%, 1.33ms p50) but never re-validated smaller.
/// Measured directly (`examples/ef_sweep.rs`, real bge-m3 corpus, ground-truth recall@10 vs
/// brute force): at 10k vectors, EFS=16 already holds recall@10=1.0000 and EFS=40 cuts p50
/// from ~3.6ms to ~2.5ms (~30%) with zero recall loss down to EFS=16. `scaled_efs` uses 64 for
/// that tier — 4x the measured-lossless floor, since only one corpus/dim was swept and a size
/// tier this small warrants margin, not the exact minimum. The 100k/500k breakpoints are a
/// reasoned interpolation, NOT independently measured — re-run the sweep at those scales before
/// trusting them as tightly as the 10k tier. Above 500k, EFS stays at the original 400: that is
/// the exact value the 1M-scale gate validated, deliberately untouched, zero regression risk.
/// `MNEME_HNSW_EFS` still overrides unconditionally when set (manual tuning / this sweep tool).
fn scaled_efs(n: usize) -> usize {
    if n <= 20_000 {
        64
    } else if n <= 100_000 {
        128
    } else if n <= 500_000 {
        256
    } else {
        400
    }
}

/// Bytes of one saved entry: the slot id (4, little-endian) and `dim` f32 values.
fn entry_len(dim: usize) -> usize {
    4 + 4 * dim
}

fn lock(labels: &Mutex<BTreeSet<u32>>) -> MutexGuard<'_, BTreeSet<u32>> {
    labels
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl MnswIndex {
    /// Create an empty index of dimension `dim`, reserving room for `capacity` vectors.
    pub fn new(dim: usize, capacity: usize) -> Result<MnswIndex> {
        let index = Index::new(&opts(dim)).map_err(|e| MnswError::Usearch(e.to_string()))?;
        index
            .reserve(capacity.max(1))
            .map_err(|e| MnswError::Usearch(e.to_string()))?;
        if std::env::var("MNEME_HNSW_EFS").is_err() {
            index.change_expansion_search(scaled_efs(capacity));
        }
        Ok(MnswIndex {
            index,
            dim,
            labels: Mutex::new(BTreeSet::new()),
        })
    }

    pub fn dim(&self) -> usize {
        self.dim
    }

    /// Number of vectors currently in the index.
    pub fn len(&self) -> usize {
        self.index.size()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Add (or replace) the vector for `slot_id`. Does NOT auto-grow — the caller must ensure
    /// capacity via [`MnswIndex::reserve`] first (usearch `reserve` reallocates the graph and is
    /// NOT safe concurrent with `search`, so growth must be coordinated by the caller, not
    /// hidden here). Concurrent `add`/`search` ARE safe.
    pub fn add(&self, slot_id: u32, vector: &[f32]) -> Result<()> {
        if vector.len() != self.dim {
            return Err(MnswError::DimMismatch {
                index: self.dim,
                got: vector.len(),
            });
        }
        self.index
            .add(slot_id as u64, vector)
            .map_err(|e| MnswError::Usearch(e.to_string()))?;
        lock(&self.labels).insert(slot_id);
        Ok(())
    }

    /// Current reserved capacity.
    pub fn capacity(&self) -> usize {
        self.index.capacity()
    }

    /// Reserve capacity for at least `capacity` vectors. NOT safe concurrent with `search` or
    /// `add` (reallocates) — the caller must hold exclusive access.
    pub fn reserve(&self, capacity: usize) -> Result<()> {
        self.index
            .reserve(capacity)
            .map_err(|e| MnswError::Usearch(e.to_string()))
    }

    /// Top-`k` approximate nearest neighbours as `(slot_id, distance)`.
    pub fn search(&self, query: &[f32], k: usize) -> Result<Vec<Candidate>> {
        if query.len() != self.dim {
            return Err(MnswError::DimMismatch {
                index: self.dim,
                got: query.len(),
            });
        }
        let m = self
            .index
            .search(query, k)
            .map_err(|e| MnswError::Usearch(e.to_string()))?;
        Ok(m.keys
            .iter()
            .zip(m.distances.iter())
            .map(|(&key, &distance)| Candidate {
                slot_id: key as u32,
                distance,
            })
            .collect())
    }

    /// Forget the vector of `slot_id`. NOT safe concurrent with `add` or `search` — the caller
    /// must hold exclusive access.
    pub fn remove(&self, slot_id: u32) -> Result<()> {
        self.index
            .remove(slot_id as u64)
            .map(|_| ())
            .map_err(|e| MnswError::Usearch(e.to_string()))?;
        lock(&self.labels).remove(&slot_id);
        Ok(())
    }

    /// Copy the vector the index holds for `slot_id` into `out`, which must be `dim` long.
    /// False when there is none.
    pub fn vector_into(&self, slot_id: u32, out: &mut [f32]) -> Result<bool> {
        if out.len() != self.dim {
            return Err(MnswError::DimMismatch {
                index: self.dim,
                got: out.len(),
            });
        }
        self.index
            .get(slot_id as u64, out)
            .map(|found| found > 0)
            .map_err(|e| MnswError::Usearch(e.to_string()))
    }

    /// True if `slot_id` is present.
    pub fn contains(&self, slot_id: u32) -> bool {
        self.index.contains(slot_id as u64)
    }

    /// Persist the index to `path` (the `.mnsw` file), replacing it whole.
    pub fn save(&self, path: &Path) -> Result<()> {
        let mut bytes = vec![0u8; self.serialized_len()];
        self.save_to_buffer(&mut bytes)?;
        let tmp = PathBuf::from(format!("{}.tmp", path.display()));
        std::fs::write(&tmp, &bytes).map_err(|e| MnswError::Usearch(e.to_string()))?;
        std::fs::rename(&tmp, path).map_err(|e| MnswError::Usearch(e.to_string()))
    }

    /// How many bytes [`MnswIndex::save_to_buffer`] writes: the frame and one entry per vector.
    pub fn serialized_len(&self) -> usize {
        FRAME_HEADER_LEN + lock(&self.labels).len() * entry_len(self.dim)
    }

    /// Persist the index into `out`, which must be [`MnswIndex::serialized_len`] long. The body
    /// holds each slot's id and vector, in id order, behind a header that names the dimension,
    /// the entry count and the body's SHA-384 digest. [`MnswIndex::load_from_buffer`] checks all of
    /// it, then rebuilds the graph.
    pub fn save_to_buffer(&self, out: &mut [u8]) -> Result<()> {
        let labels: Vec<u32> = lock(&self.labels).iter().copied().collect();
        let body_len = labels.len() * entry_len(self.dim);
        if out.len() != FRAME_HEADER_LEN + body_len {
            return Err(MnswError::Usearch(format!(
                "buffer of {} bytes for an index of {}",
                out.len(),
                FRAME_HEADER_LEN + body_len
            )));
        }
        let (header, body) = out.split_at_mut(FRAME_HEADER_LEN);
        let mut vector = vec![0f32; self.dim];
        for (at, &label) in labels.iter().enumerate() {
            if !self.vector_into(label, &mut vector)? {
                return Err(MnswError::Usearch(format!("slot {label} has no vector")));
            }
            let entry = &mut body[at * entry_len(self.dim)..(at + 1) * entry_len(self.dim)];
            entry[..4].copy_from_slice(&label.to_le_bytes());
            for (n, value) in vector.iter().enumerate() {
                entry[4 + 4 * n..8 + 4 * n].copy_from_slice(&value.to_le_bytes());
            }
        }
        header[..8].copy_from_slice(FRAME_MAGIC);
        header[8..12].copy_from_slice(&(self.dim as u32).to_le_bytes());
        header[12..20].copy_from_slice(&(labels.len() as u64).to_le_bytes());
        header[20..FRAME_HEADER_LEN].copy_from_slice(&Sha384::digest(&*body));
        Ok(())
    }

    /// Load an index of dimension `dim` from bytes written by [`MnswIndex::save_to_buffer`].
    /// Every check runs before anything is built: the frame (magic, dimension, length, digest),
    /// then each entry (whole entries only, finite values, each slot once). The graph is then
    /// built with `add`, so usearch never reads the bytes themselves (F11).
    pub fn load_from_buffer(bytes: &[u8], dim: usize) -> Result<MnswIndex> {
        let damaged = |why: &str| MnswError::Usearch(format!("the saved index is damaged: {why}"));
        if bytes.len() < FRAME_HEADER_LEN || &bytes[..8] != FRAME_MAGIC {
            return Err(damaged("not a saved index"));
        }
        let file_dim = u32::from_le_bytes(bytes[8..12].try_into().expect("4 bytes")) as usize;
        if file_dim != dim {
            return Err(MnswError::DimMismatch {
                index: file_dim,
                got: dim,
            });
        }
        if dim == 0 {
            return Err(damaged("no dimension"));
        }
        let body = &bytes[FRAME_HEADER_LEN..];
        let count = u64::from_le_bytes(bytes[12..20].try_into().expect("8 bytes"));
        if count.checked_mul(entry_len(dim) as u64) != Some(body.len() as u64) {
            return Err(damaged("the entry count does not match the length"));
        }
        if Sha384::digest(body)[..] != bytes[20..FRAME_HEADER_LEN] {
            return Err(damaged("the digest does not match"));
        }
        let size = entry_len(dim);
        if !body.chunks_exact(size).remainder().is_empty() {
            return Err(damaged("a partial entry"));
        }
        // Validate every entry before the first add.
        let mut seen = BTreeSet::new();
        let mut entries: Vec<(u32, Vec<f32>)> = Vec::with_capacity(body.len() / size);
        for entry in body.chunks_exact(size) {
            let label = u32::from_le_bytes(entry[..4].try_into().expect("4 bytes"));
            if !seen.insert(label) {
                return Err(damaged("a slot is listed twice"));
            }
            let mut values = Vec::with_capacity(dim);
            for n in 0..dim {
                let at = 4 + 4 * n;
                let value = f32::from_le_bytes(entry[at..at + 4].try_into().expect("4 bytes"));
                if !value.is_finite() {
                    return Err(damaged("a value is not finite"));
                }
                values.push(value);
            }
            entries.push((label, values));
        }
        let index = MnswIndex::new(dim, entries.len())?;
        for (label, values) in &entries {
            index.add(*label, values)?;
        }
        Ok(index)
    }

    /// Load an index of dimension `dim` from a `.mnsw` file written by [`MnswIndex::save`].
    pub fn load(path: &Path, dim: usize) -> Result<MnswIndex> {
        let bytes = std::fs::read(path).map_err(|e| MnswError::Usearch(e.to_string()))?;
        Self::load_from_buffer(&bytes, dim)
    }
}
