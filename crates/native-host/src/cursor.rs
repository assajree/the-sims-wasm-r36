//! Windows `.cur` cursor decoder and thread-safe cursor state registry for GLES2 overlay.
//!
//! The Sims 1 renders its mouse cursor via Win32 (`LoadCursorFromFileA` / `SetCursor` / `ShowCursor`)
//! using the 51 monochrome `32x32` `.cur` files under `UIGraphics/Shared/cursors/`.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// Decoded top-down RGBA8 cursor sprite + hotspot offset.
#[derive(Clone)]
pub struct CursorSprite {
    pub width: u32,
    pub height: u32,
    pub hotspot_x: u32,
    pub hotspot_y: u32,
    pub rgba: Vec<u8>,
}

struct CursorInner {
    /// Preloaded `.cur` files keyed by lowercase basename (e.g. `"arrow.cur"`).
    catalog: HashMap<String, Arc<CursorSprite>>,
    /// Allocated Win32 `HCURSOR` handles (`0x30100..`) -> decoded sprite.
    handles: HashMap<u32, Arc<CursorSprite>>,
    /// Basename -> handle deduplication cache.
    path_handles: HashMap<String, u32>,
    next_handle: u32,
    /// Fallback arrow sprite used for standard Win32 cursor handles or if a `.cur` is missing.
    default_arrow: Arc<CursorSprite>,
    /// Active cursor handle set by `SetCursor` (`0` = hidden/none).
    active_handle: u32,
    /// Win32 `ShowCursor` visibility (`count >= 0`).
    visible: bool,
    /// True once guest has called `SetCursor` or `LoadCursorFromFileA`.
    ever_set: bool,
    /// Monotonic version bumped whenever active cursor sprite changes.
    version: u64,
}

/// Serializable cursor handle mapping for warm-start snapshots.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct CursorSnapshot {
    pub path_handles: Vec<(String, u32)>,
    pub next_handle: u32,
    pub active_handle: u32,
    pub visible: bool,
    pub ever_set: bool,
}

/// Shared cursor state between guest Win32 API calls (`scheduler.rs`) and
/// the 60 Hz GLES 2.0 renderer (`display.rs`).
pub struct CursorState {
    inner: Mutex<CursorInner>,
}

impl CursorState {
    pub fn export_snapshot(&self) -> CursorSnapshot {
        let g = self.inner.lock().unwrap();
        CursorSnapshot {
            path_handles: g
                .path_handles
                .iter()
                .map(|(k, &v)| (k.clone(), v))
                .collect(),
            next_handle: g.next_handle,
            active_handle: g.active_handle,
            visible: g.visible,
            ever_set: g.ever_set,
        }
    }

    pub fn restore_snapshot(&self, snap: &CursorSnapshot) {
        let mut g = self.inner.lock().unwrap();
        g.handles.clear();
        g.path_handles.clear();
        for (name, handle) in &snap.path_handles {
            if let Some(sprite) = g.catalog.get(name).cloned() {
                g.handles.insert(*handle, sprite);
                g.path_handles.insert(name.clone(), *handle);
            }
        }
        g.next_handle = snap.next_handle.max(0x30100);
        g.active_handle = snap.active_handle;
        g.visible = snap.visible;
        g.ever_set = snap.ever_set;
        g.version = g.version.wrapping_add(1);
    }
    pub fn load_from_game_dir(game_dir: &Path) -> Arc<Self> {
        let mut catalog = HashMap::new();
        if let Some(dir) = find_cursors_dir(game_dir) {
            if let Ok(entries) = fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if !path.is_file() {
                        continue;
                    }
                    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                        continue;
                    };
                    if let Ok(bytes) = fs::read(&path) {
                        if let Some(sprite) = decode_cur(&bytes) {
                            catalog.insert(name.to_ascii_lowercase(), Arc::new(sprite));
                        }
                    }
                }
            }
        }

        let default_arrow = catalog
            .get("arrow.cur")
            .cloned()
            .unwrap_or_else(|| Arc::new(builtin_arrow_sprite()));

        println!(
            "[cursor] loaded {} game .cur sprites (default={}x{}, hot=({},{}))",
            catalog.len(),
            default_arrow.width,
            default_arrow.height,
            default_arrow.hotspot_x,
            default_arrow.hotspot_y
        );

        Arc::new(Self {
            inner: Mutex::new(CursorInner {
                catalog,
                handles: HashMap::new(),
                path_handles: HashMap::new(),
                next_handle: 0x30100,
                default_arrow,
                active_handle: 0,
                visible: true,
                ever_set: false,
                version: 1,
            }),
        })
    }

    /// Handle `user32.dll!LoadCursorFromFileA(lpFileName)` and return a unique `HCURSOR`.
    pub fn load_cursor_from_file(&self, guest_path: &str) -> u32 {
        let basename = guest_path
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or(guest_path)
            .to_ascii_lowercase();

        let mut st = self.inner.lock().unwrap();
        if let Some(&existing) = st.path_handles.get(&basename) {
            return existing;
        }
        let sprite = st
            .catalog
            .get(&basename)
            .cloned()
            .unwrap_or_else(|| Arc::clone(&st.default_arrow));
        let handle = st.next_handle;
        st.next_handle = st.next_handle.wrapping_add(1);
        st.handles.insert(handle, sprite);
        st.path_handles.insert(basename, handle);
        handle
    }

    /// Notify active cursor change from `user32.dll!SetCursor(hCursor)`.
    pub fn set_cursor(&self, handle: u32) {
        let mut st = self.inner.lock().unwrap();
        st.ever_set = true;
        if st.active_handle != handle {
            st.active_handle = handle;
            st.version = st.version.wrapping_add(1);
        }
    }

    /// Notify visibility change from `user32.dll!ShowCursor(bShow)`.
    pub fn set_show_count(&self, count: i32) {
        let mut st = self.inner.lock().unwrap();
        st.visible = count >= 0;
    }

    /// Snapshot currently visible cursor sprite + version for the 60 Hz display thread.
    /// Returns `None` when hidden (e.g. during loading screen before cursor is enabled).
    pub fn active_sprite(&self) -> Option<(u64, Arc<CursorSprite>)> {
        let st = self.inner.lock().unwrap();
        if !st.visible || !st.ever_set || st.active_handle == 0 {
            return None;
        }
        let sprite = st
            .handles
            .get(&st.active_handle)
            .cloned()
            .unwrap_or_else(|| Arc::clone(&st.default_arrow));
        Some((st.version, sprite))
    }

    /// Diagnostic summary for headless & startup logs.
    pub fn debug_summary(&self) -> String {
        let st = self.inner.lock().unwrap();
        let active_name = st
            .path_handles
            .iter()
            .find(|(_, &h)| h == st.active_handle)
            .map(|(k, _)| k.as_str())
            .unwrap_or(if st.active_handle == 0 { "none" } else { "default/std" });
        format!(
            "catalog={} loaded_handles={} visible={} ever_set={} active={:#x}({}) ver={}",
            st.catalog.len(),
            st.handles.len(),
            st.visible,
            st.ever_set,
            st.active_handle,
            active_name,
            st.version
        )
    }
}

/// Case-insensitively locate `UIGraphics/Shared/cursors` inside `game_dir`.
fn find_cursors_dir(game_dir: &Path) -> Option<std::path::PathBuf> {
    let mut cur = game_dir.to_path_buf();
    for part in ["uigraphics", "shared", "cursors"] {
        let mut next = None;
        for entry in fs::read_dir(&cur).ok()?.flatten() {
            if entry
                .file_name()
                .to_str()
                .is_some_and(|n| n.eq_ignore_ascii_case(part))
            {
                next = Some(entry.path());
                break;
            }
        }
        cur = next?;
    }
    cur.is_dir().then_some(cur)
}

/// Decode a Windows `.cur` file (`1bpp` monochrome XOR+AND mask or `4/8/32bpp` DIB) into top-down RGBA8.
pub fn decode_cur(data: &[u8]) -> Option<CursorSprite> {
    if data.len() < 22 {
        return None;
    }
    let reserved = u16::from_le_bytes([data[0], data[1]]);
    let kind = u16::from_le_bytes([data[2], data[3]]);
    let count = u16::from_le_bytes([data[4], data[5]]);
    if reserved != 0 || (kind != 1 && kind != 2) || count == 0 {
        return None;
    }

    let w_byte = data[6];
    let h_byte = data[7];
    let hotspot_x = u16::from_le_bytes([data[10], data[11]]) as u32;
    let hotspot_y = u16::from_le_bytes([data[12], data[13]]) as u32;
    let offset = u32::from_le_bytes([data[18], data[19], data[20], data[21]]) as usize;

    if offset + 40 > data.len() {
        return None;
    }
    let dib = &data[offset..];
    let bi_size = u32::from_le_bytes(dib[0..4].try_into().ok()?) as usize;
    let bi_w = i32::from_le_bytes(dib[4..8].try_into().ok()?).unsigned_abs();
    let bi_h = i32::from_le_bytes(dib[8..12].try_into().ok()?).unsigned_abs();
    let bpp = u16::from_le_bytes(dib[14..16].try_into().ok()?);
    let comp = u32::from_le_bytes(dib[16..20].try_into().ok()?);
    let clr_used = u32::from_le_bytes(dib[32..36].try_into().ok()?) as usize;

    if bi_size < 40 || comp != 0 {
        return None;
    }

    let w = if w_byte == 0 { bi_w } else { u32::from(w_byte) } as usize;
    let h = if h_byte == 0 { bi_h / 2 } else { u32::from(h_byte) } as usize;
    if w == 0 || h == 0 || w > 128 || h > 128 {
        return None;
    }

    let mask_stride = ((w + 31) / 32) * 4;
    let mut rgba = vec![0u8; w * h * 4];

    match bpp {
        1 => {
            let pal_entries = if clr_used == 0 { 2 } else { clr_used };
            let pal_off = bi_size;
            let xor_off = pal_off + pal_entries * 4;
            let and_off = xor_off + mask_stride * h;
            if and_off + mask_stride * h > dib.len() {
                return None;
            }
            let pal0 = [dib[pal_off + 2], dib[pal_off + 1], dib[pal_off], 255];
            let pal1 = if pal_entries >= 2 {
                [dib[pal_off + 6], dib[pal_off + 5], dib[pal_off + 4], 255]
            } else {
                [255, 255, 255, 255]
            };

            for dst_y in 0..h {
                let src_y = h - 1 - dst_y;
                let xor_row = &dib[xor_off + src_y * mask_stride..];
                let and_row = &dib[and_off + src_y * mask_stride..];
                for x in 0..w {
                    let byte_idx = x >> 3;
                    let bit = 7 - (x & 7);
                    let xor_bit = (xor_row[byte_idx] >> bit) & 1;
                    let and_bit = (and_row[byte_idx] >> bit) & 1;
                    let px = match (and_bit, xor_bit) {
                        (0, 0) => pal0,
                        (0, 1) => pal1,
                        (1, 0) => [0, 0, 0, 0],
                        _ => [240, 248, 255, 220],
                    };
                    let o = (dst_y * w + x) * 4;
                    rgba[o..o + 4].copy_from_slice(&px);
                }
            }
        }
        4 | 8 => {
            let pal_entries = if clr_used == 0 { 1usize << bpp } else { clr_used };
            let pal_off = bi_size;
            let xor_stride = ((w * usize::from(bpp) + 31) / 32) * 4;
            let xor_off = pal_off + pal_entries * 4;
            let and_off = xor_off + xor_stride * h;
            if and_off + mask_stride * h > dib.len() {
                return None;
            }
            for dst_y in 0..h {
                let src_y = h - 1 - dst_y;
                let xor_row = &dib[xor_off + src_y * xor_stride..];
                let and_row = &dib[and_off + src_y * mask_stride..];
                for x in 0..w {
                    let and_bit = (and_row[x >> 3] >> (7 - (x & 7))) & 1;
                    if and_bit != 0 {
                        continue;
                    }
                    let idx = if bpp == 4 {
                        let b = xor_row[x >> 1];
                        if x & 1 == 0 { (b >> 4) as usize } else { (b & 0xf) as usize }
                    } else {
                        xor_row[x] as usize
                    };
                    if idx < pal_entries {
                        let p = pal_off + idx * 4;
                        let o = (dst_y * w + x) * 4;
                        rgba[o] = dib[p + 2];
                        rgba[o + 1] = dib[p + 1];
                        rgba[o + 2] = dib[p];
                        rgba[o + 3] = 255;
                    }
                }
            }
        }
        32 => {
            let xor_off = bi_size;
            if xor_off + w * h * 4 > dib.len() {
                return None;
            }
            for dst_y in 0..h {
                let src_y = h - 1 - dst_y;
                for x in 0..w {
                    let s = xor_off + (src_y * w + x) * 4;
                    let o = (dst_y * w + x) * 4;
                    rgba[o] = dib[s + 2];
                    rgba[o + 1] = dib[s + 1];
                    rgba[o + 2] = dib[s];
                    rgba[o + 3] = dib[s + 3];
                }
            }
        }
        _ => return None,
    }

    Some(CursorSprite {
        width: w as u32,
        height: h as u32,
        hotspot_x: hotspot_x.min(w as u32 - 1),
        hotspot_y: hotspot_y.min(h as u32 - 1),
        rgba,
    })
}

/// Crisp fallback 16x16 white arrow with black outline if `Arrow.cur` is absent.
fn builtin_arrow_sprite() -> CursorSprite {
    const PATTERN: [&str; 16] = [
        "X...............",
        "XX..............",
        "XOX.............",
        "XOOX............",
        "XOOOX...........",
        "XOOOOX..........",
        "XOOOOOX.........",
        "XOOOOOOX........",
        "XOOOOOOOX.......",
        "XOOOOOXXXX......",
        "XOOXOOX.........",
        "XOX.XOOX........",
        "XX..XOOX........",
        "X....XOOX.......",
        ".....XOOX.......",
        "......XX........",
    ];
    let mut rgba = vec![0u8; 16 * 16 * 4];
    for (y, row) in PATTERN.iter().enumerate() {
        for (x, ch) in row.bytes().enumerate() {
            let o = (y * 16 + x) * 4;
            match ch {
                b'X' => rgba[o..o + 4].copy_from_slice(&[0, 0, 0, 255]),
                b'O' => rgba[o..o + 4].copy_from_slice(&[255, 255, 255, 255]),
                _ => {}
            }
        }
    }
    CursorSprite {
        width: 16,
        height: 16,
        hotspot_x: 0,
        hotspot_y: 0,
        rgba,
    }
}
