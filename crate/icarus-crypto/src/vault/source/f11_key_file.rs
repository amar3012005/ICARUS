//! Seeded mutation test (F11) of the raw key-file input: `read_key_file`, reached through `open`
//! for a `Source::Keyfile`, takes any file at the recorded path. A file is a key exactly when it is
//! a regular file of 32 to 4096 bytes that other users cannot open, and outside the folders the
//! store lives in. 2,000 iterations, with lengths at the limits and at random; a refusal is an
//! ordinary answer, a panic is not, and an accepted file must be one of those.

use super::*;
use std::panic::{catch_unwind, AssertUnwindSafe};

/// A scratch folder under the system temp folder, removed when dropped.
pub(crate) struct Scratch(std::path::PathBuf);

impl Scratch {
    pub(crate) fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let path =
            std::env::temp_dir().join(format!("icarus-f11-{tag}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&path).expect("scratch folder");
        Self(path)
    }
    pub(crate) fn path(&self) -> &std::path::Path {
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

fn write_key(path: &std::path::Path, bytes: &[u8], mode: u32) {
    fs::write(path, bytes).expect("write key file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("mode");
    }
    #[cfg(not(unix))]
    let _ = mode;
}

#[test]
fn fuzz_key_file_size_and_mode_through_open() {
    let root = Scratch::new("key-file");
    let dir = root.path().join("keys-elsewhere");
    fs::create_dir_all(&dir).expect("mkdir");
    let path = dir.join("vault.key");
    let text = path.to_str().expect("utf-8 path").to_string();
    let source = Source::Keyfile { path: text };
    let mut rng = Rng(0x4B45_5946_494C_4531);
    let n = scale(2_000);
    let mut accepted = 0usize;
    for i in 0..n {
        let len = match rng.below(6) {
            0 => [0usize, 31, 32, 33, 4095, 4096, 4097][rng.below(7)],
            _ => rng.below(4200),
        };
        let content: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
        let mode = if rng.below(5) == 0 { 0o644 } else { 0o600 };
        write_key(&path, &content, mode);
        #[cfg(unix)]
        let private = mode & 0o077 == 0;
        #[cfg(not(unix))]
        let private = true;
        let expected = (32..=4096).contains(&len) && private;
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            open(&source, "vault-id", &Credentials::default(), &[])
        }));
        let fail = |what: &str| -> ! {
            panic!("key file at iteration {i} (length {len}, mode {mode:o}): {what}")
        };
        match outcome {
            Err(_) => fail("panic"),
            Ok(Ok(_)) => {
                accepted += 1;
                if !expected {
                    fail("accepted a file that is not a private key file of 32 to 4096 bytes");
                }
            }
            Ok(Err(_)) => {
                if expected {
                    fail("refused a private key file of 32 to 4096 bytes");
                }
            }
        }
    }
    eprintln!("[fuzz] key file (open/read_key_file): {n} iterations, {accepted} accepted, no panic, no hang");
}

#[test]
fn a_key_file_inside_a_store_folder_is_refused_whatever_it_holds() {
    let root = Scratch::new("apart");
    let store = root.path().join("data");
    fs::create_dir_all(&store).expect("mkdir");
    let path = store.join("vault.key");
    let source = Source::Keyfile {
        path: path.to_str().expect("utf-8 path").to_string(),
    };
    let mut rng = Rng(0xA9A2_7001);
    for _ in 0..scale(200) {
        let len = 32 + rng.below(4000);
        let content: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
        write_key(&path, &content, 0o600);
        let apart = vec![store.clone()];
        assert!(
            open(&source, "vault-id", &Credentials::default(), &apart).is_err(),
            "a key file inside the store folder was accepted"
        );
    }
}
