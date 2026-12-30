//! Seeded mutation tests (F11) for the readers of `icarus-ledger` that take bytes from outside
//! through the public API: the erasure log (`erasures.jsonl`, one JSON line per erasure, each
//! verified against the vault) and the decoded contents of an encrypted backup, which
//! `restore_backup` reads after the outer file. 2,000 seeded iterations each. A refusal is an
//! ordinary answer; a panic, a hang, or an answer the input does not license is a failure, and
//! the input is saved to the temp folder. `ICARUS_FUZZ_ITERATIONS=n` multiplies the count.

use std::collections::BTreeSet;
use std::fs;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use icarus_crypto::seal::{StoreKey, OVERHEAD};
use icarus_crypto::vault::{self, Credentials, NewSource, Vault};
use icarus_ledger::{
    erase_tenant, erasure_log, export_tenant, restore_backup, AnchorPlace, KeyLocation,
    SignedShard, ERASURE_LOG,
};
use mseg::MemoryInput;
use sha2::{Digest, Sha384};

const DIM: usize = 4;
const TENANT: &str = "acme";
const OTHER: &str = "globex";
const ITERATIONS: usize = 2_000;
const CHUNK: usize = 1 << 20;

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

const EXTREMES: [u64; 10] = [
    0,
    1,
    2,
    7,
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
        match rng.below(9) {
            0 if !out.is_empty() => out[at] ^= 1 << rng.below(8),
            1 if !out.is_empty() => out[at] = rng.next() as u8,
            2 | 3 => {
                let width = if rng.below(2) == 0 { 4 } else { 8 };
                let value = if rng.below(4) == 0 {
                    rng.next()
                } else {
                    EXTREMES[rng.below(EXTREMES.len())]
                };
                let bytes = value.to_le_bytes();
                for (n, slot) in out.iter_mut().skip(at).take(width).enumerate() {
                    *slot = bytes[n];
                }
            }
            4 => out.truncate(at),
            5 => out.extend((0..1 + rng.below(48)).map(|_| rng.next() as u8)),
            6 if !out.is_empty() => {
                let len = 1 + rng.below(out.len() - at);
                out.drain(at..at + len);
            }
            7 if !out.is_empty() => {
                let len = 1 + rng.below(out.len() - at);
                let copy = out[at..at + len].to_vec();
                out.splice(at..at, copy);
            }
            _ => {}
        }
    }
    if out.is_empty() {
        out.push(b'\n');
    }
    out
}

fn scale(base: usize) -> usize {
    base * std::env::var("ICARUS_FUZZ_ITERATIONS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
}

fn save(name: &str, i: usize, input: &[u8]) -> PathBuf {
    let path = std::env::temp_dir().join(format!("icarus-f11-{name}-{i}.bin"));
    let _ = fs::write(&path, input);
    path
}

struct World {
    root: tempfile::TempDir,
}

impl World {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let world = Self { root };
        vault::init(
            &world.keys_dir(),
            &NewSource::Keyfile(world.root.path().join("apart/vault.key")),
            &world.apart(),
        )
        .unwrap();
        world
    }
    fn data(&self) -> PathBuf {
        self.root.path().join("data")
    }
    fn keys_dir(&self) -> PathBuf {
        self.root.path().join("home/keys")
    }
    fn apart(&self) -> Vec<PathBuf> {
        vec![self.data(), self.root.path().join("home")]
    }
    fn anchors(&self) -> PathBuf {
        self.root.path().join("anchors")
    }
    fn keys(&self) -> KeyLocation {
        KeyLocation {
            dir: self.keys_dir(),
            pin: None,
            anchors: AnchorPlace::Folder(self.anchors()),
        }
    }
    fn vault(&self) -> Vault {
        Vault::open(
            &self.keys_dir(),
            &Credentials::default(),
            &self.apart(),
            None,
        )
        .unwrap()
    }
    fn work(&self, tenant: &str) {
        let mut vault = self.vault();
        let mut store =
            SignedShard::open(&self.data(), tenant, DIM, self.keys(), &mut vault).unwrap();
        let a = store.insert(&mut vault, mem("alpha record", 1.0)).unwrap();
        store.insert(&mut vault, mem("bravo record", 2.0)).unwrap();
        store.add_edge(&mut vault, a, 1, 2, 7).unwrap();
        store.flush().unwrap();
    }
}

fn mem(text: &str, x: f32) -> MemoryInput {
    let mut mem = MemoryInput::new(text, vec![x, 1.0, 0.5, 0.25]);
    mem.created_at = Some(1_700_000_000_000_000_000 + i64::from(x as i32));
    mem.valid_from = 1_600_000_000_000_000_000;
    mem.entity_bitmap = 0b1010;
    mem
}

/// The erasure log: every line is checked against the vault. A line that verifies must be one
/// the pristine log holds; no other line may come back as verified.
#[test]
fn fuzz_erasure_log_lines() {
    let w = World::new();
    w.work(TENANT);
    w.work(OTHER);
    let mut vault = w.vault();
    erase_tenant(&w.data(), TENANT, DIM, &w.keys(), &mut vault).unwrap();
    erase_tenant(&w.data(), OTHER, DIM, &w.keys(), &mut vault).unwrap();
    drop(vault);
    let log_path = w.keys_dir().join(ERASURE_LOG);
    let pristine = fs::read(&log_path).unwrap();
    type Key = (String, u64, u64, String, String, String);
    let known: BTreeSet<Key> = erasure_log(&w.keys())
        .unwrap()
        .into_iter()
        .filter(|e| e.verified)
        .map(|e| (e.tenant, e.at, e.epoch, e.store, e.head, e.key_id))
        .collect();
    assert_eq!(known.len(), 2, "the pristine log verifies both erasures");

    let mut rng = Rng(0xE2A5_0001);
    let n = scale(ITERATIONS);
    let mut answered = 0usize;
    for i in 0..n {
        let input = if i == 0 {
            pristine.clone()
        } else {
            mutate(&mut rng, &pristine)
        };
        fs::write(&log_path, &input).unwrap();
        let started = Instant::now();
        let outcome = catch_unwind(AssertUnwindSafe(|| erasure_log(&w.keys())));
        let took = started.elapsed();
        let fail = |what: &str| -> ! {
            let saved = save("erasure-log", i, &input);
            panic!(
                "erasure log: {what} at iteration {i}, input saved to {}",
                saved.display()
            )
        };
        let answer = match outcome {
            Err(_) => fail("panic"),
            Ok(_) if took > Duration::from_secs(2) => fail("hang"),
            Ok(answer) => answer,
        };
        if let Ok(entries) = answer {
            answered += 1;
            for e in entries.iter().filter(|e| e.verified) {
                let key: Key = (
                    e.tenant.clone(),
                    e.at,
                    e.epoch,
                    e.store.clone(),
                    e.head.clone(),
                    e.key_id.clone(),
                );
                if !known.contains(&key) {
                    fail("a line that is not in the pristine log came back as verified");
                }
            }
        }
    }
    fs::write(&log_path, &pristine).unwrap();
    eprintln!("[fuzz] erasure log lines: {n} iterations, {answered} answered, no panic, no hang");
}

/// One file of a backup, taken apart: its name, its content, the size and SHA-384 its manifest
/// lists.
#[derive(Clone)]
struct Part {
    name: Vec<u8>,
    content: Vec<u8>,
    size: u64,
    hash: [u8; 48],
}

/// Read a backup apart with the tenant's key: the header's id, then each file's content from
/// its sealed chunks, as listed in the sealed manifest.
fn take_apart(bytes: &[u8], key: &[u8]) -> ([u8; 16], Vec<Part>) {
    let id: [u8; 16] = bytes[8..24].try_into().unwrap();
    let tlen = u16::from_le_bytes([bytes[24], bytes[25]]) as usize;
    let start = 26 + tlen;
    let trailer_at = bytes.len() - 16;
    let manifest_at =
        u64::from_le_bytes(bytes[trailer_at..trailer_at + 8].try_into().unwrap()) as usize;
    let skey = StoreKey::new(key, &id, TENANT);
    let manifest = skey
        .open(&[b"backup-manifest"], &bytes[manifest_at..trailer_at])
        .expect("the pristine manifest opens");
    let count = u32::from_le_bytes(manifest[..4].try_into().unwrap());
    let mut rest: &[u8] = &manifest[4..];
    let mut parts = Vec::new();
    let mut at = start;
    for n in 0..count {
        let nlen = u32::from_le_bytes(rest[..4].try_into().unwrap()) as usize;
        let name = rest[4..4 + nlen].to_vec();
        let size = u64::from_le_bytes(rest[4 + nlen..12 + nlen].try_into().unwrap());
        let hash: [u8; 48] = rest[12 + nlen..60 + nlen].try_into().unwrap();
        rest = &rest[60 + nlen..];
        let mut content = Vec::new();
        let mut left = size;
        let mut chunk = 0u32;
        while left > 0 {
            let plain = left.min(CHUNK as u64) as usize;
            let len = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
            assert_eq!(len, plain + OVERHEAD, "the pristine chunk length");
            let data = skey
                .open(
                    &[b"backup", &n.to_le_bytes(), &chunk.to_le_bytes()],
                    &bytes[at + 4..at + 4 + len],
                )
                .expect("the pristine chunk opens");
            content.extend_from_slice(&data);
            at += 4 + len;
            left -= plain as u64;
            chunk += 1;
        }
        parts.push(Part {
            name,
            content,
            size,
            hash,
        });
    }
    (id, parts)
}

/// Write a backup of `parts` in the documented layout. Chunks follow the content, the manifest
/// lists the declared sizes and hashes, and everything is sealed under `key`.
fn encode_backup(id: &[u8; 16], key: &StoreKey, parts: &[Part]) -> Vec<u8> {
    let mut out = b"ICBACK1\0".to_vec();
    out.extend_from_slice(id);
    out.extend_from_slice(&(TENANT.len() as u16).to_le_bytes());
    out.extend_from_slice(TENANT.as_bytes());
    let mut manifest = (parts.len() as u32).to_le_bytes().to_vec();
    for (n, part) in parts.iter().enumerate() {
        for (chunk_no, piece) in part.content.chunks(CHUNK).enumerate() {
            let sealed = key
                .seal(
                    &[
                        b"backup",
                        &(n as u32).to_le_bytes(),
                        &(chunk_no as u32).to_le_bytes(),
                    ],
                    piece,
                )
                .unwrap();
            out.extend_from_slice(&(sealed.len() as u32).to_le_bytes());
            out.extend_from_slice(&sealed);
        }
        manifest.extend_from_slice(&(part.name.len() as u32).to_le_bytes());
        manifest.extend_from_slice(&part.name);
        manifest.extend_from_slice(&part.size.to_le_bytes());
        manifest.extend_from_slice(&part.hash);
    }
    let manifest_at = out.len() as u64;
    out.extend_from_slice(&key.seal(&[b"backup-manifest"], &manifest).unwrap());
    out.extend_from_slice(&manifest_at.to_le_bytes());
    out.extend_from_slice(b"ICBACK1\0");
    out
}

fn files_below(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push(p);
            }
        }
    }
    out
}

/// The decoded contents of an encrypted backup, read by `restore_backup` through `backup::read`:
/// the manifest (names, sizes, hashes) and every sealed chunk. The pristine backup is taken
/// apart with the tenant's data key, changed, and sealed again with that key, so the reader
/// meets the change itself. Whatever is restored must hold exactly what the manifest lists, and
/// nothing may be written outside the tenant's restore folder.
#[test]
fn fuzz_backup_decoded_contents_through_restore() {
    let w = World::new();
    w.work(TENANT);
    let mut vault = w.vault();
    let exported = w.root.path().join("exports/acme.icbak");
    fs::create_dir_all(exported.parent().unwrap()).unwrap();
    export_tenant(
        &w.data(),
        TENANT,
        DIM,
        &w.keys(),
        &mut vault,
        &exported,
        false,
    )
    .unwrap();
    let pristine = fs::read(&exported).unwrap();
    let key = vault.data_key(TENANT).unwrap();
    drop(vault);
    let (id, parts) = take_apart(&pristine, &key);
    assert!(
        parts.len() >= 3,
        "the backup holds the store's files: {}",
        parts.len()
    );
    let skey = StoreKey::new(&key, &id, TENANT);

    let mut rng = Rng(0xBAC0_0001);
    let n = scale(ITERATIONS);
    let work_backup = w.root.path().join("work.icbak");
    let mut restored = 0usize;
    for i in 0..n {
        // 0: the pristine backup. 1: one file's content changed, its size and hash honest.
        // 2: the manifest's name, size or hash changed. 3: one file's content cut short.
        let mode = if i == 0 { 0 } else { rng.below(4) };
        let mut model = parts.clone();
        let f = rng.below(model.len());
        match mode {
            1 => {
                let content = &mut model[f].content;
                if !content.is_empty() {
                    let at = rng.below(content.len());
                    content[at] ^= 1 << rng.below(8);
                }
                model[f].size = model[f].content.len() as u64;
                model[f].hash = Sha384::digest(&model[f].content).into();
            }
            2 => match rng.below(3) {
                0 => {
                    let names: [&[u8]; 6] = [
                        b"../escape.txt",
                        b"/abs.txt",
                        b"",
                        b"sub/",
                        b"a/./b",
                        b"a/../../b",
                    ];
                    model[f].name = if rng.below(2) == 0 {
                        names[rng.below(names.len())].to_vec()
                    } else {
                        mutate(&mut rng, &model[f].name)
                    };
                }
                1 => {
                    let sizes = [0u64, 1, 0xffff, 0x7fff_ffff, u64::MAX, model[f].size + 1];
                    model[f].size = sizes[rng.below(sizes.len())];
                }
                _ => {
                    let at = rng.below(48);
                    model[f].hash[at] ^= 0x10;
                }
            },
            3 => {
                let content = &mut model[f].content;
                let cut = rng.below(content.len() + 1);
                content.truncate(cut);
            }
            _ => {}
        }
        let input = if mode == 0 {
            pristine.clone()
        } else {
            encode_backup(&id, &skey, &model)
        };
        fs::write(&work_backup, &input).unwrap();

        let into = w.root.path().join(format!("restore-{i}"));
        let mut signer = w.vault();
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            restore_backup(&mut signer, &work_backup, &into)
        }));
        let fail = |what: &str| -> ! {
            let saved = save("backup", i, &input);
            panic!(
                "backup restore: {what} at iteration {i} (mode {mode}), input saved to {}",
                saved.display()
            )
        };
        match outcome {
            Err(_) => fail("panic"),
            Ok(Err(_)) => {
                if mode == 0 {
                    fail("the pristine backup was refused");
                }
            }
            Ok(Ok(tenant)) => {
                restored += 1;
                assert_eq!(tenant, TENANT);
                let root = into.join(TENANT);
                for written in files_below(&into) {
                    if !written.starts_with(&root) {
                        fail(&format!(
                            "a file was written outside the restore folder: {}",
                            written.display()
                        ));
                    }
                }
                // What the manifest promises: a restored file has exactly the declared size and
                // SHA-384, whatever the chunks held.
                for part in &model {
                    let Ok(name) = String::from_utf8(part.name.clone()) else {
                        continue;
                    };
                    if name.is_empty() || name.starts_with('/') || name.contains("..") {
                        continue;
                    }
                    let target = root.join(&name);
                    if target.is_file() {
                        let got = fs::read(&target).unwrap();
                        let digest: [u8; 48] = Sha384::digest(&got).into();
                        if got.len() as u64 != part.size || digest != part.hash {
                            fail(&format!(
                                "restored {name}, which does not hold the size and hash its manifest lists"
                            ));
                        }
                    }
                }
            }
        }
        let _ = fs::remove_dir_all(&into);
    }
    eprintln!(
        "[fuzz] backup decoded contents: {n} iterations, {restored} restored, no panic, no hang"
    );
}
