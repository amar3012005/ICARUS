//! Seeded mutation test (F11) of the write-log replay: `read_log` takes the transactions of
//! `shard.wal` and decodes each one's content (`files::read_content` and the records inside it).
//! Two ways in: the frames as they are on disk (checksummed, so a change is refused or ends the
//! log), and the decrypted content of the first transaction, changed and sealed again under the
//! store key, so that the decoder itself reads the change. 2,000 iterations each.

use super::*;
use crate::read_log;
use icarus_crypto::seal::StoreKey;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::{Duration, Instant};

#[test]
fn fuzz_wal_transactions_and_content_through_read_log() {
    let root = tempfile::tempdir().expect("tempdir");
    let layout = Layout::under(root.path());
    vault::init(
        &layout.keys,
        &NewSource::Keyfile(root.path().join("apart/vault.key")),
        &layout.apart,
    )
    .expect("vault init");
    let mut vault =
        Vault::open(&layout.keys, &Credentials::default(), &layout.apart, None).expect("vault");
    {
        // Writes only: nothing is checkpointed, so every transaction stays in the write log.
        let mut store = SignedShard::open(&layout.data, TENANT, DIM, layout.location(), &mut vault)
            .expect("open");
        for i in 0..10 {
            store
                .insert(&mut vault, mem(&format!("wal record {i}"), i as f32))
                .expect("insert");
        }
        store
            .rewrite_text(&mut vault, 0, "rewritten")
            .expect("rewrite");
        store.add_edge(&mut vault, 0, 1, 2, 7).expect("edge");
        // Dropping a store checkpoints it, which empties the write log: keep it open instead.
        std::mem::forget(store);
    }
    let wal = fs::read(layout.data.join(TENANT).join(files::WAL)).expect("wal");
    let header = files::read_wal_header(&wal, true).expect("sealed write log header");
    let ledger = fs::read(layout.data.join(TENANT).join(files::LEDGER)).expect("ledger");
    let (store_id, _, _) = files::read_ledger_header(&ledger).expect("ledger header");
    let data_key = vault.data_key(TENANT).expect("data key");
    let key = StoreKey::new(&data_key, &store_id, TENANT);
    let body = wal[files::WAL_HEADER_LEN..].to_vec();
    let pristine = read_log(&body, header.epoch, Some(&key)).expect("the pristine write log reads");
    assert!(!pristine.is_empty(), "transactions are in the write log");
    let kept: Vec<(Vec<u8>, Vec<u8>)> = pristine
        .iter()
        .map(|t| (t.entry.clone(), t.entry_signature.clone()))
        .collect();
    let scale = std::env::var("ICARUS_FUZZ_ITERATIONS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(1);
    let n = 2_000 * scale;

    // 1. The frames on disk. A changed frame fails its checksum, so what reads back is a prefix
    //    of the transactions the log holds (a tail that no longer frames is an unfinished write).
    let mut rng = Rng(0x0A1A_0001);
    let mut answered = 0usize;
    for i in 0..n {
        let input = if i == 0 {
            body.clone()
        } else {
            mutate(&mut rng, &body)
        };
        let started = Instant::now();
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            read_log(&input, header.epoch, Some(&key))
        }));
        let took = started.elapsed();
        let fail = |what: &str| -> ! {
            let saved = std::env::temp_dir().join(format!("icarus-f11-wal-frames-{i}.bin"));
            let _ = fs::write(&saved, &input);
            panic!(
                "write log frames: {what} at iteration {i}, input saved to {}",
                saved.display()
            )
        };
        match outcome {
            Err(_) => fail("panic"),
            Ok(_) if took > Duration::from_secs(2) => fail("hang"),
            Ok(Err(_)) => {}
            Ok(Ok(txs)) => {
                answered += 1;
                for (k, t) in txs.iter().enumerate() {
                    let same = kept
                        .get(k)
                        .is_some_and(|(e, s)| *e == t.entry && *s == t.entry_signature);
                    if !same {
                        fail("it read a transaction the log does not hold");
                    }
                }
            }
        }
    }
    eprintln!("[fuzz] write log frames: {n} iterations, {answered} read, no panic, no hang");

    // 2. The decrypted content of the first transaction, changed and sealed again under the
    //    store key: the epoch, the entry, the signatures, the records and the content fields are
    //    read by the decoder itself.
    let (first_body, used) = match files::next(&body) {
        files::Next::Frame(b, used) => (b.to_vec(), used),
        _ => panic!("the first transaction is a whole frame"),
    };
    let epoch_bytes: [u8; 8] = first_body[..8].try_into().expect("epoch");
    let plain = key
        .open(&[b"wal", &epoch_bytes], &first_body[8..])
        .expect("the first transaction opens")
        .to_vec();
    let rest = &body[used..];
    let mut answered = 0usize;
    for i in 0..n {
        let changed = if i == 0 {
            plain.clone()
        } else {
            mutate(&mut rng, &plain)
        };
        let mut frame_body = epoch_bytes.to_vec();
        frame_body.extend_from_slice(&key.seal(&[b"wal", &epoch_bytes], &changed).expect("seal"));
        let mut input = files::frame(&frame_body);
        input.extend_from_slice(rest);
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            read_log(&input, header.epoch, Some(&key))
        }));
        match outcome {
            Err(_) => {
                let saved = std::env::temp_dir().join(format!("icarus-f11-wal-content-{i}.bin"));
                let _ = fs::write(&saved, &changed);
                panic!(
                    "write log content: panic at iteration {i}, content saved to {}",
                    saved.display()
                );
            }
            Ok(Ok(txs)) => {
                answered += 1;
                if txs.len() > pristine.len() {
                    panic!(
                        "write log content: more transactions than the log holds (iteration {i})"
                    );
                }
            }
            Ok(Err(_)) => {}
        }
    }
    eprintln!("[fuzz] write log content (read_content): {n} iterations, {answered} read, no panic, no hang");
}
