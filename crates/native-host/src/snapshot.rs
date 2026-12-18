//! Architecture-independent Warm-Start Snapshot for instant R36H boot (~5-10s).
//!
//! Captures:
//! - Guest 32-bit linear memory (`SharedGuestMemory`) as coalesced non-zero 4 KiB page runs
//! - `sims_runtime::Process` (regions, heap, virtual memory)
//! - `sims_runtime::Kernel` (DirectDraw, D3D3, User, GDI, DirectSound, Events, Registry, open File handles)
//! - All live guest threads' 16 Wasm register globals + `fpuControl` + exact `resume_va`
//!
//! Resumes mid-function using `the-sims-wasm`'s built-in `RESUME_NEXT` jump table + `sims_guest.blocks.bin`.

use crate::cursor::CursorSnapshot;
use crate::host_memory::{HostMemory, SharedGuestMemory};
use crate::linker::{HOST_FLAGS_ADDR, HOST_FLAGS_SIZE, IDX_CACHE_ADDR, IDX_CACHE_SIZE};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sims_runtime::kernel::{Kernel, KernelSnapshot};
use sims_runtime::{Process, ProcessSnapshot};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::time::Instant;

const SNAP_MAGIC: &[u8; 12] = b"SIMS1SNAP01\0";
/// Snapshot format version:
/// - v5: uncompressed non-zero 4 KiB page runs + HOST_FLAGS clear
/// - v6: multi-core chunked LZ4 compression (`<= 2 MiB` blocks) for process/kernel/RAM
const SNAP_VERSION: u32 = 6;
const PAGE_SIZE: usize = 4096;
const MAX_CHUNK_BYTES: usize = 2 * 1024 * 1024;
const SMS1_MAGIC: u32 = 0x3153_4d53;
const SMS1_MAX_FRAME_LEN: usize = 0x4000_0000;

fn snap_worker_count() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(1, 8)
}

/// Compute CRC32 of a file (used to bind warm snapshots to exact `sims_guest.blocks.bin` builds).
pub fn file_crc32(path: &Path) -> u32 {
    match fs::read(path) {
        Ok(bytes) => {
            let mut h = crc32fast::Hasher::new();
            h.update(&bytes);
            h.finalize()
        }
        Err(_) => 0,
    }
}

/// O(1) lookup from any x86 basic-block VA to `(func_va, block_id)` for `RESUME_NEXT` + `runAt`.
pub struct ResumeMap {
    /// `block_va -> (func_va, block_id)`
    map: HashMap<u32, (u32, i32)>,
}

impl ResumeMap {
    pub fn load(path: &Path) -> Result<Self> {
        let t0 = Instant::now();
        let data = fs::read(path)
            .with_context(|| format!("read resume block map {}", path.display()))?;
        if data.len() < 12 || &data[0..8] != b"SIMSBLK1" {
            anyhow::bail!("invalid blocks.bin header in {}", path.display());
        }
        let func_count = u32::from_le_bytes(data[8..12].try_into().unwrap()) as usize;
        let mut map = HashMap::with_capacity(func_count * 12);
        let mut off = 12usize;
        for _ in 0..func_count {
            if off + 8 > data.len() {
                anyhow::bail!("truncated blocks.bin");
            }
            let func_va = u32::from_le_bytes(data[off..off + 4].try_into().unwrap());
            let num_blocks = u32::from_le_bytes(data[off + 4..off + 8].try_into().unwrap()) as usize;
            off += 8;
            if off + num_blocks * 4 > data.len() {
                anyhow::bail!("truncated block list in blocks.bin");
            }
            for block_id in 0..num_blocks {
                let bva = u32::from_le_bytes(data[off..off + 4].try_into().unwrap());
                off += 4;
                map.entry(bva).or_insert((func_va, block_id as i32));
            }
        }
        println!(
            "[snapshot] loaded ResumeMap ({} blocks across {} funcs) in {:.2?}",
            map.len(),
            func_count,
            t0.elapsed()
        );
        Ok(Self { map })
    }

    #[inline]
    pub fn lookup(&self, va: u32) -> Option<(u32, i32)> {
        self.map.get(&va).copied()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PendingWaitSnapshot {
    pub token: u32,
    pub deadline_ms: Option<f64>,
    pub stack: u32,
    pub stack_args: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ThreadSnapshot {
    pub thread_id: u32,
    pub teb: u32,
    pub stack_base: u32,
    pub regs: [i32; 16],
    pub fpu_control: i32,
    pub resume_va: u32,
    pub pending_wait: Option<PendingWaitSnapshot>,
}

#[derive(Serialize, Deserialize)]
struct SnapshotHeader {
    version: u32,
    lang: String,
    gfx_signature: String,
    entry: u32,
    func_count: u32,
    blocks_crc32: u32,
    save_journal_len: u64,
    save_journal_crc32: u32,
    committed_bytes: u64,
    mono_ms: f64,
    threads: Vec<ThreadSnapshot>,
    cursor: CursorSnapshot,
}

pub struct LoadedSnapshot {
    pub mono_ms: f64,
    pub threads: Vec<ThreadSnapshot>,
    pub cursor: CursorSnapshot,
}

/// Compute `(len, crc32)` of `save_dir/save_journal.sms1` (0, 0 if absent).
pub fn save_journal_stamp(save_dir: &Path) -> (u64, u32) {
    let p = save_dir.join("save_journal.sms1");
    match fs::read(&p) {
        Ok(bytes) => {
            let mut h = crc32fast::Hasher::new();
            h.update(&bytes);
            (bytes.len() as u64, h.finalize())
        }
        Err(_) => (0, 0),
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Sms1Change {
    Resize { path: String },
    Write { path: String },
    Replace { path: String },
    Delete { path: String },
    Move { path: String, to: String },
    Copy { to: String },
}

fn normalize_journal_path(raw: &str) -> String {
    raw.trim()
        .replace('\\', "/")
        .trim_start_matches('/')
        .to_ascii_lowercase()
}

fn is_ignorable_journal_path(norm: &str) -> bool {
    norm == "options.iff" || norm.ends_with("/options.iff")
}

/// Inspect append-only SMS1 frames in `tail` (`bytes[expected_len..]`) and return `true`
/// iff every file mutation in `tail` is either `options.iff` or a temporary file that was
/// freshly created and subsequently deleted within the same tail (e.g. entering Create-A-Family
/// and clicking Cancel without saving a family).
fn sms1_tail_is_net_noop(tail: &[u8]) -> bool {
    let mut off = 0usize;
    // Tracks non-ignorable paths created/written in this tail -> `true` if currently alive,
    // `false` if deleted after creation.
    let mut created_alive: HashMap<String, bool> = HashMap::new();
    let mut pre_existing_deleted: HashSet<String> = HashSet::new();

    while off < tail.len() {
        if tail.len() - off < 16 {
            return false;
        }
        let word = |i: usize| u32::from_le_bytes(tail[off + i..off + i + 4].try_into().unwrap());
        let magic = word(0);
        let length = word(4) as usize;
        let meta_length = word(8) as usize;
        let expected_crc = word(12);
        if magic != SMS1_MAGIC
            || length > SMS1_MAX_FRAME_LEN
            || meta_length == 0
            || meta_length > length
            || length > tail.len() - off - 16
        {
            return false;
        }
        let payload = &tail[off + 16..off + 16 + length];
        if crc32fast::hash(payload) != expected_crc {
            return false;
        }
        let Ok(change) = serde_json::from_slice::<Sms1Change>(&payload[..meta_length]) else {
            return false;
        };
        match change {
            Sms1Change::Replace { path }
            | Sms1Change::Write { path }
            | Sms1Change::Resize { path } => {
                let norm = normalize_journal_path(&path);
                if !is_ignorable_journal_path(&norm) {
                    created_alive.insert(norm, true);
                }
            }
            Sms1Change::Delete { path } => {
                let norm = normalize_journal_path(&path);
                if !is_ignorable_journal_path(&norm) {
                    if let Some(alive) = created_alive.get_mut(&norm) {
                        *alive = false;
                    } else {
                        pre_existing_deleted.insert(norm);
                    }
                }
            }
            Sms1Change::Move { path, to } => {
                let src = normalize_journal_path(&path);
                let dst = normalize_journal_path(&to);
                if !is_ignorable_journal_path(&src) {
                    if let Some(alive) = created_alive.get_mut(&src) {
                        *alive = false;
                    } else {
                        pre_existing_deleted.insert(src);
                    }
                }
                if !is_ignorable_journal_path(&dst) {
                    created_alive.insert(dst, true);
                }
            }
            Sms1Change::Copy { to } => {
                let dst = normalize_journal_path(&to);
                if !is_ignorable_journal_path(&dst) {
                    created_alive.insert(dst, true);
                }
            }
        }
        off += 16 + length;
    }

    pre_existing_deleted.is_empty() && created_alive.values().all(|&alive| !alive)
}

/// Returns `true` if `save_journal.sms1` matches `(expected_len, expected_crc)` exactly,
/// OR both are tiny `options.iff`-only journals (`<= 16 KiB`), OR the append-only tail after
/// the exact prefix is either tiny (`<= max_tail_bytes`) or a net no-op (only `options.iff`
/// writes and/or temporary files created then deleted within the tail, e.g. cancelled CAS).
pub fn journal_is_compatible(
    save_dir: &Path,
    expected_len: u64,
    expected_crc: u32,
    max_tail_bytes: u64,
) -> bool {
    let p = save_dir.join("save_journal.sms1");
    let bytes = match fs::read(&p) {
        Ok(b) => b,
        Err(_) => return expected_len == 0 && expected_crc == 0,
    };
    let cur_len = bytes.len() as u64;
    if expected_len <= 16_384 && cur_len <= 16_384 {
        return true;
    }
    if cur_len < expected_len {
        return false;
    }
    let mut h = crc32fast::Hasher::new();
    h.update(&bytes[..expected_len as usize]);
    if h.finalize() != expected_crc {
        return false;
    }
    if cur_len - expected_len <= max_tail_bytes {
        return true;
    }
    sms1_tail_is_net_noop(&bytes[expected_len as usize..])
}

fn write_blob<W: Write>(w: &mut W, bytes: &[u8]) -> Result<()> {
    w.write_all(&(bytes.len() as u64).to_le_bytes())?;
    w.write_all(bytes)?;
    Ok(())
}

fn read_blob<R: Read>(r: &mut R) -> Result<Vec<u8>> {
    let mut len_buf = [0u8; 8];
    r.read_exact(&mut len_buf)?;
    let len = u64::from_le_bytes(len_buf) as usize;
    let mut out = vec![0u8; len];
    r.read_exact(&mut out)?;
    Ok(out)
}

#[inline]
fn is_zero_page(page: &[u8]) -> bool {
    let (prefix, aligned, suffix) = unsafe { page.align_to::<u64>() };
    prefix.iter().all(|&b| b == 0)
        && aligned.iter().all(|&w| w == 0)
        && suffix.iter().all(|&b| b == 0)
}

/// Atomically capture a warm-start snapshot to `path`.
#[allow(clippy::too_many_arguments)]
pub fn save_warm_snapshot(
    path: &Path,
    save_dir: &Path,
    lang: &str,
    gfx_signature: &str,
    entry: u32,
    func_count: u32,
    blocks_crc32: u32,
    mono_ms: f64,
    threads: Vec<ThreadSnapshot>,
    cursor: CursorSnapshot,
    shared_mem: &SharedGuestMemory,
    process: &Process<HostMemory>,
    kernel: &Kernel,
) -> Result<()> {
    let t0 = Instant::now();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp_path = path.with_extension("snap.tmp");
    let file = File::create(&tmp_path)
        .with_context(|| format!("create snapshot tmp {}", tmp_path.display()))?;
    let mut w = BufWriter::with_capacity(4 * 1024 * 1024, file);

    let (save_journal_len, save_journal_crc32) = save_journal_stamp(save_dir);
    let committed = shared_mem.committed_bytes();

    let header = SnapshotHeader {
        version: SNAP_VERSION,
        lang: lang.to_string(),
        gfx_signature: gfx_signature.to_string(),
        entry,
        func_count,
        blocks_crc32,
        save_journal_len,
        save_journal_crc32,
        committed_bytes: committed as u64,
        mono_ms,
        threads,
        cursor,
    };

    w.write_all(SNAP_MAGIC)?;
    // Keep SnapshotHeader uncompressed so version/lang/journal checks work cleanly across versions.
    write_blob(&mut w, &postcard::to_stdvec(&header)?)?;
    let proc_lz4 = lz4_flex::block::compress_prepend_size(&postcard::to_stdvec(&process.snapshot_ref())?);
    let kern_lz4 = lz4_flex::block::compress_prepend_size(&postcard::to_stdvec(&kernel.snapshot_ref())?);
    write_blob(&mut w, &proc_lz4)?;
    write_blob(&mut w, &kern_lz4)?;

    // Collect non-zero 4 KiB page runs split into <= 2 MiB chunks for balanced multi-core LZ4.
    let mem_slice = unsafe { std::slice::from_raw_parts(shared_mem.as_ptr(), committed) };
    let mut chunks: Vec<(usize, usize)> = Vec::new();
    let mut offset = 0usize;
    while offset < committed {
        let end_page = (offset + PAGE_SIZE).min(committed);
        if is_zero_page(&mem_slice[offset..end_page]) {
            offset = end_page;
            continue;
        }
        let run_start = offset;
        let mut run_end = end_page;
        while run_end < committed && (run_end - run_start) < MAX_CHUNK_BYTES {
            let next_end = (run_end + PAGE_SIZE).min(committed);
            if is_zero_page(&mem_slice[run_end..next_end]) {
                break;
            }
            run_end = next_end;
        }
        chunks.push((run_start, run_end - run_start));
        offset = run_end;
    }

    let workers = snap_worker_count();
    let mut non_zero_bytes = 0usize;
    let mut chunk_count = 0usize;

    for batch in chunks.chunks(workers) {
        let compressed: Vec<(usize, usize, Vec<u8>)> = if batch.len() == 1 {
            let (start, len) = batch[0];
            vec![(start, len, lz4_flex::block::compress(&mem_slice[start..start + len]))]
        } else {
            std::thread::scope(|s| {
                let handles: Vec<_> = batch
                    .iter()
                    .map(|&(start, len)| {
                        s.spawn(move || {
                            let comp = lz4_flex::block::compress(&mem_slice[start..start + len]);
                            (start, len, comp)
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            })
        };
        for (start, raw_len, comp) in compressed {
            w.write_all(&(start as u32).to_le_bytes())?;
            w.write_all(&(raw_len as u32).to_le_bytes())?;
            w.write_all(&(comp.len() as u32).to_le_bytes())?;
            w.write_all(&comp)?;
            non_zero_bytes += raw_len;
            chunk_count += 1;
        }
    }
    // Sentinel `(0, 0, 0)` terminates compressed RAM chunks.
    w.write_all(&0u32.to_le_bytes())?;
    w.write_all(&0u32.to_le_bytes())?;
    w.write_all(&0u32.to_le_bytes())?;
    w.flush()?;
    drop(w);

    fs::rename(&tmp_path, path)
        .with_context(|| format!("rename {} -> {}", tmp_path.display(), path.display()))?;

    let total_file_bytes = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    println!(
        "[snapshot] SAVED {} ({:.2} MiB LZ4 from {:.2} MiB RAM across {} chunks, {} threads, committed={:.1} MiB) in {:.2?}",
        path.display(),
        total_file_bytes as f64 / 1_048_576.0,
        non_zero_bytes as f64 / 1_048_576.0,
        chunk_count,
        workers,
        committed as f64 / 1_048_576.0,
        t0.elapsed()
    );
    Ok(())
}

/// Attempt to load and validate a warm-start snapshot. Returns `Ok(None)` if absent or stale.
#[allow(clippy::too_many_arguments)]
pub fn try_load_warm_snapshot(
    path: &Path,
    save_dir: &Path,
    lang: &str,
    gfx_signature: &str,
    entry: u32,
    func_count: u32,
    blocks_crc32: u32,
    shared_mem: &SharedGuestMemory,
    process: &mut Process<HostMemory>,
    kernel: &mut Kernel,
) -> Result<Option<LoadedSnapshot>> {
    if !path.is_file() {
        return Ok(None);
    }
    let t0 = Instant::now();
    let file = File::open(path).with_context(|| format!("open snapshot {}", path.display()))?;
    let mut r = BufReader::with_capacity(4 * 1024 * 1024, file);

    let mut magic = [0u8; 12];
    if r.read_exact(&mut magic).is_err() || &magic != SNAP_MAGIC {
        println!("[snapshot] ignoring {} (magic mismatch)", path.display());
        return Ok(None);
    }
    let header_bytes = read_blob(&mut r)?;
    let header: SnapshotHeader = match postcard::from_bytes(&header_bytes) {
        Ok(h) => h,
        Err(e) => {
            println!("[snapshot] ignoring {} (header decode: {e})", path.display());
            return Ok(None);
        }
    };

    let (cur_jlen, cur_jcrc) = save_journal_stamp(save_dir);
    let journal_compatible =
        journal_is_compatible(save_dir, header.save_journal_len, header.save_journal_crc32, 8_192);
    if header.version != SNAP_VERSION
        || header.lang != lang
        || header.entry != entry
        || header.func_count != func_count
        || header.blocks_crc32 != blocks_crc32
        || !journal_compatible
    {
        println!(
            "[snapshot] stale snapshot {} (ver={}/{}, blocks={:#x}/{:#x}, lang={}/{}, journal={}B:{:#x}/{}B:{:#x}) — falling back to cold boot",
            path.display(),
            header.version,
            SNAP_VERSION,
            header.blocks_crc32,
            blocks_crc32,
            header.lang,
            lang,
            header.save_journal_len,
            header.save_journal_crc32,
            cur_jlen,
            cur_jcrc
        );
        return Ok(None);
    }

    let proc_lz4 = read_blob(&mut r)?;
    let proc_bytes = lz4_flex::block::decompress_size_prepended(&proc_lz4)
        .map_err(|e| anyhow::anyhow!("decompress ProcessSnapshot: {e}"))?;
    let proc_snap: ProcessSnapshot = postcard::from_bytes(&proc_bytes)
        .context("deserialize ProcessSnapshot")?;

    let kern_lz4 = read_blob(&mut r)?;
    let kern_bytes = lz4_flex::block::decompress_size_prepended(&kern_lz4)
        .map_err(|e| anyhow::anyhow!("decompress KernelSnapshot: {e}"))?;
    let kern_snap: KernelSnapshot = postcard::from_bytes(&kern_bytes)
        .context("deserialize KernelSnapshot")?;

    // Commit guest RAM and decompress LZ4 chunks in parallel directly into SharedGuestMemory.
    let committed = header.committed_bytes as usize;
    shared_mem
        .ensure_bytes(committed as u64)
        .map_err(|e| anyhow::anyhow!("ensure_bytes({committed}): {e}"))?;
    let mem_slice = unsafe { std::slice::from_raw_parts_mut(shared_mem.as_ptr(), committed) };

    let workers = snap_worker_count();
    let mut restored_bytes = 0usize;
    let mut prev_end = 0usize;
    let mut eof_sentinel = false;

    while !eof_sentinel {
        let mut batch: Vec<(usize, usize, Vec<u8>)> = Vec::with_capacity(workers);
        for _ in 0..workers {
            let mut hdr = [0u8; 12];
            r.read_exact(&mut hdr)?;
            let off = u32::from_le_bytes(hdr[0..4].try_into().unwrap()) as usize;
            let raw_len = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as usize;
            let comp_len = u32::from_le_bytes(hdr[8..12].try_into().unwrap()) as usize;
            if off == 0 && raw_len == 0 && comp_len == 0 {
                eof_sentinel = true;
                break;
            }
            if raw_len == 0
                || off < prev_end
                || off.saturating_add(raw_len) > committed
                || comp_len > MAX_CHUNK_BYTES * 2
            {
                anyhow::bail!(
                    "snapshot RAM chunk invalid/out-of-order: off={off} raw={raw_len} comp={comp_len} prev_end={prev_end} committed={committed}"
                );
            }
            let mut comp = vec![0u8; comp_len];
            r.read_exact(&mut comp)?;
            prev_end = off + raw_len;
            restored_bytes += raw_len;
            batch.push((off, raw_len, comp));
        }

        if batch.is_empty() {
            break;
        }
        if batch.len() == 1 {
            let (off, raw_len, comp) = &batch[0];
            let got = lz4_flex::block::decompress_into(comp, &mut mem_slice[*off..*off + *raw_len])
                .map_err(|e| anyhow::anyhow!("lz4 decompress chunk at {off:#x}: {e}"))?;
            if got != *raw_len {
                anyhow::bail!(
                    "lz4 chunk size mismatch at {off:#x}: expected {raw_len}, got {got}"
                );
            }
        } else {
            let mut cursor_slice: &mut [u8] = mem_slice;
            let mut cursor_pos = 0usize;
            let mut jobs: Vec<(usize, Vec<u8>, &mut [u8])> = Vec::with_capacity(batch.len());
            for (off, raw_len, comp) in batch {
                let skip = off - cursor_pos;
                let (_, rest) = cursor_slice.split_at_mut(skip);
                let (dst, tail) = rest.split_at_mut(raw_len);
                cursor_slice = tail;
                cursor_pos = off + raw_len;
                jobs.push((off, comp, dst));
            }
            std::thread::scope(|s| -> Result<()> {
                let handles: Vec<_> = jobs
                    .into_iter()
                    .map(|(off, comp, dst)| {
                        s.spawn(move || -> Result<()> {
                            let expected = dst.len();
                            let got = lz4_flex::block::decompress_into(&comp, dst).map_err(|e| {
                                anyhow::anyhow!("lz4 decompress chunk at {off:#x}: {e}")
                            })?;
                            if got != expected {
                                anyhow::bail!(
                                    "lz4 chunk size mismatch at {off:#x}: expected {expected}, got {got}"
                                );
                            }
                            Ok(())
                        })
                    })
                    .collect();
                for h in handles {
                    h.join().unwrap()?;
                }
                Ok(())
            })?;
        }
    }

    // Clear volatile host-reserved pages (`$idxOf` cache + `HOST_FLAGS_ADDR`) so restored
    // sessions never inherit stale pan-LOD/cull/counter state across runs.
    let cache_start = IDX_CACHE_ADDR as usize;
    let cache_end = cache_start + IDX_CACHE_SIZE as usize;
    if cache_end <= committed {
        mem_slice[cache_start..cache_end].fill(0);
    }
    let flags_start = HOST_FLAGS_ADDR as usize;
    let flags_end = flags_start + HOST_FLAGS_SIZE as usize;
    if flags_end <= committed {
        mem_slice[flags_start..flags_end].fill(0);
    }

    process.restore_snapshot(proc_snap);
    kernel
        .restore_snapshot(kern_snap)
        .map_err(|e| anyhow::anyhow!("kernel.restore_snapshot: {e}"))?;

    println!(
        "[snapshot] RESTORED {} ({:.2} MiB RAM via {} LZ4 threads, {} threads, mono={:.1}ms) in {:.2?}",
        path.display(),
        restored_bytes as f64 / 1_048_576.0,
        workers,
        header.threads.len(),
        header.mono_ms,
        t0.elapsed()
    );

    Ok(Some(LoadedSnapshot {
        mono_ms: header.mono_ms,
        threads: header.threads,
        cursor: header.cursor,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linker::{ADDRESS_LIMIT, ALLOCATION_START};
    use std::sync::Arc;

    #[test]
    fn snapshot_validates_blocks_crc_and_clears_idx_cache_on_restore() {
        let dir = std::env::temp_dir().join(format!(
            "sims1_snap_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let snap_path = dir.join("test.snap");

        let shared_mem = SharedGuestMemory::new(32 * 1024 * 1024).unwrap();
        shared_mem.ensure_bytes(16 * 1024 * 1024).unwrap();
        // Dirty regular guest memory, volatile L1D idx cache, and shared host flags page.
        shared_mem.write_u32(0x0040_1000, 0xdead_beef).unwrap();
        shared_mem.write_u32(IDX_CACHE_ADDR, 0x0040_1000).unwrap();
        shared_mem.write_u32(IDX_CACHE_ADDR + 4, 42).unwrap();
        shared_mem.write_u32(HOST_FLAGS_ADDR, 1).unwrap();
        shared_mem.write_u32(HOST_FLAGS_ADDR + 4, 1).unwrap();
        shared_mem.write_u32(HOST_FLAGS_ADDR + 8, 99).unwrap();

        let mut process = Process::new(
            HostMemory::new(Arc::clone(&shared_mem)),
            ALLOCATION_START,
            ADDRESS_LIMIT,
        )
        .unwrap();
        process.adopt(IDX_CACHE_ADDR, IDX_CACHE_SIZE, true).unwrap();
        process.adopt(HOST_FLAGS_ADDR, HOST_FLAGS_SIZE, true).unwrap();
        let mut kernel = Kernel::default();
        let cursor = CursorSnapshot {
            path_handles: Vec::new(),
            next_handle: 1,
            active_handle: 0,
            visible: true,
            ever_set: false,
        };

        save_warm_snapshot(
            &snap_path,
            &dir,
            "USEnglish",
            "0,0,0,med,low,0",
            0x0063_8274,
            25530,
            0x1234_abcd,
            100.0,
            Vec::new(),
            cursor,
            &shared_mem,
            &process,
            &kernel,
        )
        .unwrap();

        // 1. Mismatched blocks_crc32 cleanly invalidates snapshot -> Ok(None).
        let stale = try_load_warm_snapshot(
            &snap_path,
            &dir,
            "USEnglish",
            "0,0,0,med,low,0",
            0x0063_8274,
            25530,
            0xdead_0000,
            &shared_mem,
            &mut process,
            &mut kernel,
        )
        .unwrap();
        assert!(stale.is_none());

        // 1b. Mismatched gfx_signature does NOT invalidate warmboot.snap (host patches RAM on restore).
        let mem_gfx = SharedGuestMemory::new(32 * 1024 * 1024).unwrap();
        mem_gfx.ensure_bytes(16 * 1024 * 1024).unwrap();
        let mut proc_gfx = Process::new(
            HostMemory::new(Arc::clone(&mem_gfx)),
            ALLOCATION_START,
            ADDRESS_LIMIT,
        )
        .unwrap();
        let mut kern_gfx = Kernel::default();
        let restored_with_diff_gfx = try_load_warm_snapshot(
            &snap_path,
            &dir,
            "USEnglish",
            "1,0,0,med,low,0",
            0x0063_8274,
            25530,
            0x1234_abcd,
            &mem_gfx,
            &mut proc_gfx,
            &mut kern_gfx,
        )
        .unwrap();
        assert!(restored_with_diff_gfx.is_some());

        // 2. Matching blocks_crc32 restores normal RAM AND zeroes IDX_CACHE_ADDR!
        let mem2 = SharedGuestMemory::new(32 * 1024 * 1024).unwrap();
        mem2.ensure_bytes(16 * 1024 * 1024).unwrap();
        let mut proc2 = Process::new(
            HostMemory::new(Arc::clone(&mem2)),
            ALLOCATION_START,
            ADDRESS_LIMIT,
        )
        .unwrap();
        let mut kern2 = Kernel::default();
        let loaded = try_load_warm_snapshot(
            &snap_path,
            &dir,
            "USEnglish",
            "0,0,0,med,low,0",
            0x0063_8274,
            25530,
            0x1234_abcd,
            &mem2,
            &mut proc2,
            &mut kern2,
        )
        .unwrap();
        assert!(loaded.is_some());
        assert_eq!(mem2.read_u32(0x0040_1000).unwrap(), 0xdead_beef);
        assert_eq!(mem2.read_u32(IDX_CACHE_ADDR).unwrap(), 0);
        assert_eq!(mem2.read_u32(IDX_CACHE_ADDR + 4).unwrap(), 0);
        assert_eq!(mem2.read_u32(HOST_FLAGS_ADDR).unwrap(), 0);
        assert_eq!(mem2.read_u32(HOST_FLAGS_ADDR + 4).unwrap(), 0);
        assert_eq!(mem2.read_u32(HOST_FLAGS_ADDR + 8).unwrap(), 0);

        let _ = fs::remove_dir_all(&dir);
    }

    fn make_sms1_frame(meta_json: &str, data: &[u8]) -> Vec<u8> {
        let meta = meta_json.as_bytes();
        let mut payload = Vec::with_capacity(meta.len() + data.len());
        payload.extend_from_slice(meta);
        payload.extend_from_slice(data);
        let crc = crc32fast::hash(&payload);
        let mut out = Vec::with_capacity(16 + payload.len());
        out.extend_from_slice(&SMS1_MAGIC.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(meta.len() as u32).to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&payload);
        out
    }

    #[test]
    fn lz4_multicore_roundtrip_bit_exact() {
        let dir = std::env::temp_dir().join(format!(
            "sims1_snap_lz4_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let snap_path = dir.join("lz4.snap");

        // Allocate 24 MiB and fill a 6.5 MiB contiguous region (> 3x MAX_CHUNK_BYTES)
        // above the volatile IDX_CACHE/HOST_FLAGS pages (0x00a2_0000..0x00a2_5000),
        // plus a separate scattered run, leaving zero gaps between them.
        let shared_mem = SharedGuestMemory::new(32 * 1024 * 1024).unwrap();
        let committed = 24 * 1024 * 1024usize;
        shared_mem.ensure_bytes(committed as u64).unwrap();
        let raw = unsafe { std::slice::from_raw_parts_mut(shared_mem.as_ptr(), committed) };
        let run1_start = 0x00c0_0000usize;
        let run1_len = 6 * 1024 * 1024 + 512 * 1024;
        for (i, b) in raw[run1_start..run1_start + run1_len].iter_mut().enumerate() {
            // Mix compressible patterns and pseudo-random bytes across chunk boundaries.
            *b = if (i & 0x1ff) < 0x180 {
                ((i >> 9) & 0xff) as u8
            } else {
                ((i.wrapping_mul(1103515245).wrapping_add(12345)) >> 16) as u8
            };
        }
        let run2_start = 0x0150_0000usize;
        let run2_len = 128 * 1024;
        for (i, b) in raw[run2_start..run2_start + run2_len].iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(37).wrapping_add(11);
        }
        let expected_run1 = raw[run1_start..run1_start + run1_len].to_vec();
        let expected_run2 = raw[run2_start..run2_start + run2_len].to_vec();

        let process = Process::new(
            HostMemory::new(Arc::clone(&shared_mem)),
            ALLOCATION_START,
            ADDRESS_LIMIT,
        )
        .unwrap();
        let kernel = Kernel::default();
        let cursor = CursorSnapshot {
            path_handles: Vec::new(),
            next_handle: 1,
            active_handle: 0,
            visible: true,
            ever_set: false,
        };

        save_warm_snapshot(
            &snap_path,
            &dir,
            "Thai",
            "0,0,0,med,low,0",
            0x0063_8274,
            25530,
            0xabcd_1234,
            250.5,
            Vec::new(),
            cursor,
            &shared_mem,
            &process,
            &kernel,
        )
        .unwrap();

        // File must be significantly smaller than 6.6 MiB raw due to LZ4 compression.
        let file_len = fs::metadata(&snap_path).unwrap().len() as usize;
        assert!(
            file_len < run1_len / 2,
            "expected LZ4 compression, got {file_len} bytes for {} raw",
            run1_len + run2_len
        );

        let mem2 = SharedGuestMemory::new(32 * 1024 * 1024).unwrap();
        let mut proc2 = Process::new(
            HostMemory::new(Arc::clone(&mem2)),
            ALLOCATION_START,
            ADDRESS_LIMIT,
        )
        .unwrap();
        let mut kern2 = Kernel::default();
        let loaded = try_load_warm_snapshot(
            &snap_path,
            &dir,
            "Thai",
            "0,0,0,med,low,0",
            0x0063_8274,
            25530,
            0xabcd_1234,
            &mem2,
            &mut proc2,
            &mut kern2,
        )
        .unwrap();
        assert!(loaded.is_some());

        let restored = unsafe { std::slice::from_raw_parts(mem2.as_ptr(), committed) };
        if let Some((idx, (&got, &exp))) = restored[run1_start..run1_start + run1_len]
            .iter()
            .zip(expected_run1.iter())
            .enumerate()
            .find(|(_, (a, b))| a != b)
        {
            panic!(
                "run1 mismatch at offset +{idx:#x} (VA {:#x}): got {got:#x}, expected {exp:#x}",
                run1_start + idx
            );
        }
        if let Some((idx, (&got, &exp))) = restored[run2_start..run2_start + run2_len]
            .iter()
            .zip(expected_run2.iter())
            .enumerate()
            .find(|(_, (a, b))| a != b)
        {
            panic!(
                "run2 mismatch at offset +{idx:#x} (VA {:#x}): got {got:#x}, expected {exp:#x}",
                run2_start + idx
            );
        }
        // Zero gap between runs stays strictly zero.
        assert!(restored[run1_start + run1_len..run2_start].iter().all(|&b| b == 0));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn journal_tail_create_then_delete_is_compatible() {
        let dir = std::env::temp_dir().join(format!(
            "sims1_journal_cas_cancel_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let jp = dir.join("save_journal.sms1");

        // Existing saved prefix (> 16 KiB so we exercise prefix + tail logic).
        let prefix = make_sms1_frame(
            r#"{"kind":"replace","path":"UserData/Neighborhood.iff"}"#,
            &vec![0x11u8; 24_000],
        );
        fs::write(&jp, &prefix).unwrap();
        let (exp_len, exp_crc) = save_journal_stamp(&dir);

        // Simulate entering Create-A-Family (creates 40 KiB temp Sim + options.iff) then Cancel (deletes temp Sim).
        let mut full = prefix.clone();
        full.extend_from_slice(&make_sms1_frame(
            r#"{"kind":"replace","path":"UserData\\Characters\\User00099.iff"}"#,
            &vec![0x22u8; 40_000],
        ));
        full.extend_from_slice(&make_sms1_frame(
            r#"{"kind":"write","path":"UserData/Options.iff","offset":0,"size":1024}"#,
            &vec![0x33u8; 1024],
        ));
        full.extend_from_slice(&make_sms1_frame(
            r#"{"kind":"delete","path":"userdata/characters/user00099.iff"}"#,
            &[],
        ));
        fs::write(&jp, &full).unwrap();

        assert!(journal_is_compatible(&dir, exp_len, exp_crc, 8_192));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn journal_tail_real_save_and_preexisting_delete_are_not_compatible() {
        let dir = std::env::temp_dir().join(format!(
            "sims1_journal_real_save_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let jp = dir.join("save_journal.sms1");

        let prefix = make_sms1_frame(
            r#"{"kind":"replace","path":"UserData/Neighborhood.iff"}"#,
            &vec![0x11u8; 24_000],
        );
        fs::write(&jp, &prefix).unwrap();
        let (exp_len, exp_crc) = save_journal_stamp(&dir);

        // Case A: Real house save (> 8 KiB) without deletion -> NOT compatible.
        let mut with_save = prefix.clone();
        with_save.extend_from_slice(&make_sms1_frame(
            r#"{"kind":"replace","path":"UserData/Houses/House01.iff"}"#,
            &vec![0x44u8; 32_000],
        ));
        fs::write(&jp, &with_save).unwrap();
        assert!(!journal_is_compatible(&dir, exp_len, exp_crc, 8_192));

        // Case B: Deleting a pre-existing Sim file (+ options.iff > 8 KiB) -> NOT compatible.
        let mut with_del = prefix.clone();
        with_del.extend_from_slice(&make_sms1_frame(
            r#"{"kind":"replace","path":"UserData/Options.iff"}"#,
            &vec![0x55u8; 12_000],
        ));
        with_del.extend_from_slice(&make_sms1_frame(
            r#"{"kind":"delete","path":"UserData/Characters/User00001.iff"}"#,
            &[],
        ));
        fs::write(&jp, &with_del).unwrap();
        assert!(!journal_is_compatible(&dir, exp_len, exp_crc, 8_192));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn journal_tail_options_iff_only_is_compatible() {
        let dir = std::env::temp_dir().join(format!(
            "sims1_journal_options_only_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let jp = dir.join("save_journal.sms1");

        let prefix = make_sms1_frame(
            r#"{"kind":"replace","path":"UserData/Neighborhood.iff"}"#,
            &vec![0x11u8; 24_000],
        );
        fs::write(&jp, &prefix).unwrap();
        let (exp_len, exp_crc) = save_journal_stamp(&dir);

        // Repeated options.iff writes exceeding 8 KiB -> still compatible.
        let mut full = prefix.clone();
        for _ in 0..4 {
            full.extend_from_slice(&make_sms1_frame(
                r#"{"kind":"replace","path":"UserData/options.iff"}"#,
                &vec![0x77u8; 4_000],
            ));
        }
        fs::write(&jp, &full).unwrap();

        assert!(journal_is_compatible(&dir, exp_len, exp_crc, 8_192));
        let _ = fs::remove_dir_all(&dir);
    }
}
