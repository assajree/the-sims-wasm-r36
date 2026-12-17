//! Nostalgic Makin' Magic loading splash screen (`--splash-seconds N`) for Warm-Start mode.
//!
//! Displays the authentic `800x600` `setup.bmp` / `setupth.bmp` splash artwork, plays the
//! original `Music/Modes/Load/loadloop.wav` music via `AudioRingBuffer`, cycles iconic
//! The Sims 1 loading captions, and lets the user press `Start` at any time to jump
//! straight into the already-restored Neighborhood 1.

use crate::audio::{AudioRingBuffer, AUDIO_BLOCK_FRAMES};
use crate::display::{HostFrame, SdlGlesDisplay};
use crate::input::{InputQueue, SdlInputState};
use crate::smooth_pan::{FrameCameraMeta, GpuPanParams};
use crate::thai_font::ThaiTextRenderer;
use sims_runtime::audio::StereoBlock;
use sims_runtime::{DrawTextRequest, TextRenderer};
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

const PHRASES_EN: &[&str] = &[
    "Reticulating Splines",
    "Composing Melodic Euphony",
    "Generating Magic Beans",
    "Normalizing Social Network",
    "Calibrating Personality Matrix",
    "Polishing Crystal Balls",
    "Brewing Toadstool Soup",
    "Aligning Astral Charts",
    "Extracting Simoleon Essence",
    "Balancing Domestic Karma",
    "Warming Up SimAntics Engine",
    "Preparing Neighborhood...",
];

const PHRASES_TH: &[&str] = &[
    "กำลังแต่งเสียงประสานไพเราะ",
    "กำลังคำนวณมูลค่าของครอบครัว",
    "กำลังเพาะเมล็ดถั่ววิเศษ",
    "กำลังปรับสมดุลความสัมพันธ์ทางสังคม",
    "กำลังปรับเทียบตารางบุคลิกภาพ",
    "กำลังขัดเงาลูกแก้วพยากรณ์",
    "กำลังต้มซุปเห็ดพิษสูตรลับ",
    "กำลังจัดเรียงแผนภูมิดวงดาว",
    "กำลังสกัดแก่นแท้แห่งซิโมลีน",
    "กำลังปรับสมดุลกรรมภายในบ้าน",
    "กำลังเตรียมละแวกเพื่อนบ้าน...",
];

struct WavLoop {
    samples: Vec<i16>, // interleaved stereo PCM16
    channels: usize,
    src_rate: f64,
    pos: f64,
}

impl WavLoop {
    fn load(game_dir: &Path) -> Option<Self> {
        let candidates = [
            "Music/Modes/Load/loadloop.wav",
            "Music/Modes/Load/loadloop_mm.wav",
            "Music/Modes/Load/loadloop_cc.wav",
        ];
        let mut path_found: Option<PathBuf> = None;
        for rel in candidates {
            let p = game_dir.join(rel);
            if p.is_file() {
                path_found = Some(p);
                break;
            }
        }
        let path = path_found?;
        let data = fs::read(&path).ok()?;
        if data.len() < 44 || &data[0..4] != b"RIFF" || &data[8..12] != b"WAVE" {
            return None;
        }
        let mut pos = 12usize;
        let mut channels = 0usize;
        let mut rate = 0u32;
        let mut bits = 0u16;
        let mut pcm_bytes: Option<&[u8]> = None;
        while pos + 8 <= data.len() {
            let id = &data[pos..pos + 4];
            let sz = u32::from_le_bytes(data[pos + 4..pos + 8].try_into().ok()?) as usize;
            let body_start = pos + 8;
            let body_end = (body_start + sz).min(data.len());
            if id == b"fmt " && body_end - body_start >= 16 {
                let fmt = u16::from_le_bytes(data[body_start..body_start + 2].try_into().ok()?);
                if fmt != 1 {
                    return None; // PCM only
                }
                channels =
                    u16::from_le_bytes(data[body_start + 2..body_start + 4].try_into().ok()?)
                        as usize;
                rate = u32::from_le_bytes(data[body_start + 4..body_start + 8].try_into().ok()?);
                bits = u16::from_le_bytes(data[body_start + 14..body_start + 16].try_into().ok()?);
            } else if id == b"data" {
                pcm_bytes = Some(&data[body_start..body_end]);
            }
            pos = body_start + sz + (sz & 1);
        }
        if channels == 0 || rate == 0 || bits != 16 {
            return None;
        }
        let raw = pcm_bytes?;
        let mut samples = Vec::with_capacity(raw.len() / 2);
        for chunk in raw.chunks_exact(2) {
            samples.push(i16::from_le_bytes([chunk[0], chunk[1]]));
        }
        if samples.len() < channels * 2 {
            return None;
        }
        println!(
            "[splash] loaded {} ({} Hz, {}ch, {:.1}s)",
            path.display(),
            rate,
            channels,
            (samples.len() / channels) as f64 / f64::from(rate)
        );
        Some(Self {
            samples,
            channels,
            src_rate: f64::from(rate),
            pos: 0.0,
        })
    }

    fn render_block(&mut self, frames: usize, out_rate: u32, gain: f32) -> StereoBlock {
        let total_frames = self.samples.len() / self.channels;
        let step = self.src_rate / f64::from(out_rate.max(1));
        let mut left = Vec::with_capacity(frames);
        let mut right = Vec::with_capacity(frames);
        for _ in 0..frames {
            let i0 = (self.pos as usize) % total_frames;
            let i1 = (i0 + 1) % total_frames;
            let frac = (self.pos - self.pos.floor()) as f32;
            let (l0, r0) = self.frame_f32(i0);
            let (l1, r1) = self.frame_f32(i1);
            left.push((l0 + (l1 - l0) * frac) * gain);
            right.push((r0 + (r1 - r0) * frac) * gain);
            self.pos += step;
            if self.pos >= total_frames as f64 {
                self.pos -= total_frames as f64;
            }
        }
        StereoBlock { left, right }
    }

    #[inline]
    fn frame_f32(&self, idx: usize) -> (f32, f32) {
        let base = idx * self.channels;
        let l = f32::from(self.samples[base]) / 32768.0;
        let r = if self.channels >= 2 {
            f32::from(self.samples[base + 1]) / 32768.0
        } else {
            l
        };
        (l, r)
    }
}

/// Decode an 800x600 uncompressed 8-bit or 24-bit BMP into RGB565 pixels (`800*600*2` bytes).
fn load_splash_rgb565(game_dir: &Path, save_dir: &Path, lang: &str) -> Option<Vec<u8>> {
    let is_thai = lang.eq_ignore_ascii_case("thai");
    let candidates = if is_thai {
        vec![
            save_dir.join("vfs_splash_setupth.bmp.bmp"),
            save_dir.join("vfs_splash_setup.bmp.bmp"),
            game_dir.join("UIGraphics/Other/setupth.bmp"),
            game_dir.join("UIGraphics/Other/setup.bmp"),
        ]
    } else {
        vec![
            save_dir.join("vfs_splash_setup.bmp.bmp"),
            game_dir.join("UIGraphics/Other/setup.bmp"),
        ]
    };

    for path in candidates {
        let Ok(data) = fs::read(&path) else {
            continue;
        };
        if let Some(rgb565) = decode_bmp_to_rgb565_800x600(&data) {
            println!("[splash] loaded artwork {}", path.display());
            return Some(rgb565);
        }
    }
    None
}

fn decode_bmp_to_rgb565_800x600(data: &[u8]) -> Option<Vec<u8>> {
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
    if w != 800 || h != 600 || comp != 0 || bf_off > data.len() {
        return None;
    }

    let mut out = vec![0u8; 800 * 600 * 2];
    match bpp {
        8 => {
            let pal = &data[14 + bi_size..bf_off];
            let stride = (w + 3) & !3;
            for y in 0..h {
                let src_y = if top_down { y } else { h - 1 - y };
                let row = bf_off + src_y * stride;
                if row + w > data.len() {
                    return None;
                }
                for x in 0..w {
                    let idx = usize::from(data[row + x]) * 4;
                    let (b, g, r) = if idx + 2 < pal.len() {
                        (pal[idx], pal[idx + 1], pal[idx + 2])
                    } else {
                        (0, 0, 0)
                    };
                    let px = rgb888_to_565(r, g, b).to_le_bytes();
                    let dst = (y * 800 + x) * 2;
                    out[dst] = px[0];
                    out[dst + 1] = px[1];
                }
            }
            Some(out)
        }
        24 => {
            let stride = (w * 3 + 3) & !3;
            for y in 0..h {
                let src_y = if top_down { y } else { h - 1 - y };
                let row = bf_off + src_y * stride;
                if row + w * 3 > data.len() {
                    return None;
                }
                for x in 0..w {
                    let b = data[row + x * 3];
                    let g = data[row + x * 3 + 1];
                    let r = data[row + x * 3 + 2];
                    let px = rgb888_to_565(r, g, b).to_le_bytes();
                    let dst = (y * 800 + x) * 2;
                    out[dst] = px[0];
                    out[dst + 1] = px[1];
                }
            }
            Some(out)
        }
        _ => None,
    }
}

#[inline]
fn rgb888_to_565(r: u8, g: u8, b: u8) -> u16 {
    ((u16::from(r) >> 3) << 11) | ((u16::from(g) >> 2) << 5) | (u16::from(b) >> 3)
}

/// Minimal 5x7 uppercase/lowercase ASCII bitmap font (6x8 cell) for crisp splash captions.
fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1E],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        'a' => [0x00, 0x00, 0x0E, 0x01, 0x0F, 0x11, 0x0F],
        'b' => [0x10, 0x10, 0x1E, 0x11, 0x11, 0x11, 0x1E],
        'c' => [0x00, 0x00, 0x0E, 0x10, 0x10, 0x11, 0x0E],
        'd' => [0x01, 0x01, 0x0F, 0x11, 0x11, 0x11, 0x0F],
        'e' => [0x00, 0x00, 0x0E, 0x11, 0x1F, 0x10, 0x0E],
        'f' => [0x06, 0x09, 0x08, 0x1C, 0x08, 0x08, 0x08],
        'g' => [0x00, 0x00, 0x0F, 0x11, 0x0F, 0x01, 0x0E],
        'h' => [0x10, 0x10, 0x16, 0x19, 0x11, 0x11, 0x11],
        'i' => [0x04, 0x00, 0x0C, 0x04, 0x04, 0x04, 0x0E],
        'j' => [0x02, 0x00, 0x06, 0x02, 0x02, 0x12, 0x0C],
        'k' => [0x10, 0x10, 0x12, 0x14, 0x18, 0x14, 0x12],
        'l' => [0x0C, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'm' => [0x00, 0x00, 0x1A, 0x15, 0x15, 0x15, 0x15],
        'n' => [0x00, 0x00, 0x16, 0x19, 0x11, 0x11, 0x11],
        'o' => [0x00, 0x00, 0x0E, 0x11, 0x11, 0x11, 0x0E],
        'p' => [0x00, 0x00, 0x1E, 0x11, 0x1E, 0x10, 0x10],
        'q' => [0x00, 0x00, 0x0F, 0x11, 0x0F, 0x01, 0x01],
        'r' => [0x00, 0x00, 0x16, 0x19, 0x10, 0x10, 0x10],
        's' => [0x00, 0x00, 0x0E, 0x10, 0x0E, 0x01, 0x1E],
        't' => [0x08, 0x08, 0x1C, 0x08, 0x08, 0x09, 0x06],
        'u' => [0x00, 0x00, 0x11, 0x11, 0x11, 0x13, 0x0D],
        'v' => [0x00, 0x00, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'w' => [0x00, 0x00, 0x11, 0x11, 0x15, 0x15, 0x0A],
        'x' => [0x00, 0x00, 0x11, 0x0A, 0x04, 0x0A, 0x11],
        'y' => [0x00, 0x00, 0x11, 0x11, 0x0F, 0x01, 0x0E],
        'z' => [0x00, 0x00, 0x1F, 0x02, 0x04, 0x08, 0x1F],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '*' => [0x00, 0x15, 0x0E, 0x1F, 0x0E, 0x15, 0x00],
        '(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        ')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        '[' => [0x0E, 0x08, 0x08, 0x08, 0x08, 0x08, 0x0E],
        ']' => [0x0E, 0x02, 0x02, 0x02, 0x02, 0x02, 0x0E],
        _ => [0x00; 7],
    }
}

struct AlphaStrip {
    width: usize,
    height: usize,
    alpha: Vec<u8>,
}

fn render_bitmap_strip(text: &str, scale: usize) -> AlphaStrip {
    let adv = 6 * scale;
    let width = text.chars().count() * adv;
    let height = 7 * scale;
    let mut alpha = vec![0u8; width * height];
    for (ci, ch) in text.chars().enumerate() {
        let g = glyph_5x7(ch);
        let gx = ci * adv;
        for (row, &bits) in g.iter().enumerate() {
            for col in 0..5 {
                if (bits & (1 << (4 - col))) == 0 {
                    continue;
                }
                for dy in 0..scale {
                    let py = row * scale + dy;
                    for dx in 0..scale {
                        let px = gx + col * scale + dx;
                        if px < width && py < height {
                            alpha[py * width + px] = 255;
                        }
                    }
                }
            }
        }
    }
    AlphaStrip {
        width,
        height,
        alpha,
    }
}

fn render_ttf_strip(
    renderer: &ThaiTextRenderer,
    text: &str,
    font_px: i32,
    bold: bool,
    pad_right: usize,
) -> AlphaStrip {
    let out = renderer.draw_text(&DrawTextRequest {
        text,
        font_face: "Noto Looped Thai",
        font_height: -font_px,
        font_weight: if bold { 700 } else { 400 },
        font_italic: false,
        font_charset: 222,
        rect: [0, 0, 16384, font_px * 2],
        flags: 0x0020, // DT_SINGLELINE
        calc_only: false,
    });
    let bw = out.buf_width as usize;
    let bh = out.buf_height as usize;
    if bw == 0 || bh == 0 || out.alpha.len() < bw * bh {
        return AlphaStrip {
            width: 0,
            height: 0,
            alpha: Vec::new(),
        };
    }
    if pad_right == 0 {
        return AlphaStrip {
            width: bw,
            height: bh,
            alpha: out.alpha,
        };
    }
    let total_w = bw + pad_right;
    let mut padded = vec![0u8; total_w * bh];
    for y in 0..bh {
        padded[y * total_w..y * total_w + bw].copy_from_slice(&out.alpha[y * bw..(y + 1) * bw]);
    }
    AlphaStrip {
        width: total_w,
        height: bh,
        alpha: padded,
    }
}

#[inline(always)]
fn blend_rgb565_pixel(buf: &mut [u8], px: usize, py: usize, r: u8, g: u8, b: u8, a: u8) {
    if a == 0 || px >= 800 || py >= 600 {
        return;
    }
    let off = (py * 800 + px) * 2;
    if a == 255 {
        let c = rgb888_to_565(r, g, b).to_le_bytes();
        buf[off] = c[0];
        buf[off + 1] = c[1];
        return;
    }
    let bg = u16::from_le_bytes([buf[off], buf[off + 1]]);
    let bg_r = (((bg >> 11) & 31) * 255 + 15) / 31;
    let bg_g = (((bg >> 5) & 63) * 255 + 31) / 63;
    let bg_b = ((bg & 31) * 255 + 15) / 31;
    let au = u16::from(a);
    let inv = 255 - au;
    let out_r = ((u16::from(r) * au + bg_r * inv + 128) >> 8) as u8;
    let out_g = ((u16::from(g) * au + bg_g * inv + 128) >> 8) as u8;
    let out_b = ((u16::from(b) * au + bg_b * inv + 128) >> 8) as u8;
    let c = rgb888_to_565(out_r, out_g, out_b).to_le_bytes();
    buf[off] = c[0];
    buf[off + 1] = c[1];
}

#[allow(clippy::too_many_arguments)]
fn blit_strip_window(
    buf: &mut [u8],
    strip: &AlphaStrip,
    scroll_x: i32,
    win_x0: usize,
    win_x1: usize,
    dst_y0: usize,
    fg: (u8, u8, u8),
    shadow: (u8, u8, u8),
    fade_edge: usize,
    wrap: bool,
) {
    if strip.width == 0 || strip.height == 0 || win_x0 >= win_x1 {
        return;
    }
    let sw = strip.width as i32;
    for sy in 0..strip.height {
        let dy = dst_y0 + sy;
        if dy >= 599 {
            break;
        }
        let row_off = sy * strip.width;
        for dx in win_x0..win_x1 {
            let mut sx = (dx as i32 - win_x0 as i32) + scroll_x;
            if wrap {
                sx = sx.rem_euclid(sw);
            } else if sx < 0 || sx >= sw {
                continue;
            }
            let a = strip.alpha[row_off + sx as usize];
            if a == 0 {
                continue;
            }
            let mut eff_a = u32::from(a);
            if fade_edge > 0 {
                let dl = dx - win_x0;
                let dr = win_x1 - 1 - dx;
                let dmin = dl.min(dr);
                if dmin < fade_edge {
                    eff_a = eff_a * dmin as u32 / fade_edge as u32;
                }
            }
            let ea = eff_a as u8;
            if ea == 0 {
                continue;
            }
            blend_rgb565_pixel(buf, dx + 1, dy + 1, shadow.0, shadow.1, shadow.2, ea);
            blend_rgb565_pixel(buf, dx, dy, fg.0, fg.1, fg.2, ea);
        }
    }
}

fn splash_env_ms(name: &str, default_ms: u64, min_ms: u64, max_ms: u64) -> f64 {
    let ms = std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(default_ms)
        .clamp(min_ms, max_ms);
    ms as f64 / 1000.0
}

/// Display the nostalgic Makin' Magic splash screen + `loadloop.wav` music + cold-boot-style
/// centered marquee (`slide-in -> hold -> slide-out & handoff`) for `seconds` seconds, or until
/// the user presses `Start` (returns `true` if user requested quit).
#[allow(clippy::too_many_arguments)]
pub fn run_nostalgic_splash(
    disp: &mut SdlGlesDisplay,
    input_state: &mut SdlInputState,
    input_queue: &InputQueue,
    audio_ring: Option<&AudioRingBuffer>,
    game_dir: &Path,
    save_dir: &Path,
    font_dir: Option<&Path>,
    lang: &str,
    backend_tag: &str,
    seconds: u64,
) -> bool {
    if seconds == 0 {
        return false;
    }
    let Some(base_pixels) = load_splash_rgb565(game_dir, save_dir, lang) else {
        println!("[splash] no 800x600 splash artwork found; skipping nostalgic splash");
        return false;
    };

    let is_thai = lang.eq_ignore_ascii_case("thai");
    let thai_renderer = if is_thai {
        ThaiTextRenderer::load(font_dir, 0)
    } else {
        None
    };

    let ver_text = format!("v{} ({backend_tag})", env!("CARGO_PKG_VERSION"));
    // Always use the ASCII 5x7 bitmap font for the version badge because
    // NotoLoopedThai-Regular.ttf is Thai-only and renders Latin/digits as `.notdef` boxes.
    let ver_strip = render_bitmap_strip(&ver_text, 2);
    let (phrase_strips, hint_strip) = if let Some(ref tr) = thai_renderer {
        let strips: Vec<AlphaStrip> = PHRASES_TH
            .iter()
            .map(|p| render_ttf_strip(tr, p, 16, false, 0))
            .collect();
        (
            strips,
            render_ttf_strip(tr, "กดปุ่ม สตาร์ท เพื่อข้าม", 14, false, 0),
        )
    } else {
        let strips: Vec<AlphaStrip> = PHRASES_EN
            .iter()
            .map(|p| render_bitmap_strip(p, 2))
            .collect();
        (strips, render_bitmap_strip("[START] Skip", 1))
    };

    let mut wav = WavLoop::load(game_dir);
    let mut frame = HostFrame {
        width: 800,
        height: 600,
        pitch: 1600,
        format: 16,
        pixels: base_pixels.clone(),
        world_pixels: None,
        hud_mask: None,
        world_height: 600,
        seq: 1,
        cam: FrameCameraMeta::default(),
    };

    // Draw static overlays once onto `frame.pixels`:
    // 1) Centered skip hint at cold-boot copyright Y position.
    let hint_y = if thai_renderer.is_some() { 534 } else { 538 };
    let hint_x = 800usize.saturating_sub(hint_strip.width) / 2;
    blit_strip_window(
        &mut frame.pixels,
        &hint_strip,
        0,
        hint_x,
        (hint_x + hint_strip.width + 2).min(800),
        hint_y,
        (195, 208, 238),
        (10, 14, 40),
        0,
        false,
    );

    // 2) Top-left version + backend badge (14px bitmap font).
    let ver_y = 14usize;
    let ver_x = 16usize;
    blit_strip_window(
        &mut frame.pixels,
        &ver_strip,
        0,
        ver_x,
        (ver_x + ver_strip.width + 2).min(800),
        ver_y,
        (195, 208, 238),
        (10, 14, 40),
        0,
        false,
    );

    // Clear any stale Start press from playfe launcher button release.
    let _ = input_state.take_start_pressed();

    let total_dur = Duration::from_secs(seconds);
    let slide_s = splash_env_ms("SIMS_SPLASH_SLIDE_MS", 1800, 100, 5000);
    let hold_s = splash_env_ms("SIMS_SPLASH_HOLD_MS", 1500, 0, 10000);
    let t0 = Instant::now();
    let marquee_y: usize = if thai_renderer.is_some() { 570 } else { 572 };
    let band_y0 = marquee_y.saturating_sub(4);
    let band_byte_start = band_y0 * 800 * 2;
    let win_x0 = 24usize;
    let win_x1 = 776usize;
    let center_x = ((win_x0 + win_x1) / 2) as f64;
    let n_phrases = phrase_strips.len();

    println!(
        "[splash] showing nostalgic splash for {seconds}s (slide={:.2}s, hold={:.2}s, press Start to skip)",
        slide_s, hold_s
    );

    loop {
        let elapsed = t0.elapsed();
        if elapsed >= total_dur {
            break;
        }

        // Poll input for Start skip or Select+Start quit (ignore first 400ms to avoid launcher bounce).
        let (win_w, win_h) = disp.window_size();
        if input_state.poll(input_queue, win_w, win_h, 0.033) {
            if let Some(ring) = audio_ring {
                ring.clear();
            }
            return true;
        }
        if elapsed >= Duration::from_millis(400) && input_state.take_start_pressed() {
            println!("[splash] skipped by Start at {:.2}s", elapsed.as_secs_f64());
            break;
        }
        // Discard any accidental clicks/keys queued during splash so Neighborhood starts clean.
        let _ = input_queue.drain_all();

        // Feed loadloop.wav into SDL2 audio ring buffer (with smooth 0.3s fade-out at the end).
        if let (Some(ring), Some(w)) = (audio_ring, wav.as_mut()) {
            let rem_s = total_dur.saturating_sub(elapsed).as_secs_f32();
            let gain = if rem_s < 0.3 {
                (rem_s / 0.3).clamp(0.0, 1.0) * 0.75
            } else {
                0.75
            };
            let mut mixed = 0;
            while ring.needs_refill() && mixed < 2 {
                let block = w.render_block(AUDIO_BLOCK_FRAMES as usize, ring.sample_rate(), gain);
                ring.push_block(&block);
                mixed += 1;
            }
        }

        // Restore only the bottom marquee band (below centered hint) instead of all 960 KiB.
        frame.pixels[band_byte_start..].copy_from_slice(&base_pixels[band_byte_start..]);

        // Cold-boot-style marquee: slide in from right -> hold centered -> slide out left as next enters.
        if n_phrases > 0 {
            let es = elapsed.as_secs_f64();
            let cycle = hold_s + slide_s;
            let draw_at_x = |buf: &mut [u8], strip: &AlphaStrip, dst_x: f64| {
                let scroll_x = (win_x0 as i32) - (dst_x.round() as i32);
                blit_strip_window(
                    buf,
                    strip,
                    scroll_x,
                    win_x0,
                    win_x1,
                    marquee_y,
                    (255, 255, 255),
                    (12, 16, 48),
                    24,
                    false,
                );
            };
            if es < slide_s {
                let p = (es / slide_s).clamp(0.0, 1.0);
                let s0 = &phrase_strips[0];
                let x_in = win_x1 as f64;
                let x_center = center_x - (s0.width as f64) * 0.5;
                draw_at_x(&mut frame.pixels, s0, x_in + (x_center - x_in) * p);
            } else if cycle > 0.0 {
                let t = es - slide_s;
                let idx = ((t / cycle) as usize) % n_phrases;
                let phase_t = t - ((t / cycle).floor() * cycle);
                let curr = &phrase_strips[idx];
                let curr_center = center_x - (curr.width as f64) * 0.5;
                if phase_t < hold_s {
                    draw_at_x(&mut frame.pixels, curr, curr_center);
                } else {
                    let p = ((phase_t - hold_s) / slide_s).clamp(0.0, 1.0);
                    let curr_out = (win_x0 as f64) - (curr.width as f64);
                    draw_at_x(
                        &mut frame.pixels,
                        curr,
                        curr_center + (curr_out - curr_center) * p,
                    );
                    let next = &phrase_strips[(idx + 1) % n_phrases];
                    let x_in = win_x1 as f64;
                    let next_center = center_x - (next.width as f64) * 0.5;
                    draw_at_x(
                        &mut frame.pixels,
                        next,
                        x_in + (next_center - x_in) * p,
                    );
                }
            }
        }

        frame.seq += 1;
        disp.present(&frame, [0.0, 0.0, 1.0, 1.0], GpuPanParams::default(), None, None);
        thread::sleep(Duration::from_millis(25));
    }

    if let Some(ring) = audio_ring {
        ring.clear();
    }
    false
}
