//! Seeded mutation fuzzing of the `.mpq` codebook reader (F11). A codebook file may come from
//! anywhere; `from_bytes` must refuse what it cannot read and never panic, hang or over-allocate,
//! and a codebook it accepts must be usable without a panic. Runs in release for the counts
//! below; `ICARUS_FUZZ_ITERATIONS=n` multiplies them. A failing input is saved to the temp folder.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::{Duration, Instant};

use mpq::{from_bytes, to_bytes, PqCodebook};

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
                let width = if rng.below(2) == 0 { 2 } else { 4 };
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

/// Runs `check` on the seeds and on mutations of them; returns how many inputs were accepted.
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
        let started = Instant::now();
        let outcome = catch_unwind(AssertUnwindSafe(|| check(&input)));
        let took = started.elapsed();
        if outcome.is_err() || took > Duration::from_secs(2) {
            let path = std::env::temp_dir().join(format!("icarus-fuzz-mpq-{i}.bin"));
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

fn trained() -> Vec<u8> {
    let mut rng = Rng(0x5EED);
    let vectors: Vec<Vec<f32>> = (0..96)
        .map(|_| {
            (0..16)
                .map(|_| (rng.below(2000) as f32 - 1000.0) / 1000.0)
                .collect()
        })
        .collect();
    let cb = PqCodebook::train(&vectors, 4, 16, 7);
    to_bytes(&cb, 1_700_000_000_000_000_000)
}

/// A codebook that loaded must encode and decode without a panic: the reader validates the
/// shape, and the codecs must rely on that.
fn use_codebook(bytes: &[u8]) -> bool {
    let Ok(cb) = from_bytes(bytes) else {
        return false;
    };
    let p = cb.params();
    let query = vec![0.25f32; p.dim];
    let code = cb.encode(&query);
    let _ = cb.decode(&code);
    true
}

#[test]
fn fuzz_mpq_reader() {
    let seed = trained();
    assert!(use_codebook(&seed), "the seed must load");
    let iterations = scale(150_000);
    let accepted = fuzz(
        "mpq reader",
        std::slice::from_ref(&seed),
        iterations,
        0xD1,
        use_codebook,
    );
    eprintln!("[fuzz] mpq reader: {iterations} iterations, {accepted} accepted, no panic, no hang");
}
