//! Seeded mutation test (F11) of the erasure log's writer as it meets an existing log: `append_log`
//! reads the lines already in `erasures.jsonl` (JSON envelope, one per line) before it appends.
//! Whatever the existing file holds, the new erasure must end up on a line of its own, and the
//! reader must answer without panicking. 2,000 iterations; `ICARUS_FUZZ_ITERATIONS=n` multiplies.

use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use icarus_crypto::sig::Algorithm;
use serde_json::json;
use std::panic::{catch_unwind, AssertUnwindSafe};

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

fn mutate(rng: &mut Rng, base: &[u8]) -> Vec<u8> {
    let mut out = base.to_vec();
    for _ in 0..1 + rng.below(4) {
        let at = rng.below(out.len().max(1));
        match rng.below(8) {
            0 if !out.is_empty() => out[at] ^= 1 << rng.below(8),
            1 if !out.is_empty() => out[at] = rng.next() as u8,
            2 if !out.is_empty() => {
                const SYNTAX: &[u8] = b"{}[]:,\"\\\n 0-9";
                out[at] = SYNTAX[rng.below(SYNTAX.len())];
            }
            3 => out.truncate(at),
            4 => out.extend((0..1 + rng.below(40)).map(|_| b' ' + rng.below(90) as u8)),
            5 if !out.is_empty() => {
                let len = 1 + rng.below(out.len() - at);
                out.drain(at..at + len);
            }
            6 if !out.is_empty() => {
                let len = 1 + rng.below(out.len() - at);
                let copy = out[at..at + len].to_vec();
                out.splice(at..at, copy);
            }
            7 => out.insert(at, b'\n'),
            _ => {}
        }
    }
    out
}

/// Two erasure lines of other tenants, as the log holds them.
fn pristine_log() -> String {
    let mut text = String::new();
    for (tenant, at) in [("globex", 1_800_000_001u64), ("initech", 1_800_000_002)] {
        let record = Record {
            tenant: tenant.into(),
            store: [5; 16],
            epoch: 3,
            head: [6; 48],
            at,
        };
        let message = STANDARD.encode(encode(&record));
        text.push_str(
            &json!({
                "tenant": tenant,
                "message": message,
                "keyId": "00112233",
                "alg": "ML-DSA-65",
                "signature": "c2ln",
            })
            .to_string(),
        );
        text.push('\n');
    }
    text
}

#[test]
fn fuzz_append_log_existing_lines() {
    let pristine = pristine_log();
    let record = Record {
        tenant: "acme".into(),
        store: [7; 16],
        epoch: 42,
        head: [9; 48],
        at: 1_800_000_000,
    };
    let erasure = Erasure {
        key_id: "aabbccdd".into(),
        alg: Algorithm::MlDsa65,
        message: STANDARD.encode(encode(&record)),
        signature: "c2ln".into(),
    };
    let scale = std::env::var("ICARUS_FUZZ_ITERATIONS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(1);
    let count = 2_000 * scale;
    let dir = tempfile::tempdir().expect("tempdir");
    let mut rng = Rng(0xA99E_4D01);
    let mut appended = 0usize;
    for i in 0..count {
        let input = if i == 0 {
            pristine.as_bytes().to_vec()
        } else {
            mutate(&mut rng, pristine.as_bytes())
        };
        fs::write(dir.path().join(LOG), &input).expect("write log");
        let outcome = catch_unwind(AssertUnwindSafe(|| append_log(dir.path(), &erasure)));
        let fail = |what: &str| -> ! {
            let saved = std::env::temp_dir().join(format!("icarus-f11-append-log-{i}.bin"));
            let _ = fs::write(&saved, &input);
            panic!(
                "append_log: {what} at iteration {i}, existing log saved to {}",
                saved.display()
            )
        };
        match outcome {
            Err(_) => fail("panic"),
            // A log that is not text is refused, and nothing is written.
            Ok(Err(_)) => {}
            Ok(Ok(path)) => {
                appended += 1;
                let text = fs::read_to_string(&path).expect("the log is text after a write");
                let found = text.lines().any(|line| {
                    serde_json::from_str::<Value>(line)
                        .ok()
                        .is_some_and(|v| v["message"] == erasure.message)
                });
                if !found {
                    fail("the new erasure is not on a line of its own (it was glued to a line that was not finished)");
                }
            }
        }
    }
    eprintln!(
        "[fuzz] erasure log append: {count} iterations, {appended} appended, no panic, no hang"
    );
}
