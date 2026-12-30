//! Seeded mutation fuzzing of the variable text region (F11): the LZ4 blocks a `.mseg` file keeps
//! its text in, and the `TextRef` (pointer, compressed length, raw length) that a slot header
//! uses to find one. Both come from disk, so either may be corrupt. The reader may refuse; it must
//! never panic, never hang, and never hand back text whose length is not the one it was given. A
//! failing input is saved to the temp folder. Runs in release; `ICARUS_FUZZ_ITERATIONS=n`
//! multiplies the counts.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::{Duration, Instant};

use mseg_format::{append_text, read_text, TextRef, MAX_TEXT_BYTES};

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

const EXTREMES: [u32; 7] = [0, 1, 2, 0xff, 0xffff, 0x7fff_ffff, u32::MAX];

/// Byte-level changes to a region of LZ4 blocks.
fn mutate_region(rng: &mut Rng, base: &[u8]) -> Vec<u8> {
    let mut out = base.to_vec();
    for _ in 0..1 + rng.below(4) {
        let at = rng.below(out.len().max(1));
        match rng.below(6) {
            0 if !out.is_empty() => out[at] ^= 1 << rng.below(8),
            1 if !out.is_empty() => out[at] = rng.next() as u8,
            2 => out.truncate(at),
            3 => out.extend((0..1 + rng.below(32)).map(|_| rng.next() as u8)),
            4 if !out.is_empty() => {
                let len = 1 + rng.below(out.len() - at);
                out.drain(at..at + len);
            }
            5 if !out.is_empty() => {
                let len = 1 + rng.below(out.len() - at);
                let copy = out[at..at + len].to_vec();
                out.splice(at..at, copy);
            }
            _ => {}
        }
    }
    out
}

/// Field-level changes to a reference: a pointer, a length, or the raw length, set to an
/// extreme or nudged by a little.
fn mutate_reference(rng: &mut Rng, base: TextRef) -> TextRef {
    let mut r = base;
    let value = |rng: &mut Rng, current: u32| match rng.below(3) {
        0 => EXTREMES[rng.below(EXTREMES.len())],
        1 => current.wrapping_add(rng.below(9) as u32).wrapping_sub(4),
        _ => rng.next() as u32,
    };
    match rng.below(3) {
        0 => r.text_ptr = value(rng, r.text_ptr),
        1 => r.text_len_lz4 = value(rng, r.text_len_lz4),
        _ => r.text_len_raw = value(rng, r.text_len_raw),
    }
    r
}

fn scale(base: usize) -> usize {
    base * std::env::var("ICARUS_FUZZ_ITERATIONS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
}

#[test]
fn fuzz_text_region_blocks_and_references() {
    let texts: Vec<Vec<u8>> = vec![
        b"the first remembered sentence, repeated repeated repeated".to_vec(),
        (0..4_000u32).map(|i| b'a' + (i % 23) as u8).collect(),
        b"x".to_vec(),
    ];
    let mut region = Vec::new();
    let refs: Vec<TextRef> = texts
        .iter()
        .map(|text| append_text(&mut region, text).expect("append"))
        .collect();
    for (reference, text) in refs.iter().zip(&texts) {
        assert_eq!(&read_text(&region, *reference).expect("pristine"), text);
    }

    let count = scale(20_000);
    let mut rng = Rng(0x7E47 ^ region.len() as u64);
    let (mut refused, mut accepted) = (0usize, 0usize);
    for i in 0..count {
        let index = rng.below(refs.len());
        let (mutated_region, reference) = if i == 0 {
            (region.clone(), refs[index])
        } else if rng.below(2) == 0 {
            (mutate_region(&mut rng, &region), refs[index])
        } else {
            (region.clone(), mutate_reference(&mut rng, refs[index]))
        };
        let started = Instant::now();
        let outcome = catch_unwind(AssertUnwindSafe(|| read_text(&mutated_region, reference)));
        let took = started.elapsed();
        let problem = match &outcome {
            Err(_) => Some("panic"),
            Ok(_) if took > Duration::from_secs(2) => Some("hang"),
            Ok(Ok(bytes))
                if bytes.len() != reference.text_len_raw as usize && !reference.is_empty() =>
            {
                Some("text of the wrong length")
            }
            Ok(Ok(bytes)) if bytes.len() > MAX_TEXT_BYTES => Some("text over the cap"),
            _ => None,
        };
        if let Some(problem) = problem {
            let saved = std::env::temp_dir().join(format!("icarus-fuzz-text-region-{i}.bin"));
            let _ = std::fs::write(&saved, &mutated_region);
            panic!(
                "text region: {problem} at iteration {i} (ref {reference:?}), region saved to {}",
                saved.display()
            );
        }
        match outcome {
            Ok(Ok(_)) => accepted += 1,
            _ => refused += 1,
        }
    }
    eprintln!(
        "[fuzz] text region: {count} iterations, {accepted} read, {refused} refused, no panic, no hang, no wrong length"
    );
    // The original still reads after the fuzzing.
    for (reference, text) in refs.iter().zip(&texts) {
        assert_eq!(&read_text(&region, *reference).expect("original"), text);
    }
}

/// The case the fuzzer found: a raw length larger than the block decodes to used to return the
/// shorter text as if it were the whole of it. A raw length over the cap is refused outright.
#[test]
fn text_reference_with_a_wrong_raw_length_is_refused() {
    let mut region = Vec::new();
    let text = b"a short remembered sentence".to_vec();
    let reference = append_text(&mut region, &text).expect("append");
    assert_eq!(read_text(&region, reference).expect("pristine"), text);
    let longer = TextRef {
        text_len_raw: reference.text_len_raw + 7,
        ..reference
    };
    assert!(read_text(&region, longer).is_err());
    let shorter = TextRef {
        text_len_raw: reference.text_len_raw - 1,
        ..reference
    };
    assert!(read_text(&region, shorter).is_err());
    let huge = TextRef {
        text_len_raw: u32::MAX,
        ..reference
    };
    assert!(read_text(&region, huge).is_err());
}
