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
