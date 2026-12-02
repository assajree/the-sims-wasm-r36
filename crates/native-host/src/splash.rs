//! Nostalgic Makin' Magic loading splash screen (`--splash-seconds N`) for Warm-Start mode.
//!
//! Displays the authentic `800x600` `setup.bmp` / `setupth.bmp` splash artwork, plays the
//! original `Music/Modes/Load/loadloop.wav` music via `AudioRingBuffer`, cycles iconic
//! The Sims 1 loading captions, and lets the user press `Start` at any time to jump
//! straight into the already-restored Neighborhood 1.

use crate::audio::{AudioRingBuffer, AUDIO_BLOCK_FRAMES};
use crate::display::{HostFrame, SdlGlesDisplay};
use crate::input::{InputQueue, SdlInputState};
use sims_runtime::audio::StereoBlock;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

const PHRASES: &[&str] = &[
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
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        '[' => [0x0E, 0x08, 0x08, 0x08, 0x08, 0x08, 0x0E],
        ']' => [0x0E, 0x02, 0x02, 0x02, 0x02, 0x02, 0x0E],
        _ => [0x00; 7],
    }
}

fn draw_text_rgb565(
    buf: &mut [u8],
    x0: usize,
    y0: usize,
    text: &str,
    scale: usize,
    color: u16,
    shadow: u16,
) {
    let adv = 6 * scale;
    let color_b = color.to_le_bytes();
    let shadow_b = shadow.to_le_bytes();
    for (ci, ch) in text.chars().enumerate() {
        let g = glyph_5x7(ch);
        let gx = x0 + ci * adv;
        for (row, &bits) in g.iter().enumerate() {
            for col in 0..5 {
                if (bits & (1 << (4 - col))) == 0 {
                    continue;
                }
                for dy in 0..scale {
                    for dx in 0..scale {
                        // Drop shadow (+1, +1)
                        let sx = gx + col * scale + dx + 1;
                        let sy = y0 + row * scale + dy + 1;
                        if sx < 800 && sy < 600 {
                            let off = (sy * 800 + sx) * 2;
                            buf[off] = shadow_b[0];
                            buf[off + 1] = shadow_b[1];
                        }
                        let px = gx + col * scale + dx;
                        let py = y0 + row * scale + dy;
                        if px < 800 && py < 600 {
                            let off = (py * 800 + px) * 2;
                            buf[off] = color_b[0];
                            buf[off + 1] = color_b[1];
                        }
                    }
                }
            }
        }
    }
}

/// Display the nostalgic Makin' Magic splash screen + `loadloop.wav` music + cycling captions
/// for `seconds` seconds, or until the user presses `Start` (returns `true` if user requested quit).
#[allow(clippy::too_many_arguments)]
pub fn run_nostalgic_splash(
    disp: &mut SdlGlesDisplay,
    input_state: &mut SdlInputState,
    input_queue: &InputQueue,
    audio_ring: Option<&AudioRingBuffer>,
    game_dir: &Path,
    save_dir: &Path,
    lang: &str,
    seconds: u64,
) -> bool {
    if seconds == 0 {
        return false;
    }
    let Some(base_pixels) = load_splash_rgb565(game_dir, save_dir, lang) else {
        println!("[splash] no 800x600 splash artwork found; skipping nostalgic splash");
        return false;
    };

    let mut wav = WavLoop::load(game_dir);
    let mut frame = HostFrame {
        width: 800,
        height: 600,
        pitch: 1600,
        format: 16,
        pixels: base_pixels.clone(),
        seq: 1,
    };

    // Clear any stale Start press from playfe launcher button release.
    let _ = input_state.take_start_pressed();

    let total_dur = Duration::from_secs(seconds);
    let t0 = Instant::now();
    let mut last_phrase_idx: Option<usize> = None;

    println!("[splash] showing nostalgic splash for {seconds}s (press Start to skip)");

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

        // Update cycling caption every 2.5 seconds.
        let phrase_idx = ((elapsed.as_secs_f64() / 2.5) as usize) % PHRASES.len();
        if last_phrase_idx != Some(phrase_idx) {
            last_phrase_idx = Some(phrase_idx);
            frame.pixels.copy_from_slice(&base_pixels);
            let phrase = PHRASES[phrase_idx];
            let scale = 2usize;
            let text_w = phrase.len() * 6 * scale;
            let x = (800usize.saturating_sub(text_w)) / 2;
            draw_text_rgb565(
                &mut frame.pixels,
                x,
                548,
                phrase,
                scale,
                rgb888_to_565(255, 255, 255),
                rgb888_to_565(12, 16, 48),
            );
            // Subtle bottom-right skip hint
            let hint = "[START] Skip";
            let hw = hint.len() * 6;
            draw_text_rgb565(
                &mut frame.pixels,
                788 - hw,
                580,
                hint,
                1,
                rgb888_to_565(180, 195, 230),
                rgb888_to_565(10, 14, 40),
            );
            frame.seq += 1;
        }

        disp.present(&frame, [0.0, 0.0, 1.0, 1.0], None);
        thread::sleep(Duration::from_millis(25));
    }

    if let Some(ring) = audio_ring {
        ring.clear();
    }
    false
}
