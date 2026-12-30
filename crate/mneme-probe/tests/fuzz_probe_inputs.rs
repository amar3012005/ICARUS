//! Seeded mutation fuzzing of the probe's two text-free input paths (F11):
//!
//! 1. `load_f32_matrix`, the little-endian float32 matrix reader that the bench loads its corpus
//!    and queries with. Each iteration mutates the bytes of a matrix file and reads it back with
//!    a dimension drawn from edge values (zero, one, the largest wrapping widths). The loader
//!    must either refuse, or return exactly the rows the bytes hold, bit for bit.
//! 2. The `mneme-bench` numeric arguments (`dim`, `top_k`, `warmup`, `repeats`) and the argument
//!    count. The real binary runs on tiny real files with mutated arguments. A malformed argument
//!    is a usage error (exit 2), a well-formed one that the files cannot satisfy is exit 1, and
//!    everything else measures (exit 0) and prints the dimension and top-k it was given. Never a
//!    panic, a signal, or a hang.
//!
//! Every run is seeded, so a repeat tries the same inputs. `ICARUS_FUZZ_ITERATIONS=n` multiplies
//! the counts. A failing input is saved to the temp folder.

use std::fs;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use mneme_probe::load_f32_matrix;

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

fn scale(base: usize) -> usize {
    base * std::env::var("ICARUS_FUZZ_ITERATIONS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
}

fn scratch(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir =
        std::env::temp_dir().join(format!("mneme-f11-{label}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).expect("scratch folder");
    dir
}

/// Byte-level changes: bit flips, random bytes, cuts, extensions, deletions and repeats.
fn mutate_bytes(rng: &mut Rng, base: &[u8]) -> Vec<u8> {
    let mut out = base.to_vec();
    for _ in 0..1 + rng.below(4) {
        let at = rng.below(out.len().max(1));
        match rng.below(8) {
            0 if !out.is_empty() => out[at] ^= 1 << rng.below(8),
            1 if !out.is_empty() => out[at] = rng.next() as u8,
            2 if !out.is_empty() => {
                // Float32 bit patterns that matter: zero, NaN, infinity, the largest finite.
                const SPECIAL: [[u8; 4]; 4] = [
                    [0, 0, 0, 0],
                    [0, 0, 0xc0, 0x7f],
                    [0, 0, 0x80, 0x7f],
                    [0xff, 0xff, 0x7f, 0x7f],
                ];
                let word = SPECIAL[rng.below(SPECIAL.len())];
                for (n, slot) in out.iter_mut().skip(at).take(4).enumerate() {
                    *slot = word[n];
                }
            }
            3 => out.truncate(at),
            4 => out.extend((0..1 + rng.below(7)).map(|_| rng.next() as u8)),
            5 if !out.is_empty() => {
                let len = 1 + rng.below(out.len() - at);
                out.drain(at..at + len);
            }
            6 if !out.is_empty() => {
                let len = 1 + rng.below(out.len() - at);
                let copy = out[at..at + len].to_vec();
                out.splice(at..at, copy);
            }
            _ => {}
        }
    }
    out
}

fn pristine_matrix(rng: &mut Rng, rows: usize, dim: usize) -> Vec<u8> {
    (0..rows * dim)
        .flat_map(|_| {
            let x = (rng.below(20_001) as f32 - 10_000.0) / 10_000.0;
            x.to_le_bytes()
        })
        .collect()
}

/// The dimensions the loader is driven with: small, zero, and the widths whose byte size wraps.
fn dim_for(rng: &mut Rng) -> usize {
    const EDGE: [usize; 8] = [
        0,
        1,
        2,
        3,
        1 << 62,
        (1 << 62) + 1,
        usize::MAX / 4,
        usize::MAX,
    ];
    if rng.below(3) == 0 {
        EDGE[rng.below(EDGE.len())]
    } else {
        1 + rng.below(6)
    }
}

#[test]
fn segment_length_saturates_instead_of_wrapping() {
    // A header of the largest count and dimension names more bytes than any file holds. The
    // length must saturate, never wrap to a small value that a short file would then match.
    let max = u32::MAX as usize;
    assert_eq!(mneme_probe::segment_len(max, max), usize::MAX);
    assert_eq!(mneme_probe::segment_len(0, 16), mneme_probe::HEADER_SIZE);
}

#[test]
fn fuzz_f32_matrix_loader() {
    let dir = scratch("matrix");
    let path = dir.join("matrix_f32.bin");
    let mut rng = Rng(0xB17C_0DE5);
    let count = scale(2_000);
    let base = pristine_matrix(&mut rng, 6, 4);
    fs::write(&path, &base).expect("pristine matrix");
    assert!(
        load_f32_matrix(&path, 4)
            .expect("the pristine matrix loads")
            .len()
            == 6,
        "pristine matrix reads back"
    );
    let mut accepted = 0usize;
    for i in 0..count {
        let dim = dim_for(&mut rng);
        let input = if i % 5 == 0 {
            // Every fifth input is a clean matrix of a random shape, so the accepting path runs.
            let rows = rng.below(7);
            let d = 1 + rng.below(5);
            pristine_matrix(&mut rng, rows, d)
        } else {
            mutate_bytes(&mut rng, &base)
        };
        fs::write(&path, &input).expect("write mutated matrix");
        let started = Instant::now();
        let outcome = catch_unwind(AssertUnwindSafe(|| load_f32_matrix(&path, dim)));
        let took = started.elapsed();
        let save = || {
            let saved = std::env::temp_dir().join(format!("icarus-fuzz-matrix-{i}.bin"));
            let _ = fs::write(&saved, &input);
            saved.display().to_string()
        };
        let Ok(result) = outcome else {
            panic!(
                "matrix loader panicked at iteration {i} (dim {dim}), input saved to {}",
                save()
            );
        };
        assert!(
            took < Duration::from_secs(2),
            "matrix loader took {took:?} at iteration {i}, input saved to {}",
            save()
        );
        // The oracle: a clean shape is read exactly; anything else is refused.
        let len = input.len();
        let expected_rows = match dim.checked_mul(4) {
            Some(row) if dim != 0 && len % row == 0 => Some(len / row),
            _ => None,
        };
        match (result, expected_rows) {
            (Ok(rows), Some(n)) => {
                assert_eq!(rows.len(), n, "row count at iteration {i} (dim {dim})");
                let mut at = 0usize;
                for row in &rows {
                    assert_eq!(row.len(), dim, "row width at iteration {i}");
                    for value in row {
                        let bytes: [u8; 4] = input[at..at + 4].try_into().expect("four bytes");
                        assert_eq!(
                            value.to_bits(),
                            u32::from_le_bytes(bytes),
                            "value at iteration {i} differs from its bytes, input saved to {}",
                            save()
                        );
                        at += 4;
                    }
                }
                accepted += 1;
            }
            (Err(_), None) => {}
            (Ok(rows), None) => panic!(
                "loader accepted {} rows of a malformed matrix (dim {dim}, {len} bytes) at \
                 iteration {i}, input saved to {}",
                rows.len(),
                save()
            ),
            (Err(error), Some(n)) => panic!(
                "loader refused a clean matrix of {n} rows (dim {dim}) at iteration {i}: {error}"
            ),
        }
    }
    let _ = fs::remove_dir_all(&dir);
    eprintln!(
        "[fuzz] f32 matrix loader: {count} iterations, {accepted} accepted, no panic, no hang"
    );
}

/// A numeric argument, as the bench reads it: plain decimal digits within `[min, max]`.
fn valid_number(text: &str, min: usize, max: usize) -> bool {
    !text.is_empty()
        && text.bytes().all(|b| b.is_ascii_digit())
        && text
            .parse::<usize>()
            .map_or(false, |v| (min..=max).contains(&v))
}

/// A numeric argument, mutated: digits and the characters a bad argument is made of.
fn mutate_arg(rng: &mut Rng, base: &str) -> String {
    const EXTREME: [&str; 9] = [
        "0",
        "-1",
        "+4",
        "1e3",
        "0x10",
        "4 ",
        "18446744073709551615",
        "18446744073709551616",
        "99999999999999999999999",
    ];
    if rng.below(4) == 0 {
        return EXTREME[rng.below(EXTREME.len())].to_string();
    }
    let mut bytes = base.as_bytes().to_vec();
    const ALPHABET: &[u8] = b"0123456789-+ .ex";
    for _ in 0..1 + rng.below(3) {
        let at = rng.below(bytes.len() + 1);
        match rng.below(4) {
            0 => bytes.insert(at.min(bytes.len()), ALPHABET[rng.below(ALPHABET.len())]),
            1 if !bytes.is_empty() => {
                bytes.remove(at.min(bytes.len() - 1));
            }
            2 if !bytes.is_empty() => {
                let i = at.min(bytes.len() - 1);
                bytes[i] = ALPHABET[rng.below(ALPHABET.len())];
            }
            _ => {}
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Run the bench with a timeout: a call that does not finish is a hang.
fn run_bench(args: &[String]) -> (Option<i32>, String, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_mneme-bench"))
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn mneme-bench");
    let started = Instant::now();
    loop {
        match child.try_wait().expect("poll mneme-bench") {
            Some(status) => {
                let mut out = String::new();
                let mut err = String::new();
                use std::io::Read;
                if let Some(mut s) = child.stdout.take() {
                    let _ = s.read_to_string(&mut out);
                }
                if let Some(mut s) = child.stderr.take() {
                    let _ = s.read_to_string(&mut err);
                }
                return (status.code(), out, err);
            }
            None if started.elapsed() > Duration::from_secs(120) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("mneme-bench did not finish with args {args:?}: a hang");
            }
            None => std::thread::sleep(Duration::from_millis(2)),
        }
    }
}

#[test]
fn fuzz_bench_numeric_arguments() {
    let dir = scratch("bench");
    let corpus = dir.join("corpus_f32.bin");
    let queries = dir.join("queries_f32.bin");
    let mut rng = Rng(0xBE4C_4A11);
    // Five corpus rows and two query rows of dimension four.
    let corpus_bytes = pristine_matrix(&mut rng, 5, 4);
    let query_bytes = pristine_matrix(&mut rng, 2, 4);
    fs::write(&corpus, &corpus_bytes).expect("corpus");
    fs::write(&queries, &query_bytes).expect("queries");

    const BASE: [&str; 6] = ["4", "1", "2", "10", "50", "5"];
    // Slot 0 dim, 1 top_k, 2 warmup, 3 repeats, 4 an extra argument that must never be accepted.
    let ranges: [(usize, usize); 5] = [
        (1, u32::MAX as usize),
        (1, usize::MAX),
        (0, 100_000),
        (1, 100_000),
        (0, usize::MAX),
    ];
    let count = scale(2_000);
    let mut measured = 0usize;
    for i in 0..count {
        // User arguments after the program name: 3 to 7. The two files come first.
        let user_args = match rng.below(10) {
            0 => 3,
            1 => 7,
            2 | 3 => 5,
            4 | 5 => 6,
            _ => 4,
        };
        let numeric_count = user_args - 2;
        let mut numeric: Vec<String> = Vec::new();
        for slot in 0..numeric_count {
            let base = BASE[(slot + i) % BASE.len()];
            let text = if rng.below(3) == 0 {
                mutate_arg(&mut rng, base)
            } else {
                base.to_string()
            };
            numeric.push(text);
        }
        let mut args = vec![corpus.display().to_string(), queries.display().to_string()];
        args.extend(numeric.iter().cloned());

        let arg_count_ok = (4..=6).contains(&user_args);
        let numbers_ok = numeric.iter().enumerate().all(|(slot, text)| {
            let (min, max) = ranges[slot];
            valid_number(text, min, max)
        });
        let args_ok = arg_count_ok && numbers_ok;

        let (code, out, err) = run_bench(&args);
        let save = || {
            let saved = std::env::temp_dir().join(format!("icarus-fuzz-bench-{i}.txt"));
            let _ = fs::write(&saved, format!("{args:?}"));
            saved.display().to_string()
        };
        assert!(
            !err.contains("panicked"),
            "mneme-bench panicked at iteration {i} with {args:?}: {err}"
        );
        let Some(code) = code else {
            panic!("mneme-bench died by a signal at iteration {i} with {args:?}");
        };
        // The files must hold whole rows at this dimension, at least one row each.
        let fits = args_ok && {
            let dim: usize = numeric[0].parse().unwrap();
            let row = dim * 4;
            corpus_bytes.len() % row == 0
                && query_bytes.len() % row == 0
                && corpus_bytes.len() >= row
                && query_bytes.len() >= row
        };
        if !args_ok {
            assert_eq!(
                code, 2,
                "a malformed argument list must exit 2 at iteration {i}: {args:?}"
            );
        } else if !fits {
            assert_eq!(
                code, 1,
                "unreadable input must exit 1 at iteration {i}: {args:?}"
            );
        } else {
            assert_eq!(
                code,
                0,
                "a valid run must measure at iteration {i}: {args:?}, stderr {err}, saved to {}",
                save()
            );
            measured += 1;
            let dim: usize = numeric[0].parse().unwrap();
            let top_k: usize = numeric[1].parse().unwrap();
            assert!(
                out.lines().any(|l| l == format!("mneme_dim={dim}")),
                "dim not echoed at iteration {i}: {out}"
            );
            assert!(
                out.lines().any(|l| l == format!("mneme_top_k={top_k}")),
                "top_k not echoed at iteration {i}: {out}"
            );
            let recall: f64 = out
                .lines()
                .find_map(|l| l.strip_prefix("mneme_recall_at_k="))
                .and_then(|v| v.parse().ok())
                .unwrap_or(f64::NAN);
            assert!(
                (0.0..=1.0).contains(&recall),
                "recall {recall} outside [0, 1] at iteration {i}: {out}"
            );
            // At this dimension the corpus file holds `rows` rows. With top_k at least that many,
            // the int8 scan and the exact oracle both return every row, so recall is exactly one.
            let rows = corpus_bytes.len() / (dim * 4);
            if top_k >= rows {
                assert!(
                    recall == 1.0,
                    "recall {recall} with top_k {top_k} >= {rows} rows at {i}: {out}"
                );
            }
        }
    }
    let _ = fs::remove_dir_all(&dir);
    eprintln!(
        "[fuzz] bench numeric arguments: {count} iterations, {measured} measured, no panic, no hang"
    );
}
