//! Original DIB validation/layout and text blitting into guest-backed DIB sections.
use super::text_render::DrawTextOutput;
use super::*;
use crate::{Error, GuestMemory, Process, Result};

#[derive(serde::Serialize, serde::Deserialize, Clone)]
pub(crate) struct Bitmap {
    pub(crate) address: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) stride: u32,
    pub(crate) bpp: u32,
    #[serde(default)]
    pub(crate) top_down: bool,
    #[serde(default = "default_rgb555_masks")]
    pub(crate) masks: [u32; 3],
    #[serde(default)]
    pub(crate) palette: Vec<[u8; 4]>,
}

fn default_rgb555_masks() -> [u32; 3] {
    [0x7c00, 0x03e0, 0x001f]
}

#[inline]
fn colorref_rgb(c: u32) -> (u8, u8, u8) {
    ((c & 0xff) as u8, ((c >> 8) & 0xff) as u8, ((c >> 16) & 0xff) as u8)
}

#[inline]
fn rgb_luma(r: u8, g: u8, b: u8) -> u8 {
    (((u32::from(r) * 77) + (u32::from(g) * 150) + (u32::from(b) * 29)) >> 8) as u8
}

#[inline]
fn blend_u8(dst: u8, src: u8, alpha: u8) -> u8 {
    let a = u32::from(alpha);
    let inv = 255 - a;
    ((u32::from(src) * a + u32::from(dst) * inv + 127) / 255) as u8
}

#[inline]
fn mask_unpack(val: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let bits = (mask >> shift).count_ones();
    let max = (1u32 << bits) - 1;
    let raw = (val & mask) >> shift;
    ((raw * 255 + max / 2) / max) as u8
}

#[inline]
fn mask_pack(c: u8, mask: u32) -> u32 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let bits = (mask >> shift).count_ones();
    let max = (1u32 << bits) - 1;
    (((u32::from(c) * max + 127) / 255) << shift) & mask
}

impl Bitmap {
    pub fn record(&self) -> Vec<u8> {
        let mut b = vec![0; 44];
        for (o, v) in [
            (4, self.width),
            (8, self.height),
            (12, self.stride),
            (20, self.address),
        ] {
            b[o..o + 4].copy_from_slice(&v.to_le_bytes());
        }
        b[16..18].copy_from_slice(&1u16.to_le_bytes());
        b[18..20].copy_from_slice(&(self.bpp as u16).to_le_bytes());
        if self.bpp == 16 {
            for (i, v) in self.masks.iter().enumerate() {
                b[24 + i * 4..28 + i * 4].copy_from_slice(&v.to_le_bytes());
            }
        }
        b
    }

    fn nearest_palette_index(&self, r: u8, g: u8, b: u8) -> u8 {
        if self.palette.is_empty() {
            return rgb_luma(r, g, b);
        }
        // Fast path for identity 256-entry grayscale ramp.
        if self.palette.len() == 256
            && self.palette[0][0] == 0
            && self.palette[0][1] == 0
            && self.palette[0][2] == 0
            && self.palette[255][0] == 255
            && self.palette[255][1] == 255
            && self.palette[255][2] == 255
            && self.palette[128][0] == 128
            && self.palette[128][1] == 128
            && self.palette[128][2] == 128
        {
            return rgb_luma(r, g, b);
        }
        let mut best_idx = 0usize;
        let mut best_dist = u32::MAX;
        for (idx, &[pb, pg, pr, _]) in self.palette.iter().enumerate() {
            let dr = i32::from(r) - i32::from(pr);
            let dg = i32::from(g) - i32::from(pg);
            let db = i32::from(b) - i32::from(pb);
            let dist = (dr * dr + dg * dg + db * db) as u32;
            if dist < best_dist {
                best_dist = dist;
                best_idx = idx;
                if dist == 0 {
                    break;
                }
            }
        }
        best_idx as u8
    }

    #[inline]
    fn palette_rgb(&self, idx: u8) -> (u8, u8, u8) {
        if let Some(&[b, g, r, _]) = self.palette.get(usize::from(idx)) {
            (r, g, b)
        } else {
            (idx, idx, idx)
        }
    }

    pub fn blit_text<M: GuestMemory>(
        &self,
        p: &mut Process<M>,
        rect: [i32; 4],
        flags: u32,
        text_color: u32,
        bk_color: u32,
        bk_opaque: bool,
        out: &DrawTextOutput,
    ) -> Result<()> {
        let bmp_w = self.width as i32;
        let bmp_h = self.height as i32;
        if bmp_w <= 0 || bmp_h <= 0 || self.stride == 0 {
            return Ok(());
        }

        let noclip = (flags & 0x0100) != 0;
        let clip_x0 = if noclip { 0 } else { rect[0].max(0) };
        let clip_y0 = if noclip { 0 } else { rect[1].max(0) };
        let clip_x1 = if noclip || rect[2] <= rect[0] {
            bmp_w
        } else {
            rect[2].min(bmp_w)
        };
        let clip_y1 = if noclip || rect[3] <= rect[1] {
            bmp_h
        } else {
            rect[3].min(bmp_h)
        };

        let (fg_r, fg_g, fg_b) = colorref_rgb(text_color);
        let (bg_r, bg_g, bg_b) = colorref_rgb(bk_color);
        let bg_idx = if self.bpp <= 8 {
            self.nearest_palette_index(bg_r, bg_g, bg_b)
        } else {
            0
        };
        let bg_16 = if self.bpp == 16 {
            (mask_pack(bg_r, self.masks[0])
                | mask_pack(bg_g, self.masks[1])
                | mask_pack(bg_b, self.masks[2])) as u16
        } else {
            0
        };

        // Determine vertical span of rows we need to touch.
        let mut y_start = i32::MAX;
        let mut y_end = i32::MIN;
        if bk_opaque && rect[2] > rect[0] && rect[3] > rect[1] {
            y_start = y_start.min(rect[1].max(0));
            y_end = y_end.max(rect[3].min(bmp_h));
        }
        if out.buf_width > 0 && out.buf_height > 0 && !out.alpha.is_empty() {
            let gy0 = out.origin_y.max(clip_y0);
            let gy1 = (out.origin_y + out.buf_height as i32).min(clip_y1);
            if gy0 < gy1 {
                y_start = y_start.min(gy0);
                y_end = y_end.max(gy1);
            }
        }
        if y_start >= y_end {
            return Ok(());
        }

        let mut row = vec![0u8; self.stride as usize];
        let [rm, gm, bm] = self.masks;

        for y in y_start..y_end {
            let mem_y = if self.top_down {
                y as u32
            } else {
                self.height - 1 - y as u32
            };
            let row_addr = self
                .address
                .checked_add(mem_y.saturating_mul(self.stride))
                .ok_or(Error::InvalidRange)?;
            p.read(row_addr, &mut row)?;

            // 1. Optional opaque background fill within rect.
            if bk_opaque && y >= rect[1].max(0) && y < rect[3].min(bmp_h) {
                let bx0 = rect[0].max(0);
                let bx1 = rect[2].min(bmp_w);
                for x in bx0..bx1 {
                    let xu = x as usize;
                    match self.bpp {
                        32 => {
                            let o = xu * 4;
                            if o + 4 <= row.len() {
                                row[o] = bg_b;
                                row[o + 1] = bg_g;
                                row[o + 2] = bg_r;
                                row[o + 3] = 0xff;
                            }
                        }
                        24 => {
                            let o = xu * 3;
                            if o + 3 <= row.len() {
                                row[o] = bg_b;
                                row[o + 1] = bg_g;
                                row[o + 2] = bg_r;
                            }
                        }
                        16 => {
                            let o = xu * 2;
                            if o + 2 <= row.len() {
                                let b = bg_16.to_le_bytes();
                                row[o] = b[0];
                                row[o + 1] = b[1];
                            }
                        }
                        8 => {
                            if xu < row.len() {
                                row[xu] = bg_idx;
                            }
                        }
                        4 => {
                            let o = xu >> 1;
                            if o < row.len() {
                                let nib = bg_idx & 0x0f;
                                if xu & 1 == 0 {
                                    row[o] = (row[o] & 0x0f) | (nib << 4);
                                } else {
                                    row[o] = (row[o] & 0xf0) | nib;
                                }
                            }
                        }
                        1 => {
                            let o = xu >> 3;
                            if o < row.len() {
                                let bit = 1u8 << (7 - (xu & 7));
                                if bg_idx != 0 {
                                    row[o] |= bit;
                                } else {
                                    row[o] &= !bit;
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }

            // 2. Blend glyph alpha coverage onto row.
            let gy = y - out.origin_y;
            if gy >= 0 && (gy as u32) < out.buf_height && !out.alpha.is_empty() {
                let gx_start = clip_x0.max(out.origin_x);
                let gx_end = clip_x1.min(out.origin_x + out.buf_width as i32);
                let src_row_off = (gy as usize) * (out.buf_width as usize);
                for x in gx_start..gx_end {
                    let gx = (x - out.origin_x) as usize;
                    let alpha = out.alpha[src_row_off + gx];
                    if alpha == 0 {
                        continue;
                    }
                    let xu = x as usize;
                    match self.bpp {
                        32 => {
                            let o = xu * 4;
                            if o + 4 <= row.len() {
                                row[o] = blend_u8(row[o], fg_b, alpha);
                                row[o + 1] = blend_u8(row[o + 1], fg_g, alpha);
                                row[o + 2] = blend_u8(row[o + 2], fg_r, alpha);
                                row[o + 3] = 0xff;
                            }
                        }
                        24 => {
                            let o = xu * 3;
                            if o + 3 <= row.len() {
                                row[o] = blend_u8(row[o], fg_b, alpha);
                                row[o + 1] = blend_u8(row[o + 1], fg_g, alpha);
                                row[o + 2] = blend_u8(row[o + 2], fg_r, alpha);
                            }
                        }
                        16 => {
                            let o = xu * 2;
                            if o + 2 <= row.len() {
                                let dst = u32::from(u16::from_le_bytes([row[o], row[o + 1]]));
                                let dr = mask_unpack(dst, rm);
                                let dg = mask_unpack(dst, gm);
                                let db = mask_unpack(dst, bm);
                                let nr = blend_u8(dr, fg_r, alpha);
                                let ng = blend_u8(dg, fg_g, alpha);
                                let nb = blend_u8(db, fg_b, alpha);
                                let packed =
                                    (mask_pack(nr, rm) | mask_pack(ng, gm) | mask_pack(nb, bm))
                                        as u16;
                                let b = packed.to_le_bytes();
                                row[o] = b[0];
                                row[o + 1] = b[1];
                            }
                        }
                        8 => {
                            if xu < row.len() {
                                let (dr, dg, db) = self.palette_rgb(row[xu]);
                                let nr = blend_u8(dr, fg_r, alpha);
                                let ng = blend_u8(dg, fg_g, alpha);
                                let nb = blend_u8(db, fg_b, alpha);
                                row[xu] = self.nearest_palette_index(nr, ng, nb);
                            }
                        }
                        4 => {
                            let o = xu >> 1;
                            if o < row.len() {
                                let cur = if xu & 1 == 0 {
                                    row[o] >> 4
                                } else {
                                    row[o] & 0x0f
                                };
                                let (dr, dg, db) = self.palette_rgb(cur);
                                let nr = blend_u8(dr, fg_r, alpha);
                                let ng = blend_u8(dg, fg_g, alpha);
                                let nb = blend_u8(db, fg_b, alpha);
                                let nib = self.nearest_palette_index(nr, ng, nb) & 0x0f;
                                if xu & 1 == 0 {
                                    row[o] = (row[o] & 0x0f) | (nib << 4);
                                } else {
                                    row[o] = (row[o] & 0xf0) | nib;
                                }
                            }
                        }
                        1 => {
                            let o = xu >> 3;
                            if o < row.len() && alpha >= 96 {
                                let bit = 1u8 << (7 - (xu & 7));
                                let fg_bit = if self.palette.len() >= 2 {
                                    self.nearest_palette_index(fg_r, fg_g, fg_b) != 0
                                } else {
                                    rgb_luma(fg_r, fg_g, fg_b) >= 128
                                };
                                if fg_bit {
                                    row[o] |= bit;
                                } else {
                                    row[o] &= !bit;
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }

            p.write(row_addr, &row)?;
        }

        Ok(())
    }
}

impl Gdi {
    pub fn create_dib<M: GuestMemory>(&mut self, p: &mut Process<M>, a: &[u32]) -> Result<u32> {
        if a[3] != 0 {
            p.write(a[3], &[0; 4])?;
        }
        if a[1] == 0 || a[2] > 1 {
            return Ok(0);
        }
        let mut head = [0; 40];
        p.read(a[1], &mut head[..4])?;
        let size = u32::from_le_bytes(head[..4].try_into().unwrap());
        let (width, height, top_down, planes, bpp, compression, clr_used) = match size {
            12 => {
                p.read(a[1], &mut head[..12])?;
                let w = |i| u16::from_le_bytes(head[i..i + 2].try_into().unwrap()) as u32;
                (w(4), w(6), false, w(8), w(10), 0, 0)
            }
            40.. => {
                p.read(a[1], &mut head)?;
                let w = |i| u32::from_le_bytes(head[i..i + 4].try_into().unwrap());
                let raw_h = w(8) as i32;
                (
                    w(4),
                    raw_h.unsigned_abs(),
                    raw_h < 0,
                    u16::from_le_bytes([head[12], head[13]]) as u32,
                    u16::from_le_bytes([head[14], head[15]]) as u32,
                    w(16),
                    w(32),
                )
            }
            _ => return Ok(0),
        };
        if width as i32 <= 0
            || height == 0
            || planes != 1
            || ![1, 4, 8, 16, 24, 32].contains(&bpp)
            || !(compression == 0 || (compression == 3 && matches!(bpp, 16 | 32)))
        {
            return Ok(0);
        }
        let mut masks = default_rgb555_masks();
        if compression == 3 {
            let mut raw_masks = [0; 12];
            p.read(
                a[1].checked_add(40).ok_or(Error::InvalidRange)?,
                &mut raw_masks,
            )?;
            let parsed = [
                u32::from_le_bytes(raw_masks[0..4].try_into().unwrap()),
                u32::from_le_bytes(raw_masks[4..8].try_into().unwrap()),
                u32::from_le_bytes(raw_masks[8..12].try_into().unwrap()),
            ];
            if parsed.iter().any(|&m| m == 0) {
                return Ok(0);
            }
            masks = parsed;
        }
        let mut palette = Vec::new();
        if bpp <= 8 {
            let max_entries = 1usize << bpp;
            let count = if clr_used == 0 {
                max_entries
            } else {
                (clr_used as usize).min(max_entries)
            };
            let pal_addr = a[1].checked_add(size).ok_or(Error::InvalidRange)?;
            let mut raw = vec![0u8; count * 4];
            if p.read(pal_addr, &mut raw).is_ok() {
                palette = raw
                    .chunks_exact(4)
                    .map(|c| [c[0], c[1], c[2], c[3]])
                    .collect();
            }
        }
        let stride = (u64::from(width) * u64::from(bpp)).div_ceil(32) * 4;
        let bytes = stride * height as u64;
        if bytes > 64 * 1024 * 1024 {
            return Ok(0);
        }
        let address = p.virtual_alloc(0, bytes as u32)?;
        let handle = self.new_object(objects::Object::Bitmap(Bitmap {
            address,
            width,
            height,
            stride: stride as u32,
            bpp,
            top_down,
            masks,
            palette,
        }))?;
        if a[3] != 0 {
            p.write(a[3], &address.to_le_bytes())?;
        }
        Ok(handle)
    }
    pub fn bitmap_record(&self, handle: u32) -> Option<Vec<u8>> {
        match self.objects.get(&handle) {
            Some(objects::Object::Bitmap(bitmap)) => Some(bitmap.record()),
            _ => None,
        }
    }
    pub fn delete_owned_object<M: GuestMemory>(
        &mut self,
        p: &mut Process<M>,
        handle: u32,
    ) -> Result<bool> {
        let address = match self.objects.get(&handle) {
            Some(objects::Object::Bitmap(bitmap)) => Some(bitmap.address),
            _ => None,
        };
        if !self.delete_object(handle) {
            return Ok(false);
        }
        if let Some(address) = address {
            p.virtual_free(address)?;
        }
        Ok(true)
    }
}
