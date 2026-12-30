//! Seeded mutation fuzzing of the probe segment reader (F11). `Segment::open` maps a file and
//! checks its header and length; `brute_scan` then reads every record. A damaged file must be
//! refused with an error, or open and scan without a panic, a hang or a fault. Every run is
//! seeded, so a repeat tries the same inputs. `ICARUS_FUZZ_ITERATIONS=n` multiplies the counts.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::{Duration, Instant};

use mneme_probe::{quantize_i8, write_segment, Segment, HEADER_SIZE};
use tempfile::tempdir;

const DIM: usize = 16;
const RECORDS: u32 = 8;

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
            // Header fields (dim, count) and record ids get extreme values as well.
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

fn unit(seed: u64) -> Vec<f32> {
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
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-6);
    v.iter_mut().for_each(|x| *x /= norm);
    v
}

fn scale(base: usize) -> usize {
    base * std::env::var("ICARUS_FUZZ_ITERATIONS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
}

/// Opens the bytes as a segment and scans it. `Ok(true)` when it opened and scanned, `Ok(false)`
/// when it was refused with an error.
fn open_and_scan(path: &std::path::Path, bytes: &[u8]) -> Result<bool, String> {
    std::fs::write(path, bytes).map_err(|e| e.to_string())?;
    let Ok(segment) = Segment::open(path) else {
        return Ok(false);
    };
    let query = quantize_i8(&unit(7));
    if query.len() != segment.dim() {
        return Ok(false);
    }
    Ok(segment.brute_scan(&query, 5).is_ok())
}

#[test]
fn fuzz_probe_segment_reader() {
    let root = tempdir().expect("tempdir");
    let seed_path = root.path().join("seed.probe");
    let ids: Vec<u32> = (0..RECORDS).collect();
    let vectors: Vec<Vec<i8>> = (0..RECORDS as u64)
        .map(|s| quantize_i8(&unit(s + 1)))
        .collect();
    write_segment(&seed_path, DIM, &ids, &vectors).expect("seed segment");
    let seed = std::fs::read(&seed_path).expect("seed bytes");
    assert_eq!(
        open_and_scan(&seed_path, &seed),
        Ok(true),
        "the seed segment opens and scans"
    );
    assert!(seed.len() > HEADER_SIZE);

    let work = root.path().join("work.probe");
    let iterations = scale(20_000);
    let mut rng = Rng(0xF11B);
    let mut accepted = 0usize;
    for i in 0..iterations {
        let input = if i == 0 {
            seed.clone()
        } else {
            mutate(&mut rng, &seed)
        };
        // Kept before the check: a crash of the process cannot be caught, but its input stays.
        let kept = std::env::temp_dir().join("icarus-fuzz-probe-last.bin");
        let _ = std::fs::write(&kept, &input);
        let started = Instant::now();
        let outcome = catch_unwind(AssertUnwindSafe(|| open_and_scan(&work, &input)));
        let took = started.elapsed();
        match outcome {
            Err(_) => panic!(
                "probe segment: panic at iteration {i}, input saved to {}",
                kept.display()
            ),
            Ok(Err(e)) => panic!("probe segment: io error at iteration {i}: {e}"),
            Ok(Ok(true)) => accepted += 1,
            Ok(Ok(false)) => {}
        }
        assert!(
            took < Duration::from_secs(2),
            "probe segment: iteration {i} took {took:?}"
        );
    }
    eprintln!("[fuzz] probe segment reader: {iterations} iterations, {accepted} accepted, no panic, no hang");
}
