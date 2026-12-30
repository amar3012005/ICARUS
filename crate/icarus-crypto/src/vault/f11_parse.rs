//! Seeded mutation tests (F11) of the vault's own readers: `Loaded::parse` (the whole `vault.json`,
//! and the nested bundle once its root signature is valid), `unb64` (every base64 value the vault
//! holds) and `wrap::unwrap` (a wrapped secret and its label). 2,000 iterations each;
//! `ICARUS_FUZZ_ITERATIONS=n` multiplies the count.
//!
//! The nested bundle is only reached past the root signature, so those inputs are re-signed with
//! the vault's own root key: the nested decoder reads the change itself.

use super::wrap::{derive, Label};
use super::*;
use std::panic::{catch_unwind, AssertUnwindSafe};

/// A scratch folder under the system temp folder, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let path =
            std::env::temp_dir().join(format!("icarus-f11-{tag}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&path).expect("scratch folder");
        Self(path)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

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

const EXTREMES: [u64; 8] = [
    0,
    1,
    0xff,
    0xffff,
    0x7fff_ffff,
    0x8000_0000,
    0xffff_ffff,
    u64::MAX,
];

fn mutate(rng: &mut Rng, base: &[u8]) -> Vec<u8> {
    let mut out = base.to_vec();
    for _ in 0..1 + rng.below(4) {
        let at = rng.below(out.len().max(1));
        match rng.below(8) {
            0 if !out.is_empty() => out[at] ^= 1 << rng.below(8),
            1 if !out.is_empty() => out[at] = rng.next() as u8,
            2 => {
                let text = format!("{}", EXTREMES[rng.below(EXTREMES.len())]);
                for (n, b) in text.bytes().enumerate() {
                    if at + n < out.len() {
                        out[at + n] = b;
                    }
                }
            }
            3 => out.truncate(at),
            4 => out.extend((0..1 + rng.below(40)).map(|_| rng.next() as u8)),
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
    if out.is_empty() {
        out.push(b'{');
    }
    out
}

fn mutate_text(rng: &mut Rng, base: &str) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/=-_ ";
    let mut chars: Vec<u8> = base.as_bytes().to_vec();
    for _ in 0..1 + rng.below(3) {
        match rng.below(4) {
            0 if !chars.is_empty() => {
                let at = rng.below(chars.len());
                chars[at] = ALPHABET[rng.below(ALPHABET.len())];
            }
            1 if !chars.is_empty() => {
                let at = rng.below(chars.len());
                chars.truncate(at);
            }
            2 => chars.push(ALPHABET[rng.below(ALPHABET.len())]),
            _ if !chars.is_empty() => {
                let at = rng.below(chars.len());
                chars.remove(at);
            }
            _ => {}
        }
    }
    String::from_utf8(chars).expect("ASCII alphabet")
}

fn fail(name: &str, i: usize, input: &[u8], what: &str) -> ! {
    let saved = std::env::temp_dir().join(format!("icarus-f11-{name}-{i}.bin"));
    let _ = std::fs::write(&saved, input);
    panic!(
        "{name}: {what} at iteration {i}, input saved to {}",
        saved.display()
    )
}

/// `Loaded::parse` on the whole `vault.json`. A file that parses must carry the bundle that the
/// root key signed, so its bundle text is the pristine one.
#[test]
fn fuzz_vault_file_parse_whole_file() {
    let root = Scratch::new("vault-parse");
    let keys = root.path().join("keys");
    let apart = vec![root.path().join("data")];
    init(
        &keys,
        &NewSource::Keyfile(root.path().join("apart/vault.key")),
        &apart,
    )
    .expect("init");
    let pristine = fs::read(keys.join(FILE)).expect("vault file");
    let base = Loaded::parse(pristine.clone(), None).expect("the pristine vault parses");
    let mut rng = Rng(0x7A17_0001);
    let n = scale(2_000);
    let mut parsed = 0usize;
    for i in 0..n {
        let input = if i == 0 {
            pristine.clone()
        } else {
            mutate(&mut rng, &pristine)
        };
        match catch_unwind(AssertUnwindSafe(|| Loaded::parse(input.clone(), None))) {
            Err(_) => fail("vault-file-parse", i, &input, "panic"),
            Ok(Err(_)) => {}
            Ok(Ok(loaded)) => {
                parsed += 1;
                if loaded.file.bundle != base.file.bundle {
                    fail(
                        "vault-file-parse",
                        i,
                        &input,
                        "accepted a bundle that the root key did not sign",
                    );
                }
            }
        }
    }
    eprintln!(
        "[fuzz] vault file (Loaded::parse): {n} iterations, {parsed} parsed, no panic, no hang"
    );
}

/// `Loaded::parse` and the nested bundle decoder, past the root signature: the bundle text is
/// changed and signed again with the vault's root key, then the file is parsed and its transitions
/// are checked, as `Vault::open` does.
#[test]
fn fuzz_vault_nested_bundle_resigned() {
    let root = Scratch::new("vault-nested");
    let keys = root.path().join("keys");
    let apart = vec![root.path().join("data")];
    init(
        &keys,
        &NewSource::Keyfile(root.path().join("apart/vault.key")),
        &apart,
    )
    .expect("init");
    let vault = Vault::open(&keys, &Credentials::default(), &apart, None).expect("open");
    let root_secret = root_secret(&vault.kek, &vault.cache.bundle, &vault.cache.file.secrets)
        .expect("the root secret");
    let bundle_text = vault.cache.file.bundle.clone();
    let secrets = vault.cache.file.secrets.clone();
    let mut rng = Rng(0x7A17_0002);
    let n = scale(2_000);
    let mut parsed = 0usize;
    for i in 0..n {
        let text = if i == 0 {
            bundle_text.clone()
        } else {
            let mutated = mutate(&mut rng, bundle_text.as_bytes());
            match String::from_utf8(mutated) {
                Ok(text) => text,
                Err(_) => continue,
            }
        };
        let signature = sig::sign(
            Algorithm::SlhDsa256s,
            &root_secret,
            text.as_bytes(),
            CTX_BUNDLE,
        )
        .expect("sign");
        let file = VaultFile {
            format: FORMAT.into(),
            bundle: text,
            bundle_signature: b64(&signature),
            secrets: secrets.clone(),
        };
        let raw = serde_json::to_vec(&file).expect("encode");
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            Loaded::parse(raw.clone(), None).map(|loaded| loaded.check_transitions().is_ok())
        }));
        match outcome {
            Err(_) => fail("vault-nested-bundle", i, &raw, "panic"),
            Ok(Err(_)) => {}
            Ok(Ok(_)) => parsed += 1,
        }
    }
    eprintln!("[fuzz] vault nested bundle (re-signed): {n} iterations, {parsed} parsed, no panic, no hang");
}

/// `unb64`, every base64 value of the vault: a text that decodes must be the canonical form of
/// the bytes it decodes to.
#[test]
fn fuzz_vault_base64_values() {
    let mut rng = Rng(0xB64_0001);
    let n = scale(2_000);
    let mut decoded = 0usize;
    for i in 0..n {
        let len = rng.below(64);
        let base: String = (0..len)
            .map(|_| {
                const ALPHABET: &[u8] =
                    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/=";
                ALPHABET[rng.below(ALPHABET.len())] as char
            })
            .collect();
        let text = if i % 3 == 0 {
            base
        } else {
            let bytes: Vec<u8> = (0..rng.below(40)).map(|_| rng.next() as u8).collect();
            let canonical = b64(&bytes);
            if i % 3 == 1 {
                canonical
            } else {
                mutate_text(&mut rng, &canonical)
            }
        };
        match catch_unwind(AssertUnwindSafe(|| unb64(&text))) {
            Err(_) => fail("vault-base64", i, text.as_bytes(), "panic"),
            Ok(Err(_)) => {}
            Ok(Ok(bytes)) => {
                decoded += 1;
                if b64(&bytes) != text {
                    fail(
                        "vault-base64",
                        i,
                        text.as_bytes(),
                        "accepted a base64 text that is not canonical",
                    );
                }
            }
        }
    }
    eprintln!("[fuzz] vault base64 (unb64): {n} iterations, {decoded} decoded, no panic, no hang");
}

/// `wrap::unwrap`: a wrapped secret, its nonce and ciphertext text, and its label. An unwrap that
/// gives a secret must be of the pristine wrapping under the pristine label and key.
#[test]
fn fuzz_wrapped_secret_unwrap() {
    let kek = derive(&[1u8; 32], b"vault-id", b"icarus.test.kek");
    let wrong = derive(&[2u8; 32], b"vault-id", b"icarus.test.kek");
    let secret = b"0123456789abcdef0123456789abcdef".to_vec();
    let label = Label {
        vault_id: "vault-id",
        purpose: "data",
        owner: "acme",
    };
    let wrapped = wrap::wrap(&kek, &label, &secret).expect("wrap");
    let mut rng = Rng(0xD0_0001);
    let n = scale(2_000);
    let mut unwrapped = 0usize;
    for i in 0..n {
        let mut w = wrapped.clone();
        let mut owner = label.owner.to_string();
        let mut use_key = &kek;
        if i > 0 {
            match rng.below(5) {
                0 => w.nonce = mutate_text(&mut rng, &wrapped.nonce),
                1 => w.ct = mutate_text(&mut rng, &wrapped.ct),
                2 => owner = mutate_text(&mut rng, label.owner),
                3 => use_key = &wrong,
                _ => {}
            }
        }
        // Changed means: any input differs from the pristine one (a mutation may change nothing).
        let changed = !std::ptr::eq(use_key, &kek)
            || w.nonce != wrapped.nonce
            || w.ct != wrapped.ct
            || owner != label.owner;
        let lab = Label {
            vault_id: label.vault_id,
            purpose: label.purpose,
            owner: &owner,
        };
        match catch_unwind(AssertUnwindSafe(|| wrap::unwrap(use_key, &lab, &w))) {
            Err(_) => panic!("wrap::unwrap: panic at iteration {i}"),
            Ok(None) => {
                if !changed {
                    panic!("wrap::unwrap: refused the pristine wrapping at iteration {i}");
                }
            }
            Ok(Some(got)) => {
                unwrapped += 1;
                if changed || got.as_slice() != secret.as_slice() {
                    panic!("wrap::unwrap: accepted a changed wrapping at iteration {i}");
                }
            }
        }
    }
    eprintln!("[fuzz] wrapped secret (wrap::unwrap): {n} iterations, {unwrapped} unwrapped, no panic, no hang");
}

/// The decoded side of a wrapped secret (F11): the secret that `wrap::wrap` seals is changed in
/// place (its length kept, or grown or cut), wrapped again under the pristine key and label, and
/// unwrapped. The decoder must return exactly the decoded bytes that were wrapped: a value that
/// differs, or a refusal of a wrapping made from valid input, is a failure. A panic is a failure.
/// The secret has no format of its own, so the check is the round trip and the label binding.
#[test]
fn fuzz_wrapped_secret_decoded_bytes_rewrapped() {
    let kek = derive(&[1u8; 32], b"vault-id", b"icarus.test.kek");
    let wrong = derive(&[2u8; 32], b"vault-id", b"icarus.test.kek");
    let label = Label {
        vault_id: "vault-id",
        purpose: "data",
        owner: "acme",
    };
    let secret = b"0123456789abcdef0123456789abcdef".to_vec();
    let mut rng = Rng(0xD0_0002);
    let n = scale(2_000);
    let mut round_trips = 0usize;
    for i in 0..n {
        let mut decoded = secret.clone();
        if i > 0 {
            match rng.below(4) {
                0 => decoded = mutate(&mut rng, &secret),
                1 => {
                    let at = rng.below(decoded.len());
                    decoded[at] ^= 1 << rng.below(8);
                }
                2 => decoded.truncate(rng.below(decoded.len() + 1)),
                _ => decoded.extend((0..rng.below(40)).map(|_| rng.next() as u8)),
            }
        }
        let Ok(wrapped) = wrap::wrap(&kek, &label, &decoded) else {
            panic!("wrap::wrap: refused a {}-byte secret at iteration {i}", decoded.len());
        };
        match catch_unwind(AssertUnwindSafe(|| wrap::unwrap(&kek, &label, &wrapped))) {
            Err(_) => panic!("wrap::unwrap: panic on decoded bytes at iteration {i}"),
            Ok(None) => panic!("wrap::unwrap: refused a wrapping of valid input at iteration {i}"),
            Ok(Some(got)) => {
                if got.as_slice() != decoded.as_slice() {
                    panic!("wrap::unwrap: returned other bytes than were wrapped at iteration {i}");
                }
                round_trips += 1;
            }
        }
        // The same wrapping under another key or another owner is refused.
        let other_owner = Label {
            vault_id: label.vault_id,
            purpose: label.purpose,
            owner: "mallory",
        };
        assert!(
            wrap::unwrap(&wrong, &label, &wrapped).is_none()
                && wrap::unwrap(&kek, &other_owner, &wrapped).is_none(),
            "wrap::unwrap: accepted a wrapping under another key or label at iteration {i}"
        );
    }
    eprintln!("[fuzz] decoded wrapped secret rewrapped and unwrapped: {n} iterations, {round_trips} round trips, no panic, no hang");
}
