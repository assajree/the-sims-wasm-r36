//! Original integer-center rasterizer, adapted from runtime-rs/src/graphics/raster.rs.
use super::{math, texture};
#[derive(Clone, Copy)]
struct Vertex {
    x: f64,
    y: f64,
    z: f64,
    rhw: f64,
    color: [f64; 4],
    u: f64,
    v: f64,
}
impl From<[f64; 7]> for Vertex {
    fn from(p: [f64; 7]) -> Self {
        Self {
            x: p[0],
            y: p[1],
            z: p[2],
            rhw: p[3],
            color: unpack(p[4] as u32),
            u: p[5],
            v: p[6],
        }
    }
}
pub(super) struct Target<'a> {
    pub pixels: &'a mut [u8],
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub bpp: u32,
    pub depth: &'a mut [f32],
    pub native_depth: Option<(&'a mut [u8], u32)>,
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

impl Target<'_> {
    #[inline(always)]
    fn pixel(&self, x: u32, y: u32) -> usize {
        (y * self.pitch + x * (self.bpp >> 3)) as usize
    }
    #[inline(always)]
    fn get_depth(&self, x: u32, y: u32) -> f64 {
        if let Some((bytes, pitch)) = &self.native_depth {
            let i = (y * pitch + x * 2) as usize;
            u16::from_le_bytes([bytes[i], bytes[i + 1]]) as f64 * (1.0 / 65535.0)
        } else {
            self.depth[(y * self.width + x) as usize] as f64
        }
    }
    #[inline(always)]
    fn get_depth_u16(&self, x: u32, y: u32) -> u16 {
        if let Some((bytes, pitch)) = &self.native_depth {
            let i = (y * pitch + x * 2) as usize;
            u16::from_le_bytes([bytes[i], bytes[i + 1]])
        } else {
            0
        }
    }
    #[inline(always)]
    fn set_depth_quantized(&mut self, x: u32, y: u32, z: f64, q16: u16) {
        self.depth[(y * self.width + x) as usize] = z as f32;
        if let Some((bytes, pitch)) = &mut self.native_depth {
            let i = (y * *pitch + x * 2) as usize;
            let q = q16.to_le_bytes();
            bytes[i] = q[0];
            bytes[i + 1] = q[1];
        }
    }
    #[inline(always)]
    fn read(&self, x: u32, y: u32) -> u32 {
        let i = self.pixel(x, y);
        if self.bpp == 32 {
            u32::from_le_bytes([
                self.pixels[i],
                self.pixels[i + 1],
                self.pixels[i + 2],
                self.pixels[i + 3],
            ])
        } else {
            let v = u16::from_le_bytes([self.pixels[i], self.pixels[i + 1]]) as usize;
            0xff000000 | (LUT5[v >> 11] << 16) | (LUT6[(v >> 5) & 63] << 8) | LUT5[v & 31]
        }
    }
    #[inline(always)]
    fn write(&mut self, x: u32, y: u32, color: u32) {
        let i = self.pixel(x, y);
        if self.bpp == 32 {
            let b = color.to_le_bytes();
            self.pixels[i..i + 4].copy_from_slice(&b);
        } else {
            let c16 = (((color >> 19) & 31) << 11
                | ((color >> 10) & 63) << 5
                | ((color >> 3) & 31)) as u16;
            let b = c16.to_le_bytes();
            self.pixels[i] = b[0];
            self.pixels[i + 1] = b[1];
        }
    }
    pub fn clear(&mut self, rect: [f64; 4], color: u32, z: f64, flags: u32) {
        let [l, t, r, b] = rect;
        let x0 = l.ceil().max(0.0) as u32;
        let y0 = t.ceil().max(0.0) as u32;
        let x1 = r.ceil().min(self.width as f64).max(0.0) as u32;
        let y1 = b.ceil().min(self.height as f64).max(0.0) as u32;
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let span = (x1 - x0) as usize;
        if flags & 1 != 0 {
            let bpp_bytes = (self.bpp >> 3) as usize;
            let row_len = span * bpp_bytes;
            let pitch = self.pitch as usize;
            let first_start = y0 as usize * pitch + x0 as usize * bpp_bytes;
            if self.bpp == 32 {
                let c = color.to_le_bytes();
                for chunk in self.pixels[first_start..first_start + row_len].chunks_exact_mut(4) {
                    chunk.copy_from_slice(&c);
                }
            } else {
                let c16 = (((color >> 19) & 31) << 11
                    | ((color >> 10) & 63) << 5
                    | ((color >> 3) & 31)) as u16;
                let c = c16.to_le_bytes();
                for chunk in self.pixels[first_start..first_start + row_len].chunks_exact_mut(2) {
                    chunk[0] = c[0];
                    chunk[1] = c[1];
                }
            }
            for y in (y0 + 1)..y1 {
                let dst = y as usize * pitch + x0 as usize * bpp_bytes;
                self.pixels.copy_within(first_start..first_start + row_len, dst);
            }
        }
        if flags & 2 != 0 {
            let zf = z as f32;
            let w = self.width as usize;
            for y in y0..y1 {
                let start = y as usize * w + x0 as usize;
                self.depth[start..start + span].fill(zf);
            }
            if let Some((bytes, pitch)) = &mut self.native_depth {
                let pitch = *pitch as usize;
                let q = ((z * 65535.0 + 0.5).floor() as u16).to_le_bytes();
                let row_len = span * 2;
                let first_start = y0 as usize * pitch + x0 as usize * 2;
                for chunk in bytes[first_start..first_start + row_len].chunks_exact_mut(2) {
                    chunk[0] = q[0];
                    chunk[1] = q[1];
                }
                for y in (y0 + 1)..y1 {
                    let dst = y as usize * pitch + x0 as usize * 2;
                    bytes.copy_within(first_start..first_start + row_len, dst);
                }
            }
        }
    }
}
pub(super) struct Options<'a> {
    pub clip: [f64; 4],
    pub cull: u32,
    pub z_enable: u32,
    pub z_write: u32,
    pub z_func: u32,
    pub alpha_blend: u32,
    pub src_blend: u32,
    pub dst_blend: u32,
    pub alpha_test: u32,
    pub alpha_ref: u32,
    pub alpha_func: u32,
    pub texture: Option<texture::TextureSampler<'a>>,
    pub stage: [u32; 7],
}
fn edge(a: Vertex, b: Vertex, x: f64, y: f64) -> f64 {
    (b.x - a.x) * (y - a.y) - (b.y - a.y) * (x - a.x)
}
fn top_left(a: Vertex, b: Vertex) -> bool {
    b.y < a.y || (b.y == a.y && b.x > a.x)
}
fn blend(p: &Options, mut src: [f64; 4], dst: u32) -> [f64; 4] {
    let dst = unpack(dst);
    let sf = p.src_blend;
    let df = p.dst_blend;
    let sa = src[3];
    let da = dst[3];
    for i in 0..3 {
        src[i] = src[i] * blend_factor(sf, src[i], dst[i], sa, da)
            + dst[i] * blend_factor(df, src[i], dst[i], sa, da);
    }
    // SRCALPHASAT uses (f, f, f, 1); other factors apply to alpha too.
    let alpha_factor = |factor| {
        if factor == 11 {
            1.0
        } else {
            blend_factor(factor, sa, da, sa, da)
        }
    };
    src[3] = sa * alpha_factor(sf) + da * alpha_factor(df);
    src
}
#[inline(always)]
fn compare_u16(function: u32, a: u16, b: u16) -> bool {
    match function {
        2 => a < b,
        3 => a == b,
        4 => a <= b,
        5 => a > b,
        6 => a != b,
        7 => a >= b,
        8 => true,
        _ => false,
    }
}

pub(super) fn triangle(s: &mut Target, p: &Options, vertices: [[f64; 7]; 3]) -> u32 {
    let a = Vertex::from(vertices[0]);
    let mut b = Vertex::from(vertices[1]);
    let mut c = Vertex::from(vertices[2]);
    if !a.x.is_finite()
        || !a.y.is_finite()
        || !a.z.is_finite()
        || !a.rhw.is_finite()
        || !b.x.is_finite()
        || !b.y.is_finite()
        || !b.z.is_finite()
        || !b.rhw.is_finite()
        || !c.x.is_finite()
        || !c.y.is_finite()
        || !c.z.is_finite()
        || !c.rhw.is_finite()
    {
        return 0;
    }
    let mut area = edge(a, b, c.x, c.y);
    let cull = p.cull;
    if area == 0.0 || (cull == 2 && area > 0.0) || (cull == 3 && area < 0.0) {
        return 0;
    }
    if area < 0.0 {
        core::mem::swap(&mut b, &mut c);
        area = -area;
    }
    let left = (p.clip[0])
        .ceil()
        .max(a.x.min(b.x).min(c.x).ceil())
        .max(0.0) as i32;
    let top = (p.clip[1])
        .ceil()
        .max(a.y.min(b.y).min(c.y).ceil())
        .max(0.0) as i32;
    let right = (s.width as f64 - 1.0)
        .min(p.clip[2].ceil() - 1.0)
        .min(a.x.max(b.x).max(c.x).floor()) as i32;
    let bottom = (s.height as f64 - 1.0)
        .min(p.clip[3].ceil() - 1.0)
        .min(a.y.max(b.y).max(c.y).floor()) as i32;
    if left > right || top > bottom {
        return 0;
    }
    let tl0 = top_left(b, c);
    let tl1 = top_left(c, a);
    let tl2 = top_left(a, b);
    let inv_area = (1.0 / area) as f32;

    // Precompute f32 edge step deltas for fast Cortex-A35 inner loop.
    let de0_dx = (-(c.y - b.y)) as f32;
    let de1_dx = (-(a.y - c.y)) as f32;
    let de2_dx = (-(b.y - a.y)) as f32;
    let de0_dy = (c.x - b.x) as f32;
    let de1_dy = (a.x - c.x) as f32;
    let de2_dy = (b.x - a.x) as f32;

    let mut row_e0 = edge(b, c, left as f64, top as f64) as f32;
    let mut row_e1 = edge(c, a, left as f64, top as f64) as f32;
    let mut row_e2 = edge(a, b, left as f64, top as f64) as f32;

    // Precompute perspective-weighted attributes in f32.
    let az = a.z as f32;
    let bz = b.z as f32;
    let cz = c.z as f32;
    let arhw = a.rhw as f32;
    let brhw = b.rhw as f32;
    let crhw = c.rhw as f32;
    let au = (a.u * a.rhw) as f32;
    let bu = (b.u * b.rhw) as f32;
    let cu = (c.u * c.rhw) as f32;
    let av = (a.v * a.rhw) as f32;
    let bv = (b.v * b.rhw) as f32;
    let cv = (c.v * c.rhw) as f32;
    let ac = [a.color[0] as f32, a.color[1] as f32, a.color[2] as f32, a.color[3] as f32];
    let bc = [b.color[0] as f32, b.color[1] as f32, b.color[2] as f32, b.color[3] as f32];
    let cc = [c.color[0] as f32, c.color[1] as f32, c.color[2] as f32, c.color[3] as f32];

    let has_native_depth = s.native_depth.is_some();
    let z_enable = p.z_enable != 0;
    let z_write = z_enable && p.z_write != 0;
    let alpha_test = p.alpha_test != 0;
    let alpha_blend = p.alpha_blend != 0;
    let has_texture = p.texture.is_some();

    let mut pixels = 0;
    for y in top..=bottom {
        let mut e0 = row_e0;
        let mut e1 = row_e1;
        let mut e2 = row_e2;
        let yu = y as u32;
        for x in left..=right {
            if (e0 > 0.0 || (e0 == 0.0 && tl0))
                && (e1 > 0.0 || (e1 == 0.0 && tl1))
                && (e2 > 0.0 || (e2 == 0.0 && tl2))
            {
                let w0 = e0 * inv_area;
                let w1 = e1 * inv_area;
                let w2 = e2 * inv_area;
                let z = az * w0 + bz * w1 + cz * w2;
                if (0.0..=1.0).contains(&z) {
                    let xu = x as u32;
                    let q16 = if has_native_depth {
                        (z * 65535.0 + 0.5) as u16
                    } else {
                        0
                    };
                    let depth_pass = if !z_enable {
                        true
                    } else if has_native_depth {
                        compare_u16(p.z_func, q16, s.get_depth_u16(xu, yu))
                    } else {
                        compare(p.z_func, z as f64, s.get_depth(xu, yu))
                    };
                    if depth_pass {
                        let cr = (ac[0] * w0 + bc[0] * w1 + cc[0] * w2).clamp(0.0, 255.0) + 0.5;
                        let cg = (ac[1] * w0 + bc[1] * w1 + cc[1] * w2).clamp(0.0, 255.0) + 0.5;
                        let cb = (ac[2] * w0 + bc[2] * w1 + cc[2] * w2).clamp(0.0, 255.0) + 0.5;
                        let ca = (ac[3] * w0 + bc[3] * w1 + cc[3] * w2).clamp(0.0, 255.0) + 0.5;
                        let diffuse = ((ca as u32) << 24)
                            | ((cr as u32) << 16)
                            | ((cg as u32) << 8)
                            | (cb as u32);
                        let packed_opt = if has_texture {
                            let rhw = arhw * w0 + brhw * w1 + crhw * w2;
                            if rhw == 0.0 {
                                None
                            } else {
                                let inv_rhw = 1.0 / rhw;
                                let u = (au * w0 + bu * w1 + cu * w2) * inv_rhw;
                                let v = (av * w0 + bv * w1 + cv * w2) * inv_rhw;
                                let tex = p.texture.as_ref().unwrap().sample(u as f64, v as f64);
                                Some(texture::combine(&p.stage, diffuse, tex))
                            }
                        } else {
                            Some(diffuse)
                        };
                        if let Some(mut packed) = packed_opt {
                            let pass_alpha = if alpha_test {
                                let alpha_val = (packed >> 24) as f64;
                                compare(p.alpha_func, alpha_val, p.alpha_ref as f64)
                            } else {
                                true
                            };
                            if pass_alpha {
                                if alpha_blend {
                                    let blended = blend(p, unpack(packed), s.read(xu, yu));
                                    packed = math::pack_color(blended);
                                }
                                s.write(xu, yu, packed);
                                if z_write {
                                    s.set_depth_quantized(xu, yu, z as f64, q16);
                                }
                                pixels += 1;
                            }
                        }
                    }
                }
            }
            e0 += de0_dx;
            e1 += de1_dx;
            e2 += de2_dx;
        }
        row_e0 += de0_dy;
        row_e1 += de1_dy;
        row_e2 += de2_dy;
    }
    pixels
}

fn unpack(v: u32) -> [f64; 4] {
    [
        (v >> 16 & 255) as f64,
        (v >> 8 & 255) as f64,
        (v & 255) as f64,
        (v >> 24) as f64,
    ]
}
fn compare(function: u32, a: f64, b: f64) -> bool {
    match function {
        2 => a < b,
        3 => a == b,
        4 => a <= b,
        5 => a > b,
        6 => a != b,
        7 => a >= b,
        8 => true,
        _ => false,
    }
}
fn blend_factor(function: u32, src: f64, dst: f64, sa: f64, da: f64) -> f64 {
    match function {
        1 => 0.0,
        2 => 1.0,
        3 => src / 255.0,
        4 => 1.0 - src / 255.0,
        5 => sa / 255.0,
        6 => 1.0 - sa / 255.0,
        7 => da / 255.0,
        8 => 1.0 - da / 255.0,
        9 => dst / 255.0,
        10 => 1.0 - dst / 255.0,
        11 => sa.min(255.0 - da) / 255.0,
        _ => 1.0,
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/graphics/d3d/raster.rs"]
mod tests;
