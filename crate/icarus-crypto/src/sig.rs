//! Signature algorithms behind one interface: ML-DSA (FIPS 204) and SLH-DSA (FIPS 205).
//!
//! An ML-DSA secret is its 32-byte seed; an SLH-DSA secret is the FIPS 205 private key.
//! Signing is hedged (fresh OS randomness on every call).

use ml_dsa::{
    EncodedSignature, EncodedVerifyingKey, Keypair, MlDsa65, MlDsa87, MlDsaParams,
    Signature as MlSignature, SigningKey as MlSigningKey, VerifyingKey as MlVerifyingKey, B32,
};
use serde::{Deserialize, Serialize};
use slh_dsa::{
    ParameterSet, Sha2_128s, Sha2_256s, Signature as SlhSignature, SigningKey as SlhSigningKey,
    VerifyingKey as SlhVerifyingKey,
};
use zeroize::{Zeroize, Zeroizing};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Algorithm {
    /// Record signatures (default).
    #[serde(rename = "ML-DSA-65")]
    MlDsa65,
    /// Record signatures, higher category.
    #[serde(rename = "ML-DSA-87")]
    MlDsa87,
    /// Root and checkpoint keys.
    #[serde(rename = "SLH-DSA-SHA2-256s")]
    SlhDsa256s,
    /// Audit checkpoints written by ICARUS 0.1.x. Verification only.
    #[serde(rename = "SLH-DSA-SHA2-128s")]
    SlhDsa128s,
}

impl Algorithm {
    pub fn name(self) -> &'static str {
        match self {
            Self::MlDsa65 => "ML-DSA-65",
            Self::MlDsa87 => "ML-DSA-87",
            Self::SlhDsa256s => "SLH-DSA-SHA2-256s",
            Self::SlhDsa128s => "SLH-DSA-SHA2-128s",
        }
    }

    /// The algorithms a tenant may choose for record signatures.
    pub fn parse_record(name: &str) -> Option<Self> {
        match name.to_ascii_uppercase().as_str() {
            "ML-DSA-65" => Some(Self::MlDsa65),
            "ML-DSA-87" => Some(Self::MlDsa87),
            _ => None,
        }
    }
}

/// Fill a fresh buffer from the operating system's random source.
pub(crate) fn random(len: usize) -> std::io::Result<Zeroizing<Vec<u8>>> {
    let mut out = Zeroizing::new(vec![0u8; len]);
    getrandom::fill(&mut out).map_err(|e| std::io::Error::other(format!("OS randomness: {e}")))?;
    Ok(out)
}

pub struct KeyPair {
    pub public: Vec<u8>,
    pub secret: Zeroizing<Vec<u8>>,
}

pub fn generate(alg: Algorithm) -> std::io::Result<KeyPair> {
    let secret = match alg {
        Algorithm::MlDsa65 | Algorithm::MlDsa87 => random(32)?,
        Algorithm::SlhDsa256s => slh_generate::<Sha2_256s>(32)?,
        Algorithm::SlhDsa128s => slh_generate::<Sha2_128s>(16)?,
    };
    let public = public_of(alg, &secret)
        .ok_or_else(|| std::io::Error::other("generated key could not be read back"))?;
    Ok(KeyPair { public, secret })
}

fn slh_generate<P: ParameterSet>(n: usize) -> std::io::Result<Zeroizing<Vec<u8>>> {
    let seeds = random(3 * n)?;
    let sk =
        SlhSigningKey::<P>::slh_keygen_internal(&seeds[..n], &seeds[n..2 * n], &seeds[2 * n..]);
    Ok(Zeroizing::new(sk.to_bytes().as_slice().to_vec()))
}

/// The public key that belongs to `secret`, or `None` when `secret` is not a key of `alg`.
pub fn public_of(alg: Algorithm, secret: &[u8]) -> Option<Vec<u8>> {
    fn ml<P: MlDsaParams>(secret: &[u8]) -> Option<Vec<u8>> {
        let sk = ml_key::<P>(secret)?;
        Some(sk.verifying_key().encode().as_slice().to_vec())
    }
    fn slh<P: ParameterSet>(secret: &[u8]) -> Option<Vec<u8>> {
        let sk = SlhSigningKey::<P>::try_from(secret).ok()?;
        Some(sk.as_ref().to_bytes().as_slice().to_vec())
    }
    match alg {
        Algorithm::MlDsa65 => ml::<MlDsa65>(secret),
        Algorithm::MlDsa87 => ml::<MlDsa87>(secret),
        Algorithm::SlhDsa256s => slh::<Sha2_256s>(secret),
        Algorithm::SlhDsa128s => slh::<Sha2_128s>(secret),
    }
}

fn ml_key<P: MlDsaParams>(seed: &[u8]) -> Option<MlSigningKey<P>> {
    let mut seed = B32::try_from(seed).ok()?;
    let sk = MlSigningKey::<P>::from_seed(&seed);
    seed.zeroize();
    Some(sk)
}

/// Sign `msg` under the domain-separating context string `ctx` (at most 255 bytes).
pub fn sign(alg: Algorithm, secret: &[u8], msg: &[u8], ctx: &[u8]) -> std::io::Result<Vec<u8>> {
    fn bad() -> std::io::Error {
        std::io::Error::other("signing failed: the key or context is not usable")
    }
    fn ml<P: MlDsaParams>(secret: &[u8], msg: &[u8], ctx: &[u8]) -> std::io::Result<Vec<u8>> {
        let sk = ml_key::<P>(secret).ok_or_else(bad)?;
        let sig = sk
            .expanded_key()
            .sign_randomized(msg, ctx, &mut getrandom::SysRng)
            .map_err(|_| bad())?;
        Ok(sig.encode().as_slice().to_vec())
    }
    fn slh<P: ParameterSet>(
        n: usize,
        secret: &[u8],
        msg: &[u8],
        ctx: &[u8],
    ) -> std::io::Result<Vec<u8>> {
        let sk = SlhSigningKey::<P>::try_from(secret).map_err(|_| bad())?;
        let rand = random(n)?;
        let sig = sk
            .try_sign_with_context(msg, ctx, Some(&rand))
            .map_err(|_| bad())?;
        Ok(sig.to_bytes().as_slice().to_vec())
    }
    match alg {
        Algorithm::MlDsa65 => ml::<MlDsa65>(secret, msg, ctx),
        Algorithm::MlDsa87 => ml::<MlDsa87>(secret, msg, ctx),
        Algorithm::SlhDsa256s => slh::<Sha2_256s>(32, secret, msg, ctx),
        Algorithm::SlhDsa128s => slh::<Sha2_128s>(16, secret, msg, ctx),
    }
}

/// `false` for a wrong, malformed or tampered signature, key or message.
pub fn verify(alg: Algorithm, public: &[u8], msg: &[u8], ctx: &[u8], signature: &[u8]) -> bool {
    fn ml<P: MlDsaParams>(public: &[u8], msg: &[u8], ctx: &[u8], signature: &[u8]) -> bool {
        let Ok(vk) = EncodedVerifyingKey::<P>::try_from(public) else {
            return false;
        };
        let Some(sig) = EncodedSignature::<P>::try_from(signature)
            .ok()
            .and_then(|enc| MlSignature::<P>::decode(&enc))
        else {
            return false;
        };
        MlVerifyingKey::<P>::decode(&vk).verify_with_context(msg, ctx, &sig)
    }
    fn slh<P: ParameterSet>(public: &[u8], msg: &[u8], ctx: &[u8], signature: &[u8]) -> bool {
        let Ok(vk) = SlhVerifyingKey::<P>::try_from(public) else {
            return false;
        };
        let Ok(sig) = SlhSignature::<P>::try_from(signature) else {
            return false;
        };
        vk.try_verify_with_context(msg, ctx, &sig).is_ok()
    }
    match alg {
        Algorithm::MlDsa65 => ml::<MlDsa65>(public, msg, ctx, signature),
        Algorithm::MlDsa87 => ml::<MlDsa87>(public, msg, ctx, signature),
        Algorithm::SlhDsa256s => slh::<Sha2_256s>(public, msg, ctx, signature),
        Algorithm::SlhDsa128s => slh::<Sha2_128s>(public, msg, ctx, signature),
    }
}

#[cfg(test)]
mod f11_inputs;

#[cfg(test)]
mod fuzz_key_bytes {
    //! Seeded mutation fuzzing of `public_of` (F11). The 0.1.x key files are read with it, so
    //! their bytes are untrusted. A key is accepted exactly when it has the length of its format
    //! (a seed for ML-DSA, a secret key for SLH-DSA); a refusal is an ordinary answer, a panic or
    //! a hang is a failure. `ICARUS_FUZZ_ITERATIONS=n` multiplies the counts.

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

    fn scale(base: usize) -> usize {
        base * std::env::var("ICARUS_FUZZ_ITERATIONS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1)
    }

    fn mutate(rng: &mut Rng, base: &[u8]) -> Vec<u8> {
        let mut out = base.to_vec();
        for _ in 0..1 + rng.below(3) {
            let at = rng.below(out.len().max(1));
            match rng.below(7) {
                0 if !out.is_empty() => out[at] ^= 1 << rng.below(8),
                1 if !out.is_empty() => out[at] = rng.next() as u8,
                2 => out.truncate(at),
                3 => out.extend((0..1 + rng.below(40)).map(|_| rng.next() as u8)),
                4 if !out.is_empty() => {
                    let len = 1 + rng.below(out.len() - at);
                    out.drain(at..at + len);
                }
                5 if !out.is_empty() => {
                    let len = 1 + rng.below(out.len() - at);
                    let copy = out[at..at + len].to_vec();
                    out.splice(at..at, copy);
                }
                6 if !out.is_empty() => {
                    let end = (at + 8).min(out.len());
                    out[at..end].fill(0);
                }
                _ => {}
            }
        }
        out
    }

    #[test]
    fn fuzz_legacy_key_bytes_public_of() {
        for alg in [
            Algorithm::MlDsa65,
            Algorithm::MlDsa87,
            Algorithm::SlhDsa256s,
            Algorithm::SlhDsa128s,
        ] {
            let key = generate(alg).expect("generate a key");
            let pristine = key.secret.to_vec();
            assert_eq!(
                public_of(alg, &pristine).as_deref(),
                Some(key.public.as_slice())
            );
            let mut rng = Rng(0xC0DE ^ alg.name().len() as u64);
            let mut accepted = 0;
            for i in 0..scale(2_000) {
                let input = if i == 0 {
                    pristine.clone()
                } else {
                    mutate(&mut rng, &pristine)
                };
                let started = Instant::now();
                let outcome = catch_unwind(AssertUnwindSafe(|| public_of(alg, &input)));
                let took = started.elapsed();
                let fail = |what: &str| -> ! {
                    let saved = std::env::temp_dir()
                        .join(format!("icarus-fuzz-key-{}-{i}.bin", alg.name()));
                    let _ = std::fs::write(&saved, &input);
                    panic!(
                        "{} {what} at iteration {i}, input saved to {}",
                        alg.name(),
                        saved.display()
                    )
                };
                if outcome.is_err() {
                    fail("panic");
                }
                if took > Duration::from_secs(2) {
                    fail("hang");
                }
                let same_format = input.len() == pristine.len();
                match outcome.expect("no panic") {
                    Some(public) => {
                        accepted += 1;
                        if !same_format || public.len() != key.public.len() {
                            fail("wrong acceptance (a key of another length)");
                        }
                    }
                    None => {
                        if same_format {
                            fail("wrong refusal (a key of the right length)");
                        }
                    }
                }
            }
            eprintln!(
                "[fuzz] legacy key {}: {} iterations, {accepted} accepted, no panic, no hang",
                alg.name(),
                scale(2_000)
            );
        }
    }
}
