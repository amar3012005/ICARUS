//! F11 at the store level: the graph is built in the background, and signed writes, deletes,
//! a close during the build and a later erasure keep the store whole.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use icarus_crypto::vault::{self, Credentials, NewSource, Vault};
use icarus_ledger::{erase_tenant, AnchorPlace, KeyLocation, SignedShard};
use mseg::{Filter, MemoryInput};

const DIM: usize = 128;
const TENANT: &str = "acme";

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

struct World {
    root: tempfile::TempDir,
}

impl World {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let w = World { root };
        vault::init(
            &w.keys_dir(),
            &NewSource::Keyfile(w.root.path().join("apart/vault.key")),
            &w.apart(),
        )
        .unwrap();
        w
    }
    fn data(&self) -> PathBuf {
        self.root.path().join("data")
    }
    fn keys_dir(&self) -> PathBuf {
        self.root.path().join("home/keys")
    }
    fn apart(&self) -> Vec<PathBuf> {
        vec![self.data(), self.root.path().join("home")]
    }
    fn keys(&self) -> KeyLocation {
        KeyLocation {
            dir: self.keys_dir(),
            pin: None,
            anchors: AnchorPlace::Folder(self.root.path().join("anchors")),
        }
    }
    fn vault(&self) -> Vault {
        Vault::open(
            &self.keys_dir(),
            &Credentials::default(),
            &self.apart(),
            None,
        )
        .unwrap()
    }
    fn open(&self, vault: &mut Vault) -> SignedShard {
        SignedShard::open(&self.data(), TENANT, DIM, self.keys(), vault).unwrap()
    }
}

#[test]
fn signed_writes_and_a_delete_during_the_build_survive_a_reopen() {
    let w = World::new();
    let mut vault = w.vault();
    {
        let mut store = w.open(&mut vault);
        for i in 0..1_500u64 {
            let mem = MemoryInput::new(format!("record {i}"), vector(i));
            store.insert(&mut vault, mem).unwrap();
        }
        store.flush().unwrap();
        store.enable_hnsw().unwrap();

        // Writes while the graph is building: a delete, then a write that takes the freed slot.
        store.delete(&mut vault, 3).unwrap();
        let needle = MemoryInput::new("needle".to_string(), vector(900_001));
        let needle_id = store.insert(&mut vault, needle).unwrap();
        assert_eq!(needle_id, 3, "the write reuses the freed slot");

        store.index_drain();
        assert!(store.hnsw_ready());
        let hits = store
            .recall(&vector(900_001), &Filter::default(), 1)
            .unwrap();
        assert_eq!(hits.first().map(|h| h.text.as_str()), Some("needle"));
        let hits = store.recall(&vector(3), &Filter::default(), 10).unwrap();
        assert!(
            hits.iter().all(|h| h.text != "record 3"),
            "deleted record came back"
        );
        store.flush().unwrap();
        assert!(store.verify_all().unwrap().ok());
    }

    // Reopened: the store verifies, and the graph built again answers the same.
    let mut store = w.open(&mut vault);
    assert!(store.verify_all().unwrap().ok());
    store.enable_hnsw().unwrap();
    store.index_drain();
    let hits = store
        .recall(&vector(900_001), &Filter::default(), 1)
        .unwrap();
    assert_eq!(hits.first().map(|h| h.text.as_str()), Some("needle"));
    let hits = store.recall(&vector(42), &Filter::default(), 1).unwrap();
    assert_eq!(hits.first().map(|h| h.text.as_str()), Some("record 42"));
}

#[test]
fn closing_during_a_build_leaves_a_store_that_verifies_and_erases() {
    let w = World::new();
    let mut vault = w.vault();
    {
        let mut store = w.open(&mut vault);
        for i in 0..1_500u64 {
            let mem = MemoryInput::new(format!("record {i}"), vector(i));
            store.insert(&mut vault, mem).unwrap();
        }
        store.flush().unwrap();
        store.enable_hnsw().unwrap();
        let at = Instant::now();
        drop(store);
        assert!(
            at.elapsed() < Duration::from_secs(10),
            "closing waited for the graph: {:?}",
            at.elapsed()
        );
    }
    {
        let mut store = w.open(&mut vault);
        assert!(store.verify_all().unwrap().ok());
    }
    let erased = erase_tenant(&w.data(), TENANT, DIM, &w.keys(), &mut vault).unwrap();
    assert!(erased.folder_removed);
    assert!(!w.data().join(TENANT).exists());
}
