//! Lazy POSIX virtual filesystem + isolated save overlay + 1080p widescreen override filter.
//!
//! Invariants:
//! 1. Read-only access to `game_dir` (`/mnt/d/Game/The Sims`); zero writes ever touch source assets.
//! 2. Ignore loose widescreen (>1024x768) BMP/TGA overrides and `.bak` files inside `UIGraphics/`
//!    so the original `800x600` assets inside `UIGraphics/UIGraphics.far` win.
//! 3. Serve file reads lazily via `FileExt::read_exact_at` behind a bounded LRU FD pool (<= 64 FDs).
//! 4. Persist all runtime file mutations (`save_journal.sms1`) and registry edits (`registry.json`)
//!    exclusively inside `--save-dir`.

use anyhow::{Context, Result};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use sims_runtime::kernel::Kernel;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;

const FD_POOL_CAPACITY: usize = 64;
const JOURNAL_COMPACT_THRESHOLD: usize = 8 * 1024 * 1024;

#[derive(Default, Debug)]
pub struct IndexStats {
    pub files_registered: usize,
    pub total_bytes: u64,
    pub widescreen_skipped: Vec<String>,
    pub splash_cropped: Vec<String>,
}

struct FdEntry {
    path: PathBuf,
    file: File,
}

/// Bounded LRU pool of open read-only file descriptors to stay far below `ulimit -n`.
struct FdPool {
    entries: VecDeque<FdEntry>,
    capacity: usize,
}

impl FdPool {
    fn new(capacity: usize) -> Self {
        Self {
            entries: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    fn read_exact_at(&mut self, path: &Path, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
        if let Some(pos) = self.entries.iter().position(|e| e.path == path) {
            let entry = self.entries.remove(pos).unwrap();
            let res = entry.file.read_exact_at(buf, offset);
            self.entries.push_back(entry);
            return res;
        }
        let file = File::open(path)?;
        let res = file.read_exact_at(buf, offset);
        if self.entries.len() >= self.capacity {
            self.entries.pop_front();
        }
        self.entries.push_back(FdEntry {
            path: path.to_path_buf(),
            file,
        });
        res
    }
}

/// Recursively index `game_dir` and register lazy POSIX readers into `kernel`.
pub fn mount_game_dir(kernel: &mut Kernel, game_dir: &Path) -> Result<IndexStats> {
    if !game_dir.is_dir() {
        anyhow::bail!("game_dir is not a directory: {}", game_dir.display());
    }

    let pool = Rc::new(RefCell::new(FdPool::new(FD_POOL_CAPACITY)));
    let mut stats = IndexStats::default();
    let mut stack = vec![(game_dir.to_path_buf(), String::new())];

    while let Some((dir_path, rel_prefix)) = stack.pop() {
        let mut entries: Vec<_> = fs::read_dir(&dir_path)
            .with_context(|| format!("read_dir {}", dir_path.display()))?
            .collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(|e| e.file_name());

        for entry in entries {
            let file_name = entry.file_name();
            let Some(name_str) = file_name.to_str() else {
                continue;
            };
            let full_path = entry.path();
            let ft = entry.file_type()?;
            let rel = if rel_prefix.is_empty() {
                name_str.to_string()
            } else {
                format!("{rel_prefix}/{name_str}")
            };

            if ft.is_dir() {
                stack.push((full_path, rel));
                continue;
            }
            if !ft.is_file() {
                continue;
            }

            // Preserve custom Makin' Magic / Thai splash screens (`UIGraphics/Other/setup*.bmp`)
            // that were padded to 1920x1080 by Sims1WidescreenPatcher by lossless center-cropping
            // back to their native 800x600 artwork.
            if let Some(cropped) = try_crop_widescreen_splash(&rel, &full_path) {
                let len = cropped.len() as u64;
                kernel
                    .add_file(&rel, &cropped)
                    .map_err(|e| anyhow::anyhow!("add_file({rel}): {e}"))?;
                stats.files_registered += 1;
                stats.total_bytes += len;
                stats.splash_cropped.push(rel);
                continue;
            }

            if should_skip_widescreen_override(&rel, &full_path) {
                stats.widescreen_skipped.push(rel);
                continue;
            }

            let size = entry.metadata()?.len();
            if size > u64::from(u32::MAX) {
                continue;
            }

            let pool_ref = Rc::clone(&pool);
            let path_owned = full_path.clone();
            let reader = Rc::new(move |offset: u64, length: usize| {
                let mut buf = vec![0u8; length];
                pool_ref
                    .borrow_mut()
                    .read_exact_at(&path_owned, offset, &mut buf)
                    .map_err(|e| {
                        sims_runtime::Error::Host(format!(
                            "read {} @ {offset}+{length}: {e}",
                            path_owned.display()
                        ))
                    })?;
                Ok(buf)
            });

            kernel
                .add_file_reader(&rel, size, reader)
                .map_err(|e| anyhow::anyhow!("add_file_reader({rel}): {e}"))?;
            stats.files_registered += 1;
            stats.total_bytes += size;
        }
    }

    Ok(stats)
}

/// Detect and ignore loose widescreen (>1024x768) BMP/TGA overrides and `.bak` files
/// generated by `Sims1WidescreenPatcher` inside `UIGraphics/`.
fn should_skip_widescreen_override(rel_path: &str, full_path: &Path) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    if !lower.starts_with("uigraphics/") {
        return false;
    }
    if lower.ends_with(".bak") {
        return true;
    }
    if lower.ends_with(".bmp") {
        if let Ok((w, h)) = read_bmp_dimensions(full_path) {
            if w > 1024 || h > 768 {
                return true;
            }
        }
    } else if lower.ends_with(".tga") {
        if let Ok((w, h)) = read_tga_dimensions(full_path) {
            if w > 1024 || h > 768 {
                return true;
            }
        }
    }
    false
}

fn read_bmp_dimensions(path: &Path) -> std::io::Result<(u32, u32)> {
    let mut f = File::open(path)?;
    let mut hdr = [0u8; 26];
    f.read_exact(&mut hdr)?;
    if &hdr[0..2] != b"BM" {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "not a BMP",
        ));
    }
    let w = i32::from_le_bytes(hdr[18..22].try_into().unwrap()).unsigned_abs();
    let h = i32::from_le_bytes(hdr[22..26].try_into().unwrap()).unsigned_abs();
    Ok((w, h))
}

fn read_tga_dimensions(path: &Path) -> std::io::Result<(u32, u32)> {
    let mut f = File::open(path)?;
    let mut hdr = [0u8; 18];
    f.read_exact(&mut hdr)?;
    let w = u16::from_le_bytes(hdr[12..14].try_into().unwrap()) as u32;
    let h = u16::from_le_bytes(hdr[14..16].try_into().unwrap()) as u32;
    Ok((w, h))
}

/// If `rel_path` is a widescreen-padded `UIGraphics/Other/setup*.bmp` (`> 800x600`),
/// decode it (supporting `BI_RGB` 8/24bpp and `BI_RLE8` 8bpp) and center-crop the
/// native `800x600` splash artwork losslessly into a standard uncompressed BMP.
fn try_crop_widescreen_splash(rel_path: &str, full_path: &Path) -> Option<Vec<u8>> {
    let lower = rel_path.to_ascii_lowercase();
    if !lower.starts_with("uigraphics/other/setup") || !lower.ends_with(".bmp") {
        return None;
    }
    let data = fs::read(full_path).ok()?;
    if data.len() < 54 || &data[0..2] != b"BM" {
        return None;
    }

    let bf_off = u32::from_le_bytes(data[10..14].try_into().ok()?) as usize;
    let bi_size = u32::from_le_bytes(data[14..18].try_into().ok()?) as usize;
    let raw_w = i32::from_le_bytes(data[18..22].try_into().ok()?);
    let raw_h = i32::from_le_bytes(data[22..26].try_into().ok()?);
    let bpp = u16::from_le_bytes(data[28..30].try_into().ok()?);
    let comp = u32::from_le_bytes(data[30..34].try_into().ok()?);

    let w = raw_w.unsigned_abs() as usize;
    let h = raw_h.unsigned_abs() as usize;
    let top_down = raw_h < 0;

    const TARGET_W: usize = 800;
    const TARGET_H: usize = 600;
    if w <= TARGET_W || h <= TARGET_H || bf_off > data.len() || 14 + bi_size > bf_off {
        return None;
    }

    let crop_x = (w - TARGET_W) / 2;
    let crop_y = (h - TARGET_H) / 2;
    let pixel_src = &data[bf_off..];

    match (bpp, comp) {
        (8, 0) | (8, 1) => {
            let palette = &data[14 + bi_size..bf_off];
            let mut decoded = vec![0u8; w.checked_mul(h)?];
            if comp == 0 {
                let stride = (w + 3) & !3;
                for y in 0..h {
                    let src_off = y.checked_mul(stride)?;
                    if src_off + w > pixel_src.len() {
                        return None;
                    }
                    decoded[y * w..y * w + w].copy_from_slice(&pixel_src[src_off..src_off + w]);
                }
            } else {
                decode_bmp_rle8(pixel_src, w, h, &mut decoded);
            }

            let out_img_size = TARGET_W * TARGET_H;
            let out_off = 54 + palette.len();
            let mut out = Vec::with_capacity(out_off + out_img_size);
            write_bmp_headers(
                &mut out,
                TARGET_W as u32,
                TARGET_H as u32,
                8,
                (palette.len() / 4) as u32,
                out_off as u32,
                out_img_size as u32,
            );
            out.extend_from_slice(palette);
            for dst_y in 0..TARGET_H {
                let src_y = if top_down {
                    h - 1 - (crop_y + dst_y)
                } else {
                    crop_y + dst_y
                };
                let row_start = src_y * w + crop_x;
                out.extend_from_slice(&decoded[row_start..row_start + TARGET_W]);
            }
            Some(out)
        }
        (24, 0) => {
            let src_stride = (w * 3 + 3) & !3;
            let dst_stride = TARGET_W * 3;
            let out_img_size = dst_stride * TARGET_H;
            let mut out = Vec::with_capacity(54 + out_img_size);
            write_bmp_headers(
                &mut out,
                TARGET_W as u32,
                TARGET_H as u32,
                24,
                0,
                54,
                out_img_size as u32,
            );
            for dst_y in 0..TARGET_H {
                let src_y = if top_down {
                    h - 1 - (crop_y + dst_y)
                } else {
                    crop_y + dst_y
                };
                let row_off = src_y.checked_mul(src_stride)? + crop_x * 3;
                if row_off + dst_stride > pixel_src.len() {
                    return None;
                }
                out.extend_from_slice(&pixel_src[row_off..row_off + dst_stride]);
            }
            Some(out)
        }
        _ => None,
    }
}

fn decode_bmp_rle8(src: &[u8], w: usize, h: usize, dst: &mut [u8]) {
    let (mut i, mut x, mut y) = (0usize, 0usize, 0usize);
    while i + 1 < src.len() && y < h {
        let count = src[i] as usize;
        let val = src[i + 1];
        i += 2;
        if count > 0 {
            let end = (x + count).min(w);
            if x < w {
                dst[y * w + x..y * w + end].fill(val);
            }
            x += count;
        } else {
            match val {
                0 => {
                    x = 0;
                    y += 1;
                }
                1 => break,
                2 => {
                    if i + 1 >= src.len() {
                        break;
                    }
                    x = x.saturating_add(src[i] as usize);
                    y = y.saturating_add(src[i + 1] as usize);
                    i += 2;
                }
                lit => {
                    let n = lit as usize;
                    if i + n > src.len() {
                        break;
                    }
                    if x < w {
                        let copy_n = n.min(w - x);
                        dst[y * w + x..y * w + x + copy_n].copy_from_slice(&src[i..i + copy_n]);
                    }
                    x += n;
                    i += n;
                    if n % 2 == 1 && i < src.len() {
                        i += 1;
                    }
                }
            }
        }
    }
}

fn write_bmp_headers(
    out: &mut Vec<u8>,
    w: u32,
    h: u32,
    bpp: u16,
    clr_used: u32,
    off_bits: u32,
    img_size: u32,
) {
    let file_size = off_bits + img_size;
    // BITMAPFILEHEADER (14 bytes)
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&file_size.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&off_bits.to_le_bytes());
    // BITMAPINFOHEADER (40 bytes)
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(h as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // planes
    out.extend_from_slice(&bpp.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    out.extend_from_slice(&img_size.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes()); // xppm
    out.extend_from_slice(&0i32.to_le_bytes()); // yppm
    out.extend_from_slice(&clr_used.to_le_bytes());
    out.extend_from_slice(&clr_used.to_le_bytes());
}

/// Manages isolated writable persistence (`save_journal.sms1` + `registry.json`) inside `--save-dir`.
pub struct SaveStorage {
    journal_path: PathBuf,
    registry_path: PathBuf,
    journal_bytes_written: usize,
}

impl SaveStorage {
    pub fn open(save_dir: &Path) -> Result<Self> {
        fs::create_dir_all(save_dir)
            .with_context(|| format!("create save_dir {}", save_dir.display()))?;
        Ok(Self {
            journal_path: save_dir.join("save_journal.sms1"),
            registry_path: save_dir.join("registry.json"),
            journal_bytes_written: 0,
        })
    }

    /// Initialize registry from Complete Collection profile, apply `--lang`,
    /// then overlay any persisted `registry.json` and `save_journal.sms1`.
    pub fn restore(&mut self, kernel: &mut Kernel, lang: &str) -> Result<()> {
        // 1. Seed initial Complete Collection registry (SIMS_GAME_EDITION=255, SIMS_SKU=1, etc.)
        // Note: `Sims.exe` checks `SIMS_OTHERLANGUAGE` BEFORE `SIMS_LANGUAGE` (VA 0x4f2e89).
        // Remove `SIMS_OTHERLANGUAGE` from the base profile so `--lang` (`SIMS_LANGUAGE`)
        // is always authoritative for USEnglish (`setup.bmp`) and Thai (`setupth.bmp`).
        let profile: serde_json::Value = serde_json::from_str(sims_compiler::complete_profile_json())
            .context("parse complete-collection profile JSON")?;
        let mut initial_reg = profile
            .get("initialRegistry")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));

        let mut lang_bytes = lang.as_bytes().to_vec();
        lang_bytes.push(0);
        let lang_b64 = BASE64.encode(&lang_bytes);
        if let Some(root) = initial_reg.as_object_mut() {
            let key = root
                .entry("hkey_local_machine\\software\\maxis\\the sims".to_string())
                .or_insert_with(|| serde_json::json!({}));
            if let Some(obj) = key.as_object_mut() {
                obj.remove("SIMS_OTHERLANGUAGE");
                obj.remove("sims_otherlanguage");
                obj.insert(
                    "SIMS_LANGUAGE".to_string(),
                    serde_json::json!({ "t": 1, "d": lang_b64 }),
                );
            }
        }
        kernel
            .import_registry(&initial_reg.to_string())
            .map_err(|e| anyhow::anyhow!("import initialRegistry: {e}"))?;

        // 2. Overlay saved registry.json if present (re-enforcing requested `--lang`).
        if self.registry_path.exists() {
            match fs::read_to_string(&self.registry_path) {
                Ok(saved) => {
                    let mut parsed: serde_json::Value =
                        serde_json::from_str(&saved).unwrap_or_else(|_| serde_json::json!({}));
                    if let Some(obj) = parsed
                        .get_mut("hkey_local_machine\\software\\maxis\\the sims")
                        .and_then(|v| v.as_object_mut())
                    {
                        obj.remove("SIMS_OTHERLANGUAGE");
                        obj.remove("sims_otherlanguage");
                        obj.insert(
                            "sims_language".to_string(),
                            serde_json::json!({ "t": 1, "d": lang_b64 }),
                        );
                    }
                    if let Err(e) = kernel.import_registry(&parsed.to_string()) {
                        eprintln!(
                            "[storage] warning: ignoring malformed {}: {e}",
                            self.registry_path.display()
                        );
                    }
                }
                Err(e) => {
                    eprintln!(
                        "[storage] warning: failed reading {}: {e}",
                        self.registry_path.display()
                    );
                }
            }
        }

        // 3. Replay saved SMS1 file journal if present.
        if self.journal_path.exists() {
            let bytes = fs::read(&self.journal_path)
                .with_context(|| format!("read {}", self.journal_path.display()))?;
            if !bytes.is_empty() {
                let valid_end = kernel
                    .restore_journal(&bytes)
                    .map_err(|e| anyhow::anyhow!("restore_journal: {e}"))?;
                if valid_end < bytes.len() {
                    eprintln!(
                        "[storage] truncating torn journal tail ({} -> {valid_end} bytes)",
                        bytes.len()
                    );
                    let f = OpenOptions::new().write(true).open(&self.journal_path)?;
                    f.set_len(valid_end as u64)?;
                }
                self.journal_bytes_written = valid_end;
            }
        }

        Ok(())
    }

    /// Flush pending file mutations from `kernel` into `save_journal.sms1`.
    pub fn flush_files(&mut self, kernel: &mut Kernel) -> Result<()> {
        let changes = kernel.take_file_changes();
        if changes.is_empty() {
            return Ok(());
        }
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.journal_path)
            .with_context(|| format!("open {}", self.journal_path.display()))?;
        f.write_all(&changes)?;
        f.flush()?;
        self.journal_bytes_written += changes.len();
        Ok(())
    }

    /// Atomically write updated registry snapshot to `registry.json`.
    pub fn flush_registry(&self, kernel: &mut Kernel) -> Result<()> {
        let Some(json) = kernel
            .take_registry_changes()
            .map_err(|e| anyhow::anyhow!("take_registry_changes: {e}"))?
        else {
            return Ok(());
        };
        let tmp = self.registry_path.with_extension("json.tmp");
        fs::write(&tmp, json.as_bytes())?;
        fs::rename(&tmp, &self.registry_path)?;
        Ok(())
    }

    /// Compact journal on clean shutdown if it grew large.
    pub fn compact_if_large(&mut self, kernel: &mut Kernel) -> Result<()> {
        self.flush_files(kernel)?;
        self.flush_registry(kernel)?;
        if self.journal_bytes_written < JOURNAL_COMPACT_THRESHOLD || !self.journal_path.exists() {
            return Ok(());
        }
        let raw = fs::read(&self.journal_path)?;
        let compacted = kernel
            .compact_journal(&raw)
            .map_err(|e| anyhow::anyhow!("compact_journal: {e}"))?;
        let tmp = self.journal_path.with_extension("sms1.tmp");
        fs::write(&tmp, &compacted)?;
        fs::rename(&tmp, &self.journal_path)?;
        self.journal_bytes_written = compacted.len();
        Ok(())
    }
}
