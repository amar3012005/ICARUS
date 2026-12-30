//! Seeded mutation fuzzing of the lexical path (F11): `tokenize` and `bm25_search`. Each
//! iteration builds a corpus and a query from a Unicode vocabulary, then mutates the text (bit
//! flips, combining marks, zero-width and control characters, surrogate-free scalars, cuts and
//! repeats) and the BM25 parameters (negative, non-finite, out-of-range values included).
//!
//! Oracles, checked on every iteration:
//! - `tokenize` returns non-empty tokens made of alphanumeric characters only, lowercase, and
//!   re-tokenizing its own output gives the same tokens.
//! - `bm25_search` never panics, returns at most `top_k` hits, sorted best-first, with unique
//!   document ids and finite positive scores. Every hit shares a token with the query, and with
//!   `top_k` large enough the hits are exactly the documents that share one. Each score equals a
//!   naive recomputation of the same formula. Parameters outside the BM25 domain return nothing.
//!
//! Runs in release; `ICARUS_FUZZ_ITERATIONS=n` multiplies the counts. A failing input is saved
//! to the temp folder.

use mneme_bm25::{bm25_search, tokenize, Bm25Doc, Bm25Params};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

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

const VOCAB: [&str; 18] = [
    "warranty",
    "Größe",
    "Ladesäule",
    "İstanbul",
    "café",
    "naïve",
    "数据",
    "データ",
    "ÉCOLE",
    "zylotech",
    "x1",
    "42",
    "the",
    "Σίσυφος",
    "ΟΔΟΣ",
    "ß",
    "e\u{301}",
    "stra\u{df}e",
];

const SEPARATORS: [&str; 9] = [" ", ", ", "-", "\n", "\t", ".", "/", "\u{200b}", "\u{0}"];

/// A random scalar value that is never a surrogate.
fn any_char(rng: &mut Rng) -> char {
    loop {
        if let Some(c) = char::from_u32((rng.next() % 0x11_0000) as u32) {
            return c;
        }
    }
}

fn document(rng: &mut Rng) -> String {
    let words = rng.below(25);
    let mut text = String::new();
    for _ in 0..words {
        text.push_str(VOCAB[rng.below(VOCAB.len())]);
        text.push_str(SEPARATORS[rng.below(SEPARATORS.len())]);
    }
    mutate_text(rng, &text)
}

fn mutate_text(rng: &mut Rng, base: &str) -> String {
    let mut chars: Vec<char> = base.chars().collect();
    for _ in 0..rng.below(5) {
        let at = rng.below(chars.len() + 1);
        match rng.below(6) {
            0 => chars.insert(at.min(chars.len()), any_char(rng)),
            1 if !chars.is_empty() => {
                chars.remove(at.min(chars.len() - 1));
            }
            2 if !chars.is_empty() => {
                const MARKS: [char; 4] = ['\u{301}', '\u{307}', '\u{200d}', '\u{fffd}'];
                let i = at.min(chars.len() - 1);
                chars[i] = MARKS[rng.below(MARKS.len())];
            }
            3 => chars.truncate(at),
            4 => {
                let copy: Vec<char> = chars.iter().take(rng.below(8)).copied().collect();
                chars.extend(copy);
            }
            _ => {}
        }
    }
    chars.into_iter().collect()
}

/// The naive reference: the same formula, recomputed from the tokens, with no caching.
fn reference_scores(texts: &[String], query: &str, params: Bm25Params) -> HashMap<u32, f64> {
    let mut query_terms: Vec<String> = Vec::new();
    for t in tokenize(query) {
        if !query_terms.contains(&t) {
            query_terms.push(t);
        }
    }
    let docs: Vec<Vec<String>> = texts.iter().map(|t| tokenize(t)).collect();
    let n = docs.len() as f64;
    let total: usize = docs.iter().map(Vec::len).sum();
    let avgdl = (total as f64 / n).max(1.0);
    let mut out = HashMap::new();
    for (id, toks) in docs.iter().enumerate() {
        if toks.is_empty() {
            continue;
        }
        let dl = toks.len() as f64;
        let mut score = 0.0;
        for term in &query_terms {
            let f = toks.iter().filter(|t| *t == term).count() as f64;
            if f == 0.0 {
                continue;
            }
            let df = docs.iter().filter(|d| d.contains(term)).count() as f64;
            let idf = (1.0 + (n - df + 0.5) / (df + 0.5)).ln();
            score += idf * (f * (params.k1 + 1.0))
                / (f + params.k1 * (1.0 - params.b + params.b * dl / avgdl));
        }
        if score > 0.0 {
            out.insert(id as u32, score);
        }
    }
    out
}

fn save(label: &str, i: usize, texts: &[String], query: &str) -> String {
    let saved = std::env::temp_dir().join(format!("icarus-fuzz-bm25-{label}-{i}.txt"));
    let _ = std::fs::write(&saved, format!("query: {query:?}\ndocs: {texts:?}"));
    saved.display().to_string()
}

#[test]
fn fuzz_tokenize_and_bm25_search() {
    let mut rng = Rng(0xB25_F00D);
    let count = scale(2_000);
    let mut hits_total = 0usize;
    let mut refused = 0usize;
    for i in 0..count {
        // A corpus of 0 to 12 documents, sometimes empty ones, and a query of 0 to 4 words.
        let doc_count = rng.below(13);
        let texts: Vec<String> = (0..doc_count).map(|_| document(&mut rng)).collect();
        let mut query = String::new();
        for _ in 0..rng.below(5) {
            query.push_str(VOCAB[rng.below(VOCAB.len())]);
            query.push(' ');
        }
        let query = mutate_text(&mut rng, &query);

        // Tokenizer oracle on the document texts and the query.
        for text in texts.iter().chain(std::iter::once(&query)) {
            let started = Instant::now();
            let tokens = tokenize(text);
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "tokenize hung at {i}"
            );
            for token in &tokens {
                assert!(!token.is_empty(), "empty token at {i}: {text:?}");
                assert!(
                    token.chars().all(char::is_alphanumeric),
                    "token {token:?} has a non-alphanumeric character at {i}: {text:?}"
                );
                assert_eq!(
                    token.to_lowercase(),
                    *token,
                    "token {token:?} not lowercase at {i}"
                );
            }
            assert_eq!(
                tokenize(&tokens.join(" ")),
                tokens,
                "re-tokenizing the tokens changes them at {i}: {text:?}"
            );
        }

        // Parameters: mostly in the domain, sometimes outside it.
        let in_domain = rng.below(5) != 0;
        let params = if in_domain {
            Bm25Params {
                k1: (rng.below(3_001) as f64) / 1_000.0,
                b: (rng.below(1_001) as f64) / 1_000.0,
            }
        } else {
            const BAD_K1: [f64; 5] = [-1.0, -0.001, f64::NAN, f64::INFINITY, f64::NEG_INFINITY];
            const BAD_B: [f64; 6] = [-0.5, 1.5, 2.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY];
            if rng.below(2) == 0 {
                Bm25Params {
                    k1: BAD_K1[rng.below(BAD_K1.len())],
                    b: 0.75,
                }
            } else {
                Bm25Params {
                    k1: 1.5,
                    b: BAD_B[rng.below(BAD_B.len())],
                }
            }
        };
        let top_k = match rng.below(4) {
            0 => 0,
            1 => usize::MAX,
            2 => 3,
            _ => rng.below(20),
        };

        let docs: Vec<Bm25Doc> = texts
            .iter()
            .enumerate()
            .map(|(id, text)| Bm25Doc {
                id: id as u32,
                text,
            })
            .collect();
        let started = Instant::now();
        let hits = bm25_search(&docs, &query, top_k, params);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "bm25_search hung at {i}"
        );

        if !in_domain {
            refused += 1;
            assert!(
                hits.is_empty(),
                "out-of-domain params {params:?} returned {} hits at {i}: saved {}",
                hits.len(),
                save("params", i, &texts, &query)
            );
            continue;
        }
        hits_total += hits.len();
        assert!(hits.len() <= top_k, "more hits than top_k at {i}");
        let mut seen = HashSet::new();
        for hit in &hits {
            assert!(seen.insert(hit.id), "duplicate id {} at {i}", hit.id);
            assert!(
                hit.score.is_finite() && hit.score > 0.0,
                "score {} at {i}",
                hit.score
            );
        }
        for w in hits.windows(2) {
            assert!(w[0].score >= w[1].score, "hits not best-first at {i}");
        }
        let reference = reference_scores(&texts, &query, params);
        let query_tokens: HashSet<String> = tokenize(&query).into_iter().collect();
        for hit in &hits {
            let toks = tokenize(&texts[hit.id as usize]);
            assert!(
                toks.iter().any(|t| query_tokens.contains(t)),
                "doc {} returned with no query term at {i}: saved {}",
                hit.id,
                save("match", i, &texts, &query)
            );
            let expected = reference.get(&hit.id).copied().unwrap_or(f64::NAN);
            assert!(
                (hit.score - expected).abs() <= 1e-9 * expected.abs().max(1.0),
                "score of doc {} is {} but the reference is {expected} at {i}: saved {}",
                hit.id,
                hit.score,
                save("score", i, &texts, &query)
            );
        }
        if top_k >= texts.len() {
            let got: HashSet<u32> = hits.iter().map(|h| h.id).collect();
            let want: HashSet<u32> = reference.keys().copied().collect();
            assert_eq!(
                got,
                want,
                "the hit set is not the set of matching documents at {i}: saved {}",
                save("set", i, &texts, &query)
            );
        }
    }
    eprintln!(
        "[fuzz] tokenize and bm25_search: {count} iterations, {hits_total} hits checked, \
         {refused} out-of-domain parameter sets refused, no panic, no hang"
    );
}
