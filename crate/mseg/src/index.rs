//! Asynchronous HNSW indexer (SPEC §6.2: recall never blocks on index rebuild).
//!
//! A single background thread owns the add path into the `usearch` index. Enabling the graph
//! starts that thread on a snapshot of the live vectors (F11): the graph is built in the
//! background, so opening a store does not wait for it. Until the snapshot is in the graph
//! ([`AsyncIndexer::is_ready`]), the segment recalls by exact scan. Every later `enqueue` goes
//! through the same channel, behind the snapshot, so the graph receives the adds in the order
//! they were made. `recall` calls `search` on the shared index once it is ready — usearch
//! supports concurrent search while the thread adds — so a query never waits for pending adds;
//! it sees a slightly stale index (bounded by the async lag), exactly as the invariant allows.
//! This module is the ONLY place index mutation happens; the append path (`append.rs`) has no
//! edge to it.
//!
//! Dropping the indexer cancels a build that has not finished: it stops after the add in hand,
//! so closing a store never waits for the whole graph.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender, SyncSender};
use std::sync::{Arc, RwLock};
use std::thread::JoinHandle;

use mnsw_index::{Candidate, MnswIndex};

use mseg_format::{MsegError, Result};

/// Bounded async-index queue. Past this many pending adds, `enqueue` waits for the thread to catch
/// up (backpressure that never drops a vector and never reorders adds).
const QUEUE_CAP: usize = 65_536;

/// Messages to the background indexer thread.
enum Msg {
    Add(u32, Vec<f32>),
    /// Barrier: the thread replies once every prior `Add` has been applied (flush/test helper).
    Drain(Sender<()>),
}

/// Grow the index capacity to at least `need`, doubling, BEFORE any add can overflow it.
/// usearch `reserve` reallocates the graph and is unsafe concurrent with `search`/`add`, so it
/// runs under the RwLock **write** guard (exclusive) while search/add take the **read** guard.
fn ensure_capacity(index: &RwLock<MnswIndex>, need: usize) {
    let (len_cap_ok, cap) = {
        let g = index.read().expect("index lock");
        (g.len() < g.capacity() && need <= g.capacity(), g.capacity())
    };
    if !len_cap_ok {
        let target = need.max(cap * 2).max(16);
        let g = index.write().expect("index lock");
        let _ = g.reserve(target);
    }
}

/// Owns the HNSW index and the background add thread. The index is behind an `RwLock` purely to
/// serialize the unsafe `reserve` (write) against concurrent `search`/`add` (read).
pub(crate) struct AsyncIndexer {
    index: Arc<RwLock<MnswIndex>>,
    tx: Option<SyncSender<Msg>>,
    queued: Arc<AtomicU64>, // enqueued-but-not-yet-applied = index lag (0 once caught up)
    failures: Arc<AtomicU64>, // adds that errored; should always be 0, >0 = degraded recall
    ready: Arc<AtomicBool>, // the snapshot is in the graph
    cancel: Arc<AtomicBool>, // set when the indexer is dropped: a build stops early
    handle: Option<JoinHandle<()>>,
}

/// Apply one add: grow under the write guard, then add under the read guard (concurrent with
/// searches). A slot that is used again replaces its old vector. A failed add is COUNTED, never
/// silently lost.
fn apply_add(index: &Arc<RwLock<MnswIndex>>, failures: &AtomicU64, id: u32, v: &[f32]) {
    if index.read().expect("index lock").contains(id)
        && index.write().expect("index lock").remove(id).is_err()
    {
        failures.fetch_add(1, Ordering::Relaxed);
        return;
    }
    let need = index.read().expect("index lock").len() + 1;
    ensure_capacity(index, need);
    let g = index.read().expect("index lock");
    if g.add(id, v).is_err() {
        failures.fetch_add(1, Ordering::Relaxed);
    }
}

impl AsyncIndexer {
    /// An index of dimension `dim` that is built in the background from `snapshot` (live slot
    /// ids and their vectors, all of dimension `dim`). Returns at once; [`AsyncIndexer::is_ready`]
    /// turns true when the snapshot is in the graph. An empty snapshot is ready at once.
    pub fn build(
        dim: usize,
        capacity: usize,
        snapshot: Vec<(u32, Vec<f32>)>,
    ) -> Result<AsyncIndexer> {
        Self::start(MnswIndex::new(dim, capacity).map_err(map_err)?, snapshot)
    }

    /// True once the snapshot is in the graph and every add since has been queued behind it.
    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    /// Persist the current index to a `.mnsw` file. Callers check [`AsyncIndexer::is_ready`]
    /// first: a build in progress has no complete graph to save.
    pub fn save(&self, path: &std::path::Path) -> Result<()> {
        self.drain();
        self.index
            .read()
            .expect("index lock")
            .save(path)
            .map_err(map_err)
    }

    /// Serialize the current index into a buffer that `room` provides for its length. Callers
    /// check [`AsyncIndexer::is_ready`] first, as for [`AsyncIndexer::save`].
    pub fn save_into<'a>(&self, room: impl FnOnce(usize) -> Result<&'a mut [u8]>) -> Result<()> {
        self.drain();
        let index = self.index.read().expect("index lock");
        let out = room(index.serialized_len())?;
        index.save_to_buffer(out).map_err(map_err)
    }

    /// Start the background thread on `index`: it adds the snapshot first (stopping early if the
    /// indexer is dropped), marks the graph ready, then applies the queued adds in order.
    fn start(index: MnswIndex, snapshot: Vec<(u32, Vec<f32>)>) -> Result<AsyncIndexer> {
        let index = Arc::new(RwLock::new(index));
        let (tx, rx) = mpsc::sync_channel::<Msg>(QUEUE_CAP); // bounded → backpressure, no RAM blowup
        let queued = Arc::new(AtomicU64::new(0));
        let failures = Arc::new(AtomicU64::new(0));
        let ready = Arc::new(AtomicBool::new(snapshot.is_empty()));
        let cancel = Arc::new(AtomicBool::new(false));
        let worker = index.clone();
        let w_queued = queued.clone();
        let w_failures = failures.clone();
        let w_ready = ready.clone();
        let w_cancel = cancel.clone();
        let handle = std::thread::Builder::new()
            .name("mneme-hnsw-indexer".into())
            .spawn(move || {
                if !snapshot.is_empty() {
                    if !add_snapshot(&worker, &w_failures, &snapshot, &w_cancel) {
                        return; // cancelled: the graph is never ready, nothing else is applied
                    }
                    drop(snapshot);
                    w_ready.store(true, Ordering::Release);
                }
                for msg in rx {
                    if w_cancel.load(Ordering::Acquire) {
                        break;
                    }
                    match msg {
                        Msg::Add(id, v) => {
                            apply_add(&worker, &w_failures, id, &v);
                            w_queued.fetch_sub(1, Ordering::Relaxed);
                        }
                        Msg::Drain(ack) => {
                            let _ = ack.send(());
                        }
                    }
                }
            })?;
        Ok(AsyncIndexer {
            index,
            tx: Some(tx),
            queued,
            failures,
            ready,
            cancel,
            handle: Some(handle),
        })
    }

    /// Enqueue a vector for asynchronous indexing. Never drops the add and never applies it out of
    /// order: when the queue is full the caller waits for the thread. Only a dead thread makes the
    /// add happen here, in the caller.
    pub fn enqueue(&self, slot_id: u32, vector: &[f32]) {
        if let Some(tx) = &self.tx {
            self.queued.fetch_add(1, Ordering::Relaxed);
            if tx.send(Msg::Add(slot_id, vector.to_vec())).is_err() {
                self.queued.fetch_sub(1, Ordering::Relaxed);
                apply_add(&self.index, &self.failures, slot_id, vector);
            }
        }
    }

    /// Pending adds not yet applied to the graph (index lag). 0 = fully caught up.
    pub fn index_lag(&self) -> u64 {
        self.queued.load(Ordering::Relaxed)
    }

    /// Count of adds that errored — should always be 0; >0 means recall may be missing vectors.
    pub fn add_failures(&self) -> u64 {
        self.failures.load(Ordering::Relaxed)
    }

    /// Concurrent approximate search over the current index snapshot (never blocks on adds).
    /// Callers use it only when [`AsyncIndexer::is_ready`].
    pub fn search(&self, query: &[f32], k: usize) -> Result<Vec<Candidate>> {
        self.index
            .read()
            .expect("index lock")
            .search(query, k)
            .map_err(map_err)
    }

    /// Number of vectors indexed so far.
    pub fn len(&self) -> usize {
        self.index.read().expect("index lock").len()
    }

    /// Block until every `enqueue` issued before this call has been applied, the snapshot
    /// included. Test/flush only: during a build this waits for the build to finish.
    pub fn drain(&self) {
        if let Some(tx) = &self.tx {
            let (ack_tx, ack_rx) = mpsc::channel();
            if tx.send(Msg::Drain(ack_tx)).is_ok() {
                let _ = ack_rx.recv();
            }
        }
    }
}

/// Add the snapshot to a fresh index. Returns false when the indexer was dropped meanwhile.
/// `MNEME_BUILD_PARALLEL=1` adds in parallel chunks (opt-in, see BENCHMARKS.md: it changes the
/// graph's shape); the default is sequential and deterministic.
fn add_snapshot(
    index: &Arc<RwLock<MnswIndex>>,
    failures: &AtomicU64,
    snapshot: &[(u32, Vec<f32>)],
    cancel: &AtomicBool,
) -> bool {
    const CHUNK: usize = 256;
    let parallel = std::env::var("MNEME_BUILD_PARALLEL").as_deref() == Ok("1");
    ensure_capacity(index, snapshot.len());
    for chunk in snapshot.chunks(CHUNK) {
        if cancel.load(Ordering::Acquire) {
            return false;
        }
        if parallel {
            use rayon::prelude::*;
            let g = index.read().expect("index lock");
            chunk.par_iter().for_each(|(id, v)| {
                if g.add(*id, v).is_err() {
                    failures.fetch_add(1, Ordering::Relaxed);
                }
            });
        } else {
            for (id, v) in chunk {
                apply_add(index, failures, *id, v);
            }
        }
    }
    !cancel.load(Ordering::Acquire)
}

impl Drop for AsyncIndexer {
    fn drop(&mut self) {
        // A build stops after the add in hand; the queue is closed so that the thread's loop ends.
        self.cancel.store(true, Ordering::Release);
        self.tx.take();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn map_err(e: mnsw_index::MnswError) -> MsegError {
    MsegError::Index(e.to_string())
}
