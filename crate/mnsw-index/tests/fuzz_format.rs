//! Seeded mutation fuzzing of the `.mnsw` saved-index loader (F11). A saved index is read by
//! `MnswIndex::load_from_buffer`, which validates every byte before usearch receives a vector:
//! a damaged file must be refused with an error, never a panic, an abort, a crash of the
//! process, a hang or a huge allocation. An index that loads must answer a search without a
//! panic. Runs in release; `ICARUS_FUZZ_ITERATIONS=n` multiplies the counts.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::{Duration, Instant};

use mnsw_index::MnswIndex;

const DIM: usize = 16;
/// Header of a saved index: magic, dimension, count and the SHA-384 of the body.
const HEADER: usize = 68;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

const EXTREMES: [u64; 9] = [
    0,
    1,
    2,
    0xff,
    0xffff,
    0x7fff_ffff,
    0x8000_0000,
    0xffff_ffff,
    u64::MAX,
];

fn mutate(rng: &mut Rng, base: &[u8]) -> Vec<u8> {
    let mut out = base.to_vec();
    for _ in 0..1 + rng.below(4) {
        let at = rng.below(out.len().max(1));
        match rng.below(8) {
            0 if !out.is_empty() => out[at] ^= 1 << rng.below(8),
            1 if !out.is_empty() => out[at] = rng.next() as u8,
            2 | 3 => {
                let width = if rng.below(2) == 0 { 4 } else { 8 };
                let value = if rng.below(4) == 0 {
                    rng.next()
                } else {
                    EXTREMES[rng.below(EXTREMES.len())]
                };
                let bytes = value.to_le_bytes();
                for (n, slot) in out.iter_mut().skip(at).take(width).enumerate() {
                    *slot = bytes[n];
                }
            }
            4 => out.truncate(at),
            5 => out.extend((0..1 + rng.below(32)).map(|_| rng.next() as u8)),
            6 if !out.is_empty() => {
                let len = 1 + rng.below(out.len() - at);
                out.drain(at..at + len);
            }
            _ => {}
        }
    }
    if out.is_empty() {
        out.push(0);
    }
    out
}

fn fuzz(
    name: &str,
    seeds: &[Vec<u8>],
    iterations: usize,
    seed: u64,
    check: impl Fn(&[u8]) -> bool,
) -> usize {
    let mut rng = Rng(seed | 1);
    let mut accepted = 0;
    for i in 0..iterations {
        let input = if i < seeds.len() {
            seeds[i].clone()
        } else {
            mutate(&mut rng, &seeds[i % seeds.len()])
        };
        // Kept before the check: a crash of the process cannot be caught, but its input stays.
        let _ = std::fs::write(
            std::env::temp_dir().join(format!("icarus-fuzz-mnsw-{name}-last.bin")),
            &input,
        );
        let started = Instant::now();
        let outcome = catch_unwind(AssertUnwindSafe(|| check(&input)));
        let took = started.elapsed();
        if outcome.is_err() || took > Duration::from_secs(2) {
            let path = std::env::temp_dir().join(format!("icarus-fuzz-mnsw-{i}.bin"));
            let _ = std::fs::write(&path, &input);
            panic!(
                "{name}: {} at iteration {i}, input saved to {}",
                if outcome.is_err() { "panic" } else { "hang" },
                path.display()
            );
        }
        accepted += usize::from(outcome.unwrap_or(false));
    }
    accepted
}

fn scale(base: usize) -> usize {
    base * std::env::var("ICARUS_FUZZ_ITERATIONS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
}

/// The frame `save_to_buffer` writes around a body, with a correct count and digest: what
/// somebody who can make a digest does. A body altered inside this frame reaches the loader's
/// entry checks, which must refuse it or accept only finite vectors.
fn reframe(dim: usize, body: &[u8]) -> Vec<u8> {
    use sha2::{Digest, Sha384};
    let entry = 4 + dim * 4;
    let count = (body.len() / entry) as u64;
    let mut out = Vec::with_capacity(HEADER + body.len());
    out.extend_from_slice(b"MNSWIDX2");
    out.extend_from_slice(&(dim as u32).to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&Sha384::digest(body));
    out.extend_from_slice(body);
    out
}

fn seed_index() -> Vec<u8> {
    let index = MnswIndex::new(DIM, 64).expect("index");
    let mut rng = Rng(0xFACE);
    for slot in 0..48u32 {
        let v: Vec<f32> = (0..DIM)
            .map(|_| (rng.below(2000) as f32 - 1000.0) / 1000.0)
            .collect();
        index.add(slot, &v).expect("add");
    }
    let mut out = vec![0u8; index.serialized_len()];
    index.save_to_buffer(&mut out).expect("save");
    out
}

/// Loads the bytes as an index of the seed's dimension, then searches it. A refusal is
/// `false`; a load that succeeds must also answer a search.
fn load_and_search(bytes: &[u8]) -> bool {
    let Ok(index) = MnswIndex::load_from_buffer(bytes, DIM) else {
        return false;
    };
    let query = vec![0.1f32; DIM];
    let _ = index.search(&query, 5);
    true
}

/// The body of a saved index behind a correct frame: the loader's own entries, mutated. Before
/// F11 the body was usearch's graph, which usearch loaded and searched; now every entry is
/// checked by this crate and usearch only receives labels and finite vectors.
#[test]
fn fuzz_mnsw_usearch_payload() {
    let seed = seed_index();
    let body = seed[HEADER..].to_vec();
    let framed = reframe(DIM, &body);
    assert!(load_and_search(&framed), "the reframed seed must load");
    let iterations = scale(20_000);
    let accepted = fuzz(
        "mnsw payload",
        std::slice::from_ref(&framed),
        iterations,
        0xE2,
        |bytes| {
            if bytes.len() > HEADER {
                // Mutate the body only; the frame is rebuilt around it.
                let body = bytes[HEADER..].to_vec();
                return load_and_search(&reframe(DIM, &body));
            }
            false
        },
    );
    eprintln!(
        "[fuzz] mnsw payload behind a correct frame: {iterations} iterations, {accepted} accepted"
    );
}

#[test]
fn fuzz_mnsw_loader() {
    let seed = seed_index();
    assert!(load_and_search(&seed), "the seed must load");
    let iterations = scale(40_000);
    let accepted = fuzz(
        "mnsw loader",
        std::slice::from_ref(&seed),
        iterations,
        0xE1,
        load_and_search,
    );
    eprintln!(
        "[fuzz] mnsw loader: {iterations} iterations, {accepted} accepted, no panic, no hang"
    );
}

/// Replays one saved input: `ICARUS_MNSW_REPLAY=<file>`, and `ICARUS_MNSW_REPLAY_SEARCH=1` to
/// search too. Used to find which step of the loader crashes; ignored in ordinary runs.
#[test]
#[ignore]
fn replay_saved_index() {
    let Ok(path) = std::env::var("ICARUS_MNSW_REPLAY") else {
        return;
    };
    let saved = std::fs::read(path).expect("saved input");
    // The fuzzer re-frames the body of a mutated input before the load: do the same.
    let bytes = if std::env::var("ICARUS_MNSW_REPLAY_REFRAME").is_ok() {
        reframe(DIM, &saved[HEADER..])
    } else {
        saved
    };
    eprintln!("[replay] loading {} bytes", bytes.len());
    let loaded = MnswIndex::load_from_buffer(&bytes, DIM);
    eprintln!("[replay] load returned ok={}", loaded.is_ok());
    if let (Ok(index), true) = (loaded, std::env::var("ICARUS_MNSW_REPLAY_SEARCH").is_ok()) {
        eprintln!("[replay] searching");
        let _ = index.search(&[0.1f32; DIM], 5);
        eprintln!("[replay] search returned");
    }
}

/// Regression (F11): a saved index that is cut, altered, of another dimension, or not an index
/// is refused with an error before usearch reads it.
#[test]
fn a_damaged_or_foreign_saved_index_is_refused_before_usearch_reads_it() {
    let seed = seed_index();
    assert!(MnswIndex::load_from_buffer(&seed, DIM).is_ok());
    assert!(
        MnswIndex::load_from_buffer(&seed[..seed.len() - 1], DIM).is_err(),
        "cut"
    );
    assert!(
        MnswIndex::load_from_buffer(&seed[..40], DIM).is_err(),
        "cut in the header"
    );
    let mut flipped = seed.clone();
    let last = flipped.len() - 1;
    flipped[last] ^= 1;
    assert!(
        MnswIndex::load_from_buffer(&flipped, DIM).is_err(),
        "flipped payload"
    );
    assert!(
        matches!(
            MnswIndex::load_from_buffer(&seed, DIM + 1),
            Err(mnsw_index::MnswError::DimMismatch { .. })
        ),
        "another dimension"
    );
    assert!(MnswIndex::load_from_buffer(b"not an index at all, just text", DIM).is_err());
    assert!(MnswIndex::load_from_buffer(&[], DIM).is_err());
}

/// Regression (F11): behind a correct digest, a body that lists a slot twice, holds a value that
/// is not finite, or is not a whole number of entries is refused by the loader's own checks.
#[test]
fn a_frame_with_a_valid_digest_but_a_bad_body_is_refused() {
    let entry = |label: u32, value: f32| {
        let mut e = label.to_le_bytes().to_vec();
        for _ in 0..DIM {
            e.extend_from_slice(&value.to_le_bytes());
        }
        e
    };
    let good = [entry(1, 0.5), entry(2, -0.25)].concat();
    assert!(
        MnswIndex::load_from_buffer(&reframe(DIM, &good), DIM).is_ok(),
        "two entries load"
    );
    let twice = [entry(1, 0.5), entry(1, 0.25)].concat();
    assert!(
        MnswIndex::load_from_buffer(&reframe(DIM, &twice), DIM).is_err(),
        "a slot twice"
    );
    let nan = [entry(1, 0.5), entry(2, f32::NAN)].concat();
    assert!(
        MnswIndex::load_from_buffer(&reframe(DIM, &nan), DIM).is_err(),
        "a NaN value"
    );
    let inf = entry(3, f32::INFINITY);
    assert!(
        MnswIndex::load_from_buffer(&reframe(DIM, &inf), DIM).is_err(),
        "an infinite value"
    );
    let short = good[..good.len() - 1].to_vec();
    assert!(
        MnswIndex::load_from_buffer(&reframe(DIM, &short), DIM).is_err(),
        "a short entry"
    );
}
