//! F11: the HNSW graph is built in the background. Enabling it returns at once; recall is an
//! exact scan until the graph holds every vector; writes and deletes made during the build are
//! kept; closing a segment during a build does not wait for the whole graph.

use std::time::{Duration, Instant};

use mseg::{Filter, Hit, MemoryInput, Segment};
use tempfile::tempdir;

fn vector(seed: u64, dim: usize) -> Vec<f32> {
    let mut s = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut v: Vec<f32> = (0..dim)
        .map(|_| {
            s ^= s >> 12;
            s ^= s << 25;
            s ^= s >> 27;
            let bits = s.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11;
            (bits as f64 / (1u64 << 53) as f64) as f32 - 0.5
        })
        .collect();
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    v.iter_mut().for_each(|x| *x /= n);
    v
}

fn insert(seg: &mut Segment, seed: u64, dim: usize) -> u32 {
    seg.insert(MemoryInput::new(
        format!("record {seed}"),
        vector(seed, dim),
    ))
    .unwrap()
}

fn top(seg: &mut Segment, seed: u64, dim: usize, k: usize) -> Vec<Hit> {
    seg.recall(&vector(seed, dim), &Filter::default(), k)
        .unwrap()
}

fn assert_first_hit(seg: &mut Segment, seed: u64, dim: usize, id: u32) {
    let hits = top(seg, seed, dim, 1);
    assert_eq!(
        hits.first().map(|h| (h.slot_id, h.text.clone())),
        Some((id, format!("record {seed}"))),
        "record {seed} is not found"
    );
}

#[test]
fn recall_gives_the_same_answers_before_and_after_the_graph_is_ready() {
    let dim = 64;
    let dir = tempdir().unwrap();
    let mut seg = Segment::create(dir.path(), "s", dim).unwrap();
    let ids: Vec<u32> = (0..2_000).map(|i| insert(&mut seg, i, dim)).collect();
    seg.enable_hnsw().unwrap();
    for seed in [0u64, 17, 999, 1_999] {
        assert_first_hit(&mut seg, seed, dim, ids[seed as usize]);
    }
    seg.index_drain();
    assert!(seg.hnsw_ready());
    assert_eq!(seg.index_lag(), 0);
    assert_eq!(seg.index_failures(), 0);
    assert_eq!(seg.hnsw_len(), 2_000, "every live vector is in the graph");
    for seed in [0u64, 17, 999, 1_999] {
        assert_first_hit(&mut seg, seed, dim, ids[seed as usize]);
    }
}

#[test]
fn an_empty_segment_has_a_ready_graph_at_once() {
    let dir = tempdir().unwrap();
    let mut seg = Segment::create(dir.path(), "s", 8).unwrap();
    seg.enable_hnsw().unwrap();
    assert!(seg.hnsw_ready());
}

#[test]
fn a_write_and_a_delete_during_the_build_are_kept() {
    let dim = 256;
    let n = 20_000u64;
    let dir = tempdir().unwrap();
    let mut seg = Segment::create(dir.path(), "s", dim).unwrap();
    let ids: Vec<u32> = (0..n).map(|i| insert(&mut seg, i, dim)).collect();
    seg.enable_hnsw().unwrap();
    assert!(
        !seg.hnsw_ready(),
        "the build must still run for this test to mean anything"
    );

    // Recall is still exact while the build runs: a record written now is found.
    let added = insert(&mut seg, 90_001, dim);
    assert_first_hit(&mut seg, 90_001, dim, added);

    // A delete, then a write that takes the freed slot back (the snapshot holds the old vector).
    seg.delete(ids[5]).unwrap();
    let reused = insert(&mut seg, 90_002, dim);
    assert_eq!(reused, ids[5], "the write reuses the freed slot");

    seg.index_drain();
    assert!(seg.hnsw_ready());
    assert_eq!(seg.index_lag(), 0);
    assert_eq!(seg.index_failures(), 0);

    assert_first_hit(&mut seg, 90_001, dim, added);
    assert_first_hit(&mut seg, 90_002, dim, reused);
    // The deleted record is not answered for its own vector: no resurrection.
    let hits = top(&mut seg, 5, dim, 10);
    assert!(
        hits.iter().all(|h| h.text != "record 5"),
        "a deleted record came back"
    );
    for seed in [0u64, 4, 6, 12_345, 19_999] {
        assert_first_hit(&mut seg, seed, dim, ids[seed as usize]);
    }
}

#[test]
fn a_flush_during_the_build_writes_no_graph_and_does_not_wait() {
    let dim = 1024;
    let dir = tempdir().unwrap();
    let mut seg = Segment::create(dir.path(), "s", dim).unwrap();
    for i in 0..20_000u64 {
        insert(&mut seg, i, dim);
    }
    seg.enable_hnsw().unwrap();
    assert!(!seg.hnsw_ready());
    let at = Instant::now();
    seg.flush().unwrap();
    assert!(
        at.elapsed() < Duration::from_secs(5),
        "flush waited for the build: {:?}",
        at.elapsed()
    );
    assert!(
        !dir.path().join("s.mnsw").exists(),
        "a graph that is not complete was saved"
    );
}

#[test]
fn closing_during_a_build_does_not_wait_for_the_graph() {
    let dim = 1024;
    let dir = tempdir().unwrap();
    let mut seg = Segment::create(dir.path(), "s", dim).unwrap();
    for i in 0..20_000u64 {
        insert(&mut seg, i, dim);
    }
    seg.enable_hnsw().unwrap();
    assert!(!seg.hnsw_ready());
    // A plain segment commits its records at flush (drop only flushes the mapped files).
    seg.flush().unwrap();
    let at = Instant::now();
    drop(seg);
    let took = at.elapsed();
    assert!(
        took < Duration::from_secs(5),
        "closing waited for the whole graph: {took:?}"
    );
    // Reopening gives a store that answers, exact until its own graph is ready.
    let mut seg = Segment::open(dir.path(), "s").unwrap();
    seg.enable_hnsw().unwrap();
    assert_first_hit(&mut seg, 7, dim, 7);
}
