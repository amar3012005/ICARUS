//! Seeded mutation test (F11) of `verify`, the public-key and signature inputs: a public key and a
//! signature from outside are decoded by `verify` for each algorithm. Every changed key or
//! signature must be refused, and the pristine pair accepted. 2,000 iterations per algorithm;
//! `ICARUS_FUZZ_ITERATIONS=n` multiplies the count.

use super::*;
use std::panic::{catch_unwind, AssertUnwindSafe};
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

fn mutate(rng: &mut Rng, base: &[u8]) -> Vec<u8> {
    let mut out = base.to_vec();
    for _ in 0..1 + rng.below(3) {
        let at = rng.below(out.len().max(1));
        match rng.below(8) {
            0 if !out.is_empty() => out[at] ^= 1 << rng.below(8),
            1 if !out.is_empty() => out[at] = rng.next() as u8,
            2 if !out.is_empty() => out[at] = [0u8, 0xff, 0x80, 0x01][rng.below(4)],
            3 => out.truncate(at),
            4 => out.extend((0..1 + rng.below(16)).map(|_| rng.next() as u8)),
            5 if !out.is_empty() => {
                let end = (at + 1 + rng.below(8)).min(out.len());
                out[at..end].fill(0);
            }
            6 if !out.is_empty() => {
                let len = 1 + rng.below(out.len() - at);
                out.drain(at..at + len);
            }
            _ => {}
        }
    }
    out
}

fn scale(base: usize) -> usize {
    base * std::env::var("ICARUS_FUZZ_ITERATIONS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
}

#[test]
fn fuzz_verify_public_key_and_signature_inputs() {
    let msg = b"a record of the store, signed once";
    let ctx = b"icarus.record.v1";
    let n = scale(2_000);
    for alg in [
        Algorithm::MlDsa65,
        Algorithm::MlDsa87,
        Algorithm::SlhDsa256s,
        Algorithm::SlhDsa128s,
    ] {
        let key = generate(alg).expect("generate");
        let signature = sign(alg, &key.secret, msg, ctx).expect("sign");
        assert!(
            verify(alg, &key.public, msg, ctx, &signature),
            "{} verifies its own signature",
            alg.name()
        );
        let mut rng = Rng(0x51_6E_0001 ^ alg.name().len() as u64);
        let mut accepted = 0usize;
        for i in 0..n {
            // Even: the public key is changed. Odd: the signature is changed. Some are unchanged.
            let (public, sig_bytes) = if i == 0 {
                (key.public.clone(), signature.clone())
            } else if i % 2 == 0 {
                (mutate(&mut rng, &key.public), signature.clone())
            } else {
                (key.public.clone(), mutate(&mut rng, &signature))
            };
            let started = Instant::now();
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                verify(alg, &public, msg, ctx, &sig_bytes)
            }));
            let took = started.elapsed();
            let pristine = public == key.public && sig_bytes == signature;
            let fail = |what: &str| -> ! {
                let saved =
                    std::env::temp_dir().join(format!("icarus-f11-verify-{}-{i}.bin", alg.name()));
                let _ = std::fs::write(&saved, &sig_bytes);
                panic!(
                    "verify {}: {what} at iteration {i}, signature saved to {}",
                    alg.name(),
                    saved.display()
                )
            };
            let answer = match outcome {
                Err(_) => fail("panic"),
                Ok(_) if took > Duration::from_secs(2) => fail("hang"),
                Ok(answer) => answer,
            };
            if answer {
                accepted += 1;
                if !pristine {
                    fail("accepted a changed public key or signature");
                }
            } else if pristine {
                fail("refused the pristine public key and signature");
            }
        }
        eprintln!(
            "[fuzz] verify inputs {}: {n} iterations, {accepted} accepted, no panic, no hang",
            alg.name()
        );
    }
}
