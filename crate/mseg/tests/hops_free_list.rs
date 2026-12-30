//! Regression (F11): a deleted slot is on the free list, and its adjacency[0] is the next free
//! slot, not a neighbour. A graph walk must not expand from it, nor return it.

use mseg::{Filter, MemoryInput, Shard};

const DIM: usize = 4;

#[test]
fn a_deleted_slot_does_not_lead_the_hop_walk() {
    let root = tempfile::tempdir().expect("tempdir");
    let mut shard = Shard::open(root.path(), "acme", DIM).expect("open");
    let segment = shard.segment();
    // Slot 0 matches the query and links to slot 1.
    let mut matched = MemoryInput::new("a", vec![1.0, 0.0, 0.0, 0.0]);
    matched.adjacency[0] = 1;
    segment.insert(matched).expect("insert a");
    segment
        .insert(MemoryInput::new("b", vec![0.0, 1.0, 0.0, 0.0]))
        .expect("insert b");
    segment
        .insert(MemoryInput::new("c", vec![0.0, 0.0, 1.0, 0.0]))
        .expect("insert c");
    // Slot 1 is deleted: its adjacency[0] now links to the free list.
    segment.delete(1).expect("delete b");
    let hits = segment
        .recall_with_hops(&[1.0, 0.0, 0.0, 0.0], &Filter::default(), 3, 2)
        .expect("recall with hops");
    assert!(hits.iter().any(|h| h.text == "a"), "the match is returned");
    assert!(
        hits.iter().all(|h| h.text != "b"),
        "a deleted record is not returned"
    );
}
