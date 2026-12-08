//! Primitive assembly and viewport clearing ported from the working D3D renderer.
use super::*;

#[derive(Default)]
pub(super) struct DrawScratch {
    vtx_bytes: Vec<u8>,
    idx_bytes: Vec<u8>,
    indices: Vec<usize>,
    lights: Vec<math::Light>,
    points: Vec<[f64; 10]>,
    tris: Vec<raster::PreparedTri>,
}

struct TexSnap {
    pixels: Rc<Vec<u8>>,
    width: u32,
    height: u32,
    pitch: u32,
    bpp: u32,
    masks: [u32; 4],
    source_key: Option<(u32, u32)>,
    palette: Option<[[u8; 4]; 256]>,
}

impl Graphics {
    pub(super) fn d3d_draw<M: GuestMemory>(
        &mut self,
        p: &mut Process<M>,
        a: &[u32],
        indexed: bool,
        legacy: bool,
    ) -> Result<u32> {
        let mut scratch = std::mem::take(&mut self.d3d.scratch);
        let result = self.d3d_draw_with_scratch(p, a, indexed, legacy, &mut scratch);
        self.d3d.scratch = scratch;
        result
    }

    fn d3d_draw_with_scratch<M: GuestMemory>(
        &mut self,
        p: &mut Process<M>,
        a: &[u32],
        indexed: bool,
        legacy: bool,
        scratch: &mut DrawScratch,
    ) -> Result<u32> {
        let id = self.d3d.device_id(a[0]).ok_or(Error::InvalidAllocation)?;
        let device = &self.d3d.devices[&id];
        let Some(view) = self.d3d.viewports.get(&device.viewport).cloned() else {
            return Ok(INVALID);
        };
        if !device.in_scene || a[3] == 0 || a[4] == 0 {
            return Ok(INVALID);
        }
        let fvf = if legacy {
            match a[2] {
                1 => 0x112,
                3 => 0x1c4,
                _ => return Ok(NOT_IMPLEMENTED),
            }
        } else {
            a[2]
        };
        let transformed = fvf & 14 == 4;
        if !(4..=6).contains(&a[1])
            || (!transformed && fvf & 14 != 2)
            || fvf & !0x1d6 != 0
            || (transformed && fvf & 16 != 0)
        {
            return Ok(NOT_IMPLEMENTED);
        }
        let count = if indexed { a[6] } else { a[4] };
        if (indexed && count != 0 && a[5] == 0) || (a[1] == 4 && !count.is_multiple_of(3)) {
            return Ok(INVALID);
        }
        let stride = vertices::stride(fvf);
        let size = (a[4] as usize)
            .checked_mul(stride)
            .filter(|size| *size <= MAX_BYTES)
            .ok_or(Error::InvalidRange)?;
        scratch.vtx_bytes.resize(size, 0);
        p.read(a[3], &mut scratch.vtx_bytes)?;
        if count as usize > MAX_BYTES / 2 {
            return Ok(INVALID);
        }
        scratch.indices.clear();
        scratch.indices.reserve(count as usize);
        if indexed {
            scratch.idx_bytes.resize(count as usize * 2, 0);
            p.read(a[5], &mut scratch.idx_bytes)?;
            scratch.indices.extend(
                scratch
                    .idx_bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|b| u16::from_le_bytes(*b) as usize),
            );
        } else {
            scratch.indices.extend(0..count as usize);
        }
        if scratch.indices.iter().any(|i| *i >= a[4] as usize) {
            return Ok(INVALID);
        }
        let material = self
            .d3d
            .materials
            .values()
            .find(|m| Some(m.handle) == device.light_states.get(1))
            .map(vertices::material);
        scratch.lights.clear();
        scratch.lights.extend(
            view.lights
                .iter()
                .filter_map(|id| self.d3d.lights.get(id))
                .map(vertices::light),
        );
        if !transformed && scratch.lights.iter().any(|l| l.enabled && l.kind > 4) {
            return Ok(NOT_IMPLEMENTED);
        }
        let xform = vertices::DrawTransform::new(device);
        scratch.points.clear();
        scratch.points.reserve(a[4] as usize);
        for b in scratch.vtx_bytes.chunks_exact(stride) {
            scratch.points.push(vertices::decode(
                b,
                fvf,
                &xform,
                &view,
                material.as_ref(),
                &scratch.lights,
            ));
        }
        let tex_surf_id = self
            .d3d
            .textures
            .get(&device.texture)
            .filter(|_| device.texture_states.get(1) != Some(1))
            .copied();
        if let Some(tid) = tex_surf_id {
            self.sync_surface_from_guest(p, tid)?;
        }
        let device = &self.d3d.devices[&id];
        let tex_snap = if let Some(tid) = tex_surf_id {
            if let Some(t) = self.surfaces.get(&tid) {
                let palette = if t.format.bits == 8 {
                    self.palettes.get(&t.palette).map(|p| p.entries)
                } else {
                    None
                };
                if !texture::supported(t)
                    || (t.format.bits == 8 && palette.is_none())
                    || device.texture_states.get(16) != device.texture_states.get(17)
                {
                    return Ok(NOT_IMPLEMENTED);
                }
                Some(TexSnap {
                    pixels: Rc::clone(&t.pixels),
                    width: t.width,
                    height: t.height,
                    pitch: t.pitch,
                    bpp: t.format.bits,
                    masks: texture::masks(t),
                    source_key: t.source_key,
                    palette,
                })
            } else {
                None
            }
        } else {
            None
        };
        let get = |k| device.render.get(k).unwrap_or(0);
        let stage = |k| device.texture_states.get(k).unwrap_or(0);
        let options = raster::Options {
            clip: [
                view.rect[0] as f64,
                view.rect[1] as f64,
                view.rect[0] as f64 + view.rect[2] as f64,
                view.rect[1] as f64 + view.rect[3] as f64,
            ],
            cull: get(22),
            z_enable: get(7),
            z_write: get(14),
            z_func: get(23),
            alpha_blend: get(27),
            src_blend: get(19),
            dst_blend: get(20),
            alpha_test: get(15),
            alpha_ref: get(24),
            alpha_func: get(25),
            stage: [
                stage(1),
                stage(2),
                stage(3),
                stage(4),
                stage(5),
                stage(6),
                device.texture_factor,
            ],
            texture: tex_snap.as_ref().map(|t| texture::TextureSampler {
                pixels: &t.pixels,
                width: t.width,
                height: t.height,
                pitch: t.pitch,
                bpp: t.bpp,
                masks: t.masks,
                palette: t.palette.as_ref().map(|p| p.as_slice()),
                color_key: if device.color_key { t.source_key } else { None },
                address_u: stage(13),
                address_v: stage(14),
                linear: stage(16) == 2,
                border: stage(15),
            }),
        };
        let mut extents = device.clip_extents;
        let update = a[if indexed { 7 } else { 5 }] & 8 == 0;
        let proj = view.projection();
        let mut triangles = 0u32;
        let points = &scratch.points;
        let indices = &scratch.indices;
        let tris = &mut scratch.tris;
        tris.clear();
        self.with_d3d_target(p, id, tex_surf_id, |target| {
            let t_w = target.width;
            let t_h = target.height;
            let mut min_y = i32::MAX;
            let mut max_y = i32::MIN;
            let mut total_area = 0u64;
            let mut update_bounds = |pts: &[[f64; 7]]| {
                if update {
                    if let Some(bounds) = extents.as_mut() {
                        for p in pts {
                            bounds[0] = bounds[0].min(p[0].max(options.clip[0]));
                            bounds[1] = bounds[1].max(p[0].min(options.clip[2]));
                            bounds[2] = bounds[2].min(p[1].max(options.clip[1]));
                            bounds[3] = bounds[3].max(p[1].min(options.clip[3]));
                            bounds[4] = bounds[4].min(p[2]);
                            bounds[5] = bounds[5].max(p[2]);
                        }
                    }
                }
            };
            let mut push_tri = |tri: [[f64; 7]; 3]| {
                if let Some(prepared) = raster::PreparedTri::prepare(t_w, t_h, &options, tri) {
                    min_y = min_y.min(prepared.top);
                    max_y = max_y.max(prepared.bottom);
                    total_area = total_area.saturating_add(prepared.bbox_area());
                    tris.push(prepared);
                }
            };
            let mut emit = |i: usize, j: usize, k: usize| {
                let t0 = points[indices[i]];
                let t1 = points[indices[j]];
                let t2 = points[indices[k]];
                if transformed {
                    let tri = [
                        [t0[0], t0[1], t0[2], t0[3], t0[4], t0[5], t0[6]],
                        [t1[0], t1[1], t1[2], t1[3], t1[4], t1[5], t1[6]],
                        [t2[0], t2[1], t2[2], t2[3], t2[4], t2[5], t2[6]],
                    ];
                    update_bounds(&tri);
                    push_tri(tri);
                } else {
                    let inside = |v: &[f64; 10]| {
                        let w = v[3];
                        w > 0.0
                            && v[0] >= -w
                            && v[0] <= w
                            && v[1] >= -w
                            && v[1] <= w
                            && v[2] >= 0.0
                            && v[2] <= w
                    };
                    if inside(&t0) && inside(&t1) && inside(&t2) {
                        let tri = [
                            math::project(t0, &proj),
                            math::project(t1, &proj),
                            math::project(t2, &proj),
                        ];
                        update_bounds(&tri);
                        push_tri(tri);
                    } else {
                        let polygon: Vec<[f64; 7]> = math::clip(&[t0, t1, t2])
                            .iter()
                            .map(|v| math::project(*v, &proj))
                            .collect();
                        update_bounds(&polygon);
                        for n in 1..polygon.len().saturating_sub(1) {
                            push_tri([polygon[0], polygon[n], polygon[n + 1]]);
                        }
                    }
                }
                triangles = triangles.wrapping_add(1);
            };
            match a[1] {
                4 => {
                    for i in (0..count as usize).step_by(3) {
                        emit(i, i + 1, i + 2);
                    }
                }
                5 => {
                    for i in 0..(count as usize).saturating_sub(2) {
                        emit(i + (i & 1), i + 1 - (i & 1), i + 2);
                    }
                }
                6 => {
                    for i in 1..(count as usize).saturating_sub(1) {
                        emit(0, i, i + 1);
                    }
                }
                _ => {}
            }
            if !tris.is_empty() {
                parallel::rasterize_triangles(target, &options, tris, min_y, max_y, total_area);
            }
        })?;
        let device = self.d3d.devices.get_mut(&id).unwrap();
        device.triangles = device.triangles.wrapping_add(triangles);
        device.clip_extents = extents;
        Ok(0)
    }

    pub(super) fn with_d3d_target<M: GuestMemory>(
        &mut self,
        p: &mut Process<M>,
        id: u32,
        tex_surf_id: Option<u32>,
        draw: impl FnOnce(&mut raster::Target),
    ) -> Result<()> {
        let target_id = self
            .d3d
            .devices
            .get(&id)
            .ok_or(Error::InvalidAllocation)?
            .target;
        let (t_w, t_h, t_pitch, t_bpp, t_primary, t_guest, t_len, t_host_cur, depth_id) = {
            let s = self
                .surfaces
                .get(&target_id)
                .ok_or(Error::InvalidAllocation)?;
            (
                s.width,
                s.height,
                s.pitch,
                s.format.bits,
                s.primary,
                s.guest_pixels,
                s.pixels.len(),
                s.host_pixels_current,
                s.depth,
            )
        };

        // Zero-copy direct guest-RAM rasterization when lazy_unlock is active and
        // the backbuffer's authoritative pixels currently live in guest RAM.
        let target_in_guest = self.lazy_unlock
            && !t_primary
            && t_guest != 0
            && !t_host_cur
            && tex_surf_id != Some(target_id);
        if target_in_guest {
            let depth_info = if depth_id != 0 {
                self.surfaces.get(&depth_id).map(|d| {
                    (
                        d.pitch,
                        d.guest_pixels,
                        d.pixels.len(),
                        d.host_pixels_current,
                    )
                })
            } else {
                None
            };
            match depth_info {
                None => {
                    let count = t_w as usize * t_h as usize;
                    let device = self
                        .d3d
                        .devices
                        .get_mut(&id)
                        .ok_or(Error::InvalidAllocation)?;
                    if device.depth.len() != count {
                        device.depth = vec![1.; count];
                    }
                    if let Some(t_slice) = p.slice_mut(t_guest, t_len) {
                        let mut target = raster::Target {
                            width: t_w,
                            height: t_h,
                            pitch: t_pitch,
                            bpp: t_bpp,
                            pixels: t_slice,
                            depth: &mut device.depth,
                            native_depth: None,
                        };
                        draw(&mut target);
                        return Ok(());
                    }
                }
                Some((d_pitch, d_guest, d_len, d_host_cur)) => {
                    let depth_in_guest = d_guest != 0 && !d_host_cur;
                    if depth_in_guest {
                        if let Some((t_slice, d_slice)) =
                            p.slices_mut_pair(t_guest, t_len, d_guest, d_len)
                        {
                            let mut target = raster::Target {
                                width: t_w,
                                height: t_h,
                                pitch: t_pitch,
                                bpp: t_bpp,
                                pixels: t_slice,
                                depth: &mut [],
                                native_depth: Some((d_slice, d_pitch)),
                            };
                            draw(&mut target);
                            return Ok(());
                        }
                    } else if let Some(t_slice) = p.slice_mut(t_guest, t_len) {
                        let depth_surf = self.surfaces.get_mut(&depth_id).unwrap();
                        let mut target = raster::Target {
                            width: t_w,
                            height: t_h,
                            pitch: t_pitch,
                            bpp: t_bpp,
                            pixels: t_slice,
                            depth: &mut [],
                            native_depth: Some((depth_surf.pixels_mut().as_mut_slice(), d_pitch)),
                        };
                        draw(&mut target);
                        return Ok(());
                    }
                }
            }
        }

        self.sync_surface_from_guest(p, target_id)?;
        if depth_id != 0 {
            self.sync_surface_from_guest(p, depth_id)?;
        }
        let device = self
            .d3d
            .devices
            .get_mut(&id)
            .ok_or(Error::InvalidAllocation)?;
        let count = t_w as usize * t_h as usize;
        if depth_id == 0 && device.depth.len() != count {
            device.depth = vec![1.; count];
        }
        let mut depth = self.surfaces.remove(&depth_id);
        let surface = self.surfaces.get_mut(&target_id).unwrap();
        let mut target = raster::Target {
            width: surface.width,
            height: surface.height,
            pitch: surface.pitch,
            bpp: surface.format.bits,
            pixels: surface.pixels_mut().as_mut_slice(),
            depth: if depth.is_some() {
                &mut []
            } else {
                &mut device.depth
            },
            native_depth: depth.as_mut().map(|d| {
                let pitch = d.pitch;
                (d.pixels_mut().as_mut_slice(), pitch)
            }),
        };
        draw(&mut target);
        if let Some(depth) = depth {
            self.surfaces.insert(depth_id, depth);
        }
        Ok(())
    }
}
