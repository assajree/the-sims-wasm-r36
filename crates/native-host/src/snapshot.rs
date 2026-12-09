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
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::time::Instant;

const SNAP_MAGIC: &[u8; 12] = b"SIMS1SNAP01\0";
const SNAP_VERSION: u32 = 5;
const PAGE_SIZE: usize = 4096;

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

/// Returns `true` if `save_journal.sms1` matches `(expected_len, expected_crc)` exactly,
/// OR both are tiny `options.iff`-only journals (`<= 16 KiB`), OR the journal only has a
/// tiny append-only `options.iff` exit tail (`<= max_tail_bytes`) after the exact prefix.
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
    if cur_len < expected_len || cur_len - expected_len > max_tail_bytes {
        return false;
    }
    let mut h = crc32fast::Hasher::new();
    h.update(&bytes[..expected_len as usize]);
    h.finalize() == expected_crc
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
    write_blob(&mut w, &postcard::to_stdvec(&header)?)?;
    write_blob(&mut w, &postcard::to_stdvec(&process.snapshot_ref())?)?;
    write_blob(&mut w, &postcard::to_stdvec(&kernel.snapshot_ref())?)?;

    // Stream coalesced non-zero 4 KiB page runs directly from SharedGuestMemory.
    let mem_slice = unsafe { std::slice::from_raw_parts(shared_mem.as_ptr(), committed) };
    let mut offset = 0usize;
    let mut non_zero_bytes = 0usize;
    let mut run_count = 0usize;

    while offset < committed {
        let end_page = (offset + PAGE_SIZE).min(committed);
        if is_zero_page(&mem_slice[offset..end_page]) {
            offset = end_page;
            continue;
        }
        let run_start = offset;
        let mut run_end = end_page;
        while run_end < committed {
            let next_end = (run_end + PAGE_SIZE).min(committed);
            if is_zero_page(&mem_slice[run_end..next_end]) {
                break;
            }
            run_end = next_end;
        }
        let run_len = run_end - run_start;
        w.write_all(&(run_start as u32).to_le_bytes())?;
        w.write_all(&(run_len as u32).to_le_bytes())?;
        w.write_all(&mem_slice[run_start..run_end])?;
        non_zero_bytes += run_len;
        run_count += 1;
        offset = run_end;
    }
    // Sentinel `(0, 0)` terminates memory runs.
    w.write_all(&0u32.to_le_bytes())?;
    w.write_all(&0u32.to_le_bytes())?;
    w.flush()?;
    drop(w);

    fs::rename(&tmp_path, path)
        .with_context(|| format!("rename {} -> {}", tmp_path.display(), path.display()))?;

    let total_file_bytes = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    println!(
        "[snapshot] SAVED {} ({:.2} MiB total, {:.2} MiB RAM across {} runs, committed={:.1} MiB) in {:.2?}",
        path.display(),
        total_file_bytes as f64 / 1_048_576.0,
        non_zero_bytes as f64 / 1_048_576.0,
        run_count,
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

    let proc_bytes = read_blob(&mut r)?;
    let proc_snap: ProcessSnapshot = postcard::from_bytes(&proc_bytes)
        .context("deserialize ProcessSnapshot")?;

    let kern_bytes = read_blob(&mut r)?;
    let kern_snap: KernelSnapshot = postcard::from_bytes(&kern_bytes)
        .context("deserialize KernelSnapshot")?;

    // Commit guest RAM and read sparse non-zero page runs directly into SharedGuestMemory.
    let committed = header.committed_bytes as usize;
    shared_mem
        .ensure_bytes(committed as u64)
        .map_err(|e| anyhow::anyhow!("ensure_bytes({committed}): {e}"))?;
    let mem_slice = unsafe { std::slice::from_raw_parts_mut(shared_mem.as_ptr(), committed) };

    let mut restored_bytes = 0usize;
    loop {
        let mut hdr = [0u8; 8];
        r.read_exact(&mut hdr)?;
        let off = u32::from_le_bytes(hdr[0..4].try_into().unwrap()) as usize;
        let len = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as usize;
        if off == 0 && len == 0 {
            break;
        }
        if off + len > committed {
            anyhow::bail!("snapshot RAM run out of bounds: {off}+{len} > {committed}");
        }
        r.read_exact(&mut mem_slice[off..off + len])?;
        restored_bytes += len;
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
        "[snapshot] RESTORED {} ({:.2} MiB RAM, {} threads, mono={:.1}ms) in {:.2?}",
        path.display(),
        restored_bytes as f64 / 1_048_576.0,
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
            0x0063_8274,
            25530,
            0xdead_0000,
            &shared_mem,
            &mut process,
            &mut kernel,
        )
        .unwrap();
        assert!(stale.is_none());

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
}
