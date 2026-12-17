//! Pure-Rust Thai & Latin GDI DrawTextA shaper/rasterizer (`rustybuzz` + `ab_glyph_rasterizer`).
//!
//! Uses `NotoLoopedThai-Regular.ttf` (and optional `NotoLoopedThai-Bold.ttf`) with full
//! OpenType GSUB/GPOS shaping so Thai combining vowels, tone marks, and tall consonants
//! (`ป`, `ฝ`, `ฟ`, `ญ`, `ฐ`) render cleanly into Win32 GDI DIBSections without C FreeType deps.

use ab_glyph_rasterizer::{point, Rasterizer};
use rustybuzz::ttf_parser::{GlyphId, OutlineBuilder};
use rustybuzz::{Face, UnicodeBuffer};
use sims_runtime::{DrawTextOutput, DrawTextRequest, TextRenderer};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const MAX_GLYPH_CACHE: usize = 2048;

const DT_CENTER: u32 = 0x0001;
const DT_RIGHT: u32 = 0x0002;
const DT_VCENTER: u32 = 0x0004;
const DT_BOTTOM: u32 = 0x0008;
const DT_WORDBREAK: u32 = 0x0010;
const DT_SINGLELINE: u32 = 0x0020;

#[derive(Hash, Eq, PartialEq, Clone, Copy)]
struct GlyphKey {
    bold: bool,
    glyph_id: u16,
    px_q2: u16, // pixel size * 4
}

#[derive(Clone)]
struct CachedGlyph {
    offset_x: i32,
    offset_y: i32, // relative to baseline (negative = above baseline)
    width: u32,
    height: u32,
    alpha: Vec<u8>,
}

struct OutlineSink {
    rasterizer: Rasterizer,
    scale: f32,
    origin_x: f32,
    origin_y: f32,
    cur_x: f32,
    cur_y: f32,
    start_x: f32,
    start_y: f32,
}

impl OutlineSink {
    #[inline]
    fn map(&self, x: f32, y: f32) -> (f32, f32) {
        (x * self.scale - self.origin_x, self.origin_y - y * self.scale)
    }
}

impl OutlineBuilder for OutlineSink {
    fn move_to(&mut self, x: f32, y: f32) {
        let (mx, my) = self.map(x, y);
        self.cur_x = mx;
        self.cur_y = my;
        self.start_x = mx;
        self.start_y = my;
    }

    fn line_to(&mut self, x: f32, y: f32) {
        let (nx, ny) = self.map(x, y);
        self.rasterizer
            .draw_line(point(self.cur_x, self.cur_y), point(nx, ny));
        self.cur_x = nx;
        self.cur_y = ny;
    }

    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        let (c1x, c1y) = self.map(x1, y1);
        let (nx, ny) = self.map(x, y);
        self.rasterizer.draw_quad(
            point(self.cur_x, self.cur_y),
            point(c1x, c1y),
            point(nx, ny),
        );
        self.cur_x = nx;
        self.cur_y = ny;
    }

    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        let (c1x, c1y) = self.map(x1, y1);
        let (c2x, c2y) = self.map(x2, y2);
        let (nx, ny) = self.map(x, y);
        self.rasterizer.draw_cubic(
            point(self.cur_x, self.cur_y),
            point(c1x, c1y),
            point(c2x, c2y),
            point(nx, ny),
        );
        self.cur_x = nx;
        self.cur_y = ny;
    }

    fn close(&mut self) {
        if (self.cur_x - self.start_x).abs() > 1e-4 || (self.cur_y - self.start_y).abs() > 1e-4 {
            self.rasterizer.draw_line(
                point(self.cur_x, self.cur_y),
                point(self.start_x, self.start_y),
            );
            self.cur_x = self.start_x;
            self.cur_y = self.start_y;
        }
    }
}

pub struct ThaiTextRenderer {
    regular_data: Vec<u8>,
    bold_data: Option<Vec<u8>>,
    size_boost: i32,
    cache: Mutex<HashMap<GlyphKey, CachedGlyph>>,
}

impl ThaiTextRenderer {
    /// Locate and load `NotoLoopedThai-Regular.ttf` (+ optional Bold) from candidate directories.
    pub fn load(font_dir: Option<&Path>, size_boost: i32) -> Option<Arc<Self>> {
        let mut search_dirs: Vec<PathBuf> = Vec::new();
        if let Some(dir) = font_dir {
            search_dirs.push(dir.to_path_buf());
        }
        if let Ok(exe) = std::env::current_exe() {
            if let Some(parent) = exe.parent() {
                search_dirs.push(parent.join("fonts"));
            }
        }
        search_dirs.push(PathBuf::from("fonts"));
        search_dirs.push(PathBuf::from("ports/sims/fonts"));
        search_dirs.push(PathBuf::from("/usr/share/fonts/truetype/noto"));

        let regular_names = [
            "NotoLoopedThai-Regular.ttf",
            "NotoSansThai-Regular.ttf",
            "NotoSerifThai-Regular.ttf",
        ];
        let bold_names = [
            "NotoLoopedThai-Bold.ttf",
            "NotoSansThai-Bold.ttf",
            "NotoSerifThai-Bold.ttf",
        ];

        let mut regular_path = None;
        let mut bold_path = None;
        for dir in &search_dirs {
            if regular_path.is_none() {
                for name in &regular_names {
                    let p = dir.join(name);
                    if p.is_file() {
                        regular_path = Some(p);
                        break;
                    }
                }
            }
            if bold_path.is_none() {
                for name in &bold_names {
                    let p = dir.join(name);
                    if p.is_file() {
                        bold_path = Some(p);
                        break;
                    }
                }
            }
        }

        let reg_p = regular_path?;
        let regular_data = std::fs::read(&reg_p).ok()?;
        // Validate face parses cleanly.
        Face::from_slice(&regular_data, 0)?;

        let bold_data = bold_path.and_then(|p| {
            let data = std::fs::read(&p).ok()?;
            Face::from_slice(&data, 0)?;
            println!("[thai-font] loaded bold font: {}", p.display());
            Some(data)
        });

        println!(
            "[thai-font] loaded regular font: {} (size_boost={:+})",
            reg_p.display(),
            size_boost
        );

        Some(Arc::new(Self {
            regular_data,
            bold_data,
            size_boost,
            cache: Mutex::new(HashMap::with_capacity(256)),
        }))
    }

    fn face(&self, bold: bool) -> (Face<'_>, bool) {
        if bold {
            if let Some(ref data) = self.bold_data {
                if let Some(f) = Face::from_slice(data, 0) {
                    return (f, true);
                }
            }
        }
        (
            Face::from_slice(&self.regular_data, 0).expect("validated font face"),
            false,
        )
    }

    fn resolve_px(&self, font_height: i32) -> f32 {
        let base = if font_height < 0 {
            (-font_height) as f32
        } else if font_height > 0 {
            (font_height as f32 * 0.84).max(8.0)
        } else {
            14.0
        };
        (base + self.size_boost as f32).clamp(8.0, 72.0)
    }

    fn rasterize_glyph(
        &self,
        face: &Face<'_>,
        used_bold: bool,
        glyph_id: u16,
        px: f32,
        scale: f32,
    ) -> CachedGlyph {
        let key = GlyphKey {
            bold: used_bold,
            glyph_id,
            px_q2: (px * 4.0).round() as u16,
        };
        if let Ok(guard) = self.cache.lock() {
            if let Some(cached) = guard.get(&key) {
                return cached.clone();
            }
        }

        let gid = GlyphId(glyph_id);
        let glyph = match face.glyph_bounding_box(gid) {
            Some(bb) => {
                let min_x = (bb.x_min as f32 * scale).floor();
                let max_x = (bb.x_max as f32 * scale).ceil();
                let min_y = (bb.y_min as f32 * scale).floor();
                let max_y = (bb.y_max as f32 * scale).ceil();
                let w = ((max_x - min_x) as i32).max(1) as usize;
                let h = ((max_y - min_y) as i32).max(1) as usize;
                let mut sink = OutlineSink {
                    rasterizer: Rasterizer::new(w, h),
                    scale,
                    origin_x: min_x,
                    origin_y: max_y,
                    cur_x: 0.0,
                    cur_y: 0.0,
                    start_x: 0.0,
                    start_y: 0.0,
                };
                face.outline_glyph(gid, &mut sink);
                let mut alpha = vec![0u8; w * h];
                sink.rasterizer.for_each_pixel(|idx, cov| {
                    let v = (cov * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                    alpha[idx] = v;
                });
                CachedGlyph {
                    offset_x: min_x as i32,
                    offset_y: -(max_y as i32),
                    width: w as u32,
                    height: h as u32,
                    alpha,
                }
            }
            None => CachedGlyph {
                offset_x: 0,
                offset_y: 0,
                width: 0,
                height: 0,
                alpha: Vec::new(),
            },
        };

        if let Ok(mut guard) = self.cache.lock() {
            if guard.len() >= MAX_GLYPH_CACHE {
                guard.clear();
            }
            guard.insert(key, glyph.clone());
        }
        glyph
    }

    fn shape_line(&self, face: &Face<'_>, line: &str, scale: f32) -> (Vec<ShapedGlyph>, f32) {
        if line.is_empty() {
            return (Vec::new(), 0.0);
        }
        let mut buf = UnicodeBuffer::new();
        buf.push_str(line);
        buf.guess_segment_properties();
        let output = rustybuzz::shape(face, &[], buf);
        let infos = output.glyph_infos();
        let positions = output.glyph_positions();
        let mut glyphs = Vec::with_capacity(infos.len());
        let mut pen_x = 0.0f32;
        for (info, pos) in infos.iter().zip(positions.iter()) {
            let x = pen_x + pos.x_offset as f32 * scale;
            let y = -(pos.y_offset as f32 * scale);
            glyphs.push(ShapedGlyph {
                glyph_id: info.glyph_id as u16,
                x,
                y,
            });
            pen_x += pos.x_advance as f32 * scale;
        }
        (glyphs, pen_x)
    }

    /// Rasterize a single Unicode glyph centered inside `(box_x, box_y, box_w, box_h)`
    /// on an RGBA8 buffer (used for Thai keycap labels on the OSK).
    #[allow(clippy::too_many_arguments)]
    pub fn rasterize_centered_glyph(
        &self,
        ch: char,
        px_size: f32,
        dst: &mut [u8],
        buf_w: usize,
        buf_h: usize,
        box_x: usize,
        box_y: usize,
        box_w: usize,
        box_h: usize,
        fg: [u8; 4],
    ) -> bool {
        let (face, used_bold) = self.face(false);
        let Some(gid) = face.glyph_index(ch) else {
            return false;
        };
        if gid.0 == 0 {
            return false;
        }
        let upem = face.units_per_em().max(1) as f32;
        let scale = px_size / upem;
        let glyph = self.rasterize_glyph(&face, used_bold, gid.0, px_size, scale);
        if glyph.width == 0 || glyph.height == 0 {
            return false;
        }
        let gw = glyph.width as usize;
        let gh = glyph.height as usize;
        let ox = box_x + box_w.saturating_sub(gw) / 2;
        let oy = box_y + box_h.saturating_sub(gh) / 2;
        let fg_a = fg[3] as u32;
        for gy in 0..gh {
            let py = oy + gy;
            if py >= buf_h {
                break;
            }
            for gx in 0..gw {
                let px = ox + gx;
                if px >= buf_w {
                    break;
                }
                let a = (glyph.alpha[gy * gw + gx] as u32 * fg_a + 127) / 255;
                if a == 0 {
                    continue;
                }
                let off = (py * buf_w + px) * 4;
                if a >= 255 {
                    dst[off..off + 4].copy_from_slice(&[fg[0], fg[1], fg[2], 255]);
                } else {
                    let inv = 255 - a;
                    dst[off] = ((fg[0] as u32 * a + dst[off] as u32 * inv + 127) / 255) as u8;
                    dst[off + 1] =
                        ((fg[1] as u32 * a + dst[off + 1] as u32 * inv + 127) / 255) as u8;
                    dst[off + 2] =
                        ((fg[2] as u32 * a + dst[off + 2] as u32 * inv + 127) / 255) as u8;
                    dst[off + 3] = 255;
                }
            }
        }
        true
    }

    fn measure_width(&self, face: &Face<'_>, text: &str, scale: f32) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        let mut buf = UnicodeBuffer::new();
        buf.push_str(text);
        buf.guess_segment_properties();
        let output = rustybuzz::shape(face, &[], buf);
        let adv: i32 = output.glyph_positions().iter().map(|p| p.x_advance).sum();
        adv as f32 * scale
    }

    fn wrap_paragraph(&self, face: &Face<'_>, para: &str, max_w: f32, scale: f32) -> Vec<String> {
        if para.is_empty() || max_w <= 0.0 || self.measure_width(face, para, scale) <= max_w {
            return vec![para.to_owned()];
        }
        // Split into grapheme-safe Thai/Latin clusters so combining vowels & tone marks never detach.
        let clusters = split_clusters(para);
        let mut lines = Vec::new();
        let mut current = String::new();
        let mut i = 0;
        while i < clusters.len() {
            // Collect next whitespace-delimited token if possible.
            let start = i;
            if clusters[i].chars().all(|c| c.is_whitespace()) {
                let ws = clusters[i];
                let candidate = format!("{current}{ws}");
                if self.measure_width(face, &candidate, scale) <= max_w {
                    current = candidate;
                } else if !current.is_empty() {
                    lines.push(current.trim_end().to_owned());
                    current.clear();
                }
                i += 1;
                continue;
            }
            while i < clusters.len() && !clusters[i].chars().all(|c| c.is_whitespace()) {
                i += 1;
            }
            let word: String = clusters[start..i].concat();
            let candidate = format!("{current}{word}");
            if self.measure_width(face, &candidate, scale) <= max_w {
                current = candidate;
                continue;
            }
            // If current line already has text and the word fits on a fresh line, break before word.
            if !current.trim_end().is_empty() && self.measure_width(face, &word, scale) <= max_w {
                lines.push(current.trim_end().to_owned());
                current = word;
                continue;
            }
            // Word itself is wider than max_w (common in unspaced Thai sentences): break by cluster.
            for cluster in &clusters[start..i] {
                let cand = format!("{current}{cluster}");
                if !current.is_empty() && self.measure_width(face, &cand, scale) > max_w {
                    lines.push(current.trim_end().to_owned());
                    current.clear();
                }
                current.push_str(cluster);
            }
        }
        if !current.is_empty() || lines.is_empty() {
            lines.push(current.trim_end().to_owned());
        }
        lines
    }
}

struct ShapedGlyph {
    glyph_id: u16,
    x: f32,
    y: f32,
}

#[inline]
fn is_thai_combining(ch: char) -> bool {
    matches!(
        ch as u32,
        0x0e31 | 0x0e34..=0x0e3a | 0x0e47..=0x0e4e | 0x0300..=0x036f
    )
}

fn split_clusters(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut iter = s.char_indices().peekable();
    while let Some((idx, ch)) = iter.next() {
        if idx > start && !is_thai_combining(ch) {
            out.push(&s[start..idx]);
            start = idx;
        }
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

impl TextRenderer for ThaiTextRenderer {
    fn draw_text(&self, req: &DrawTextRequest<'_>) -> DrawTextOutput {
        let want_bold = req.font_weight >= 600;
        let (face, used_bold) = self.face(want_bold);
        let px = self.resolve_px(req.font_height);
        let upem = face.units_per_em().max(1) as f32;
        let scale = px / upem;

        let ascender = (face.ascender() as f32 * scale).ceil().max(px * 0.78);
        let descender = (-face.descender() as f32 * scale).ceil().max(px * 0.22);
        let line_height = (ascender + descender).ceil() as i32;
        let baseline_offset = ascender.ceil() as i32;

        let single = (req.flags & DT_SINGLELINE) != 0;
        let wordbreak = (req.flags & DT_WORDBREAK) != 0;
        let rect_w = (req.rect[2] - req.rect[0]).max(0);
        let rect_h = (req.rect[3] - req.rect[1]).max(0);

        let lines: Vec<String> = if single {
            vec![req.text.replace(['\r', '\n'], " ")]
        } else {
            let mut result = Vec::new();
            for raw_para in req.text.split('\n') {
                let para = raw_para.strip_suffix('\r').unwrap_or(raw_para);
                if wordbreak && rect_w > 0 {
                    result.extend(self.wrap_paragraph(&face, para, rect_w as f32, scale));
                } else {
                    result.push(para.to_owned());
                }
            }
            if result.is_empty() {
                result.push(String::new());
            }
            result
        };

        let mut shaped_lines = Vec::with_capacity(lines.len());
        let mut max_line_w = 0.0f32;
        for line in &lines {
            let (glyphs, w) = self.shape_line(&face, line, scale);
            max_line_w = max_line_w.max(w);
            shaped_lines.push((glyphs, w));
        }

        let total_w = max_line_w.ceil() as i32;
        let total_h = (shaped_lines.len() as i32) * line_height;

        if req.calc_only {
            return DrawTextOutput {
                width: total_w,
                height: total_h,
                ..Default::default()
            };
        }

        let start_y = if single && (req.flags & DT_VCENTER) != 0 && rect_h > 0 {
            req.rect[1] + (rect_h - total_h) / 2
        } else if single && (req.flags & DT_BOTTOM) != 0 && rect_h > 0 {
            req.rect[3] - total_h
        } else {
            req.rect[1]
        };

        // First pass: collect rasterized glyphs and compute exact bounding box in DC coords.
        struct PlacedGlyph {
            dst_x: i32,
            dst_y: i32,
            glyph: CachedGlyph,
        }
        let mut placed = Vec::new();
        let mut min_x = i32::MAX;
        let mut min_y = i32::MAX;
        let mut max_x = i32::MIN;
        let mut max_y = i32::MIN;

        for (line_idx, (glyphs, line_w)) in shaped_lines.iter().enumerate() {
            let lw = line_w.ceil() as i32;
            let line_x = if (req.flags & DT_CENTER) != 0 && rect_w > 0 {
                req.rect[0] + (rect_w - lw) / 2
            } else if (req.flags & DT_RIGHT) != 0 && rect_w > 0 {
                req.rect[2] - lw
            } else {
                req.rect[0]
            };
            let baseline_y = start_y + (line_idx as i32) * line_height + baseline_offset;

            for g in glyphs {
                let cg = self.rasterize_glyph(&face, used_bold, g.glyph_id, px, scale);
                if cg.width == 0 || cg.height == 0 {
                    continue;
                }
                let dx = line_x + g.x.round() as i32 + cg.offset_x;
                let dy = baseline_y + g.y.round() as i32 + cg.offset_y;
                min_x = min_x.min(dx);
                min_y = min_y.min(dy);
                max_x = max_x.max(dx + cg.width as i32);
                max_y = max_y.max(dy + cg.height as i32);
                placed.push(PlacedGlyph {
                    dst_x: dx,
                    dst_y: dy,
                    glyph: cg,
                });
            }
        }

        if placed.is_empty() || max_x <= min_x || max_y <= min_y {
            return DrawTextOutput {
                width: total_w,
                height: total_h,
                ..Default::default()
            };
        }

        let buf_w = (max_x - min_x) as usize;
        let buf_h = (max_y - min_y) as usize;
        let mut alpha = vec![0u8; buf_w * buf_h];

        for pg in placed {
            let ox = (pg.dst_x - min_x) as usize;
            let oy = (pg.dst_y - min_y) as usize;
            let gw = pg.glyph.width as usize;
            let gh = pg.glyph.height as usize;
            for gy in 0..gh {
                let dst_row = (oy + gy) * buf_w + ox;
                let src_row = gy * gw;
                for gx in 0..gw {
                    let s = pg.glyph.alpha[src_row + gx];
                    if s == 0 {
                        continue;
                    }
                    let d = alpha[dst_row + gx];
                    // Porter-Duff over for smooth overlapping Thai combining marks.
                    let combined = u16::from(d) + u16::from(s) - (u16::from(d) * u16::from(s)) / 255;
                    alpha[dst_row + gx] = combined.min(255) as u8;
                }
            }
        }

        DrawTextOutput {
            width: total_w,
            height: total_h,
            origin_x: min_x,
            origin_y: min_y,
            buf_width: buf_w as u32,
            buf_height: buf_h as u32,
            alpha,
        }
    }
}
