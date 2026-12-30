//! mneme Python binding (pyo3). Same engine and on-disk format the Node binding wraps ("Path B —
//! `.amr` as the relational store" per that crate's docs) — one Rust core, two language bindings,
//! identical behavior. This is not a reimplementation of the engine.
//!
//! SCOPE, STATED HONESTLY: this is a v0.1 covering the operations most useful for evaluating and
//! integrating the engine from Python -- open, insert (plain and layered), vector recall (plain
//! and layer-filtered), BM25 lexical search, edges/graph traversal, and lifecycle (delete, flush,
//! live_count). It is not full parity with every method the Node binding exposes (temporal
//! snapshot/rewrite operations are not yet here); nothing below claims otherwise.

// `#[pymethods]`'s macro-generated glue for every `PyResult<T>`-returning method performs its own
// error conversion on top of what the method body already does, which clippy sees as converting
// `PyErr` to `PyErr` and flags as useless_conversion. Confirmed macro-generated, not a real issue
// in this crate's own code: every PyResult-returning method is flagged identically regardless of
// its body, while `live_count` (returns a bare `u32`, no PyResult) is not flagged at all. An
// impl-level `#[allow]` did not reach it -- the macro emits additional code outside that impl
// block's span -- so this is crate-level, which is the standard mitigation for this known pyo3+
// clippy interaction.
#![allow(clippy::useless_conversion)]

use icarus_crypto::vault::{self, Credentials, NewSource};
use icarus_ledger::{
    Anchor, AnchorPlace, AnchorStatus, EnvSigner, KeyLocation, SignedShard, SlotStatus,
};
use mneme_bm25::{bm25_search, Bm25Doc, Bm25Params};
use mseg::{Filter as MsegFilter, MemoryInput};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyModule};
use zeroize::Zeroizing;

/// Map the engine's error type to a Python exception with the real message, not a generic one --
/// a caller debugging "why did my insert fail" needs the engine's own words (dimension mismatch,
/// corrupt shard, tombstoned slot), not "an error occurred".
fn to_py_err<E: std::fmt::Display>(e: E) -> PyErr {
    PyValueError::new_err(e.to_string())
}

/// What the rollback anchor says, as `status` (`matches`, `rolled_back`, `damaged` or
/// `not_checked`) with
/// `write` (the last write the anchor saw) or `reason`.
fn rollback_dict<'py>(py: Python<'py>, status: &AnchorStatus) -> PyResult<Bound<'py, PyDict>> {
    let out = PyDict::new(py);
    match status {
        AnchorStatus::Matches { epoch } => {
            out.set_item("status", "matches")?;
            out.set_item("write", *epoch)?;
        }
        AnchorStatus::RolledBack(why) => {
            out.set_item("status", "rolled_back")?;
            out.set_item("reason", why)?;
        }
        AnchorStatus::Damaged(why) => {
            out.set_item("status", "damaged")?;
            out.set_item("reason", why)?;
        }
        AnchorStatus::NotChecked(why) => {
            out.set_item("status", "not_checked")?;
            out.set_item("reason", why)?;
        }
    }
    Ok(out)
}

/// One recall or BM25 hit.
#[pyclass]
#[derive(Clone)]
pub struct MnemeHit {
    #[pyo3(get)]
    pub slot_id: u32,
    #[pyo3(get)]
    pub score: f64,
    #[pyo3(get)]
    pub text: String,
}

#[pymethods]
impl MnemeHit {
    fn __repr__(&self) -> String {
        format!(
            "MnemeHit(slot_id={}, score={:.4}, text={:?})",
            self.slot_id,
            self.score,
            if self.text.len() > 40 {
                format!("{}…", &self.text[..40])
            } else {
                self.text.clone()
            }
        )
    }
}

/// A per-org mneme store (wraps one `.amr` shard). Not thread-safe by construction (matches the
/// Node binding: one shard, one owner) -- share across threads only behind your own lock, the
/// same rule that applies there.
#[pyclass]
pub struct MnemeStore {
    shard: SignedShard,
    signer: EnvSigner,
    dim: usize,
}

#[pymethods]
impl MnemeStore {
    /// Open (or create) the shard for `org_id` under `data_root` with embedding dimension `dim`.
    ///
    /// The store is encrypted and every write signed, with the tenant's keys from the vault in
    /// `key_dir` (default: `$ICARUS_HOME/keys`, else `~/.icarus/keys`), created with
    /// `icarus init`. A passphrase is read from `ICARUS_PASSPHRASE`.
    #[new]
    #[pyo3(signature = (data_root, org_id, dim, key_dir=None))]
    fn open(
        data_root: String,
        org_id: String,
        dim: usize,
        key_dir: Option<String>,
    ) -> PyResult<Self> {
        let data_root = std::path::PathBuf::from(data_root);
        let keys = match key_dir {
            Some(dir) => KeyLocation {
                dir: dir.into(),
                pin: std::env::var("ICARUS_ROOT_FINGERPRINT")
                    .ok()
                    .filter(|v| !v.is_empty()),
                anchors: AnchorPlace::from_env(),
            },
            None => KeyLocation::from_env().map_err(to_py_err)?,
        };
        let mut signer = EnvSigner::new(keys.clone(), &data_root);
        let mut shard =
            SignedShard::open(&data_root, &org_id, dim, keys, &mut signer).map_err(to_py_err)?;
        shard.set_source("python").map_err(to_py_err)?;
        Ok(MnemeStore { shard, signer, dim })
    }

    /// Check one slot's content and signature. Returns a dict with `status` (`verified`,
    /// `unsigned` or `failed`) and, when known, `key_id`, `alg`, `generation`, `deleted` and
    /// `reason`.
    fn verify_slot<'py>(&mut self, py: Python<'py>, slot_id: u32) -> PyResult<Bound<'py, PyDict>> {
        let out = PyDict::new(py);
        match self.shard.verify_slot(slot_id).map_err(to_py_err)? {
            SlotStatus::Verified {
                key_id,
                alg,
                generation,
                deleted,
                adopted,
            } => {
                out.set_item("status", "verified")?;
                out.set_item("key_id", key_id)?;
                out.set_item("alg", alg.name())?;
                out.set_item("generation", generation)?;
                out.set_item("deleted", deleted)?;
                out.set_item("adopted", adopted)?;
            }
            SlotStatus::Unsigned => out.set_item("status", "unsigned")?,
            SlotStatus::Failed(why) => {
                out.set_item("status", "failed")?;
                out.set_item("reason", why)?;
            }
        }
        Ok(out)
    }

    /// Why what this store returns is not to be taken as it is, or `None`.
    fn integrity_warning(&mut self) -> Option<String> {
        self.shard.integrity_warning()
    }

    /// Check every slot against the signature ledger, the audit log and the rollback anchor.
    /// `ok` is false if anything was changed, cut or rolled back. A missing anchor does not
    /// make `ok` false: look at `rollback["status"]`.
    fn verify_all<'py>(&mut self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let report = self.shard.verify_all().map_err(to_py_err)?;
        let out = PyDict::new(py);
        out.set_item("ok", report.ok())?;
        out.set_item("verified", report.verified)?;
        out.set_item("deleted", report.deleted)?;
        out.set_item("adopted", report.adopted)?;
        out.set_item("unsigned", report.unsigned)?;
        out.set_item("failures", report.failures)?;
        out.set_item("store_error", report.store_error)?;
        out.set_item("legacy", report.legacy)?;
        out.set_item("encrypted", report.encrypted)?;
        match report.audit {
            Some(audit) => {
                let log = PyDict::new(py);
                log.set_item("entries", audit.entries)?;
                log.set_item("checkpointed", audit.checkpointed)?;
                log.set_item("failures", audit.failures)?;
                out.set_item("audit", log)?;
            }
            None => out.set_item("audit", py.None())?,
        }
        out.set_item("rollback", rollback_dict(py, &report.rollback)?)?;
        Ok(out)
    }

    /// The writes from number `from_write` on, at most `limit`, as the audit log records them.
    /// `verify_all()` checks their signatures.
    #[pyo3(signature = (from_write=1, limit=100))]
    fn audit_entries<'py>(
        &mut self,
        py: Python<'py>,
        from_write: u64,
        limit: usize,
    ) -> PyResult<Vec<Bound<'py, PyDict>>> {
        let entries = self
            .shard
            .audit_entries(from_write, limit)
            .map_err(to_py_err)?;
        entries
            .into_iter()
            .map(|e| {
                let out = PyDict::new(py);
                out.set_item("write", e.seq)?;
                out.set_item("time_ns", e.at)?;
                out.set_item("op", e.op.name())?;
                out.set_item("source", e.source)?;
                out.set_item("key_id", e.key_id)?;
                out.set_item("alg", e.alg.name())?;
                out.set_item(
                    "slots",
                    e.changes.iter().map(|t| t.slot).collect::<Vec<_>>(),
                )?;
                Ok(out)
            })
            .collect()
    }

    /// Sign the head of the audit log with the SLH-DSA checkpoint key. Returns the number of
    /// the last write now covered. Done by itself every 1024 writes.
    fn audit_checkpoint(&mut self) -> PyResult<u64> {
        self.shard
            .audit_checkpoint(&mut self.signer)
            .map_err(to_py_err)
    }

    /// The rollback anchor of the store as it is now, as JSON, to keep somewhere else.
    fn anchor_export(&mut self) -> PyResult<String> {
        Ok(self.shard.anchor_export().map_err(to_py_err)?.to_json())
    }

    /// Compare the store with an anchor exported earlier. Returns a dict like
    /// `verify_all()["rollback"]`.
    fn anchor_check<'py>(&mut self, py: Python<'py>, anchor: &str) -> PyResult<Bound<'py, PyDict>> {
        let anchor = Anchor::parse(anchor.as_bytes()).map_err(to_py_err)?;
        let status = self.shard.check_anchor(&anchor).map_err(to_py_err)?;
        rollback_dict(py, &status)
    }

    /// Accept the store as it is although the anchor had seen a later or different state, for
    /// example after restoring a backup on purpose. The audit log records the decision.
    fn anchor_accept(&mut self) -> PyResult<()> {
        self.shard
            .anchor_accept(&mut self.signer)
            .map_err(to_py_err)
    }

    /// The number of the last write and the head of the audit log, in hex.
    fn position(&self) -> (u64, String) {
        self.shard.position()
    }

    /// Insert a memory (text + embedding). `valid_from` is nanoseconds since epoch (0 =
    /// unspecified). Returns the stable slot id.
    fn insert(&mut self, text: String, vector: Vec<f32>, valid_from: i64) -> PyResult<u32> {
        if vector.len() != self.dim {
            return Err(PyValueError::new_err(format!(
                "vector dim {} != store dim {}",
                vector.len(),
                self.dim
            )));
        }
        let mut m = MemoryInput::new(text, vector);
        m.valid_from = valid_from;
        self.shard.insert(&mut self.signer, m).map_err(to_py_err)
    }

    /// Insert tagged with a layer (0=memory, 1=evidence, 2=cognitive). Lets one shard hold all
    /// three layers, separated, for layer-filtered recall.
    fn insert_layered(
        &mut self,
        text: String,
        vector: Vec<f32>,
        valid_from: i64,
        layer: u8,
    ) -> PyResult<u32> {
        if vector.len() != self.dim {
            return Err(PyValueError::new_err(format!(
                "vector dim {} != store dim {}",
                vector.len(),
                self.dim
            )));
        }
        let mut m = MemoryInput::new(text, vector);
        m.valid_from = valid_from;
        m.layer = layer;
        self.shard.insert(&mut self.signer, m).map_err(to_py_err)
    }

    /// Build the HNSW overlay over current vectors (call after a bulk load). Below the overlay,
    /// recall is exact brute force.
    fn enable_hnsw(&mut self) -> PyResult<()> {
        self.shard.enable_hnsw().map_err(to_py_err)
    }

    /// Train this shard's PQ (Product Quantization) codebook and encode every live vector into
    /// its compact code, enabling `recall_pq()`. Deterministic given `seed` (same seed -> same
    /// codebook -> same recall_pq results). No implicit auto-train — this is the only way to
    /// make `pq_trained()` true, so a caller always knows exactly when the training cost was
    /// paid. Blocks for its full duration (k-means over every live vector) — call it after a
    /// bulk load or from a background job, not on a per-request path.
    ///
    /// Real, measured tradeoff (bge-m3, see mneme/bench/RESULTS.md) vs `enable_hnsw()`: at 10k
    /// vectors PQ wins BOTH build time and query latency at equal recall; at 100k it still
    /// builds ~6x faster but queries ~3x slower at equal recall (PQ stays O(n) per query with a
    /// cheap per-item cost; HNSW's near-O(log n) traversal wins as the shard grows). Good fit:
    /// shards you rebuild often (dev/test, small orgs). Measure your own shard size before
    /// choosing this over `enable_hnsw()` at real scale.
    fn train_pq(&mut self, seed: u64) -> PyResult<()> {
        self.shard.train_pq(seed).map_err(to_py_err)?;
        Ok(())
    }

    /// True if `train_pq()` has run at least once for this shard.
    fn pq_trained(&mut self) -> bool {
        self.shard.pq_trained()
    }

    /// PQ/ADC-backed recall — see `train_pq()`'s docstring for the real tradeoff before
    /// reaching for this over `recall()`. FAILS CLOSED: raises `ValueError` if `train_pq()`
    /// hasn't run yet, rather than silently falling back to a different search.
    fn recall_pq(&mut self, query: Vec<f32>, top_k: usize) -> PyResult<Vec<MnemeHit>> {
        if !self.shard.pq_trained() {
            return Err(PyValueError::new_err(
                "recall_pq: no PQ codebook trained yet -- call train_pq() first (see pq_trained())",
            ));
        }
        let hits = self
            .shard
            .recall_pq(&query, &MsegFilter::default(), top_k)
            .map_err(to_py_err)?;
        Ok(hits
            .into_iter()
            .map(|h| MnemeHit {
                slot_id: h.slot_id,
                score: h.score as f64,
                text: h.text,
            })
            .collect())
    }

    /// Recall the top-`top_k` memories for `query` (a raw embedding vector).
    fn recall(&mut self, query: Vec<f32>, top_k: usize) -> PyResult<Vec<MnemeHit>> {
        let hits = self
            .shard
            .recall(&query, &MsegFilter::default(), top_k)
            .map_err(to_py_err)?;
        Ok(hits
            .into_iter()
            .map(|h| MnemeHit {
                slot_id: h.slot_id,
                score: h.score as f64,
                text: h.text,
            })
            .collect())
    }

    /// Layer-filtered recall: `layer` 0=memory, 1=evidence, 2=cognitive; pass -1 for all layers.
    fn recall_layer(
        &mut self,
        query: Vec<f32>,
        top_k: usize,
        layer: i32,
    ) -> PyResult<Vec<MnemeHit>> {
        let filter = MsegFilter {
            layer: if layer < 0 { None } else { Some(layer as u8) },
            ..Default::default()
        };
        let hits = self
            .shard
            .recall(&query, &filter, top_k)
            .map_err(to_py_err)?;
        Ok(hits
            .into_iter()
            .map(|h| MnemeHit {
                slot_id: h.slot_id,
                score: h.score as f64,
                text: h.text,
            })
            .collect())
    }

    /// Native BM25 lexical search over every live record's stored text -- real document-
    /// frequency/IDF statistics, not a substring heuristic. See `mneme-bm25` for the algorithm;
    /// identical scoring to the Node binding's `bm25_search`, same shared crate.
    ///
    /// Known limitation stated rather than hidden: does not currently filter by layer (the
    /// underlying `Hit` type does not surface one) -- filter the returned `slot_id`s yourself if
    /// you need layer-scoped lexical search.
    fn bm25_search(&mut self, query: String, top_k: usize) -> PyResult<Vec<MnemeHit>> {
        let n = self.shard.slot_count();
        let mut rows: Vec<(u32, String)> = Vec::new();
        for idx in 0..n {
            if let Ok(hit) = self.shard.get(idx) {
                rows.push((idx, hit.text));
            }
        }
        let docs: Vec<Bm25Doc> = rows
            .iter()
            .map(|(id, text)| Bm25Doc { id: *id, text })
            .collect();
        let hits = bm25_search(&docs, &query, top_k, Bm25Params::default());
        let text_by_id: std::collections::HashMap<u32, &String> =
            rows.iter().map(|(id, text)| (*id, text)).collect();
        Ok(hits
            .into_iter()
            .map(|h| MnemeHit {
                slot_id: h.id,
                score: h.score,
                text: text_by_id
                    .get(&h.id)
                    .map(|t| (*t).clone())
                    .unwrap_or_default(),
            })
            .collect())
    }

    /// Add a typed edge slot_id -> target (type + weight, 0-255 each).
    fn add_edge(&mut self, slot_id: u32, target: u32, edge_type: u8, weight: u8) -> PyResult<()> {
        self.shard
            .add_edge(&mut self.signer, slot_id, target, edge_type, weight)
            .map_err(to_py_err)
    }

    /// Typed graph traversal from a single seed slot, up to `max_hops` of `edge_type` edges.
    fn traverse_typed(&mut self, seed: u32, edge_type: u8, max_hops: u8) -> PyResult<Vec<u32>> {
        self.shard
            .traverse_typed(&[seed], edge_type, max_hops)
            .map_err(to_py_err)
    }

    /// Number of live memories in the shard.
    fn live_count(&mut self) -> u32 {
        self.shard.live_count()
    }

    /// Delete a memory by slot id (tombstone; text/vector bytes reclaimed on the next compact()).
    fn delete(&mut self, slot_id: u32) -> PyResult<()> {
        self.shard
            .delete(&mut self.signer, slot_id)
            .map_err(to_py_err)
    }

    /// Flush pending writes to disk. The engine flushes on write already; call explicitly only
    /// when you need a durability point before an external event (e.g. before a backup snapshot).
    fn flush(&mut self) -> PyResult<()> {
        self.shard.flush().map_err(to_py_err)
    }
}

/// Create the vault that holds the signing keys, once per computer or server. Returns the root
/// fingerprint; keep a copy away from the data, it is what a later verifier pins.
///
/// Give `key_file` (created if missing, must not live in the data or key folder) or `passphrase`
/// (12 characters or more; `ICARUS_PASSPHRASE` is used when neither is given). `key_dir` defaults
/// to `$ICARUS_HOME/keys`, else `~/.icarus/keys`. An existing vault is never overwritten.
#[pyfunction]
#[pyo3(signature = (data_root, key_dir=None, passphrase=None, key_file=None))]
fn init_vault(
    data_root: String,
    key_dir: Option<String>,
    passphrase: Option<String>,
    key_file: Option<String>,
) -> PyResult<String> {
    let passphrase = passphrase.map(Zeroizing::new);
    let dir = match key_dir {
        Some(dir) => dir.into(),
        None => KeyLocation::from_env().map_err(to_py_err)?.dir,
    };
    let source = match (key_file, passphrase) {
        (Some(_), Some(_)) => {
            return Err(PyValueError::new_err(
                "give either key_file or passphrase, not both",
            ))
        }
        (Some(path), None) => NewSource::Keyfile(path.into()),
        (None, given) => NewSource::Passphrase(
            given
                .or_else(|| Credentials::from_env().passphrase)
                .ok_or_else(|| {
                    PyValueError::new_err("give key_file or passphrase (or ICARUS_PASSPHRASE)")
                })?,
        ),
    };
    vault::init(&dir, &source, &[data_root.into()])
        .map(|report| report.fingerprint)
        .map_err(to_py_err)
}

#[pymodule]
fn mneme_python(_py: Python<'_>, m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<MnemeStore>()?;
    m.add_class::<MnemeHit>()?;
    m.add_function(wrap_pyfunction!(init_vault, m)?)?;
    Ok(())
}

#[cfg(test)]
mod anchor_fuzz;
