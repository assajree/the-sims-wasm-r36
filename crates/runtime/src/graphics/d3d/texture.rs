//! Palette/mask sampling and stage-zero combine ported from runtime-rs/src/graphics/texture.rs.
use super::math::pack_color;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TexFmt {
    Pal8,
    Rgb565,
    Argb1555,
    Argb4444,
    Rgb888,
    Argb8888,
    Generic,
}

pub(super) struct TextureSampler<'a> {
    pub pixels: &'a [u8],
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub bpp: u32,
    /// Red, green, blue, alpha masks.
    pub masks: [u32; 4],
    /// Palette entries retain source RGBA byte order; palette alpha was ignored.
    pub palette: Option<&'a [[u8; 4]]>,
    pub color_key: Option<(u32, u32)>,
    pub address_u: u32,
    pub address_v: u32,
    pub linear: bool,
    pub border: u32,
}

impl<'a> TextureSampler<'a> {
    #[inline(always)]
    pub fn fmt(&self) -> TexFmt {
        if self.bpp == 8 {
            return TexFmt::Pal8;
        }
        match self.masks {
            [0xf800, 0x07e0, 0x001f, 0] => TexFmt::Rgb565,
            [0x7c00, 0x03e0, 0x001f, 0x8000] => TexFmt::Argb1555,
            [0x0f00, 0x00f0, 0x000f, 0xf000] => TexFmt::Argb4444,
            [0x00ff_0000, 0x0000_ff00, 0x0000_00ff, 0] => TexFmt::Rgb888,
            [0x00ff_0000, 0x0000_ff00, 0x0000_00ff, 0xff00_0000] => TexFmt::Argb8888,
            _ => TexFmt::Generic,
        }
    }

    #[inline(always)]
    pub fn sample_nearest_fast(&self, u: f32, v: f32, fmt: TexFmt) -> u32 {
        if !u.is_finite() || !v.is_finite() || self.width == 0 || self.height == 0 {
            return 0;
        }
        let xi = (u * self.width as f32).floor() as i64;
        let yi = (v * self.height as f32).floor() as i64;
        let x = coordinate(xi, i64::from(self.width), self.address_u);
        let y = coordinate(yi, i64::from(self.height), self.address_v);
        if x < 0 || y < 0 {
            return self.border;
        }
        let bytes = (self.bpp >> 3) as usize;
        let offset = (y as usize) * (self.pitch as usize) + (x as usize) * bytes;
        let Some(source) = self.pixels.get(offset..offset + bytes) else {
            return 0;
        };
        let pixel = match bytes {
            2 => u32::from(u16::from_le_bytes([source[0], source[1]])),
            1 => u32::from(source[0]),
            4 => u32::from_le_bytes([source[0], source[1], source[2], source[3]]),
            3 => u32::from(source[0]) | (u32::from(source[1]) << 8) | (u32::from(source[2]) << 16),
            _ => return 0,
        };
        if let Some((low, high)) = self.color_key {
            if pixel >= low && pixel <= high {
                return 0;
            }
        }
        match fmt {
            TexFmt::Rgb565 => {
                0xff00_0000
                    | (LUT5[((pixel >> 11) & 31) as usize] << 16)
                    | (LUT6[((pixel >> 5) & 63) as usize] << 8)
                    | LUT5[(pixel & 31) as usize]
            }
            TexFmt::Argb1555 => {
                let a = if (pixel & 0x8000) != 0 { 0xff00_0000 } else { 0 };
                a | (LUT5[((pixel >> 10) & 31) as usize] << 16)
                    | (LUT5[((pixel >> 5) & 31) as usize] << 8)
                    | LUT5[(pixel & 31) as usize]
            }
            TexFmt::Argb4444 => {
                let a = (pixel >> 12) & 15;
                let r = (pixel >> 8) & 15;
                let g = (pixel >> 4) & 15;
                let b = pixel & 15;
                (((a << 4) | a) << 24)
                    | (((r << 4) | r) << 16)
                    | (((g << 4) | g) << 8)
                    | ((b << 4) | b)
            }
            TexFmt::Pal8 => {
                let Some(color) = self.palette.and_then(|palette| palette.get(pixel as usize)) else {
                    return 0;
                };
                0xff00_0000
                    | u32::from(color[0]) << 16
                    | u32::from(color[1]) << 8
                    | u32::from(color[2])
            }
            TexFmt::Rgb888 => 0xff00_0000 | (pixel & 0x00ff_ffff),
            TexFmt::Argb8888 => pixel,
            TexFmt::Generic => {
                channel(pixel, self.masks[3], 255) << 24
                    | channel(pixel, self.masks[0], 0) << 16
                    | channel(pixel, self.masks[1], 0) << 8
                    | channel(pixel, self.masks[2], 0)
            }
        }
    }
}
const LUT5: [u32; 32] = {
    let mut t = [0u32; 32];
    let mut i = 0;
    while i < 32 {
        t[i] = ((i as u32) * 255 + 15) / 31;
        i += 1;
    }
    t
};

const LUT6: [u32; 64] = {
    let mut t = [0u32; 64];
    let mut i = 0;
    while i < 64 {
        t[i] = ((i as u32) * 255 + 31) / 63;
        i += 1;
    }
    t
};

impl TextureSampler<'_> {
    #[inline]
    pub fn sample(&self, u: f64, v: f64) -> u32 {
        if !u.is_finite() || !v.is_finite() {
            return 0;
        }
        let x = u * f64::from(self.width);
        let y = v * f64::from(self.height);
        if !self.linear {
            return self.texel(x.floor() as i64, y.floor() as i64);
        }
        let x = x - 0.5;
        let y = y - 0.5;
        let ix = x.floor();
        let iy = y.floor();
        let fx = x - ix;
        let fy = y - iy;
        let (px, py) = (ix as i64, iy as i64);
        let c00 = self.texel(px, py);
        let c10 = self.texel(px.saturating_add(1), py);
        let c01 = self.texel(px, py.saturating_add(1));
        let c11 = self.texel(px.saturating_add(1), py.saturating_add(1));
        let w00 = (1.0 - fx) * (1.0 - fy);
        let w10 = fx * (1.0 - fy);
        let w01 = (1.0 - fx) * fy;
        let w11 = fx * fy;
        let r = ((c00 >> 16) & 255) as f64 * w00
            + ((c10 >> 16) & 255) as f64 * w10
            + ((c01 >> 16) & 255) as f64 * w01
            + ((c11 >> 16) & 255) as f64 * w11;
        let g = ((c00 >> 8) & 255) as f64 * w00
            + ((c10 >> 8) & 255) as f64 * w10
            + ((c01 >> 8) & 255) as f64 * w01
            + ((c11 >> 8) & 255) as f64 * w11;
        let b = (c00 & 255) as f64 * w00
            + (c10 & 255) as f64 * w10
            + (c01 & 255) as f64 * w01
            + (c11 & 255) as f64 * w11;
        let a = (c00 >> 24) as f64 * w00
            + (c10 >> 24) as f64 * w10
            + (c01 >> 24) as f64 * w01
            + (c11 >> 24) as f64 * w11;
        pack_color([r, g, b, a])
    }
    #[inline]
    fn texel(&self, x: i64, y: i64) -> u32 {
        if self.width == 0 || self.height == 0 {
            return 0;
        }
        let x = coordinate(x, i64::from(self.width), self.address_u);
        let y = coordinate(y, i64::from(self.height), self.address_v);
        if x < 0 || y < 0 {
            return self.border;
        }
        let bytes = (self.bpp >> 3) as usize;
        if !matches!(bytes, 1..=4) {
            return 0;
        }
        let Some(offset) = (y as usize)
            .checked_mul(self.pitch as usize)
            .and_then(|row| {
                (x as usize)
                    .checked_mul(bytes)
                    .and_then(|column| row.checked_add(column))
            })
        else {
            return 0;
        };
        let Some(end) = offset.checked_add(bytes) else {
            return 0;
        };
        let Some(source) = self.pixels.get(offset..end) else {
            return 0;
        };
        let pixel = match bytes {
            1 => u32::from(source[0]),
            2 => u32::from(u16::from_le_bytes([source[0], source[1]])),
            3 => u32::from(source[0]) | (u32::from(source[1]) << 8) | (u32::from(source[2]) << 16),
            4 => u32::from_le_bytes([source[0], source[1], source[2], source[3]]),
            _ => return 0,
        };
        if self
            .color_key
            .is_some_and(|(low, high)| pixel >= low && pixel <= high)
        {
            return 0;
        }
        if self.bpp == 8 {
            let Some(color) = self.palette.and_then(|palette| palette.get(pixel as usize)) else {
                return 0;
            };
            return 0xff00_0000
                | u32::from(color[0]) << 16
                | u32::from(color[1]) << 8
                | u32::from(color[2]);
        }
        // Fast paths for the standard DirectDraw texture formats.
        match self.masks {
            [0xf800, 0x07e0, 0x001f, 0] => {
                return 0xff00_0000
                    | (LUT5[((pixel >> 11) & 31) as usize] << 16)
                    | (LUT6[((pixel >> 5) & 63) as usize] << 8)
                    | LUT5[(pixel & 31) as usize];
            }
            [0x7c00, 0x03e0, 0x001f, 0x8000] => {
                let a = if (pixel & 0x8000) != 0 { 0xff00_0000 } else { 0 };
                return a
                    | (LUT5[((pixel >> 10) & 31) as usize] << 16)
                    | (LUT5[((pixel >> 5) & 31) as usize] << 8)
                    | LUT5[(pixel & 31) as usize];
            }
            [0x0f00, 0x00f0, 0x000f, 0xf000] => {
                let a = (pixel >> 12) & 15;
                let r = (pixel >> 8) & 15;
                let g = (pixel >> 4) & 15;
                let b = pixel & 15;
                return (((a << 4) | a) << 24)
                    | (((r << 4) | r) << 16)
                    | (((g << 4) | g) << 8)
                    | ((b << 4) | b);
            }
            [0x00ff_0000, 0x0000_ff00, 0x0000_00ff, 0] => {
                return 0xff00_0000 | (pixel & 0x00ff_ffff);
            }
            [0x00ff_0000, 0x0000_ff00, 0x0000_00ff, 0xff00_0000] => {
                return pixel;
            }
            _ => {}
        }
        channel(pixel, self.masks[3], 255) << 24
            | channel(pixel, self.masks[0], 0) << 16
            | channel(pixel, self.masks[1], 0) << 8
            | channel(pixel, self.masks[2], 0)
    }
}
#[inline]
fn coordinate(x: i64, size: i64, mode: u32) -> i64 {
    match mode {
        3 => x.clamp(0, size - 1),
        4 => {
            if x < 0 || x >= size {
                -1
            } else {
                x
            }
        }
        2 => {
            let value = x.rem_euclid(2 * size);
            if value < size {
                value
            } else {
                2 * size - 1 - value
            }
        }
        _ => {
            if (size & (size - 1)) == 0 {
                x & (size - 1)
            } else {
                x.rem_euclid(size)
            }
        }
    }
}
#[inline]
fn channel(pixel: u32, mask: u32, empty: u32) -> u32 {
    if mask == 0 {
        return empty;
    }
    let shift = mask.trailing_zeros();
    let max = mask >> shift;
    let v = (pixel & mask) >> shift;
    match max {
        255 => v,
        31 => LUT5[v as usize],
        63 => LUT6[v as usize],
        15 => (v << 4) | v,
        1 => if v != 0 { 255 } else { 0 },
        _ => (f64::from(v) * 255.0 / f64::from(max) + 0.5).floor() as u32,
    }
}
#[inline(always)]
fn div255(prod: u32) -> u32 {
    let t = prod + 128;
    (t + (t >> 8)) >> 8
}

/// Old packed stage descriptor: color op/arg1/arg2, alpha op/arg1/arg2, texture factor.
#[inline(always)]
pub(super) fn combine(stage: &[u32; 7], diffuse: u32, texture: u32) -> u32 {
    // Fast-paths for the two dominant D3D stage0 modes in The Sims 1:
    //   1) MODULATE(TEXTURE, DIFFUSE) with alpha = SELECTARG1(TEXTURE) or DIFFUSE or MODULATE
    //   2) SELECTARG1(TEXTURE)
    if stage[0] == 4 && stage[1] == 2 && (stage[2] == 0 || stage[2] == 1) {
        let r = div255(((texture >> 16) & 255) * ((diffuse >> 16) & 255));
        let g = div255(((texture >> 8) & 255) * ((diffuse >> 8) & 255));
        let b = div255((texture & 255) * (diffuse & 255));
        let a = match (stage[3], stage[4], stage[5]) {
            (1, _, _) => diffuse >> 24,
            (2, 2, _) => texture >> 24,
            (2, 0 | 1, _) => diffuse >> 24,
            (4, 2, 0 | 1) => div255((texture >> 24) * (diffuse >> 24)),
            _ => {
                let ta = texture >> 24;
                combine_alpha(stage, diffuse, texture, ta)
            }
        };
        return (a << 24) | (r << 16) | (g << 8) | b;
    }
    if stage[0] == 2 && stage[1] == 2 {
        let a = match (stage[3], stage[4]) {
            (1, _) => diffuse >> 24,
            (2, 2) => texture >> 24,
            (2, 0 | 1) => diffuse >> 24,
            _ => combine_alpha(stage, diffuse, texture, texture >> 24),
        };
        return (a << 24) | (texture & 0x00ff_ffff);
    }
    combine_generic(stage, diffuse, texture)
}

#[inline(always)]
fn stage_argument(stage: &[u32; 7], diffuse: u32, texture: u32, index: usize, shift: u32) -> u32 {
    let selector = stage[index];
    let source = match selector & 15 {
        2 => texture,
        3 => stage[6],
        _ => diffuse,
    };
    let value = (source >> if selector & 32 != 0 { 24 } else { shift }) & 255;
    if selector & 16 != 0 {
        255 - value
    } else {
        value
    }
}

#[inline(always)]
fn stage_op_u32(op: u32, a: u32, b: u32, alpha: u32) -> u32 {
    match op {
        2 => a,
        3 => b,
        4 => div255(a * b),
        7 => (a + b).min(255),
        13 => div255(a * alpha + b * (255 - alpha)),
        _ => b,
    }
}

#[inline(always)]
fn combine_alpha(stage: &[u32; 7], diffuse: u32, texture: u32, tex_alpha: u32) -> u32 {
    if stage[3] == 1 {
        diffuse >> 24
    } else {
        stage_op_u32(
            stage[3],
            stage_argument(stage, diffuse, texture, 4, 24),
            stage_argument(stage, diffuse, texture, 5, 24),
            tex_alpha,
        )
    }
}

#[inline]
fn combine_generic(stage: &[u32; 7], diffuse: u32, texture: u32) -> u32 {
    let tex_alpha = texture >> 24;
    let b = stage_op_u32(
        stage[0],
        stage_argument(stage, diffuse, texture, 1, 0),
        stage_argument(stage, diffuse, texture, 2, 0),
        tex_alpha,
    );
    let g = stage_op_u32(
        stage[0],
        stage_argument(stage, diffuse, texture, 1, 8),
        stage_argument(stage, diffuse, texture, 2, 8),
        tex_alpha,
    );
    let r = stage_op_u32(
        stage[0],
        stage_argument(stage, diffuse, texture, 1, 16),
        stage_argument(stage, diffuse, texture, 2, 16),
        tex_alpha,
    );
    let a = combine_alpha(stage, diffuse, texture, tex_alpha);
    (a << 24) | (r << 16) | (g << 8) | b
}
#[cfg(test)]
#[path = "../../../tests/unit/graphics/d3d/texture.rs"]
mod tests;

pub(super) fn masks(surface: &super::Surface) -> [u32; 4] {
    surface
        .pixel_format
        .as_ref()
        .map(|p| {
            std::array::from_fn(|i| {
                u32::from_le_bytes(p[16 + i * 4..20 + i * 4].try_into().unwrap())
            })
        })
        .unwrap_or([
            surface.format.red,
            surface.format.green,
            surface.format.blue,
            0,
        ])
}
pub(super) fn supported(surface: &super::Surface) -> bool {
    if surface.width == 0 || surface.height == 0 {
        return false;
    }
    let Some(p) = surface.pixel_format.as_ref() else {
        return matches!(surface.format.bits, 16 | 32);
    };
    let flags = u32::from_le_bytes(p[4..8].try_into().unwrap());
    if flags & 0x20 != 0 {
        return surface.format.bits == 8;
    }
    let values = [
        flags,
        surface.format.bits,
        masks(surface)[0],
        masks(surface)[1],
        masks(surface)[2],
        masks(surface)[3],
    ];
    [
        [0x40, 16, 0xf800, 0x7e0, 0x1f, 0],
        [0x41, 16, 0x7c00, 0x3e0, 0x1f, 0x8000],
        [0x41, 16, 0xf00, 0xf0, 0xf, 0xf000],
        [0x40, 32, 0xff0000, 0xff00, 0xff, 0],
        [0x41, 32, 0xff0000, 0xff00, 0xff, 0xff000000],
    ]
    .contains(&values)
}
