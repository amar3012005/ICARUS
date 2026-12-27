//! The cryptography ICARUS uses, in one place.
//!
//! No primitive is written here: every algorithm comes from the RustCrypto crates pinned in
//! `Cargo.toml`. `tests/known_answer.rs` checks each of them against published vectors (NIST
//! ACVP for ML-DSA, ML-KEM and SLH-DSA; C2SP Wycheproof for AES-256-GCM-SIV and HKDF-SHA-384;
//! RFC 9106 for Argon2id), so a dependency upgrade that changes an output fails the build.
//!
//! [`vault`] holds every secret key: wrapped on disk, unwrapped only in this process's memory,
//! and never handed to a caller as bytes.
//!
//! [`seal`] encrypts what a store holds, under keys derived from the tenant's data key.
//!
//! These crates have not had an independent security audit, and passing vectors is not FIPS
//! validation.
#![forbid(unsafe_code)]

pub mod seal;
pub mod sig;
pub mod vault;
