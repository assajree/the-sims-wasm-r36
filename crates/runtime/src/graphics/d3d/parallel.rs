//! Persistent horizontal-band worker pool for multi-core D3D software rasterization.
//!
//! Each worker renders a strictly disjoint horizontal slice `[band_top, band_bottom]` of the
//! color and depth buffers, iterating the exact same pre-prepared triangle list in draw order.
//! Because scanline bands never overlap in memory and edge equations step identically from
//! `tri.top`, output is bit-exact with single-threaded rasterization with zero lock contention.

use super::raster::{BandTarget, Options, PreparedTri, Target};

/// Minimum prepared triangle count to justify waking worker threads.
#[cfg(not(target_arch = "wasm32"))]
const PARALLEL_MIN_TRIS: usize = 8;
/// Minimum total triangle bounding-box pixel area required alongside `PARALLEL_MIN_TRIS`
/// so small multi-triangle meshes (e.g. distant Sim heads/hands) stay single-threaded.
#[cfg(not(target_arch = "wasm32"))]
const PARALLEL_MIN_TRIS_AREA: u64 = 1536;
/// Minimum total triangle bounding-box pixel area to justify waking worker threads.
#[cfg(not(target_arch = "wasm32"))]
const PARALLEL_MIN_AREA: u64 = 4096;
/// Minimum scanlines per band so workers do real shading work rather than fighting overhead.
#[cfg(not(target_arch = "wasm32"))]
const MIN_ROWS_PER_BAND: i32 = 4;

/// Decide whether a prepared triangle batch justifies waking the horizontal-band worker pool.
#[cfg(not(target_arch = "wasm32"))]
#[inline]
fn should_use_parallel(max_bands: usize, tri_count: usize, total_area: u64, span_rows: i32) -> bool {
    max_bands >= 2
        && (total_area >= PARALLEL_MIN_AREA
            || (tri_count >= PARALLEL_MIN_TRIS && total_area >= PARALLEL_MIN_TRIS_AREA))
        && span_rows >= MIN_ROWS_PER_BAND * 2
}

/// Rasterize all prepared triangles onto `target`, automatically using the persistent
/// horizontal-band worker pool on multi-core native hosts when the workload is large enough.
pub(super) fn rasterize_triangles(
    target: &mut Target<'_>,
    options: &Options<'_>,
    tris: &[PreparedTri],
    min_y: i32,
    max_y: i32,
    total_area: u64,
) -> u32 {
    if tris.is_empty() || min_y > max_y {
        return 0;
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let span_rows = max_y - min_y + 1;
        let max_bands = pool_max_bands();
        if should_use_parallel(max_bands, tris.len(), total_area, span_rows) {
            let bands = (span_rows / MIN_ROWS_PER_BAND)
                .clamp(2, max_bands as i32) as usize;
            return rasterize_parallel_bands(target, options, tris, min_y, max_y, bands);
        }
    }

    let _ = total_area;
    rasterize_single(target, options, tris, min_y, max_y)
}

/// Single-threaded reference rasterization over `[min_y, max_y]`.
pub(super) fn rasterize_single(
    target: &mut Target<'_>,
    options: &Options<'_>,
    tris: &[PreparedTri],
    min_y: i32,
    max_y: i32,
) -> u32 {
    let mut band = BandTarget::from_target(target);
    let mut pixels = 0u32;
    for tri in tris {
        pixels += tri.rasterize_band(&mut band, options, min_y, max_y);
    }
    pixels
}

#[cfg(not(target_arch = "wasm32"))]
mod native_pool {
    use super::*;
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex, OnceLock};
    use std::thread;

    /// Maximum total bands (1 main thread + up to 3 persistent worker threads on >=4 cores).
    const MAX_WORKERS: usize = 3;

    #[derive(Clone, Copy)]
    struct BandSliceDesc {
        pixels_ptr: *mut u8,
        pixels_len: usize,
        depth_ptr: *mut f32,
        depth_len: usize,
        z_ptr: *mut u8,
        z_len: usize,
        z_pitch: u32,
        has_native_depth: bool,
        width: u32,
        pitch: u32,
        bpp: u32,
        band_top: i32,
        band_bottom: i32,
    }

    // Safety: Each BandSliceDesc points to a strictly disjoint horizontal slice of the
    // caller's target buffers, guaranteed alive for the entire duration of the dispatch
    // because the main thread blocks until `remaining == 0` before returning.
    unsafe impl Send for BandSliceDesc {}
    unsafe impl Sync for BandSliceDesc {}

    #[derive(Clone, Copy)]
    struct WorkerJob {
        desc: BandSliceDesc,
        tris_ptr: *const PreparedTri,
        tris_len: usize,
        options_ptr: *const Options<'static>,
    }

    // Safety: Every pointer inside `WorkerJob` targets either immutable caller buffers
    // (`tris`, `options`) or a strictly disjoint mutable horizontal band slice of `target`,
    // guaranteed alive until `PoolShared::remaining` drops to 0 (enforced by `DispatchGuard`).
    unsafe impl Send for WorkerJob {}

    struct WakeState {
        generation: u64,
        tris_ptr: *const PreparedTri,
        tris_len: usize,
        options_ptr: *const Options<'static>,
        worker_bands: [Option<BandSliceDesc>; MAX_WORKERS],
    }

    unsafe impl Send for WakeState {}

    /// All synchronization primitives and per-worker slots live inside `'static` `Arc<PoolShared>`
    /// rather than on the caller's stack, eliminating stack use-after-free races for both idle
    /// workers and the last finishing worker's `done_mu`/`done_cv` notification.
    struct PoolShared {
        wake_mu: Mutex<WakeState>,
        wake_cv: Condvar,
        worker_pixels: [AtomicU32; MAX_WORKERS],
        remaining: AtomicUsize,
        done_mu: Mutex<()>,
        done_cv: Condvar,
    }

    struct RasterPool {
        worker_count: usize,
        dispatch_lock: Mutex<()>,
        shared: Arc<PoolShared>,
    }

    static POOL: OnceLock<RasterPool> = OnceLock::new();

    fn get_pool() -> &'static RasterPool {
        POOL.get_or_init(|| {
            let cpus = thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1);
            let target_workers = cpus.saturating_sub(1).min(MAX_WORKERS);
            let shared = Arc::new(PoolShared {
                wake_mu: Mutex::new(WakeState {
                    generation: 0,
                    tris_ptr: std::ptr::null(),
                    tris_len: 0,
                    options_ptr: std::ptr::null(),
                    worker_bands: [None; MAX_WORKERS],
                }),
                wake_cv: Condvar::new(),
                worker_pixels: [const { AtomicU32::new(0) }; MAX_WORKERS],
                remaining: AtomicUsize::new(0),
                done_mu: Mutex::new(()),
                done_cv: Condvar::new(),
            });
            let mut spawned = 0usize;
            for worker_idx in 0..target_workers {
                let s = Arc::clone(&shared);
                if thread::Builder::new()
                    .name(format!("d3d-raster-{worker_idx}"))
                    .spawn(move || worker_loop(worker_idx, s))
                    .is_ok()
                {
                    spawned += 1;
                } else {
                    break;
                }
            }
            RasterPool {
                worker_count: spawned,
                dispatch_lock: Mutex::new(()),
                shared,
            }
        })
    }

    pub(super) fn pool_max_bands() -> usize {
        get_pool().worker_count + 1
    }

    fn worker_loop(worker_idx: usize, shared: Arc<PoolShared>) {
        let mut seen_gen = 0u64;
        loop {
            // Copy our own band descriptor by value strictly while holding `wake_mu`.
            // Idle workers (`worker_bands[worker_idx].is_none()`) never touch any caller pointers.
            let job_opt: Option<WorkerJob> = {
                let mut st = shared.wake_mu.lock().unwrap();
                while st.generation == seen_gen {
                    st = shared.wake_cv.wait(st).unwrap();
                }
                seen_gen = st.generation;
                st.worker_bands[worker_idx].map(|desc| WorkerJob {
                    desc,
                    tris_ptr: st.tris_ptr,
                    tris_len: st.tris_len,
                    options_ptr: st.options_ptr,
                })
            };

            let Some(job) = job_opt else {
                continue;
            };

            let res = catch_unwind(AssertUnwindSafe(|| unsafe {
                run_band_desc(&job.desc, job.tris_ptr, job.tris_len, job.options_ptr)
            }));
            let px = res.unwrap_or(0);
            shared.worker_pixels[worker_idx].store(px, Ordering::Relaxed);

            // All accesses to caller buffers/pointers have completed before `fetch_sub(1)`.
            // `done_mu`/`done_cv` live in `Arc<PoolShared>`, so notifying after `fetch_sub`
            // is strictly lifetime-safe even if the caller has already woken and returned.
            if shared.remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
                let _g = shared.done_mu.lock().unwrap();
                shared.done_cv.notify_one();
            }
        }
    }

    /// RAII guard ensuring all active workers finish and `WakeState` pointers are cleared
    /// before `rasterize_parallel_bands` returns or unwinds on panic.
    struct DispatchGuard<'a> {
        shared: &'a PoolShared,
        finished: bool,
    }

    impl DispatchGuard<'_> {
        fn wait_and_clear(&mut self) {
            if self.finished {
                return;
            }
            // Brief low-latency spin before parking on Condvar (kept short for 4-core RK3326).
            let mut spins = 0u32;
            while self.shared.remaining.load(Ordering::Acquire) != 0 {
                if spins < 256 {
                    std::hint::spin_loop();
                    spins += 1;
                } else {
                    let mut g = self.shared.done_mu.lock().unwrap();
                    while self.shared.remaining.load(Ordering::Acquire) != 0 {
                        g = self.shared.done_cv.wait(g).unwrap();
                    }
                    break;
                }
            }
            // Clear caller pointers & band descriptors under `wake_mu` before buffers go out of scope.
            {
                let mut st = self.shared.wake_mu.lock().unwrap();
                st.tris_ptr = std::ptr::null();
                st.tris_len = 0;
                st.options_ptr = std::ptr::null();
                st.worker_bands = [None; MAX_WORKERS];
            }
            self.finished = true;
        }
    }

    impl Drop for DispatchGuard<'_> {
        fn drop(&mut self) {
            self.wait_and_clear();
        }
    }

    unsafe fn run_band_desc(
        desc: &BandSliceDesc,
        tris_ptr: *const PreparedTri,
        tris_len: usize,
        options_ptr: *const Options<'static>,
    ) -> u32 {
        let tris = std::slice::from_raw_parts(tris_ptr, tris_len);
        let options = &*options_ptr;
        let pixels = std::slice::from_raw_parts_mut(desc.pixels_ptr, desc.pixels_len);
        let depth = if desc.depth_len > 0 {
            std::slice::from_raw_parts_mut(desc.depth_ptr, desc.depth_len)
        } else {
            &mut []
        };
        let native_depth = if desc.has_native_depth {
            Some((
                std::slice::from_raw_parts_mut(desc.z_ptr, desc.z_len),
                desc.z_pitch,
            ))
        } else {
            None
        };
        let mut band = BandTarget {
            pixels,
            width: desc.width,
            pitch: desc.pitch,
            bpp: desc.bpp,
            depth,
            native_depth,
            y_offset: desc.band_top as u32,
        };
        let mut drawn = 0u32;
        for tri in tris {
            drawn += tri.rasterize_band(&mut band, options, desc.band_top, desc.band_bottom);
        }
        drawn
    }

    /// Split `target` into `num_bands` disjoint horizontal slices covering `[min_y, max_y]`
    /// using safe `split_at_mut`, execute Band 0 on the calling thread and Bands `1..num_bands`
    /// on persistent workers, and wait for all workers to finish before returning.
    pub(super) fn rasterize_parallel_bands(
        target: &mut Target<'_>,
        options: &Options<'_>,
        tris: &[PreparedTri],
        min_y: i32,
        max_y: i32,
        num_bands: usize,
    ) -> u32 {
        let pool = get_pool();
        let active_bands = num_bands.clamp(1, pool.worker_count + 1);
        let span_rows = max_y - min_y + 1;
        if active_bands < 2 || span_rows < 2 {
            return rasterize_single(target, options, tris, min_y, max_y);
        }

        let _dispatch_guard = pool.dispatch_lock.lock().unwrap();

        let width = target.width;
        let pitch = target.pitch as usize;
        let bpp = target.bpp;
        let has_native_depth = target.native_depth.is_some();
        let z_pitch = target
            .native_depth
            .as_ref()
            .map(|(_, p)| *p as usize)
            .unwrap_or(0);
        let has_f32_depth = !has_native_depth && !target.depth.is_empty();

        // Advance slices to `min_y` so every subsequent `split_at_mut` creates strictly disjoint
        // row-aligned slices for `[band_top, band_bottom]`.
        let start_y = min_y as usize;
        let pix_start = start_y * pitch;
        if pix_start >= target.pixels.len() {
            return 0;
        }
        let mut pix_rem = &mut target.pixels[pix_start..];
        let mut depth_rem: &mut [f32] = if has_f32_depth {
            let d_start = start_y * width as usize;
            if d_start >= target.depth.len() {
                return 0;
            }
            &mut target.depth[d_start..]
        } else {
            &mut []
        };
        let mut z_rem: &mut [u8] = if let Some((zb, _)) = target.native_depth.as_mut() {
            let z_start = start_y * z_pitch;
            if z_start >= zb.len() {
                return 0;
            }
            &mut zb[z_start..]
        } else {
            &mut []
        };

        // Partition `[min_y, max_y]` evenly into `active_bands` non-empty disjoint bands.
        let base_rows = span_rows / active_bands as i32;
        let extra = span_rows % active_bands as i32;
        let mut cur_y = min_y;

        let mut band_descs = [None; MAX_WORKERS + 1];
        for (b, slot) in band_descs.iter_mut().take(active_bands).enumerate() {
            let rows = base_rows + i32::from((b as i32) < extra);
            let band_top = cur_y;
            let band_bottom = cur_y + rows - 1;
            cur_y += rows;

            let is_last = b + 1 == active_bands;
            let pix_bytes = if is_last {
                pix_rem.len()
            } else {
                (rows as usize * pitch).min(pix_rem.len())
            };
            let (bpix, prest) = pix_rem.split_at_mut(pix_bytes);
            pix_rem = prest;

            let (bdepth, drest) = if has_f32_depth {
                let d_elems = if is_last {
                    depth_rem.len()
                } else {
                    (rows as usize * width as usize).min(depth_rem.len())
                };
                depth_rem.split_at_mut(d_elems)
            } else {
                (&mut [][..], &mut [][..])
            };
            depth_rem = drest;

            let (bz, zrest) = if has_native_depth {
                let z_bytes = if is_last {
                    z_rem.len()
                } else {
                    (rows as usize * z_pitch).min(z_rem.len())
                };
                z_rem.split_at_mut(z_bytes)
            } else {
                (&mut [][..], &mut [][..])
            };
            z_rem = zrest;

            *slot = Some(BandSliceDesc {
                pixels_ptr: bpix.as_mut_ptr(),
                pixels_len: bpix.len(),
                depth_ptr: bdepth.as_mut_ptr(),
                depth_len: bdepth.len(),
                z_ptr: bz.as_mut_ptr(),
                z_len: bz.len(),
                z_pitch: z_pitch as u32,
                has_native_depth,
                width,
                pitch: pitch as u32,
                bpp,
                band_top,
                band_bottom,
            });
        }

        let main_desc = band_descs[0].unwrap();
        let worker_active = active_bands - 1;
        let mut worker_bands = [None; MAX_WORKERS];
        worker_bands[..worker_active].copy_from_slice(&band_descs[1..=worker_active]);

        // Erase the lifetime of `options` strictly for the guarded dispatch; `DispatchGuard`
        // guarantees `remaining == 0` and clears `WakeState` before returning or unwinding.
        let options_ptr = (options as *const Options<'_>).cast::<Options<'static>>();
        let tris_ptr = tris.as_ptr();
        let tris_len = tris.len();

        for px in pool.shared.worker_pixels.iter().take(worker_active) {
            px.store(0, Ordering::Relaxed);
        }
        pool.shared.remaining.store(worker_active, Ordering::Release);

        // Publish job and wake worker threads.
        {
            let mut st = pool.shared.wake_mu.lock().unwrap();
            st.tris_ptr = tris_ptr;
            st.tris_len = tris_len;
            st.options_ptr = options_ptr;
            st.worker_bands = worker_bands;
            st.generation = st.generation.wrapping_add(1);
            pool.shared.wake_cv.notify_all();
        }

        let mut guard = DispatchGuard {
            shared: &pool.shared,
            finished: false,
        };

        // Execute Band 0 directly on the calling thread while workers run Bands 1..active_bands.
        let mut total_pixels = unsafe { run_band_desc(&main_desc, tris_ptr, tris_len, options_ptr) };

        guard.wait_and_clear();

        for px in pool.shared.worker_pixels.iter().take(worker_active) {
            total_pixels += px.load(Ordering::Relaxed);
        }
        total_pixels
    }
}

#[cfg(not(target_arch = "wasm32"))]
use native_pool::{pool_max_bands, rasterize_parallel_bands};

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::graphics::d3d::texture::TextureSampler;

    fn make_options<'a>(
        width: u32,
        height: u32,
        alpha_blend: u32,
        alpha_test: u32,
        z_enable: u32,
        texture: Option<TextureSampler<'a>>,
    ) -> Options<'a> {
        Options {
            clip: [0.0, 0.0, width as f64, height as f64],
            cull: 3, // D3DCULL_CCW
            z_enable,
            z_write: z_enable,
            z_func: 4, // D3DCMP_LESSEQUAL
            alpha_blend,
            src_blend: 5, // SRCALPHA
            dst_blend: 6, // INVSRCALPHA
            alpha_test,
            alpha_ref: 64,
            alpha_func: 7, // GREATEREQUAL
            texture,
            stage: [4, 2, 0, 2, 2, 0, 0xffff_ffff], // MODULATE
        }
    }

    fn verify_bit_exact(
        width: u32,
        height: u32,
        bpp: u32,
        use_native_depth: bool,
        options: &Options<'_>,
        raw_tris: &[[[f64; 7]; 3]],
        bands: usize,
    ) {
        let pitch = width * (bpp >> 3);
        let z_pitch = width * 2;
        let mut pix_single = vec![0x3au8; (pitch * height) as usize];
        let mut pix_par = pix_single.clone();
        let mut d_single = if use_native_depth {
            Vec::new()
        } else {
            vec![1.0f32; (width * height) as usize]
        };
        let mut d_par = d_single.clone();
        let mut z_single = if use_native_depth {
            vec![0xffu8; (z_pitch * height) as usize]
        } else {
            Vec::new()
        };
        let mut z_par = z_single.clone();

        let mut prepared = Vec::new();
        let mut min_y = i32::MAX;
        let mut max_y = i32::MIN;
        for &tri in raw_tris {
            if let Some(p) = PreparedTri::prepare(width, height, options, tri) {
                min_y = min_y.min(p.top);
                max_y = max_y.max(p.bottom);
                prepared.push(p);
            }
        }

        let mut t_single = Target {
            pixels: &mut pix_single,
            width,
            height,
            pitch,
            bpp,
            depth: &mut d_single,
            native_depth: if use_native_depth {
                Some((&mut z_single, z_pitch))
            } else {
                None
            },
        };
        let mut t_par = Target {
            pixels: &mut pix_par,
            width,
            height,
            pitch,
            bpp,
            depth: &mut d_par,
            native_depth: if use_native_depth {
                Some((&mut z_par, z_pitch))
            } else {
                None
            },
        };

        let px_s = if prepared.is_empty() {
            0
        } else {
            rasterize_single(&mut t_single, options, &prepared, min_y, max_y)
        };
        let px_p = if prepared.is_empty() {
            0
        } else {
            rasterize_parallel_bands(&mut t_par, options, &prepared, min_y, max_y, bands)
        };

        assert_eq!(px_s, px_p, "drawn pixel counts differ");
        assert_eq!(pix_single, pix_par, "color buffer mismatch");
        assert_eq!(d_single, d_par, "f32 depth buffer mismatch");
        assert_eq!(z_single, z_par, "native 16-bit depth buffer mismatch");
    }

    #[test]
    fn multicore_rgb565_native_depth_overlapping_textured_is_bit_exact() {
        // 16x16 RGB565 texture with varied colors.
        let mut tex_bytes = vec![0u8; 16 * 16 * 2];
        for y in 0..16usize {
            for x in 0..16usize {
                let c16 = (((x * 2) & 31) << 11 | ((y * 4) & 63) << 5 | ((x + y) & 31)) as u16;
                let off = (y * 16 + x) * 2;
                tex_bytes[off..off + 2].copy_from_slice(&c16.to_le_bytes());
            }
        }
        let sampler = TextureSampler {
            pixels: &tex_bytes,
            width: 16,
            height: 16,
            pitch: 32,
            bpp: 16,
            masks: [0xf800, 0x07e0, 0x001f, 0],
            palette: None,
            color_key: None,
            address_u: 1,
            address_v: 1,
            linear: false,
            border: 0,
        };
        let options = make_options(256, 192, 0, 0, 1, Some(sampler));

        // Mix of overlapping Z triangles, partial off-screen clips, perspective rhw,
        // degenerate (collinear/zero-area), NaN, and backface-culled triangles.
        let tris = [
            // Large background triangle spanning many bands (fractional coordinates)
            [
                [-12.3, -5.7, 0.85, 0.8, 0xffff8040u32 as f64, 0.0, 0.0],
                [270.4, 21.2, 0.75, 1.1, 0xff40ff80u32 as f64, 1.0, 0.0],
                [118.6, 210.8, 0.65, 0.9, 0xff4080ffu32 as f64, 0.5, 1.0],
            ],
            // Overlapping closer triangle (tests Z-compare and band split seams)
            [
                [40.25, 15.5, 0.30, 1.0, 0xffe0c020u32 as f64, 0.1, 0.2],
                [220.75, 48.25, 0.55, 1.0, 0xff20c0e0u32 as f64, 0.9, 0.3],
                [95.5, 175.75, 0.20, 1.0, 0xffc020e0u32 as f64, 0.4, 0.9],
            ],
            // Intersecting triangle that crosses the previous one in Z
            [
                [10.0, 90.3, 0.60, 0.7, 0xffaabbccu32 as f64, 0.0, 0.5],
                [245.0, 82.7, 0.15, 1.3, 0xffccbbaau32 as f64, 1.0, 0.5],
                [128.0, 188.1, 0.40, 1.0, 0xff55dd77u32 as f64, 0.5, 1.0],
            ],
            // Degenerate zero-area collinear triangle
            [
                [10.0, 10.0, 0.5, 1.0, 0xffffffffu32 as f64, 0.0, 0.0],
                [50.0, 50.0, 0.5, 1.0, 0xffffffffu32 as f64, 0.5, 0.5],
                [90.0, 90.0, 0.5, 1.0, 0xffffffffu32 as f64, 1.0, 1.0],
            ],
            // NaN vertex (must be skipped cleanly)
            [
                [f64::NAN, 10.0, 0.5, 1.0, 0xffffffffu32 as f64, 0.0, 0.0],
                [100.0, 10.0, 0.5, 1.0, 0xffffffffu32 as f64, 0.5, 0.5],
                [50.0, 100.0, 0.5, 1.0, 0xffffffffu32 as f64, 1.0, 1.0],
            ],
            // Backface-culled triangle (reversed winding)
            [
                [20.0, 20.0, 0.1, 1.0, 0xffff0000u32 as f64, 0.0, 0.0],
                [20.0, 160.0, 0.1, 1.0, 0xffff0000u32 as f64, 0.0, 1.0],
                [180.0, 20.0, 0.1, 1.0, 0xffff0000u32 as f64, 1.0, 0.0],
            ],
            // Tiny 1px sliver right across a band boundary
            [
                [60.0, 47.2, 0.05, 1.0, 0xff00ff00u32 as f64, 0.0, 0.0],
                [190.0, 48.1, 0.05, 1.0, 0xff00ff00u32 as f64, 1.0, 0.0],
                [125.0, 49.4, 0.05, 1.0, 0xff00ff00u32 as f64, 0.5, 1.0],
            ],
        ];

        for bands in [2usize, 3, 4] {
            verify_bit_exact(256, 192, 16, true, &options, &tris, bands);
        }
    }

    #[test]
    fn multicore_32bpp_alpha_blend_and_alpha_test_is_bit_exact() {
        let mut options = make_options(160, 120, 1, 1, 1, None);
        options.cull = 1; // D3DCULL_NONE (render both windings)
        options.clip = [8.0, 6.0, 152.0, 114.0];

        // Multiple overlapping translucent layers (draw order matters for alpha blending!).
        let tris = [
            [
                [5.0, 5.0, 0.7, 1.0, 0xc0ff2020u32 as f64, 0.0, 0.0],
                [155.0, 12.0, 0.7, 1.0, 0x8020ff20u32 as f64, 1.0, 0.0],
                [80.0, 118.0, 0.7, 1.0, 0xff2020ffu32 as f64, 0.5, 1.0],
            ],
            [
                [20.0, 100.0, 0.5, 1.0, 0x90ffffffu32 as f64, 0.0, 0.0],
                [140.0, 95.0, 0.5, 1.0, 0x30ffaa00u32 as f64, 1.0, 0.0], // alpha < 64 tests alpha_test!
                [75.0, 10.0, 0.5, 1.0, 0xd000aaffu32 as f64, 0.5, 1.0],
            ],
            [
                [40.0, 20.0, 0.3, 1.0, 0x70112233u32 as f64, 0.0, 0.0],
                [120.0, 30.0, 0.3, 1.0, 0xe0ddeeffu32 as f64, 1.0, 0.0],
                [90.0, 110.0, 0.3, 1.0, 0x20884422u32 as f64, 0.5, 1.0],
            ],
        ];

        // Repeated calls exercise persistent worker reuse across generations.
        for _ in 0..3 {
            for bands in [2usize, 3, 4] {
                verify_bit_exact(160, 120, 32, false, &options, &tris, bands);
            }
        }
    }

    #[test]
    fn multicore_padded_pitch_nonzero_miny_and_rapid_band_switching_stress() {
        // Exercises padded row pitch (`pitch > width * 2`, `z_pitch > width * 2`),
        // non-zero `min_y`, top-level `rasterize_triangles` threshold dispatch,
        // and 150 rapid back-to-back dispatches alternating `bands = 2, 3, 4`
        // (stressing idle-worker wakeup and last-worker completion synchronization).
        let width = 128u32;
        let height = 128u32;
        let pitch = width * 2 + 16; // 16-byte row padding
        let z_pitch = width * 2 + 8; // 8-byte depth padding
        let options = make_options(width, height, 0, 0, 1, None);

        let raw_tris: Vec<[[f64; 7]; 3]> = (0..10)
            .map(|i| {
                let f = i as f64;
                [
                    [10.0 + f * 3.0, 24.5 + f * 2.0, 0.8 - f * 0.05, 1.0, (0xff204080u32 + i * 0x00110907) as f64, 0.0, 0.0],
                    [118.0 - f * 2.0, 32.25 + f * 3.5, 0.7 - f * 0.04, 1.0, (0xff804020u32 + i * 0x00071109) as f64, 1.0, 0.0],
                    [64.5 + (f - 5.0) * 4.0, 110.75 - f * 1.5, 0.6 - f * 0.03, 1.0, (0xff40a060u32 + i * 0x00090711) as f64, 0.5, 1.0],
                ]
            })
            .collect();

        let mut prepared = Vec::new();
        let mut min_y = i32::MAX;
        let mut max_y = i32::MIN;
        let mut total_area = 0u64;
        for &tri in &raw_tris {
            if let Some(p) = PreparedTri::prepare(width, height, &options, tri) {
                min_y = min_y.min(p.top);
                max_y = max_y.max(p.bottom);
                total_area = total_area.saturating_add(p.bbox_area());
                prepared.push(p);
            }
        }
        assert!(min_y > 0, "expected non-zero min_y to exercise slice offset");
        assert!(prepared.len() >= PARALLEL_MIN_TRIS);

        let mut ref_pix = vec![0x5cu8; (pitch * height) as usize];
        let mut ref_z = vec![0xffu8; (z_pitch * height) as usize];
        let ref_px = {
            let mut t = Target {
                pixels: &mut ref_pix,
                width,
                height,
                pitch,
                bpp: 16,
                depth: &mut [],
                native_depth: Some((&mut ref_z, z_pitch)),
            };
            rasterize_single(&mut t, &options, &prepared, min_y, max_y)
        };

        // Top-level auto-dispatch (`rasterize_triangles`) must match reference bit-for-bit.
        let mut auto_pix = vec![0x5cu8; (pitch * height) as usize];
        let mut auto_z = vec![0xffu8; (z_pitch * height) as usize];
        let auto_px = {
            let mut t = Target {
                pixels: &mut auto_pix,
                width,
                height,
                pitch,
                bpp: 16,
                depth: &mut [],
                native_depth: Some((&mut auto_z, z_pitch)),
            };
            rasterize_triangles(&mut t, &options, &prepared, min_y, max_y, total_area)
        };
        assert_eq!(auto_px, ref_px);
        assert_eq!(auto_pix, ref_pix);
        assert_eq!(auto_z, ref_z);

        // Rapid alternating band-count stress loop.
        for iter in 0..150usize {
            let bands = 2 + (iter % 3); // 2, 3, 4
            let mut par_pix = vec![0x5cu8; (pitch * height) as usize];
            let mut par_z = vec![0xffu8; (z_pitch * height) as usize];
            let par_px = {
                let mut t = Target {
                    pixels: &mut par_pix,
                    width,
                    height,
                    pitch,
                    bpp: 16,
                    depth: &mut [],
                    native_depth: Some((&mut par_z, z_pitch)),
                };
                rasterize_parallel_bands(&mut t, &options, &prepared, min_y, max_y, bands)
            };
            assert_eq!(par_px, ref_px, "stress iter {iter} bands={bands}: pixel count");
            assert_eq!(par_pix, ref_pix, "stress iter {iter} bands={bands}: color");
            assert_eq!(par_z, ref_z, "stress iter {iter} bands={bands}: depth");
        }
    }

    #[test]
    fn area_gate_thresholds_and_bit_exact_parity() {
        // Gate unit checks: `tris >= 8` requires `area >= 1536`, while `tris < 8` requires `area >= 4096`.
        assert!(!should_use_parallel(4, PARALLEL_MIN_TRIS, PARALLEL_MIN_TRIS_AREA - 1, 32));
        assert!(should_use_parallel(4, PARALLEL_MIN_TRIS, PARALLEL_MIN_TRIS_AREA, 32));
        assert!(!should_use_parallel(4, PARALLEL_MIN_TRIS - 1, PARALLEL_MIN_AREA - 1, 32));
        assert!(should_use_parallel(4, PARALLEL_MIN_TRIS - 1, PARALLEL_MIN_AREA, 32));
        assert!(!should_use_parallel(4, PARALLEL_MIN_TRIS, PARALLEL_MIN_AREA, MIN_ROWS_PER_BAND * 2 - 1));
        assert!(!should_use_parallel(1, PARALLEL_MIN_TRIS, PARALLEL_MIN_AREA, 32));

        let width = 128u32;
        let height = 128u32;
        let pitch = width * 2;
        let z_pitch = width * 2;
        let options = make_options(width, height, 0, 0, 1, None);

        // Build two >= 8-triangle batches:
        //   1) `small` (`area < 1536`): stays single-threaded under `rasterize_triangles`.
        //   2) `medium` (`1536 <= area < 4096`): dispatches to the parallel pool.
        for (label, tri_size, expect_parallel) in [("small", 8.0f64, false), ("medium", 16.0f64, true)] {
            let raw_tris: Vec<[[f64; 7]; 3]> = (0..10u32)
                .map(|i| {
                    let x0 = 8.0 + (i % 5) as f64 * 22.0;
                    let y0 = 12.0 + (i / 5) as f64 * 48.0;
                    [
                        [x0, y0, 0.5 - i as f64 * 0.02, 1.0, (0xff3060a0u32 + i * 0x00090705) as f64, 0.0, 0.0],
                        [x0 + tri_size, y0 + 2.0, 0.45 - i as f64 * 0.02, 1.0, (0xffa06030u32 + i * 0x00050907) as f64, 1.0, 0.0],
                        [x0 + tri_size * 0.5, y0 + tri_size, 0.4 - i as f64 * 0.02, 1.0, (0xff60a030u32 + i * 0x00070509) as f64, 0.5, 1.0],
                    ]
                })
                .collect();

            let mut prepared = Vec::new();
            let mut min_y = i32::MAX;
            let mut max_y = i32::MIN;
            let mut total_area = 0u64;
            for &tri in &raw_tris {
                if let Some(p) = PreparedTri::prepare(width, height, &options, tri) {
                    min_y = min_y.min(p.top);
                    max_y = max_y.max(p.bottom);
                    total_area = total_area.saturating_add(p.bbox_area());
                    prepared.push(p);
                }
            }
            assert!(prepared.len() >= PARALLEL_MIN_TRIS, "{label}: expected >= 8 tris");
            let span_rows = max_y - min_y + 1;
            if expect_parallel {
                assert!(
                    (PARALLEL_MIN_TRIS_AREA..PARALLEL_MIN_AREA).contains(&total_area),
                    "{label}: expected area in [1536, 4096), got {total_area}"
                );
            } else {
                assert!(
                    total_area < PARALLEL_MIN_TRIS_AREA,
                    "{label}: expected area < 1536, got {total_area}"
                );
            }
            assert_eq!(
                should_use_parallel(4, prepared.len(), total_area, span_rows),
                expect_parallel,
                "{label}: gate decision mismatch"
            );

            let mut ref_pix = vec![0x42u8; (pitch * height) as usize];
            let mut ref_z = vec![0xffu8; (z_pitch * height) as usize];
            let ref_px = {
                let mut t = Target {
                    pixels: &mut ref_pix,
                    width,
                    height,
                    pitch,
                    bpp: 16,
                    depth: &mut [],
                    native_depth: Some((&mut ref_z, z_pitch)),
                };
                rasterize_single(&mut t, &options, &prepared, min_y, max_y)
            };

            let mut auto_pix = vec![0x42u8; (pitch * height) as usize];
            let mut auto_z = vec![0xffu8; (z_pitch * height) as usize];
            let auto_px = {
                let mut t = Target {
                    pixels: &mut auto_pix,
                    width,
                    height,
                    pitch,
                    bpp: 16,
                    depth: &mut [],
                    native_depth: Some((&mut auto_z, z_pitch)),
                };
                rasterize_triangles(&mut t, &options, &prepared, min_y, max_y, total_area)
            };

            assert_eq!(auto_px, ref_px, "{label}: pixel count mismatch");
            assert_eq!(auto_pix, ref_pix, "{label}: color buffer mismatch");
            assert_eq!(auto_z, ref_z, "{label}: native depth mismatch");
        }
    }
}
