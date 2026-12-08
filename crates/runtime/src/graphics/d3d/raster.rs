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

/// Horizontal-band view of a `Target` starting at screen scanline `y_offset`.
/// When `y_offset == 0`, this is identical to the full `Target`.
pub(super) struct BandTarget<'a> {
    pub pixels: &'a mut [u8],
    pub width: u32,
    pub pitch: u32,
    pub bpp: u32,
    pub depth: &'a mut [f32],
    pub native_depth: Option<(&'a mut [u8], u32)>,
    pub y_offset: u32,
}

impl<'a> BandTarget<'a> {
    pub(super) fn from_target(t: &'a mut Target<'_>) -> Self {
        Self {
            pixels: t.pixels,
            width: t.width,
            pitch: t.pitch,
            bpp: t.bpp,
            depth: t.depth,
            native_depth: t
                .native_depth
                .as_mut()
                .map(|(bytes, pitch)| (&mut **bytes, *pitch)),
            y_offset: 0,
        }
    }

    #[inline(always)]
    fn pixel(&self, x: u32, y: u32) -> usize {
        ((y - self.y_offset) * self.pitch + x * (self.bpp >> 3)) as usize
    }
    #[inline(always)]
    fn get_depth(&self, x: u32, y: u32) -> f64 {
        let ly = y - self.y_offset;
        if let Some((bytes, pitch)) = &self.native_depth {
            let i = (ly * pitch + x * 2) as usize;
            u16::from_le_bytes([bytes[i], bytes[i + 1]]) as f64 * (1.0 / 65535.0)
        } else {
            self.depth[(ly * self.width + x) as usize] as f64
        }
    }
    #[inline(always)]
    fn get_depth_u16(&self, x: u32, y: u32) -> u16 {
        let ly = y - self.y_offset;
        if let Some((bytes, pitch)) = &self.native_depth {
            let i = (ly * pitch + x * 2) as usize;
            u16::from_le_bytes([bytes[i], bytes[i + 1]])
        } else {
            0
        }
    }
    #[inline(always)]
    fn set_depth_quantized(&mut self, x: u32, y: u32, z: f64, q16: u16) {
        let ly = y - self.y_offset;
        if let Some((bytes, pitch)) = &mut self.native_depth {
            let i = (ly * *pitch + x * 2) as usize;
            let q = q16.to_le_bytes();
            bytes[i] = q[0];
            bytes[i + 1] = q[1];
        } else {
            self.depth[(ly * self.width + x) as usize] = z as f32;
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
                for chunk in self.pixels[first_start..first_start + row_len]
                    .as_chunks_mut::<4>()
                    .0
                {
                    *chunk = c;
                }
            } else {
                let c16 = (((color >> 19) & 31) << 11
                    | ((color >> 10) & 63) << 5
                    | ((color >> 3) & 31)) as u16;
                let c = c16.to_le_bytes();
                for chunk in self.pixels[first_start..first_start + row_len]
                    .as_chunks_mut::<2>()
                    .0
                {
                    *chunk = c;
                }
            }
            for y in (y0 + 1)..y1 {
                let dst = y as usize * pitch + x0 as usize * bpp_bytes;
                self.pixels.copy_within(first_start..first_start + row_len, dst);
            }
        }
        if flags & 2 != 0 {
            if let Some((bytes, pitch)) = &mut self.native_depth {
                let pitch = *pitch as usize;
                let q = ((z * 65535.0 + 0.5).floor() as u16).to_le_bytes();
                let row_len = span * 2;
                let first_start = y0 as usize * pitch + x0 as usize * 2;
                for chunk in bytes[first_start..first_start + row_len]
                    .as_chunks_mut::<2>()
                    .0
                {
                    *chunk = q;
                }
                for y in (y0 + 1)..y1 {
                    let dst = y as usize * pitch + x0 as usize * 2;
                    bytes.copy_within(first_start..first_start + row_len, dst);
                }
            } else {
                let zf = z as f32;
                let w = self.width as usize;
                for y in y0..y1 {
                    let start = y as usize * w + x0 as usize;
                    self.depth[start..start + span].fill(zf);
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

#[inline(always)]
fn clip_edge_span(re: f32, dx: f32, left: i32, x0: &mut i32, x1: &mut i32) -> bool {
    if dx > 0.0 {
        if re < 0.0 {
            let k = (-re / dx).ceil() as i32;
            *x0 = (*x0).max(left + k - 1);
        }
    } else if dx < 0.0 {
        if re < 0.0 {
            return false;
        }
        let k = (-re / dx).floor() as i32;
        *x1 = (*x1).min(left + k + 1);
    } else if re < 0.0 {
        return false;
    }
    *x0 <= *x1
}

#[inline(always)]
fn pack_rgb565(color: u32) -> [u8; 2] {
    let c16 = (((color >> 19) & 31) << 11
        | ((color >> 10) & 63) << 5
        | ((color >> 3) & 31)) as u16;
    c16.to_le_bytes()
}

/// Pre-culled, clipped, and gradient-precomputed triangle ready for single-threaded or
/// parallel horizontal-band rasterization.
#[derive(Clone, Copy)]
pub(super) struct PreparedTri {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    tl0: bool,
    tl1: bool,
    tl2: bool,
    inv_area: f32,
    de0_dx: f32,
    de1_dx: f32,
    de2_dx: f32,
    de0_dy: f32,
    de1_dy: f32,
    de2_dy: f32,
    base_e0: f32,
    base_e1: f32,
    base_e2: f32,
    az: f32,
    bz: f32,
    cz: f32,
    arhw: f32,
    brhw: f32,
    crhw: f32,
    au: f32,
    bu: f32,
    cu: f32,
    av: f32,
    bv: f32,
    cv: f32,
    ac: [f32; 4],
    bc: [f32; 4],
    cc: [f32; 4],
    dz_dx: f32,
    drhw_dx: f32,
    du_dx: f32,
    dv_dx: f32,
    dr_dx: f32,
    dg_dx: f32,
    db_dx: f32,
    da_dx: f32,
    flat_rhw: bool,
    flat_inv_rhw: f32,
}

impl PreparedTri {
    #[inline]
    pub(super) fn bbox_area(&self) -> u64 {
        ((self.right - self.left + 1) as u64) * ((self.bottom - self.top + 1) as u64)
    }

    pub(super) fn prepare(
        width: u32,
        height: u32,
        p: &Options<'_>,
        vertices: [[f64; 7]; 3],
    ) -> Option<Self> {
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
            return None;
        }
        let mut area = edge(a, b, c.x, c.y);
        let cull = p.cull;
        if area == 0.0 || (cull == 2 && area > 0.0) || (cull == 3 && area < 0.0) {
            return None;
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
        let right = (width as f64 - 1.0)
            .min(p.clip[2].ceil() - 1.0)
            .min(a.x.max(b.x).max(c.x).floor()) as i32;
        let bottom = (height as f64 - 1.0)
            .min(p.clip[3].ceil() - 1.0)
            .min(a.y.max(b.y).max(c.y).floor()) as i32;
        if left > right || top > bottom {
            return None;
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

        let base_e0 = edge(b, c, left as f64, top as f64) as f32;
        let base_e1 = edge(c, a, left as f64, top as f64) as f32;
        let base_e2 = edge(a, b, left as f64, top as f64) as f32;

        // Precompute perspective-weighted attributes & per-pixel X gradients in f32.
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
        let ac = [
            a.color[0] as f32,
            a.color[1] as f32,
            a.color[2] as f32,
            a.color[3] as f32,
        ];
        let bc = [
            b.color[0] as f32,
            b.color[1] as f32,
            b.color[2] as f32,
            b.color[3] as f32,
        ];
        let cc = [
            c.color[0] as f32,
            c.color[1] as f32,
            c.color[2] as f32,
            c.color[3] as f32,
        ];

        let dw0_dx = de0_dx * inv_area;
        let dw1_dx = de1_dx * inv_area;
        let dw2_dx = de2_dx * inv_area;
        let dz_dx = az * dw0_dx + bz * dw1_dx + cz * dw2_dx;
        let drhw_dx = arhw * dw0_dx + brhw * dw1_dx + crhw * dw2_dx;
        let du_dx = au * dw0_dx + bu * dw1_dx + cu * dw2_dx;
        let dv_dx = av * dw0_dx + bv * dw1_dx + cv * dw2_dx;
        let dr_dx = ac[0] * dw0_dx + bc[0] * dw1_dx + cc[0] * dw2_dx;
        let dg_dx = ac[1] * dw0_dx + bc[1] * dw1_dx + cc[1] * dw2_dx;
        let db_dx = ac[2] * dw0_dx + bc[2] * dw1_dx + cc[2] * dw2_dx;
        let da_dx = ac[3] * dw0_dx + bc[3] * dw1_dx + cc[3] * dw2_dx;
        let flat_rhw =
            arhw != 0.0 && (arhw - brhw).abs() < 1e-7 && (arhw - crhw).abs() < 1e-7;
        let flat_inv_rhw = if flat_rhw { 1.0 / arhw } else { 0.0 };

        Some(Self {
            left,
            top,
            right,
            bottom,
            tl0,
            tl1,
            tl2,
            inv_area,
            de0_dx,
            de1_dx,
            de2_dx,
            de0_dy,
            de1_dy,
            de2_dy,
            base_e0,
            base_e1,
            base_e2,
            az,
            bz,
            cz,
            arhw,
            brhw,
            crhw,
            au,
            bu,
            cu,
            av,
            bv,
            cv,
            ac,
            bc,
            cc,
            dz_dx,
            drhw_dx,
            du_dx,
            dv_dx,
            dr_dx,
            dg_dx,
            db_dx,
            da_dx,
            flat_rhw,
            flat_inv_rhw,
        })
    }

    pub(super) fn rasterize_band(
        &self,
        s: &mut BandTarget<'_>,
        p: &Options<'_>,
        band_top: i32,
        band_bottom: i32,
    ) -> u32 {
        let y_start = self.top.max(band_top);
        let y_end = self.bottom.min(band_bottom);
        if y_start > y_end {
            return 0;
        }

        // Step edge equations identically from `self.top` to `y_start` so every scanline
        // matches single-threaded `f32` accumulation bit-for-bit across band boundaries.
        let mut row_e0 = self.base_e0;
        let mut row_e1 = self.base_e1;
        let mut row_e2 = self.base_e2;
        for _ in self.top..y_start {
            row_e0 += self.de0_dy;
            row_e1 += self.de1_dy;
            row_e2 += self.de2_dy;
        }

        let left = self.left;
        let right = self.right;
        let tl0 = self.tl0;
        let tl1 = self.tl1;
        let tl2 = self.tl2;
        let inv_area = self.inv_area;
        let de0_dx = self.de0_dx;
        let de1_dx = self.de1_dx;
        let de2_dx = self.de2_dx;
        let de0_dy = self.de0_dy;
        let de1_dy = self.de1_dy;
        let de2_dy = self.de2_dy;
        let az = self.az;
        let bz = self.bz;
        let cz = self.cz;
        let arhw = self.arhw;
        let brhw = self.brhw;
        let crhw = self.crhw;
        let au = self.au;
        let bu = self.bu;
        let cu = self.cu;
        let av = self.av;
        let bv = self.bv;
        let cv = self.cv;
        let ac = self.ac;
        let bc = self.bc;
        let cc = self.cc;
        let dz_dx = self.dz_dx;
        let drhw_dx = self.drhw_dx;
        let du_dx = self.du_dx;
        let dv_dx = self.dv_dx;
        let dr_dx = self.dr_dx;
        let dg_dx = self.dg_dx;
        let db_dx = self.db_dx;
        let da_dx = self.da_dx;
        let flat_rhw = self.flat_rhw;
        let flat_inv_rhw = self.flat_inv_rhw;

        let has_native_depth = s.native_depth.is_some();
        let z_enable = p.z_enable != 0;
        let z_write = z_enable && p.z_write != 0;
        let alpha_test = p.alpha_test != 0;
        let alpha_blend = p.alpha_blend != 0;
        let tex_ref = p.texture.as_ref();
        let tex_fmt = tex_ref.map(|t| t.fmt());
        let tex_linear = tex_ref.is_some_and(|t| t.linear);

        let mut pixels = 0u32;
        let y_off = s.y_offset as usize;

        // Fast specialized 16-bit RGB565 + 16-bit native depth + opaque path
        // (covers >95% of 3D Sim/object triangles in The Sims 1).
        if s.bpp == 16 && has_native_depth && !alpha_blend {
            let pitch = s.pitch as usize;
            let (z_bytes, z_pitch) = s.native_depth.as_mut().unwrap();
            let z_pitch = *z_pitch as usize;
            let z_func = p.z_func;
            let alpha_func = p.alpha_func;
            let alpha_ref = p.alpha_ref as u16;
            for y in y_start..=y_end {
                let mut x0 = left;
                let mut x1 = right;
                if clip_edge_span(row_e0, de0_dx, left, &mut x0, &mut x1)
                    && clip_edge_span(row_e1, de1_dx, left, &mut x0, &mut x1)
                    && clip_edge_span(row_e2, de2_dx, left, &mut x0, &mut x1)
                {
                    let dx_start = (x0 - left) as f32;
                    let mut e0 = row_e0 + dx_start * de0_dx;
                    let mut e1 = row_e1 + dx_start * de1_dx;
                    let mut e2 = row_e2 + dx_start * de2_dx;

                    let w0 = e0 * inv_area;
                    let w1 = e1 * inv_area;
                    let w2 = e2 * inv_area;
                    let mut z = az * w0 + bz * w1 + cz * w2;
                    let mut rhw = arhw * w0 + brhw * w1 + crhw * w2;
                    let mut u_w = au * w0 + bu * w1 + cu * w2;
                    let mut v_w = av * w0 + bv * w1 + cv * w2;
                    let mut cr = ac[0] * w0 + bc[0] * w1 + cc[0] * w2;
                    let mut cg = ac[1] * w0 + bc[1] * w1 + cc[1] * w2;
                    let mut cb = ac[2] * w0 + bc[2] * w1 + cc[2] * w2;
                    let mut ca = ac[3] * w0 + bc[3] * w1 + cc[3] * w2;

                    let ly = y as usize - y_off;
                    let row_pix = &mut s.pixels[ly * pitch..];
                    let row_z = &mut z_bytes[ly * z_pitch..];
                    let mut entered = false;

                    for x in x0..=x1 {
                        let in_tri = (e0 > 0.0 || (e0 == 0.0 && tl0))
                            && (e1 > 0.0 || (e1 == 0.0 && tl1))
                            && (e2 > 0.0 || (e2 == 0.0 && tl2));
                        if in_tri {
                            entered = true;
                            if (0.0..=1.0).contains(&z) {
                                let q16 = (z * 65535.0 + 0.5) as u16;
                                let off = (x as usize) * 2;
                                let depth_pass = !z_enable
                                    || compare_u16(
                                        z_func,
                                        q16,
                                        u16::from_le_bytes([row_z[off], row_z[off + 1]]),
                                    );
                                if depth_pass {
                                    let diffuse = (((ca.clamp(0.0, 255.0) + 0.5) as u32) << 24)
                                        | (((cr.clamp(0.0, 255.0) + 0.5) as u32) << 16)
                                        | (((cg.clamp(0.0, 255.0) + 0.5) as u32) << 8)
                                        | ((cb.clamp(0.0, 255.0) + 0.5) as u32);
                                    let packed_opt = if let Some(tex) = tex_ref {
                                        if flat_rhw {
                                            let u = u_w * flat_inv_rhw;
                                            let v = v_w * flat_inv_rhw;
                                            let sample = if tex_linear {
                                                tex.sample(u as f64, v as f64)
                                            } else {
                                                tex.sample_nearest_fast(u, v, tex_fmt.unwrap())
                                            };
                                            Some(texture::combine(&p.stage, diffuse, sample))
                                        } else if rhw == 0.0 {
                                            None
                                        } else {
                                            let inv_rhw = 1.0 / rhw;
                                            let u = u_w * inv_rhw;
                                            let v = v_w * inv_rhw;
                                            let sample = if tex_linear {
                                                tex.sample(u as f64, v as f64)
                                            } else {
                                                tex.sample_nearest_fast(u, v, tex_fmt.unwrap())
                                            };
                                            Some(texture::combine(&p.stage, diffuse, sample))
                                        }
                                    } else {
                                        Some(diffuse)
                                    };
                                    if let Some(packed) = packed_opt {
                                        if !alpha_test
                                            || compare_u16(
                                                alpha_func,
                                                (packed >> 24) as u16,
                                                alpha_ref,
                                            )
                                        {
                                            let c16 = pack_rgb565(packed);
                                            row_pix[off] = c16[0];
                                            row_pix[off + 1] = c16[1];
                                            if z_write {
                                                let qb = q16.to_le_bytes();
                                                row_z[off] = qb[0];
                                                row_z[off + 1] = qb[1];
                                            }
                                            pixels += 1;
                                        }
                                    }
                                }
                            }
                        } else if entered {
                            break;
                        }
                        e0 += de0_dx;
                        e1 += de1_dx;
                        e2 += de2_dx;
                        z += dz_dx;
                        rhw += drhw_dx;
                        u_w += du_dx;
                        v_w += dv_dx;
                        cr += dr_dx;
                        cg += dg_dx;
                        cb += db_dx;
                        ca += da_dx;
                    }
                }
                row_e0 += de0_dy;
                row_e1 += de1_dy;
                row_e2 += de2_dy;
            }
            return pixels;
        }

        // General fallback path (32bpp, alpha blending, or software f32 depth).
        for y in y_start..=y_end {
            let mut x0 = left;
            let mut x1 = right;
            if clip_edge_span(row_e0, de0_dx, left, &mut x0, &mut x1)
                && clip_edge_span(row_e1, de1_dx, left, &mut x0, &mut x1)
                && clip_edge_span(row_e2, de2_dx, left, &mut x0, &mut x1)
            {
                let dx_start = (x0 - left) as f32;
                let mut e0 = row_e0 + dx_start * de0_dx;
                let mut e1 = row_e1 + dx_start * de1_dx;
                let mut e2 = row_e2 + dx_start * de2_dx;
                let w0 = e0 * inv_area;
                let w1 = e1 * inv_area;
                let w2 = e2 * inv_area;
                let mut z = az * w0 + bz * w1 + cz * w2;
                let mut rhw = arhw * w0 + brhw * w1 + crhw * w2;
                let mut u_w = au * w0 + bu * w1 + cu * w2;
                let mut v_w = av * w0 + bv * w1 + cv * w2;
                let mut cr = ac[0] * w0 + bc[0] * w1 + cc[0] * w2;
                let mut cg = ac[1] * w0 + bc[1] * w1 + cc[1] * w2;
                let mut cb = ac[2] * w0 + bc[2] * w1 + cc[2] * w2;
                let mut ca = ac[3] * w0 + bc[3] * w1 + cc[3] * w2;
                let yu = y as u32;
                let mut entered = false;

                for x in x0..=x1 {
                    let in_tri = (e0 > 0.0 || (e0 == 0.0 && tl0))
                        && (e1 > 0.0 || (e1 == 0.0 && tl1))
                        && (e2 > 0.0 || (e2 == 0.0 && tl2));
                    if in_tri {
                        entered = true;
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
                                let diffuse = (((ca.clamp(0.0, 255.0) + 0.5) as u32) << 24)
                                    | (((cr.clamp(0.0, 255.0) + 0.5) as u32) << 16)
                                    | (((cg.clamp(0.0, 255.0) + 0.5) as u32) << 8)
                                    | ((cb.clamp(0.0, 255.0) + 0.5) as u32);
                                let packed_opt = if let Some(tex) = tex_ref {
                                    if rhw == 0.0 {
                                        None
                                    } else {
                                        let inv_rhw =
                                            if flat_rhw { flat_inv_rhw } else { 1.0 / rhw };
                                        let u = u_w * inv_rhw;
                                        let v = v_w * inv_rhw;
                                        let sample = if tex_linear {
                                            tex.sample(u as f64, v as f64)
                                        } else {
                                            tex.sample_nearest_fast(u, v, tex_fmt.unwrap())
                                        };
                                        Some(texture::combine(&p.stage, diffuse, sample))
                                    }
                                } else {
                                    Some(diffuse)
                                };
                                if let Some(mut packed) = packed_opt {
                                    let pass_alpha = !alpha_test
                                        || compare_u16(
                                            p.alpha_func,
                                            (packed >> 24) as u16,
                                            p.alpha_ref as u16,
                                        );
                                    if pass_alpha {
                                        if alpha_blend {
                                            let blended =
                                                blend(p, unpack(packed), s.read(xu, yu));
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
                    } else if entered {
                        break;
                    }
                    e0 += de0_dx;
                    e1 += de1_dx;
                    e2 += de2_dx;
                    z += dz_dx;
                    rhw += drhw_dx;
                    u_w += du_dx;
                    v_w += dv_dx;
                    cr += dr_dx;
                    cg += dg_dx;
                    cb += db_dx;
                    ca += da_dx;
                }
            }
            row_e0 += de0_dy;
            row_e1 += de1_dy;
            row_e2 += de2_dy;
        }
        pixels
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn triangle(s: &mut Target, p: &Options, vertices: [[f64; 7]; 3]) -> u32 {
    let Some(tri) = PreparedTri::prepare(s.width, s.height, p, vertices) else {
        return 0;
    };
    let mut band = BandTarget::from_target(s);
    tri.rasterize_band(&mut band, p, tri.top, tri.bottom)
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
