//! A saved search graph must never hide a record. Each case leaves a graph that no longer
//! matches the store and asks for the records it does not know about.

use mseg::{Filter, MemoryInput, Segment};
use tempfile::tempdir;

const DIM: usize = 64;

/// A vector that depends on `seed` only, spread over the whole sphere, so that each record is
/// the one nearest to itself by a clear margin.
fn vector(seed: u64) -> Vec<f32> {
    let mut s = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut v: Vec<f32> = (0..DIM)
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

fn insert(seg: &mut Segment, seed: u64) -> u32 {
    seg.insert(MemoryInput::new(format!("record {seed}"), vector(seed)))
        .unwrap()
}

fn assert_first_hit(seg: &mut Segment, seed: u64, id: u32) {
    let hits = seg.recall(&vector(seed), &Filter::default(), 1).unwrap();
    assert_eq!(
        hits.first().map(|h| (h.slot_id, h.text.clone())),
        Some((id, format!("record {seed}"))),
        "record {seed} is not found"
    );
}

#[test]
fn an_older_saved_graph_at_10_000_records_still_returns_the_right_results() {
    let dir = tempdir().unwrap();
    let graph = dir.path().join("s.mnsw");
    let ids: Vec<u32> = {
        let mut seg = Segment::create(dir.path(), "s", DIM).unwrap();
        let ids = (0..10_000).map(|i| insert(&mut seg, i)).collect();
        seg.enable_hnsw().unwrap();
        // A graph is saved only once it is complete (F11): wait for the background build.
        seg.index_drain();
        seg.flush().unwrap();
        ids
    };
    let old_graph = std::fs::read(&graph).unwrap();

    // Without the graph loaded: 30 new records, and 30 that take the place of deleted ones.
    let (added, reused) = {
        let mut seg = Segment::open(dir.path(), "s").unwrap();
        let added: Vec<(u64, u32)> = (20_000..20_030).map(|s| (s, insert(&mut seg, s))).collect();
        for &id in &ids[100..130] {
            seg.delete(id).unwrap();
        }
        let reused: Vec<(u64, u32)> = (30_000..30_030).map(|s| (s, insert(&mut seg, s))).collect();
        assert!(reused.iter().all(|&(_, id)| ids[100..130].contains(&id)));
        seg.flush().unwrap();
        (added, reused)
    };

    // The graph of before those writes comes back, as an older release would leave it.
    std::fs::write(&graph, old_graph).unwrap();
    let mut seg = Segment::open(dir.path(), "s").unwrap();
    seg.enable_hnsw().unwrap();
    assert!(seg.hnsw_enabled());
    for &(seed, id) in added.iter().chain(&reused) {
        assert_first_hit(&mut seg, seed, id);
    }
    assert_first_hit(&mut seg, 5_000, ids[5_000]);
}

#[test]
fn a_write_without_the_graph_loaded_removes_the_saved_one() {
    let dir = tempdir().unwrap();
    let graph = dir.path().join("s.mnsw");
    {
        let mut seg = Segment::create(dir.path(), "s", DIM).unwrap();
        for i in 0..50 {
            insert(&mut seg, i);
        }
        seg.enable_hnsw().unwrap();
        // A graph is saved only once it is complete (F11): wait for the background build.
        seg.index_drain();
        seg.flush().unwrap();
    }
    assert!(graph.exists());
    let mut seg = Segment::open(dir.path(), "s").unwrap();
    assert!(graph.exists(), "opening alone keeps the graph");
    insert(&mut seg, 100);
    assert!(!graph.exists(), "an out-of-date graph stays behind");
}

#[test]
fn a_record_in_a_reused_slot_is_found_while_the_graph_is_loaded() {
    let dir = tempdir().unwrap();
    let mut seg = Segment::create(dir.path(), "s", DIM).unwrap();
    let ids: Vec<u32> = (0..500).map(|i| insert(&mut seg, i)).collect();
    seg.enable_hnsw().unwrap();
    seg.delete(ids[7]).unwrap();
    let id = insert(&mut seg, 900);
    assert_eq!(id, ids[7]);
    seg.index_drain();
    assert_eq!(seg.index_failures(), 0);
    assert_first_hit(&mut seg, 900, id);
}
