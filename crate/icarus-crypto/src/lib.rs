//! The cryptography ICARUS uses, in one place.
//!
//! No primitive is written here: every algorithm comes from the RustCrypto crates pinned in
//! `Cargo.toml`. `tests/known_answer.rs` checks each of them against published vectors (NIST
//! ACVP for ML-DSA, ML-KEM and SLH-DSA; C2SP Wycheproof for AES-256-GCM-SIV and HKDF-SHA-384),
//! so a dependency upgrade that changes an output fails the build.
//!
//! These crates have not had an independent security audit, and passing vectors is not FIPS
//! validation.
#![forbid(unsafe_code)]
