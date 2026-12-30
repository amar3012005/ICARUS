//! mneme P1 benchmark binary.
//!
//! Loads the real bge-m3 corpus + queries produced by `bench/gen_vectors.py`, builds a
//! probe `.mseg` segment, and measures the per-query wall-clock latency of a brute-force
//! int8 cosine recall@k — the number the P1 gate compares against Qdrant REST.
//!
//! Usage:
//!   mneme-bench <corpus_f32.bin> <queries_f32.bin> <dim> <top_k> [warmup] [repeats]
//!
//! Prints, on stdout:
//!   mneme_scan_p50_ms=<f>        # median per-query recall latency (the gate number)
//!   mneme_scan_p90_ms=<f>
//!   mneme_scan_mean_ms=<f>
//!   mneme_recall_at_k=<f>        # overlap of int8 top-k vs exact f32 oracle (quality sanity)
//!   mneme_n_corpus=<n>  mneme_n_query=<n>  mneme_dim=<d>
//!
//! Exit codes: 0 measured, 2 usage or a malformed numeric argument, 1 a run-time failure (an
//! unreadable or inconsistent input, a segment that cannot be written or opened). A bad input
//! is reported on stderr, never as a panic.
//!
//! The mneme number measures only the recall operation (no network, no process spawn),
//! exactly mirroring what Qdrant's REST p50 measures: time to answer one query.

use std::path::Path;
use std::str::FromStr;
use std::time::Instant;

use mneme_probe::{exact_topk_f32, load_f32_matrix, quantize_i8, write_segment, Segment};

/// The segment format stores the dimension and the record count as u32.
const MAX_FORMAT_DIM: usize = u32::MAX as usize;
/// Upper bounds for the optional counts: a mistyped huge value must fail fast, not run for hours.
const MAX_WARMUP: usize = 100_000;
const MAX_REPEATS: usize = 100_000;
const DEFAULT_WARMUP: usize = 50;
const DEFAULT_REPEATS: usize = 5;

const USAGE: &str =
    "usage: mneme-bench <corpus_f32.bin> <queries_f32.bin> <dim> <top_k> [warmup] [repeats]";

fn percentile(sorted_ms: &[f64], p: f64) -> f64 {
    if sorted_ms.is_empty() {
        return f64::NAN;
    }
    let rank = (p / 100.0) * ((sorted_ms.len() - 1) as f64);
    let lo = rank.floor() as usize;
    let hi = rank.ceil() as usize;
    if lo == hi {
        sorted_ms[lo]
    } else {
        let frac = rank - lo as f64;
        sorted_ms[lo] * (1.0 - frac) + sorted_ms[hi] * frac
    }
}

/// Exit with a usage error (code 2) and the message on stderr.
fn usage_error(message: &str) -> ! {
    eprintln!("mneme-bench: {message}\n{USAGE}");
    std::process::exit(2);
}

/// Exit with a run-time failure (code 1) and the message on stderr.
fn run_error(message: &str) -> ! {
    eprintln!("mneme-bench: {message}");
    std::process::exit(1);
}

/// A strictly decimal argument in `[min, max]`. Anything else (a sign, a space, a fraction, an
/// overflow) is refused, never silently replaced by a default.
fn number(text: &str, name: &str, min: usize, max: usize) -> usize {
    let valid_digits = !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    match valid_digits.then(|| usize::from_str(text).ok()).flatten() {
        Some(value) if (min..=max).contains(&value) => value,
        _ => usage_error(&format!(
            "{name} must be a whole number from {min} to {max}, got {text:?}"
        )),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 5 || args.len() > 7 {
        usage_error("expected 4 to 6 arguments");
    }
    let corpus_path = Path::new(&args[1]);
    let queries_path = Path::new(&args[2]);
    let dim = number(&args[3], "dim", 1, MAX_FORMAT_DIM);
    let top_k = number(&args[4], "top_k", 1, usize::MAX);
    let warmup = match args.get(5) {
        Some(text) => number(text, "warmup", 0, MAX_WARMUP),
        None => DEFAULT_WARMUP,
    };
    let repeats = match args.get(6) {
        Some(text) => number(text, "repeats", 1, MAX_REPEATS),
        None => DEFAULT_REPEATS,
    };

    eprintln!("loading corpus {corpus_path:?} (dim={dim}) ...");
    let corpus_f32 = load_f32_matrix(corpus_path, dim)
        .unwrap_or_else(|e| run_error(&format!("cannot load corpus: {e}")));
    let queries_f32 = load_f32_matrix(queries_path, dim)
        .unwrap_or_else(|e| run_error(&format!("cannot load queries: {e}")));
    if corpus_f32.is_empty() || queries_f32.is_empty() {
        run_error("corpus and queries must each hold at least one row");
    }
    if corpus_f32.len() > u32::MAX as usize {
        run_error("corpus has more rows than the segment format can id");
    }
    eprintln!(
        "corpus={} queries={} dim={dim}",
        corpus_f32.len(),
        queries_f32.len()
    );

    // Build the segment: quantize corpus to int8, write, mmap-open. The name carries the process
    // id, so two runs at once never truncate each other's segment under the other's mapping.
    let ids: Vec<u32> = (0..corpus_f32.len() as u32).collect();
    let corpus_i8: Vec<Vec<i8>> = corpus_f32.iter().map(|v| quantize_i8(v)).collect();
    let seg_path =
        std::env::temp_dir().join(format!("mneme_p1_bench_{}.msegp1", std::process::id()));
    if let Err(e) = write_segment(&seg_path, dim, &ids, &corpus_i8) {
        run_error(&format!("cannot write the probe segment: {e}"));
    }
    let seg = match Segment::open(&seg_path) {
        Ok(seg) => seg,
        Err(e) => {
            let _ = std::fs::remove_file(&seg_path);
            run_error(&format!("cannot open the probe segment: {e}"));
        }
    };
    eprintln!(
        "segment built: {} slots, {} bytes on disk",
        seg.count(),
        std::fs::metadata(&seg_path).map(|m| m.len()).unwrap_or(0)
    );

    let queries_i8: Vec<Vec<i8>> = queries_f32.iter().map(|v| quantize_i8(v)).collect();
    let scan = |q: &[i8]| -> Vec<mneme_probe::Hit> {
        seg.brute_scan(q, top_k).unwrap_or_else(|e| {
            let _ = std::fs::remove_file(&seg_path);
            run_error(&format!("scan failed: {e}"))
        })
    };

    // Warmup: page in the mmap + warm rayon pool + CPU caches.
    for q in queries_i8.iter().take(warmup.min(queries_i8.len())) {
        std::hint::black_box(scan(q));
    }

    // Timed: per-query latency, `repeats` passes over all queries, keep every sample.
    let mut samples_ms: Vec<f64> =
        Vec::with_capacity(queries_i8.len().saturating_mul(repeats).min(1 << 20));
    for _ in 0..repeats {
        for q in &queries_i8 {
            let t = Instant::now();
            let hits = scan(q);
            let dt = t.elapsed().as_secs_f64() * 1000.0;
            std::hint::black_box(&hits);
            samples_ms.push(dt);
        }
    }
    samples_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p50 = percentile(&samples_ms, 50.0);
    let p90 = percentile(&samples_ms, 90.0);
    let mean = samples_ms.iter().sum::<f64>() / samples_ms.len() as f64;

    // Recall@k vs exact f32 oracle (quality sanity — int8 should lose little). Both sides return
    // min(top_k, corpus rows) hits, so the denominator is that count, not top_k.
    let per_query = top_k.min(corpus_f32.len());
    let mut overlap = 0usize;
    let mut denom = 0usize;
    for (qi, q_f32) in queries_f32.iter().enumerate() {
        let exact: std::collections::HashSet<u32> = exact_topk_f32(&corpus_f32, q_f32, top_k)
            .into_iter()
            .collect();
        let approx: Vec<u32> = scan(&queries_i8[qi])
            .into_iter()
            .map(|h| h.slot_id)
            .collect();
        overlap += approx.iter().filter(|id| exact.contains(id)).count();
        denom += per_query;
    }
    let recall = overlap as f64 / denom as f64;

    // Machine-readable lines (consumed by the bench wrapper -> RESULTS.md).
    println!("mneme_scan_p50_ms={p50:.4}");
    println!("mneme_scan_p90_ms={p90:.4}");
    println!("mneme_scan_mean_ms={mean:.4}");
    println!("mneme_recall_at_k={recall:.4}");
    println!("mneme_n_corpus={}", corpus_f32.len());
    println!("mneme_n_query={}", queries_f32.len());
    println!("mneme_dim={dim}");
    println!("mneme_top_k={top_k}");

    let _ = std::fs::remove_file(&seg_path);
}
