//! Seeded mutation of the DECODED regions of a sealed store (F11). `Sealed::open` decrypts the
//! six regions into memory (slots, vectors, text, edges, codebook, graph). A ciphertext mutation
//! is refused by the chunk authentication before any decoder sees it, so it cannot reach the
//! decoders. Here each chunk is decrypted, its plaintext is changed in place (the length is kept),
//! it is sealed again for its own place, its SHA-384 is written into the manifest, and the
//! manifest is sealed again. The store then opens with the changed plaintext and the real decoder
//! reads it:
//!
//! * slots, vectors, text, edges: `Segment::open_sealed`, then `get`, `read_vector`, `slot_edges`
//!   and `recall` over every slot. Text is decoded by the LZ4 block reader.
//! * codebook: `Segment::pq_codebook` (`mpq::from_bytes` of the region).
//! * graph: `MnswIndex::load_from_buffer` on the decrypted region. `Segment` does not read this
//!   region on open (the graph is rebuilt), so this is the decoder that reads it.
//!
//! Acceptance. A refusal is an ordinary answer. A panic or a hang (over 2 s) is a failure. An
//! answer must stay inside the format: text within `MAX_TEXT_BYTES`, vectors of `DIM` values.
//! The graph frame carries a SHA-384 of its body, so an accepted graph whose bytes differ from the
//! stored ones is a failure. A changed text, vector or edge that is accepted is counted and printed,
//! not failed: a resealed chunk is authentic to the store key, and content truth is checked by the
//! ledger's signed records above this layer.
//!
//! The unmutated input (iteration 0) must be accepted and must read back the stored content.
//! `ICARUS_FUZZ_ITERATIONS=n` multiplies the counts.

use std::fs;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use icarus_crypto::seal::{self, StoreKey};
use mseg::{Filter, MemoryInput, Segment, MAX_TEXT_BYTES};

const ITERATIONS: usize = 2_000;
const DIM: usize = 64;
const NAME: &str = "shard";
const TENANT: &str = "acme";
const STORE: [u8; 16] = [7; 16];
const KEY: [u8; 32] = [42; 32];
const CHUNK: usize = 256 * 1024;

/// The region numbers of `sealed.rs` (`Region as u8`), in manifest order.
const SLOTS: usize = 0;
const VECTORS: usize = 1;
const TEXT: usize = 2;
const EDGES: usize = 3;
const CODEBOOK: usize = 4;
const GRAPH: usize = 5;
const REGION_NAMES: [&str; 6] = ["slots", "vectors", "text", "edges", "codebook", "graph"];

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
    0xff,
    0xffff,
    0x7fff_ffff,
    0x8000_0000,
    0xffff_ffff,
    u64::MAX,
    1 << 40,
];

/// A change of the decoded bytes that keeps their length: bit flips, random bytes, extreme
/// integers written over 4 or 8 bytes, a run zeroed, and a run copied from elsewhere.
fn mutate_in_place(rng: &mut Rng, buf: &mut [u8]) {
    if buf.is_empty() {
        return;
    }
    for _ in 0..1 + rng.below(4) {
        let at = rng.below(buf.len());
        match rng.below(6) {
            0 => buf[at] ^= 1 << rng.below(8),
            1 => buf[at] = rng.next() as u8,
            2 | 3 => {
                let width = if rng.below(2) == 0 { 4 } else { 8 };
                let value = if rng.below(4) == 0 {
                    rng.next()
                } else {
                    EXTREMES[rng.below(EXTREMES.len())]
                };
                let bytes = value.to_le_bytes();
                for (n, slot) in buf.iter_mut().skip(at).take(width).enumerate() {
                    *slot = bytes[n];
                }
            }
            4 => {
                let len = (1 + rng.below(64)).min(buf.len() - at);
                buf[at..at + len].fill(0);
            }
            _ => {
                let len = (1 + rng.below(buf.len() - at)).min(buf.len() - at);
                let src = rng.below(buf.len() - len + 1);
                let copy = buf[src..src + len].to_vec();
                buf[at..at + len].copy_from_slice(&copy);
            }
        }
    }
}

fn scale(base: usize) -> usize {
    base * std::env::var("ICARUS_FUZZ_ITERATIONS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
}

/// Every file under `dir`, by path relative to it.
fn tree(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in fs::read_dir(&d).expect("dir") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file() && path.file_name().is_some_and(|n| n != "shard.lock") {
                let rel = path.strip_prefix(dir).expect("under dir").to_path_buf();
                out.push((rel, fs::read(&path).expect("read")));
            }
        }
    }
    out.sort();
    out
}

fn write_tree(files: &[(PathBuf, Vec<u8>)], dir: &Path) {
    let _ = fs::remove_dir_all(dir);
    for (rel, bytes) in files {
        let path = dir.join(rel);
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(path, bytes).expect("write");
    }
}

fn file<'a>(all: &'a [(PathBuf, Vec<u8>)], rel: &str) -> &'a [u8] {
    &all.iter()
        .find(|(p, _)| p == Path::new(rel))
        .unwrap_or_else(|| panic!("{rel} is in the store"))
        .1
}

/// An encrypted segment with every region in use: 400 vectors of 64 values with text, one deleted
/// slot, edges on slots 0 and 1 (slot 0 spills past its inline edges), a trained PQ codebook and a
/// built HNSW graph that the flush saves.
fn populate(dir: &Path) {
    let mut seg = Segment::create_sealed(dir, NAME, DIM, &KEY, TENANT, STORE).expect("create");
    for i in 0..400u32 {
        let text = format!("sealed record {i} {}", "padding ".repeat(1 + (i as usize * 7) % 23));
        let vector: Vec<f32> = (0..DIM)
            .map(|d| (((i as usize * 31 + d * 17) % 97) as f32 - 48.0) / 48.0)
            .collect();
        seg.insert(MemoryInput::new(text, vector)).expect("insert");
    }
    seg.delete(3).expect("delete");
    for target in 5..17u32 {
        seg.add_edge(0, target, 2, 9).expect("edge");
    }
    for target in 2..9u32 {
        seg.add_edge(1, target, 1, 4).expect("edge");
    }
    seg.train_pq(2026).expect("train");
    seg.enable_hnsw().expect("hnsw");
    for _ in 0..1200 {
        if seg.hnsw_ready() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(seg.hnsw_ready(), "the graph is built before the flush");
    seg.flush().expect("flush");
}

/// The index of a sealed store, read as `sealed.rs` writes it: 24 bytes of header, then the
/// sealed manifest. The manifest layout: format u16, dim u32, generation u64, epoch u64, chunk
/// size u32, hash key 32, graph flag u8, then per region (len u64, count u32, count times
/// generation u64 and SHA-384 48).
struct Index {
    head: [u8; 24],
    manifest: Vec<u8>,
    /// Per region: the length and, per chunk, the generation and the offset of its hash.
    regions: Vec<(u64, Vec<(u64, usize)>)>,
}

fn read_index(all: &[(PathBuf, Vec<u8>)], key: &StoreKey, index: &[u8]) -> Index {
    let manifest = key.open(&[b"index"], &index[24..]).expect("the manifest opens").to_vec();
    let u64_at = |at: usize| u64::from_le_bytes(manifest[at..at + 8].try_into().expect("8"));
    let u32_at = |at: usize| u32::from_le_bytes(manifest[at..at + 4].try_into().expect("4"));
    assert_eq!(u32_at(22) as usize, CHUNK);
    let mut at = 59;
    let mut regions = Vec::new();
    for _ in 0..6 {
        let len = u64_at(at);
        let count = u32_at(at + 8) as usize;
        at += 12;
        let mut chunks = Vec::with_capacity(count);
        for _ in 0..count {
            chunks.push((u64_at(at), at + 8));
            at += 8 + 48;
        }
        regions.push((len, chunks));
    }
    assert_eq!(at, manifest.len(), "the manifest has no trailing bytes");
    let _ = all;
    Index {
        head: index[..24].try_into().expect("24"),
        manifest,
        regions,
    }
}

/// The store key of a sealed store, from the index header.
fn store_key(index: &[u8]) -> StoreKey {
    let store: [u8; 16] = index[8..24].try_into().expect("16");
    StoreKey::new(&KEY, &store, TENANT)
}

/// The live (non-zero generation) chunks of a region.
fn live_chunks(index: &Index, region: usize) -> Vec<usize> {
    index.regions[region]
        .1
        .iter()
        .enumerate()
        .filter(|(_, (g, _))| *g != 0)
        .map(|(n, _)| n)
        .collect()
}

fn chunk_context(region: usize, n: usize, generation: u64) -> ([u8; 1], [u8; 4], [u8; 8]) {
    ([region as u8], (n as u32).to_le_bytes(), generation.to_le_bytes())
}

/// The plaintext of one chunk of a region, decrypted as `Sealed::open` decrypts it.
fn decode_chunk(all: &[(PathBuf, Vec<u8>)], key: &StoreKey, index: &Index, region: usize, n: usize) -> Vec<u8> {
    let (generation, _) = index.regions[region].1[n];
    let name = format!("{}-{:06}-{:010}", region, n, generation);
    let sealed = file(all, &format!("sealed/{name}"));
    let (r, c, g) = chunk_context(region, n, generation);
    key.open(&[b"chunk", &r, &c, &g], sealed)
        .expect("the chunk opens under its own place")
        .to_vec()
}

/// The whole store with one chunk of `region` changed in its decoded bytes and sealed again for
/// the same place, its hash written into the manifest and the manifest sealed again. The length
/// of the chunk is kept, so the manifest only changes in that one hash.
fn with_decoded_chunk(
    all: &[(PathBuf, Vec<u8>)],
    key: &StoreKey,
    index: &Index,
    region: usize,
    n: usize,
    plain: &[u8],
) -> Vec<(PathBuf, Vec<u8>)> {
    let (generation, hash_at) = index.regions[region].1[n];
    let name = format!("{}-{:06}-{:010}", region, n, generation);
    let (r, c, g) = chunk_context(region, n, generation);
    let sealed = key.seal(&[b"chunk", &r, &c, &g], plain).expect("seal");
    let mut manifest = index.manifest.clone();
    manifest[hash_at..hash_at + 48].copy_from_slice(&seal::sha384(&sealed));
    let mut index_bytes = index.head.to_vec();
    index_bytes.extend_from_slice(&key.seal(&[b"index"], &manifest).expect("seal"));
    let mut out: Vec<(PathBuf, Vec<u8>)> = all
        .iter()
        .filter(|(p, _)| p != Path::new("sealed/index") && p != Path::new(&format!("sealed/{name}")))
        .cloned()
        .collect();
    out.push((PathBuf::from("sealed/index"), index_bytes));
    out.push((PathBuf::from(format!("sealed/{name}")), sealed));
    out
}

/// The decrypted region, all its chunks in order (what `Sealed::open` holds in memory).
fn decode_region(all: &[(PathBuf, Vec<u8>)], key: &StoreKey, index: &Index, region: usize) -> Vec<u8> {
    let len = index.regions[region].0 as usize;
    let mut out = Vec::with_capacity(len);
    for n in 0..index.regions[region].1.len() {
        if index.regions[region].1[n].0 != 0 {
            out.extend(decode_chunk(all, key, index, region, n));
        } else {
            // A chunk of zeros has no file: it is the zeros of its place in the region.
            out.extend(std::iter::repeat(0u8).take(CHUNK.min(len - n * CHUNK)));
        }
    }
    out.truncate(len);
    out
}

/// What one open-and-read of a store answers, as comparable text.
fn read_segment(work: &Path, region: usize) -> Option<Vec<String>> {
    let mut seg = Segment::open_sealed(work, NAME, &KEY, TENANT).ok()?;
    let mut out = Vec::new();
    let count = seg.slot_count();
    for slot in 0..count.min(400) {
        match region {
            TEXT => {
                if let Ok(hit) = seg.get(slot) {
                    out.push(format!("text {slot} {}", hit.text));
                }
            }
            VECTORS => {
                if let Ok(v) = seg.read_vector(slot as usize) {
                    out.push(format!("vector {slot} {v:?}"));
                }
            }
            EDGES => {
                if let Ok(e) = seg.slot_edges(slot) {
                    out.push(format!("edges {slot} {e:?}"));
                }
            }
            _ => {
                if let Ok(hit) = seg.get(slot) {
                    out.push(format!("slot {slot} {}", hit.text));
                }
            }
        }
    }
    if region == SLOTS || region == VECTORS {
        if let Ok(hits) = seg.recall(&[0.5; DIM], &Filter::default(), 5) {
            out.push(format!("recall {:?}", hits.iter().map(|h| h.slot_id).collect::<Vec<_>>()));
        }
    }
    if region == CODEBOOK {
        // The codebook is decoded, then used by recall_pq, which slices vectors by its shape.
        match seg.pq_codebook().map(|cb| cb.params()) {
            Ok(p) => {
                out.push(format!("codebook m={} k={} dim={}", p.m, p.k, p.dim));
                if let Ok(hits) = seg.recall_pq(&[0.5; DIM], &Filter::default(), 5) {
                    out.push(format!(
                        "recall_pq {:?}",
                        hits.iter().map(|h| h.slot_id).collect::<Vec<_>>()
                    ));
                }
            }
            Err(_) => out.push("codebook refused".into()),
        }
    }
    Some(out)
}

/// One graph region read through the graph decoder. Its answer is whether it loaded, and a
/// fingerprint of what loaded.
fn read_graph(region_bytes: &[u8]) -> Option<usize> {
    mnsw_index::MnswIndex::load_from_buffer(region_bytes, DIM)
        .ok()
        .map(|ix| ix.len())
}

fn check_text(answer: &[String]) -> Result<(), String> {
    for line in answer {
        if let Some(rest) = line.strip_prefix("text ") {
            let text = rest.splitn(2, ' ').nth(1).unwrap_or("");
            if text.len() > MAX_TEXT_BYTES {
                return Err("a text longer than the format allows".into());
            }
        }
    }
    Ok(())
}

fn check_vector(answer: &[String]) -> Result<(), String> {
    for line in answer {
        if let Some(rest) = line.strip_prefix("vector ") {
            let values = rest.split_once('[').map(|(_, v)| v.trim_end_matches(']').split(',').count());
            if values != Some(DIM) {
                return Err("a vector that is not of the store's dimension".into());
            }
        }
    }
    Ok(())
}

/// Drive the mutation of one region. `read` answers from a work copy; `accept` judges an answer
/// the reader gave for a changed chunk.
#[allow(clippy::too_many_arguments)]
fn drive<T: PartialEq + std::fmt::Debug>(
    label: &str,
    all: &[(PathBuf, Vec<u8>)],
    key: &StoreKey,
    index: &Index,
    region: usize,
    seed: u64,
    iterations: usize,
    work: &Path,
    mutate: &dyn Fn(&mut Rng, &mut [u8]),
    read: impl Fn(&Path) -> Option<T>,
    accept: impl Fn(&T) -> Result<(), String>,
) -> (usize, usize) {
    let chunks = live_chunks(index, region);
    assert!(!chunks.is_empty(), "{label}: the region has stored chunks");
    let expected = read(&work_pristine(all, work)).unwrap_or_else(|| {
        panic!("{label}: the unmutated store is accepted")
    });
    let mut rng = Rng(seed | 1);
    let mut answered = 0;
    let mut changed_but_read = 0;
    for i in 0..iterations {
        let n = chunks[rng.below(chunks.len())];
        let (copy, changed): (Vec<(PathBuf, Vec<u8>)>, Vec<u8>) = if i == 0 {
            (all.to_vec(), Vec::new())
        } else {
            let mut plain = decode_chunk(all, key, index, region, n);
            let before = plain.clone();
            mutate(&mut rng, &mut plain);
            let copy = with_decoded_chunk(all, key, index, region, n, &plain);
            (copy, if plain == before { Vec::new() } else { plain })
        };
        write_tree(&copy, work);
        let started = Instant::now();
        let outcome = catch_unwind(AssertUnwindSafe(|| read(work)));
        let took = started.elapsed();
        let fail = |what: &str| -> ! {
            let name = REGION_NAMES[region];
            let saved: PathBuf = std::env::temp_dir().join(format!("icarus-f11-decoded-{name}-{i}.bin"));
            let _ = fs::write(&saved, &changed);
            panic!("{label}: {what} at iteration {i} in chunk {n}, decoded bytes saved to {}", saved.display())
        };
        let answer = match outcome {
            Err(_) => fail("panic"),
            Ok(_) if took > Duration::from_secs(2) => fail("hang"),
            Ok(answer) => answer,
        };
        if i == 0 {
            match answer {
                Some(ref a) if *a == expected => {}
                _ => panic!("{label}: the unmutated input is not accepted with the stored content"),
            }
            continue;
        }
        if let Some(a) = answer {
            if let Err(why) = accept(&a) {
                fail(&why);
            }
            answered += 1;
            if a != expected {
                changed_but_read += 1;
            }
        }
    }
    eprintln!(
        "[fuzz] {label} {}: {iterations} iterations, {answered} accepted, {changed_but_read} accepted with changed content, no panic, no hang",
        REGION_NAMES[region]
    );
    (answered, changed_but_read)
}

/// The store as it was written, copied to the work folder for the baseline read.
fn work_pristine(all: &[(PathBuf, Vec<u8>)], work: &Path) -> PathBuf {
    let base = work.with_file_name(format!(
        "{}-pristine",
        work.file_name().expect("name").to_string_lossy()
    ));
    write_tree(all, &base);
    base
}

fn segment_case(region: usize, seed: u64) {
    segment_case_with(region, seed, &|rng, buf| mutate_in_place(rng, buf));
}

fn segment_case_with(region: usize, seed: u64, mutate: &dyn Fn(&mut Rng, &mut [u8])) {
    let root = tempfile::tempdir().expect("tempdir");
    let pristine = root.path().join("pristine");
    populate(&pristine);
    let all = tree(&pristine);
    let index_bytes = file(&all, "sealed/index").to_vec();
    let key = store_key(&index_bytes);
    let index = read_index(&all, &key, &index_bytes);
    let work = root.path().join("work");
    let (answered, changed) = drive(
        "decoded region read through open_sealed",
        &all,
        &key,
        &index,
        region,
        seed,
        scale(ITERATIONS),
        &work,
        mutate,
        |dir| read_segment(dir, region),
        |answer| {
            check_text(answer)?;
            check_vector(answer)?;
            check_codebook_shape(answer)
        },
    );
    let _ = (answered, changed);
}

#[test]
fn fuzz_decoded_slots_region_through_open_sealed() {
    segment_case(SLOTS, 0x51_07);
}

#[test]
fn fuzz_decoded_vectors_region_through_open_sealed() {
    segment_case(VECTORS, 0x7E_C7);
}

#[test]
fn fuzz_decoded_text_region_through_open_sealed() {
    segment_case(TEXT, 0x7E_47);
}

#[test]
fn fuzz_decoded_edges_region_through_open_sealed() {
    segment_case(EDGES, 0xED_6E);
}

/// The codebook header is `magic 4, version 2, m 2, k 2, dim 4` (`mpq` format). A forged header
/// that keeps the length (`n = k * dim` centroids) is the case that matters: the decoder checks
/// length and the m/dim relation, not the segment's dimension, so such a header is accepted and
/// then used by `recall_pq`. Half of the iterations forge the shape, the rest are byte changes.
fn reshape_codebook(rng: &mut Rng, buf: &mut [u8]) {
    const DIMS: [usize; 6] = [16, 32, 64, 128, 256, 8];
    let dim = DIMS[rng.below(DIMS.len())];
    let k = (DIM * 256) / dim; // keeps k * dim centroids, so the length still matches
    let divisors: Vec<usize> = (1..=dim).filter(|m| dim % m == 0).collect();
    let m = divisors[rng.below(divisors.len())];
    buf[6..8].copy_from_slice(&(m as u16).to_le_bytes());
    buf[8..10].copy_from_slice(&(k as u16).to_le_bytes());
    buf[10..14].copy_from_slice(&(dim as u32).to_le_bytes());
}

fn codebook_mutation(rng: &mut Rng, buf: &mut [u8]) {
    if rng.below(2) == 0 && buf.len() >= 32 {
        reshape_codebook(rng, buf);
    } else {
        mutate_in_place(rng, buf);
    }
}

fn check_codebook_shape(answer: &[String]) -> Result<(), String> {
    for line in answer {
        // A refused codebook is the line "codebook refused"; an accepted one carries its shape.
        if let Some(shape) = line.strip_prefix("codebook m=") {
            // train_pq writes m = pick_m(DIM) = DIM and k = 256 for this store.
            if format!("m={shape}") != format!("m={DIM} k=256 dim={DIM}") {
                return Err(format!("a codebook of another shape was accepted: m={shape}"));
            }
        }
    }
    Ok(())
}

#[test]
fn fuzz_decoded_codebook_region_through_pq_codebook() {
    segment_case_with(CODEBOOK, 0xC0_DE, &|rng, buf| codebook_mutation(rng, buf));
}

#[test]
fn fuzz_decoded_graph_region_through_load_from_buffer() {
    let root = tempfile::tempdir().expect("tempdir");
    let pristine = root.path().join("pristine");
    populate(&pristine);
    let all = tree(&pristine);
    let index_bytes = file(&all, "sealed/index").to_vec();
    let key = store_key(&index_bytes);
    let index = read_index(&all, &key, &index_bytes);
    let stored = decode_region(&all, &key, &index, GRAPH);
    let stored_count = read_graph(&stored).expect("the stored graph loads");
    // The graph is read whole, so a change anywhere in it is a change of the region.
    let chunks = live_chunks(&index, GRAPH);
    assert!(!chunks.is_empty(), "the graph region is stored");
    let mut rng = Rng(0x6247_0000 | 1);
    let mut accepted = 0;
    let iterations = scale(ITERATIONS);
    for i in 0..iterations {
        let n = chunks[rng.below(chunks.len())];
        let mut region = stored.clone();
        let mut local = decode_chunk(&all, &key, &index, GRAPH, n);
        if i > 0 {
            mutate_in_place(&mut rng, &mut local);
        }
        // Splice the changed chunk into the whole region, at its place.
        let start = n * CHUNK;
        region[start..start + local.len()].copy_from_slice(&local);
        let started = Instant::now();
        let outcome = catch_unwind(AssertUnwindSafe(|| read_graph(&region)));
        let took = started.elapsed();
        let fail = |what: &str| -> ! {
            let saved = std::env::temp_dir().join(format!("icarus-f11-decoded-graph-{i}.bin"));
            let _ = fs::write(&saved, &region);
            panic!("graph region: {what} at iteration {i} in chunk {n}, decoded bytes saved to {}", saved.display())
        };
        let answer = match outcome {
            Err(_) => fail("panic"),
            Ok(_) if took > Duration::from_secs(2) => fail("hang"),
            Ok(answer) => answer,
        };
        if i == 0 {
            assert_eq!(answer, Some(stored_count), "the unmutated graph loads with its slots");
            continue;
        }
        if answer.is_some() && region != stored {
            // The frame carries a SHA-384 of its body: a changed graph must be refused.
            fail("a changed graph was accepted");
        }
        if answer.is_some() {
            accepted += 1;
        }
    }
    eprintln!("[fuzz] decoded graph region through load_from_buffer: {iterations} iterations, {accepted} accepted (unchanged), no panic, no hang");
}
