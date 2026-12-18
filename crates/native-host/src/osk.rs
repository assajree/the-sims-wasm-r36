//! On-Screen Virtual Keyboard (OSK) for R36H / R36S handheld text entry.
//!
//! Modeled after NFSU2's `vkbd` (`ports/r36s/d3d9_gles/vkbd.h`):
//! - Supports dual-language EN QWERTY (10-col) + Thai Kedmanee (13-col) layouts,
//!   toggled via `Select` or the `TH/EN` key, with CP874 `WM_CHAR` injection and
//!   Dark Blue The Sims 1 styling.
//! - Software-rasterized into a cached `600x234` RGBA8 buffer only when state changes
//!   (key selection, Shift, dock position, or A/B mapping), then uploaded once per change
//!   and composited as a single GLES2 quad in `display.rs` (near-zero CPU overhead).
//! - Docks at bottom (`y = 236..470` in virtual `640x480`) by default; `L1`/`R1` toggles
//!   bottom <-> top (`y = 10..244`) if a game text field sits near the bottom.

use crate::thai_font::ThaiTextRenderer;
use std::sync::Arc;

pub const OSK_PANEL_W: u32 = 600;
pub const OSK_PANEL_H: u32 = 234;

pub const VK_BACK: u32 = 0x08;
pub const VK_RETURN: u32 = 0x0D;
pub const VK_SHIFT: u32 = 0x10;
pub const VK_SPACE: u32 = 0x20;
const VK_OEM_MINUS: u32 = 0xBD;
const VK_OEM_PERIOD: u32 = 0xBE;
const VK_OEM_7: u32 = 0xDE; // '\''

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OskLang {
    En,
    Th,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OskSpecial {
    Normal,
    Shift,
    LangToggle,
    Space,
    Delete,
    Enter,
}

/// Convert Unicode char (ASCII printable or Thai U+0E01..=U+0E5B) to Windows-874 (CP874) byte.
pub fn unicode_to_cp874(ch: char) -> Option<u8> {
    let cp = ch as u32;
    match cp {
        0x20..=0x7E => Some(cp as u8),
        0x0E01..=0x0E3A => Some((cp - 0x0E01 + 0xA1) as u8),
        0x0E3F..=0x0E5B => Some((cp - 0x0E3F + 0xDF) as u8),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OskKey {
    pub lower: char,
    pub upper: char,
    pub vk: u32,
    pub needs_shift: bool,
    pub width: u8,
    pub special: OskSpecial,
}

impl OskKey {
    const fn normal(lower: char, upper: char, vk: u32, needs_shift: bool) -> Self {
        Self {
            lower,
            upper,
            vk,
            needs_shift,
            width: 1,
            special: OskSpecial::Normal,
        }
    }

    const fn special(vk: u32, width: u8, special: OskSpecial) -> Self {
        Self {
            lower: '\0',
            upper: '\0',
            vk,
            needs_shift: false,
            width,
            special,
        }
    }
}

const ROW_0: &[OskKey] = &[
    OskKey::normal('1', '1', 0x31, false),
    OskKey::normal('2', '2', 0x32, false),
    OskKey::normal('3', '3', 0x33, false),
    OskKey::normal('4', '4', 0x34, false),
    OskKey::normal('5', '5', 0x35, false),
    OskKey::normal('6', '6', 0x36, false),
    OskKey::normal('7', '7', 0x37, false),
    OskKey::normal('8', '8', 0x38, false),
    OskKey::normal('9', '9', 0x39, false),
    OskKey::normal('0', '0', 0x30, false),
];

const ROW_1: &[OskKey] = &[
    OskKey::normal('q', 'Q', 0x51, false),
    OskKey::normal('w', 'W', 0x57, false),
    OskKey::normal('e', 'E', 0x45, false),
    OskKey::normal('r', 'R', 0x52, false),
    OskKey::normal('t', 'T', 0x54, false),
    OskKey::normal('y', 'Y', 0x59, false),
    OskKey::normal('u', 'U', 0x55, false),
    OskKey::normal('i', 'I', 0x49, false),
    OskKey::normal('o', 'O', 0x4F, false),
    OskKey::normal('p', 'P', 0x50, false),
];

const ROW_2: &[OskKey] = &[
    OskKey::normal('a', 'A', 0x41, false),
    OskKey::normal('s', 'S', 0x53, false),
    OskKey::normal('d', 'D', 0x44, false),
    OskKey::normal('f', 'F', 0x46, false),
    OskKey::normal('g', 'G', 0x47, false),
    OskKey::normal('h', 'H', 0x48, false),
    OskKey::normal('j', 'J', 0x4A, false),
    OskKey::normal('k', 'K', 0x4B, false),
    OskKey::normal('l', 'L', 0x4C, false),
    OskKey::normal('-', '-', VK_OEM_MINUS, false),
];

const ROW_3: &[OskKey] = &[
    OskKey::normal('z', 'Z', 0x5A, false),
    OskKey::normal('x', 'X', 0x58, false),
    OskKey::normal('c', 'C', 0x43, false),
    OskKey::normal('v', 'V', 0x56, false),
    OskKey::normal('b', 'B', 0x42, false),
    OskKey::normal('n', 'N', 0x4E, false),
    OskKey::normal('m', 'M', 0x4D, false),
    OskKey::normal('.', '.', VK_OEM_PERIOD, false),
    OskKey::normal('_', '_', VK_OEM_MINUS, true),
    OskKey::normal('\'', '\'', VK_OEM_7, false),
];

const ROW_4: &[OskKey] = &[
    OskKey::special(VK_SHIFT, 2, OskSpecial::Shift),
    OskKey::special(0, 2, OskSpecial::LangToggle),
    OskKey::special(VK_SPACE, 2, OskSpecial::Space),
    OskKey::special(VK_BACK, 2, OskSpecial::Delete),
    OskKey::special(VK_RETURN, 2, OskSpecial::Enter),
];

pub const OSK_ROWS: &[&[OskKey]] = &[ROW_0, ROW_1, ROW_2, ROW_3, ROW_4];

const TH_ROW_0: &[OskKey] = &[
    OskKey::normal('ๅ', '+', 0, false),
    OskKey::normal('/', '๑', 0, false),
    OskKey::normal('-', '๒', 0, false),
    OskKey::normal('ภ', '๓', 0, false),
    OskKey::normal('ถ', '๔', 0, false),
    OskKey::normal('ุ', 'ู', 0, false),
    OskKey::normal('ึ', '฿', 0, false),
    OskKey::normal('ค', '๕', 0, false),
    OskKey::normal('ต', '๖', 0, false),
    OskKey::normal('จ', '๗', 0, false),
    OskKey::normal('ข', '๘', 0, false),
    OskKey::normal('ช', '๙', 0, false),
    OskKey::normal('ๆ', '๐', 0, false),
];

const TH_ROW_1: &[OskKey] = &[
    OskKey::normal('ไ', '"', 0, false),
    OskKey::normal('ำ', 'ฎ', 0, false),
    OskKey::normal('พ', 'ฑ', 0, false),
    OskKey::normal('ะ', 'ธ', 0, false),
    OskKey::normal('ั', 'ํ', 0, false),
    OskKey::normal('ี', '๊', 0, false),
    OskKey::normal('ร', 'ณ', 0, false),
    OskKey::normal('น', 'ฯ', 0, false),
    OskKey::normal('ย', 'ญ', 0, false),
    OskKey::normal('บ', 'ฐ', 0, false),
    OskKey::normal('ล', ',', 0, false),
    OskKey::normal('ฃ', 'ฅ', 0, false),
    OskKey::normal('_', '(', 0, false),
];

const TH_ROW_2: &[OskKey] = &[
    OskKey::normal('ฟ', 'ฤ', 0, false),
    OskKey::normal('ห', 'ฆ', 0, false),
    OskKey::normal('ก', 'ฏ', 0, false),
    OskKey::normal('ด', 'โ', 0, false),
    OskKey::normal('เ', 'ฌ', 0, false),
    OskKey::normal('้', '็', 0, false),
    OskKey::normal('่', '๋', 0, false),
    OskKey::normal('า', 'ษ', 0, false),
    OskKey::normal('ส', 'ศ', 0, false),
    OskKey::normal('ว', 'ซ', 0, false),
    OskKey::normal('ง', '.', 0, false),
    OskKey::normal('ฮ', ')', 0, false),
    OskKey::normal('แ', 'ฉ', 0, false),
];

const TH_ROW_3: &[OskKey] = &[
    OskKey::normal('ผ', 'ฮ', 0, false),
    OskKey::normal('ป', 'ฯ', 0, false),
    OskKey::normal('แ', 'ฉ', 0, false),
    OskKey::normal('อ', 'ฮ', 0, false),
    OskKey::normal('ิ', 'ฺ', 0, false),
    OskKey::normal('ื', '์', 0, false),
    OskKey::normal('ท', '?', 0, false),
    OskKey::normal('ม', 'ฒ', 0, false),
    OskKey::normal('ใ', 'ฬ', 0, false),
    OskKey::normal('ฝ', 'ฦ', 0, false),
    OskKey::normal('.', ',', 0, false),
    OskKey::normal('-', '+', 0, false),
    OskKey::normal('+', '*', 0, false),
];

const TH_ROW_4: &[OskKey] = &[
    OskKey::special(VK_SHIFT, 2, OskSpecial::Shift),
    OskKey::special(0, 2, OskSpecial::LangToggle),
    OskKey::special(VK_SPACE, 5, OskSpecial::Space),
    OskKey::special(VK_BACK, 2, OskSpecial::Delete),
    OskKey::special(VK_RETURN, 2, OskSpecial::Enter),
];

pub const OSK_TH_ROWS: &[&[OskKey]] = &[TH_ROW_0, TH_ROW_1, TH_ROW_2, TH_ROW_3, TH_ROW_4];

/// Result of activating the currently highlighted key on the OSK.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OskPressAction {
    /// Emit a timed Win32 virtual key tap (with optional Shift wrapper).
    Tap { vk: u32, with_shift: bool },
    /// Emit a direct `WM_CHAR` (CP874 byte) to the focused window.
    Char { ch: u32 },
    /// Emit a timed Win32 virtual key tap (`VK_RETURN`) and close the OSK.
    TapAndClose { vk: u32 },
    /// Internal state change only (e.g. Shift or Lang toggled); no guest key emitted.
    None,
}

/// Borrowed GPU overlay snapshot passed to `SdlGlesDisplay::present`.
pub struct OskOverlay<'a> {
    pub version: u64,
    pub width: u32,
    pub height: u32,
    pub top_docked: bool,
    pub rgba: &'a [u8],
}

pub struct OskState {
    visible: bool,
    top_docked: bool,
    lang: OskLang,
    row: usize,
    col: usize,
    shift: bool,
    version: u64,
    dirty: bool,
    last_ok_is_b: bool,
    rgba: Vec<u8>,
    thai_font: Option<Arc<ThaiTextRenderer>>,
}

impl Default for OskState {
    fn default() -> Self {
        Self::new(false, None)
    }
}

impl OskState {
    pub fn new(initial_thai: bool, thai_font: Option<Arc<ThaiTextRenderer>>) -> Self {
        Self {
            visible: false,
            top_docked: false,
            lang: if initial_thai { OskLang::Th } else { OskLang::En },
            row: 1, // Start on 'Q' / 'ไ'
            col: 0,
            shift: !initial_thai, // EN starts uppercase for names; TH starts unshifted
            version: 0,
            dirty: true,
            last_ok_is_b: true,
            rgba: Vec::new(),
            thai_font,
        }
    }

    fn active_rows(&self) -> &'static [&'static [OskKey]] {
        match self.lang {
            OskLang::En => OSK_ROWS,
            OskLang::Th => OSK_TH_ROWS,
        }
    }

    pub fn lang(&self) -> OskLang {
        self.lang
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    #[cfg(test)]
    pub fn is_shift(&self) -> bool {
        self.shift
    }

    #[cfg(test)]
    pub fn cursor(&self) -> (usize, usize) {
        (self.row, self.col)
    }

    pub fn current_key(&self) -> OskKey {
        let rows = self.active_rows();
        let r = self.row.min(rows.len() - 1);
        let c = self.col.min(rows[r].len() - 1);
        rows[r][c]
    }

    fn mark_dirty(&mut self) {
        self.dirty = true;
        self.version = self.version.wrapping_add(1).max(1);
    }

    pub fn set_visible(&mut self, visible: bool) {
        if self.visible != visible {
            self.visible = visible;
            self.mark_dirty();
            println!(
                "[osk] Virtual keyboard {}",
                if visible { "opened" } else { "closed" }
            );
        }
    }

    pub fn toggle_visible(&mut self) -> bool {
        let next = !self.visible;
        self.set_visible(next);
        next
    }

    pub fn toggle_shift(&mut self) {
        self.shift = !self.shift;
        self.mark_dirty();
    }

    pub fn toggle_language(&mut self) {
        self.lang = match self.lang {
            OskLang::En => OskLang::Th,
            OskLang::Th => OskLang::En,
        };
        let rows = self.active_rows();
        self.row = self.row.min(rows.len() - 1);
        self.col = self.col.min(rows[self.row].len() - 1);
        self.shift = false;
        self.mark_dirty();
    }

    pub fn toggle_dock_position(&mut self) {
        self.top_docked = !self.top_docked;
        self.mark_dirty();
    }

    pub fn set_top_docked(&mut self, top: bool) {
        if self.top_docked != top {
            self.top_docked = top;
            self.mark_dirty();
        }
    }

    /// Horizontal center of a key in grid units, preserving column alignment across rows
    /// with different key widths (matching NFSU2 `vkbd::keyCenter`).
    fn key_center(rows: &[&[OskKey]], row: usize, col: usize) -> f32 {
        let r = rows[row];
        let mut x = 0.0f32;
        for k in &r[..col] {
            x += f32::from(k.width);
        }
        x + f32::from(r[col].width) * 0.5
    }

    pub fn move_cursor(&mut self, dx: i32, dy: i32) {
        let rows = self.active_rows();
        let mut row = self.row.min(rows.len() - 1);
        let mut col = self.col.min(rows[row].len() - 1);
        let row_count = rows.len() as i32;

        if dy != 0 {
            let cx = Self::key_center(rows, row, col);
            row = (row as i32 + dy).rem_euclid(row_count) as usize;
            let mut best = 0usize;
            let mut best_dist = f32::MAX;
            for i in 0..rows[row].len() {
                let d = (Self::key_center(rows, row, i) - cx).abs();
                if d < best_dist {
                    best_dist = d;
                    best = i;
                }
            }
            col = best;
        }
        if dx != 0 {
            let n = rows[row].len() as i32;
            col = (col as i32 + dx).rem_euclid(n) as usize;
        }

        if row != self.row || col != self.col {
            self.row = row;
            self.col = col;
            self.mark_dirty();
        }
    }

    /// Activate the currently highlighted key.
    pub fn press_selected(&mut self) -> OskPressAction {
        let k = self.current_key();
        match k.special {
            OskSpecial::Shift => {
                self.toggle_shift();
                OskPressAction::None
            }
            OskSpecial::LangToggle => {
                self.toggle_language();
                OskPressAction::None
            }
            OskSpecial::Space => OskPressAction::Tap {
                vk: VK_SPACE,
                with_shift: false,
            },
            OskSpecial::Delete => OskPressAction::Tap {
                vk: VK_BACK,
                with_shift: false,
            },
            OskSpecial::Enter => {
                self.set_visible(false);
                OskPressAction::TapAndClose { vk: VK_RETURN }
            }
            OskSpecial::Normal => {
                if self.lang == OskLang::Th || k.vk == 0 {
                    let ch = if self.shift { k.upper } else { k.lower };
                    if let Some(cp874) = unicode_to_cp874(ch) {
                        OskPressAction::Char {
                            ch: u32::from(cp874),
                        }
                    } else {
                        OskPressAction::None
                    }
                } else {
                    let is_letter = k.lower.is_ascii_lowercase();
                    let with_shift = k.needs_shift || (is_letter && self.shift);
                    OskPressAction::Tap {
                        vk: k.vk,
                        with_shift,
                    }
                }
            }
        }
    }

    /// Return the GPU overlay snapshot when visible, re-rasterizing only on state changes.
    pub fn overlay(&mut self, ok_is_b: bool) -> Option<OskOverlay<'_>> {
        if !self.visible {
            return None;
        }
        if self.dirty || self.last_ok_is_b != ok_is_b || self.rgba.is_empty() {
            self.last_ok_is_b = ok_is_b;
            self.render_panel(ok_is_b);
            self.dirty = false;
            if self.version == 0 {
                self.version = 1;
            }
        }
        Some(OskOverlay {
            version: self.version,
            width: OSK_PANEL_W,
            height: OSK_PANEL_H,
            top_docked: self.top_docked,
            rgba: &self.rgba,
        })
    }

    fn render_panel(&mut self, ok_is_b: bool) {
        let w = OSK_PANEL_W as usize;
        let h = OSK_PANEL_H as usize;
        self.rgba.resize(w * h * 4, 0);

        // Dark Blue The Sims 1 theme backdrop (#0A1936E6).
        fill_rect(&mut self.rgba, w, h, 0, 0, w, h, [10, 25, 54, 230]);
        // Outer frame (#3878C8FF).
        stroke_rect(&mut self.rgba, w, h, 0, 0, w, h, [56, 120, 200, 255]);
        // Top accent bar (#3898FFFF).
        fill_rect(&mut self.rgba, w, h, 0, 0, w, 2, [56, 152, 255, 255]);

        // Hint bar: 1x 5x7 font when long, or 2x when compact; 1x fits 52 chars = 311px cleanly.
        let hint = if ok_is_b {
            "B:TYPE Y:DEL X:SHIFT SEL:TH/EN L1:POS START:OK A:CLOSE"
        } else {
            "A:TYPE Y:DEL X:SHIFT SEL:TH/EN L1:POS START:OK B:CLOSE"
        };
        let hint_scale = if text_width(hint, 2) <= w - 24 { 2 } else { 1 };
        let hint_w = text_width(hint, hint_scale);
        let hint_x = w.saturating_sub(hint_w) / 2;
        let hint_y = if hint_scale == 2 { 10 } else { 13 };
        draw_text(
            &mut self.rgba,
            w,
            h,
            hint_x,
            hint_y,
            hint,
            hint_scale,
            [200, 224, 255, 255],
        );

        let rows = self.active_rows();
        let (unit, gap, left) = match self.lang {
            OskLang::En => (58usize, 4usize, 12usize),
            OskLang::Th => (44usize, 3usize, 14usize),
        };
        let key_h = 35usize;
        let top = 32usize;

        for (r, keys) in rows.iter().enumerate() {
            let mut x = left;
            let y = top + r * (key_h + gap);
            for (c, k) in keys.iter().enumerate() {
                let kw = usize::from(k.width) * unit - gap;
                let selected = r == self.row && c == self.col;
                let active = (k.special == OskSpecial::Shift && self.shift)
                    || (k.special == OskSpecial::LangToggle && self.lang == OskLang::Th);

                let (bg, border, fg) = if selected {
                    (
                        [56, 152, 255, 255],
                        [216, 240, 255, 255],
                        [10, 22, 48, 255],
                    )
                } else if active {
                    (
                        [28, 78, 148, 255],
                        [88, 166, 255, 255],
                        [255, 255, 255, 255],
                    )
                } else {
                    (
                        [20, 43, 88, 255],
                        [44, 82, 150, 255],
                        [240, 246, 255, 255],
                    )
                };

                fill_rect(&mut self.rgba, w, h, x, y, kw, key_h, bg);
                stroke_rect(&mut self.rgba, w, h, x, y, kw, key_h, border);

                let mut single_buf = [0u8; 4];
                let label: &str = match k.special {
                    OskSpecial::Shift => {
                        if self.lang == OskLang::Th {
                            "SHIFT"
                        } else if self.shift {
                            "ABC"
                        } else {
                            "abc"
                        }
                    }
                    OskSpecial::LangToggle => match self.lang {
                        OskLang::Th => "TH/EN",
                        OskLang::En => "EN/TH",
                    },
                    OskSpecial::Space => "SPACE",
                    OskSpecial::Delete => "DEL",
                    OskSpecial::Enter => "OK",
                    OskSpecial::Normal => {
                        let ch = if self.shift { k.upper } else { k.lower };
                        ch.encode_utf8(&mut single_buf)
                    }
                };

                let mut drew_thai = false;
                if k.special == OskSpecial::Normal {
                    let ch = if self.shift { k.upper } else { k.lower };
                    if !ch.is_ascii() {
                        if let Some(ref tf) = self.thai_font {
                            drew_thai = tf.rasterize_centered_glyph(
                                ch, 20.0, &mut self.rgba, w, h, x, y, kw, key_h, fg,
                            );
                        }
                    }
                }
                if !drew_thai {
                    let scale = if label.len() > 3 && kw < 70 { 1 } else { 2 };
                    let tw = text_width(label, scale);
                    let th = 7 * scale;
                    let tx = x + kw.saturating_sub(tw) / 2;
                    let ty = y + key_h.saturating_sub(th) / 2;
                    draw_text(&mut self.rgba, w, h, tx, ty, label, scale, fg);
                }

                x += usize::from(k.width) * unit;
            }
        }
    }
}

fn fill_rect(
    buf: &mut [u8],
    bw: usize,
    bh: usize,
    x: usize,
    y: usize,
    rw: usize,
    rh: usize,
    rgba: [u8; 4],
) {
    let x1 = (x + rw).min(bw);
    let y1 = (y + rh).min(bh);
    for py in y.min(bh)..y1 {
        let row_off = py * bw * 4;
        for px in x.min(bw)..x1 {
            let o = row_off + px * 4;
            buf[o..o + 4].copy_from_slice(&rgba);
        }
    }
}

fn stroke_rect(
    buf: &mut [u8],
    bw: usize,
    bh: usize,
    x: usize,
    y: usize,
    rw: usize,
    rh: usize,
    rgba: [u8; 4],
) {
    if rw == 0 || rh == 0 {
        return;
    }
    fill_rect(buf, bw, bh, x, y, rw, 1, rgba);
    fill_rect(buf, bw, bh, x, y + rh - 1, rw, 1, rgba);
    fill_rect(buf, bw, bh, x, y, 1, rh, rgba);
    fill_rect(buf, bw, bh, x + rw - 1, y, 1, rh, rgba);
}

fn text_width(text: &str, scale: usize) -> usize {
    let n = text.chars().count();
    if n == 0 {
        0
    } else {
        (n * 6 - 1) * scale
    }
}

fn draw_text(
    buf: &mut [u8],
    bw: usize,
    bh: usize,
    x: usize,
    y: usize,
    text: &str,
    scale: usize,
    rgba: [u8; 4],
) {
    for (ci, ch) in text.chars().enumerate() {
        let rows = glyph_5x7(ch);
        let ox = x + ci * 6 * scale;
        for (ry, &bits) in rows.iter().enumerate() {
            for rx in 0..5usize {
                if (bits & (1 << (4 - rx))) != 0 {
                    fill_rect(
                        buf,
                        bw,
                        bh,
                        ox + rx * scale,
                        y + ry * scale,
                        scale,
                        scale,
                        rgba,
                    );
                }
            }
        }
    }
}

/// Crisp 5x7 bitmap font covering all uppercase, lowercase, digits, and symbols used on the OSK.
fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        '0' => [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
        '1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        '2' => [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111],
        '3' => [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
        '4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        '5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        '6' => [0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110],
        '7' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
        '8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        '9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100],

        'A' => [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'B' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110],
        'C' => [0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110],
        'D' => [0b11110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11110],
        'E' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
        'F' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
        'G' => [0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01111],
        'H' => [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'I' => [0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        'J' => [0b00111, 0b00010, 0b00010, 0b00010, 0b00010, 0b10010, 0b01100],
        'K' => [0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001],
        'L' => [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111],
        'M' => [0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001],
        'N' => [0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001],
        'O' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'P' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
        'Q' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101],
        'R' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
        'S' => [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
        'T' => [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        'U' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'V' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
        'W' => [0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001],
        'X' => [0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001],
        'Y' => [0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100],
        'Z' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111],

        'a' => [0b00000, 0b00000, 0b01110, 0b00001, 0b01111, 0b10001, 0b01111],
        'b' => [0b10000, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b11110],
        'c' => [0b00000, 0b00000, 0b01110, 0b10001, 0b10000, 0b10001, 0b01110],
        'd' => [0b00001, 0b00001, 0b01111, 0b10001, 0b10001, 0b10001, 0b01111],
        'e' => [0b00000, 0b00000, 0b01110, 0b10001, 0b11111, 0b10000, 0b01110],
        'f' => [0b00110, 0b01001, 0b01000, 0b11100, 0b01000, 0b01000, 0b01000],
        'g' => [0b00000, 0b01111, 0b10001, 0b10001, 0b01111, 0b00001, 0b01110],
        'h' => [0b10000, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b10001],
        'i' => [0b00100, 0b00000, 0b01100, 0b00100, 0b00100, 0b00100, 0b01110],
        'j' => [0b00010, 0b00000, 0b00110, 0b00010, 0b00010, 0b10010, 0b01100],
        'k' => [0b10000, 0b10000, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010],
        'l' => [0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        'm' => [0b00000, 0b00000, 0b11010, 0b10101, 0b10101, 0b10001, 0b10001],
        'n' => [0b00000, 0b00000, 0b11110, 0b10001, 0b10001, 0b10001, 0b10001],
        'o' => [0b00000, 0b00000, 0b01110, 0b10001, 0b10001, 0b10001, 0b01110],
        'p' => [0b00000, 0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000],
        'q' => [0b00000, 0b01111, 0b10001, 0b10001, 0b01111, 0b00001, 0b00001],
        'r' => [0b00000, 0b00000, 0b10110, 0b11001, 0b10000, 0b10000, 0b10000],
        's' => [0b00000, 0b00000, 0b01111, 0b10000, 0b01110, 0b00001, 0b11110],
        't' => [0b01000, 0b01000, 0b11100, 0b01000, 0b01000, 0b01001, 0b00110],
        'u' => [0b00000, 0b00000, 0b10001, 0b10001, 0b10001, 0b10011, 0b01101],
        'v' => [0b00000, 0b00000, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
        'w' => [0b00000, 0b00000, 0b10001, 0b10001, 0b10101, 0b10101, 0b01010],
        'x' => [0b00000, 0b00000, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001],
        'y' => [0b00000, 0b10001, 0b10001, 0b10001, 0b01111, 0b00001, 0b01110],
        'z' => [0b00000, 0b00000, 0b11111, 0b00010, 0b00100, 0b01000, 0b11111],

        '-' => [0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000],
        '.' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b01100, 0b01100],
        '_' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b11111],
        '\'' => [0b00100, 0b00100, 0b00100, 0b00000, 0b00000, 0b00000, 0b00000],
        ':' => [0b00000, 0b00100, 0b00100, 0b00000, 0b00100, 0b00100, 0b00000],
        '/' => [0b00001, 0b00010, 0b00010, 0b00100, 0b01000, 0b01000, 0b10000],
        _ => [0; 7],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osk_layout_rows_sum_to_ten_units() {
        for (i, row) in OSK_ROWS.iter().enumerate() {
            let sum: u32 = row.iter().map(|k| u32::from(k.width)).sum();
            assert_eq!(sum, 10, "row {i} width sum must be 10 units");
        }
    }

    #[test]
    fn osk_navigation_wraps_and_preserves_column_center() {
        let mut osk = OskState::default();
        assert_eq!(osk.cursor(), (1, 0)); // 'Q'

        // Wrap left from col 0 -> col 9 ('P')
        osk.move_cursor(-1, 0);
        assert_eq!(osk.cursor(), (1, 9));

        // Wrap right from col 9 -> col 0 ('Q')
        osk.move_cursor(1, 0);
        assert_eq!(osk.cursor(), (1, 0));

        // Move to 't' (row 1, col 4, center = 4.5) then down to bottom row (row 4)
        // SPACE covers units [4..6] (center 5.0) -> must land on SPACE (col 2).
        osk.move_cursor(4, 0);
        assert_eq!(osk.current_key().lower, 't');
        osk.move_cursor(0, 3);
        assert_eq!(osk.cursor(), (4, 2));
        assert_eq!(osk.current_key().special, OskSpecial::Space);

        // Move right twice -> Enter ('OK', col 4, center 9.0), wrap down -> row 0 col 8 or 9
        osk.move_cursor(2, 0);
        assert_eq!(osk.current_key().special, OskSpecial::Enter);
        osk.move_cursor(0, 1);
        assert_eq!(osk.cursor().0, 0);
        assert!(osk.cursor().1 >= 8);
    }

    #[test]
    fn osk_press_actions_and_shift_handling() {
        let mut osk = OskState::default();
        osk.set_visible(true);
        assert!(osk.is_visible());
        assert!(osk.is_shift());

        // Row 1 Col 0 = 'Q' (uppercase when shift=true)
        assert_eq!(
            osk.press_selected(),
            OskPressAction::Tap {
                vk: 0x51,
                with_shift: true
            }
        );

        // Toggle Shift -> lowercase 'q'
        osk.toggle_shift();
        assert!(!osk.is_shift());
        assert_eq!(
            osk.press_selected(),
            OskPressAction::Tap {
                vk: 0x51,
                with_shift: false
            }
        );

        // Underscore ('_', row 3, col 8) always needs Shift even when shift=false
        osk.move_cursor(8, 2);
        assert_eq!(osk.current_key().lower, '_');
        assert_eq!(
            osk.press_selected(),
            OskPressAction::Tap {
                vk: VK_OEM_MINUS,
                with_shift: true
            }
        );

        // Enter key closes OSK and returns TapAndClose(VK_RETURN)
        osk.move_cursor(0, 1); // lands on Enter (col 4)
        assert_eq!(osk.current_key().special, OskSpecial::Enter);
        assert_eq!(
            osk.press_selected(),
            OskPressAction::TapAndClose { vk: VK_RETURN }
        );
        assert!(!osk.is_visible());
    }

    #[test]
    fn osk_thai_cp874_and_language_toggle() {
        assert_eq!(unicode_to_cp874('ก'), Some(0xA1));
        assert_eq!(unicode_to_cp874('ฮ'), Some(0xCE));
        assert_eq!(unicode_to_cp874('เ'), Some(0xE0));
        assert_eq!(unicode_to_cp874('฿'), Some(0xDF));
        assert_eq!(unicode_to_cp874('A'), Some(0x41));

        let mut osk = OskState::new(true, None);
        assert_eq!(osk.lang(), OskLang::Th);
        assert!(!osk.is_shift());

        // Row 2 Col 2 = 'ก' -> CP874 0xA1
        osk.move_cursor(2, 1);
        assert_eq!(osk.current_key().lower, 'ก');
        assert_eq!(osk.press_selected(), OskPressAction::Char { ch: 0xA1 });

        // Toggle language -> EN
        osk.toggle_language();
        assert_eq!(osk.lang(), OskLang::En);
    }

    #[test]
    fn osk_render_panel_produces_expected_rgba_and_bumps_version() {
        let mut osk = OskState::default();
        assert!(osk.overlay(true).is_none());

        osk.set_visible(true);
        let ov1 = osk.overlay(true).expect("visible overlay");
        assert_eq!(ov1.width, OSK_PANEL_W);
        assert_eq!(ov1.height, OSK_PANEL_H);
        assert_eq!(ov1.rgba.len(), (OSK_PANEL_W * OSK_PANEL_H * 4) as usize);
        assert!(!ov1.top_docked);
        let v1 = ov1.version;
        assert!(ov1.rgba.iter().any(|&b| b != 0));

        // Calling overlay again without changes keeps exact same version.
        let ov2 = osk.overlay(true).expect("visible overlay");
        assert_eq!(ov2.version, v1);

        // Toggling dock position bumps version and sets top_docked.
        osk.toggle_dock_position();
        let ov3 = osk.overlay(true).expect("visible overlay");
        assert!(ov3.version > v1);
        assert!(ov3.top_docked);
    }
}
