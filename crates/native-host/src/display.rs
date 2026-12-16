//! Display presenter:
//! - Headless PNG capture for fast x86_64 verification (`--headless-out`).
//! - SDL2 KMSDRM + OpenGL ES 2.0 renderer scaling `800x600` RGB565/RGBA -> `640x480`
//!   with `GL_LINEAR`/`GL_NEAREST` toggle and UV crop uniform ready for Phase 2 1:1 Zoom.

use crate::cursor::CursorSprite;
use crate::osk::OskOverlay;
use crate::sdl2_ffi::*;
use crate::smooth_pan::{FrameCameraMeta, GpuPanParams, SmoothPanState};
use anyhow::{Context, Result};
use sims_runtime::PackedFrame;
use std::ffi::{c_void, CString};
use std::fs::{self, File};
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Owned, Send-safe snapshot of a completed DirectDraw frame (`format` = 16 RGB565 or 32 RGBA8),
/// optionally paired with a clean World RGB565 buffer and per-frame Curved-HUD mask (`0x00`/`0xFF`).
pub struct HostFrame {
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub format: u32,
    pub pixels: Vec<u8>,
    pub world_pixels: Option<Vec<u8>>,
    pub hud_mask: Option<Vec<u8>>,
    /// Active clean World viewport height in guest pixels (`600` in Compact HUD,
    /// `500` in Full Live HUD, `450` in Full Buy/Build HUD).
    pub world_height: u32,
    pub seq: u64,
    pub cam: FrameCameraMeta,
}

impl HostFrame {
    /// Convert to tightly-packed RGBA8 for PNG output.
    pub fn to_rgba8(&self) -> Vec<u8> {
        let w = self.width as usize;
        let h = self.height as usize;
        let pitch = self.pitch as usize;
        if self.format == 32 && pitch == w * 4 && self.pixels.len() >= w * h * 4 {
            return self.pixels[..w * h * 4].to_vec();
        }
        let mut rgba = vec![0u8; w * h * 4];
        if self.format == 16 {
            for y in 0..h {
                let row_in = &self.pixels[y * pitch..y * pitch + w * 2];
                let row_out = &mut rgba[y * w * 4..(y + 1) * w * 4];
                for x in 0..w {
                    let c = u16::from_le_bytes([row_in[x * 2], row_in[x * 2 + 1]]);
                    let r = ((c >> 11) & 31) as u32;
                    let g = ((c >> 5) & 63) as u32;
                    let b = (c & 31) as u32;
                    let o = x * 4;
                    row_out[o] = ((r * 255) / 31) as u8;
                    row_out[o + 1] = ((g * 255) / 63) as u8;
                    row_out[o + 2] = ((b * 255) / 31) as u8;
                    row_out[o + 3] = 255;
                }
            }
        } else {
            for y in 0..h {
                let src = &self.pixels[y * pitch..y * pitch + w * 4];
                rgba[y * w * 4..(y + 1) * w * 4].copy_from_slice(src);
            }
        }
        rgba
    }

    /// Fast hash + non-black pixel ratio for headless boot progress detection.
    pub fn fingerprint(&self) -> (u64, f32) {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        let mut non_zero = 0u64;
        let mut sampled = 0u64;
        let step = (self.pixels.len() / 4096).max(4) & !1;
        let mut i = 0;
        while i + 1 < self.pixels.len() {
            let word = u16::from_le_bytes([self.pixels[i], self.pixels[i + 1]]);
            hash ^= u64::from(word);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            if word != 0 {
                non_zero += 1;
            }
            sampled += 1;
            i += step;
        }
        let ratio = if sampled == 0 {
            0.0
        } else {
            non_zero as f32 / sampled as f32
        };
        (hash, ratio)
    }
}

struct MailboxState {
    pending: Option<HostFrame>,
    recycled: Option<Vec<u8>>,
    recycled_world: Option<Vec<u8>>,
    recycled_mask: Option<Vec<u8>>,
    mask_scratch: Option<Vec<u8>>,
    seq: u64,
    finished: bool,
    last_publish: Option<Instant>,
}

/// Latest-frame mailbox connecting the guest thread to the main display/capture loop.
pub struct FrameMailbox {
    state: Mutex<MailboxState>,
    notify: Condvar,
}

impl FrameMailbox {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(MailboxState {
                pending: None,
                recycled: None,
                recycled_world: None,
                recycled_mask: None,
                mask_scratch: None,
                seq: 0,
                finished: false,
                last_publish: None,
            }),
            notify: Condvar::new(),
        })
    }

    /// Returns `true` if at least `min_interval` has elapsed to warrant copying a new framebuffer.
    /// Avoids cloning 960 KiB frames 600+ times/sec during unthrottled loading screens.
    pub fn should_accept_frame_with_min(&self, min_interval: Duration) -> bool {
        let guard = self.state.lock().unwrap();
        match guard.last_publish {
            None => true,
            Some(last) => last.elapsed() >= min_interval,
        }
    }

    pub fn publish(&self, packed: PackedFrame, cam: FrameCameraMeta) -> u64 {
        self.publish_internal(packed, cam, None)
    }

    /// Atomically publish `packed` (`primary_fb`) together with the synchronized clean `world_fb`
    /// and per-frame Curved-HUD mask whenever in-Lot GPU Smooth Pan is enabled and `world_fb` is valid.
    pub fn publish_with_world(
        &self,
        packed: PackedFrame,
        cam: FrameCameraMeta,
        smooth_pan: &SmoothPanState,
    ) -> u64 {
        self.publish_internal(packed, cam, Some(smooth_pan))
    }

    fn publish_internal(
        &self,
        packed: PackedFrame,
        cam: FrameCameraMeta,
        smooth_pan: Option<&SmoothPanState>,
    ) -> u64 {
        let want_world = smooth_pan
            .map(|sp| cam.in_lot && packed.format == 16 && sp.is_gpu_smooth_enabled() && sp.is_world_valid())
            .unwrap_or(false);

        let (mut buf, mut world_buf, mut mask_buf, mut scratch_buf) = {
            let mut guard = self.state.lock().unwrap();
            let prev_pending = guard.pending.take();
            let (p_pix, p_world, p_mask) = match prev_pending {
                Some(f) => (Some(f.pixels), f.world_pixels, f.hud_mask),
                None => (None, None, None),
            };
            let buf = guard.recycled.take().or(p_pix).unwrap_or_default();
            if want_world {
                let w = guard.recycled_world.take().or(p_world).unwrap_or_default();
                let m = guard.recycled_mask.take().or(p_mask).unwrap_or_default();
                let s = guard.mask_scratch.take().unwrap_or_default();
                (buf, Some(w), Some(m), Some(s))
            } else {
                if guard.recycled_world.is_none() {
                    guard.recycled_world = p_world;
                }
                if guard.recycled_mask.is_none() {
                    guard.recycled_mask = p_mask;
                }
                (buf, None, None, None)
            }
        };

        buf.clear();
        buf.extend_from_slice(&packed.pixels);

        let (final_world, final_mask, world_height) = if let (
            Some(sp),
            Some(mut wb),
            Some(mut mb),
            Some(mut sb),
        ) = (smooth_pan, world_buf.take(), mask_buf.take(), scratch_buf.take())
        {
            let captured_h = sp.try_build_world_and_mask(
                &buf,
                packed.pitch as usize,
                packed.width,
                packed.height,
                cam,
                &mut wb,
                &mut mb,
                &mut sb,
            );
            scratch_buf = Some(sb);
            if let Some(wh) = captured_h {
                (Some(wb), Some(mb), wh)
            } else {
                world_buf = Some(wb);
                mask_buf = Some(mb);
                (None, None, packed.height)
            }
        } else {
            (None, None, packed.height)
        };

        let mut guard = self.state.lock().unwrap();
        if let Some(sb) = scratch_buf {
            guard.mask_scratch = Some(sb);
        }
        if let Some(wb) = world_buf {
            if guard.recycled_world.is_none() {
                guard.recycled_world = Some(wb);
            }
        }
        if let Some(mb) = mask_buf {
            if guard.recycled_mask.is_none() {
                guard.recycled_mask = Some(mb);
            }
        }
        guard.seq += 1;
        let seq = guard.seq;
        let prev = guard.pending.replace(HostFrame {
            width: packed.width,
            height: packed.height,
            pitch: packed.pitch,
            format: packed.format,
            pixels: buf,
            world_pixels: final_world,
            hud_mask: final_mask,
            world_height,
            seq,
            cam,
        });
        if let Some(prev) = prev {
            if guard.recycled.is_none() {
                guard.recycled = Some(prev.pixels);
            }
            if guard.recycled_world.is_none() {
                guard.recycled_world = prev.world_pixels;
            }
            if guard.recycled_mask.is_none() {
                guard.recycled_mask = prev.hud_mask;
            }
        }
        guard.last_publish = Some(Instant::now());
        self.notify.notify_all();
        seq
    }

    /// Return a consumed frame's pixel buffers for double-buffered reuse (eliminates
    /// 960 KiB `malloc`/`free` churn on every published frame).
    pub fn recycle(&self, frame: HostFrame) {
        let mut guard = self.state.lock().unwrap();
        if guard.recycled.is_none() {
            guard.recycled = Some(frame.pixels);
        }
        if guard.recycled_world.is_none() {
            guard.recycled_world = frame.world_pixels;
        }
        if guard.recycled_mask.is_none() {
            guard.recycled_mask = frame.hud_mask;
        }
    }

    pub fn mark_finished(&self) {
        let mut guard = self.state.lock().unwrap();
        guard.finished = true;
        self.notify.notify_all();
    }

    pub fn wait_frame(&self, timeout: Duration) -> (Option<HostFrame>, bool) {
        let mut guard = self.state.lock().unwrap();
        if guard.pending.is_none() && !guard.finished {
            let (g, _) = self.notify.wait_timeout(guard, timeout).unwrap();
            guard = g;
        }
        (guard.pending.take(), guard.finished)
    }

    /// Non-blocking poll for the latest guest frame so the 60 Hz VSync SDL loop
    /// can redraw the cursor overlay smoothly without waiting an extra 16ms before swap.
    pub fn try_take_frame(&self) -> (Option<HostFrame>, bool) {
        let mut guard = self.state.lock().unwrap();
        (guard.pending.take(), guard.finished)
    }
}

pub fn save_frame_png(frame: &HostFrame, path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = File::create(path).with_context(|| format!("create {}", path.display()))?;
    let w = BufWriter::new(file);
    let mut encoder = png::Encoder::new(w, frame.width, frame.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    let rgba = frame.to_rgba8();
    writer.write_image_data(&rgba)?;
    Ok(())
}

/// Headless capture driver: saves milestone frames (`frame_XXXX.png`) + latest
/// `out_neighborhood.png` into `out_dir` until timeout or target frame count.
pub fn run_headless_loop(
    mailbox: &FrameMailbox,
    audio_ring: Option<&crate::audio::AudioRingBuffer>,
    out_dir: &Path,
    max_seconds: u64,
    max_frames: u64,
    abort: &dyn Fn(),
) -> Result<u64> {
    fs::create_dir_all(out_dir)?;
    let start = Instant::now();
    let mut last_hash = 0u64;
    let mut last_save = Instant::now() - Duration::from_secs(10);
    let mut distinct_saved = 0u64;
    let mut total_frames = 0u64;
    let mut total_audio_samples = 0usize;
    let mut max_audio_peak = 0.0f32;
    let mut last_frame: Option<HostFrame> = None;

    loop {
        if let Some(ring) = audio_ring {
            let (n, peak) = ring.drain_headless();
            total_audio_samples += n;
            if peak > max_audio_peak {
                max_audio_peak = peak;
            }
        }

        let elapsed = start.elapsed().as_secs();
        if elapsed >= max_seconds {
            println!(
                "[headless] reached time limit ({max_seconds}s); total_frames={total_frames}, distinct={distinct_saved}, audio_samples={total_audio_samples}, audio_peak={max_audio_peak:.4}"
            );
            abort();
            break;
        }

        let (frame_opt, finished) = mailbox.wait_frame(Duration::from_millis(50));
        if let Some(frame) = frame_opt {
            total_frames += 1;
            let (hash, non_black) = frame.fingerprint();
            if hash != last_hash && non_black > 0.01 && last_save.elapsed() >= Duration::from_secs(2) {
                last_hash = hash;
                last_save = Instant::now();
                distinct_saved += 1;
                let fname = format!("frame_{:04}_seq{:05}.png", distinct_saved, frame.seq);
                let path = out_dir.join(&fname);
                save_frame_png(&frame, &path)?;
                let rss = crate::host_memory::current_rss_mib()
                    .map(|v| format!("{v:.1} MiB"))
                    .unwrap_or_else(|| "?".into());
                println!(
                    "[headless] t={:.2}s saved {} ({}x{} fmt={} non_black={:.1}% RSS={})",
                    start.elapsed().as_secs_f64(),
                    path.display(),
                    frame.width,
                    frame.height,
                    frame.format,
                    non_black * 100.0,
                    rss
                );
            }
            if let Some(old) = last_frame.replace(frame) {
                mailbox.recycle(old);
            }
            if max_frames > 0 && total_frames >= max_frames {
                println!(
                    "[headless] reached target frame count ({max_frames}); stopping cleanly"
                );
                abort();
                break;
            }
        }
        if finished {
            break;
        }
    }

    if let Some(final_frame) = last_frame {
        let nbhd_path: PathBuf = out_dir.join("out_neighborhood.png");
        save_frame_png(&final_frame, &nbhd_path)?;
        println!(
            "[headless] wrote final frame -> {} ({}x{}, fmt={})",
            nbhd_path.display(),
            final_frame.width,
            final_frame.height,
            final_frame.format
        );
    }

    Ok(total_frames)
}

const VERTEX_SHADER_SRC: &str = "\
attribute vec2 a_pos;\n\
attribute vec2 a_uv;\n\
uniform vec4 u_uv_rect;\n\
varying vec2 v_uv;\n\
void main() {\n\
    v_uv = mix(u_uv_rect.xy, u_uv_rect.zw, a_uv);\n\
    gl_Position = vec4(a_pos, 0.0, 1.0);\n\
}\n";

const FRAGMENT_SHADER_SRC: &str = "\
precision mediump float;\n\
uniform sampler2D u_tex;\n\
uniform sampler2D u_world_tex;\n\
uniform sampler2D u_mask_tex;\n\
uniform vec4 u_pan_shift;\n\
uniform vec4 u_edge_params;\n\
varying vec2 v_uv;\n\
void main() {\n\
    if (u_edge_params.x > 0.5) {\n\
        float mask = texture2D(u_mask_tex, v_uv).r;\n\
        if (mask > 0.5) {\n\
            gl_FragColor = texture2D(u_tex, v_uv);\n\
        } else {\n\
            vec2 w_uv = v_uv - u_pan_shift.xy;\n\
            float v_max = u_pan_shift.z;\n\
            vec2 clamped = vec2(clamp(w_uv.x, 0.0, 1.0), clamp(w_uv.y, 0.0, v_max));\n\
            vec4 col = texture2D(u_world_tex, clamped);\n\
            vec2 oob_lo = max(-w_uv, vec2(0.0));\n\
            vec2 oob_hi = max(vec2(w_uv.x - 1.0, w_uv.y - v_max), vec2(0.0));\n\
            float oob = max(max(oob_lo.x, oob_hi.x), max(oob_lo.y, oob_hi.y));\n\
            float fade = clamp(oob / max(u_edge_params.y, 0.001), 0.0, 1.0);\n\
            gl_FragColor = vec4(mix(col.rgb, vec3(0.05, 0.07, 0.10), fade * 0.85), col.a);\n\
        }\n\
    } else {\n\
        gl_FragColor = texture2D(u_tex, v_uv);\n\
    }\n\
}\n";

/// Compute normalized UV shift `(du, dv, v_max)` for True Curved-HUD GPU Smooth Pan.
/// Returns `None` when panning is inactive or when clean `world_fb`/`hud_mask` are absent
/// (safe fallback to unshifted `primary_fb`; never falls back to a horizontal `y=500` cut).
#[inline]
fn compute_curved_pan_shift(
    pan: GpuPanParams,
    has_world_and_mask: bool,
    format: u32,
    game_w: u32,
    game_h: u32,
    world_h: u32,
) -> Option<[f32; 3]> {
    if !pan.active || !has_world_and_mask || format != 16 {
        return None;
    }
    let gw = game_w.max(1) as f32;
    let gh = game_h.max(1) as f32;
    let wh = world_h.clamp(1, game_h.max(1)) as f32;
    let v_max = ((wh - 0.5) / gh).clamp(0.0, 1.0);
    Some([pan.shift_x / gw, pan.shift_y / gh, v_max])
}

/// SDL2 + OpenGL ES 2.0 fullscreen/windowed display presenter (`800x600` -> `640x480`)
/// with hardware-composited 60 FPS `.cur` mouse cursor overlay and Dual-Layer GPU Smooth Pan.
pub struct SdlGlesDisplay {
    sdl: Arc<SdlLib>,
    window: *mut SDL_Window,
    gl_ctx: SDL_GLContext,
    gl: Gles2,
    program: u32,
    a_pos: i32,
    a_uv: i32,
    vbo: u32,
    cursor_vbo: u32,
    texture: u32,
    world_tex: u32,
    mask_tex: u32,
    cursor_tex: u32,
    cursor_tex_version: u64,
    fps_tex: u32,
    fps_tex_w: u32,
    fps_tex_h: u32,
    fps_text: String,
    status_tex: u32,
    status_tex_w: u32,
    status_tex_h: u32,
    status_text: String,
    osk_tex: u32,
    osk_tex_version: u64,
    u_uv_rect: i32,
    u_pan_shift: i32,
    u_edge_params: i32,
    tex_w: u32,
    tex_h: u32,
    tex_fmt: u32,
    world_tex_w: u32,
    world_tex_h: u32,
    mask_tex_w: u32,
    mask_tex_h: u32,
    last_uploaded_seq: u64,
    last_world_uploaded_seq: u64,
    linear_filter: bool,
    scratch: Vec<u8>,
}

/// Cursor overlay parameters passed on every 60 Hz presentation tick.
pub struct CursorOverlay<'a> {
    pub version: u64,
    pub sprite: &'a CursorSprite,
    /// Cursor position in guest `800x600` coordinates.
    pub game_x: f32,
    pub game_y: f32,
    /// Screen-pixel scale multiplier (`1.0` = exact 1:1 physical `32x32` px on R36H `640x480`).
    pub scale: f32,
}

impl SdlGlesDisplay {
    pub fn create(sdl: Arc<SdlLib>, linear_filter: bool) -> Result<Self> {
        // Request OpenGL ES 2.0 context (compatible with ARM Mali-G31 MP2 KMSDRM & desktop Mesa).
        unsafe {
            (sdl.gl_set_attribute)(SDL_GL_CONTEXT_PROFILE_MASK, SDL_GL_CONTEXT_PROFILE_ES);
            (sdl.gl_set_attribute)(SDL_GL_CONTEXT_MAJOR_VERSION, 2);
            (sdl.gl_set_attribute)(SDL_GL_CONTEXT_MINOR_VERSION, 0);
            (sdl.gl_set_attribute)(SDL_GL_DOUBLEBUFFER, 1);
        }

        let driver = unsafe {
            let p = (sdl.get_current_video_driver)();
            if p.is_null() {
                "unknown".to_string()
            } else {
                std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        };
        let is_kms = driver.eq_ignore_ascii_case("kmsdrm");
        let (init_w, init_h, flags) = if is_kms {
            (640, 480, SDL_WINDOW_OPENGL | SDL_WINDOW_FULLSCREEN_DESKTOP)
        } else {
            (
                800,
                600,
                SDL_WINDOW_OPENGL | SDL_WINDOW_SHOWN | SDL_WINDOW_RESIZABLE,
            )
        };

        let title = CString::new("The Sims 1 (R36H Native Host)")?;
        let window = unsafe {
            (sdl.create_window)(
                title.as_ptr(),
                SDL_WINDOWPOS_CENTERED,
                SDL_WINDOWPOS_CENTERED,
                init_w,
                init_h,
                flags,
            )
        };
        if window.is_null() {
            anyhow::bail!("SDL_CreateWindow failed ({driver}): {}", sdl.last_error());
        }

        let gl_ctx = unsafe { (sdl.gl_create_context)(window) };
        if gl_ctx.is_null() {
            unsafe {
                (sdl.destroy_window)(window);
            }
            anyhow::bail!("SDL_GL_CreateContext(GLES2) failed: {}", sdl.last_error());
        }

        unsafe {
            let _ = (sdl.gl_set_swap_interval)(1);
            let _ = (sdl.show_cursor)(0);
        }

        let gl = Gles2::load(&sdl)?;
        println!(
            "[display] SDL2 driver={driver} GLES2 renderer='{}' version='{}'",
            gl.string(GL_RENDERER),
            gl.string(GL_VERSION)
        );

        let p = init_gles_pipeline(&gl, linear_filter)?;

        Ok(Self {
            sdl,
            window,
            gl_ctx,
            gl,
            program: p.program,
            a_pos: p.a_pos,
            a_uv: p.a_uv,
            vbo: p.vbo,
            cursor_vbo: p.cursor_vbo,
            texture: p.texture,
            world_tex: p.world_tex,
            mask_tex: p.mask_tex,
            cursor_tex: p.cursor_tex,
            cursor_tex_version: 0,
            fps_tex: p.fps_tex,
            fps_tex_w: 0,
            fps_tex_h: 0,
            fps_text: String::new(),
            status_tex: p.status_tex,
            status_tex_w: 0,
            status_tex_h: 0,
            status_text: String::new(),
            osk_tex: p.osk_tex,
            osk_tex_version: 0,
            u_uv_rect: p.u_uv_rect,
            u_pan_shift: p.u_pan_shift,
            u_edge_params: p.u_edge_params,
            tex_w: 0,
            tex_h: 0,
            tex_fmt: 0,
            world_tex_w: 0,
            world_tex_h: 0,
            mask_tex_w: 0,
            mask_tex_h: 0,
            last_uploaded_seq: 0,
            last_world_uploaded_seq: 0,
            linear_filter,
            scratch: Vec::new(),
        })
    }

    pub fn window_size(&self) -> (i32, i32) {
        let (mut w, mut h) = (640, 480);
        unsafe {
            (self.sdl.get_window_size)(self.window, &mut w, &mut h);
        }
        (w.max(1), h.max(1))
    }

    pub fn set_linear_filter(&mut self, linear: bool) {
        if self.linear_filter == linear {
            return;
        }
        self.linear_filter = linear;
        let mode = if linear { GL_LINEAR } else { GL_NEAREST };
        unsafe {
            (self.gl.active_texture)(GL_TEXTURE0);
            (self.gl.bind_texture)(GL_TEXTURE_2D, self.texture);
            (self.gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, mode);
            (self.gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, mode);
            (self.gl.bind_texture)(GL_TEXTURE_2D, self.world_tex);
            (self.gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, mode);
            (self.gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, mode);
            (self.gl.bind_texture)(GL_TEXTURE_2D, self.texture);
        }
    }

    /// Upload `frame` to GLES 2.0 texture (only when `frame.seq` advances) and draw either:
    /// - Fast single fullscreen quad when idle / non-Lot / Classic mode (`!pan.active`), or
    /// - Dual-Layer GPU Smooth Pan (Layer 1: shifted World viewport with edge-reveal matte fade;
    ///   Layer 2: motionless locked bottom HUD).
    ///
    /// Draws the 60 FPS hardware-composited `.cur` cursor and optional FPS badge on top.
    pub fn present(
        &mut self,
        frame: &HostFrame,
        uv_rect: [f32; 4],
        pan: GpuPanParams,
        cursor: Option<CursorOverlay<'_>>,
        osk: Option<OskOverlay<'_>>,
    ) {
        let mut draw_w = 0;
        let mut draw_h = 0;
        unsafe {
            (self.sdl.gl_get_drawable_size)(self.window, &mut draw_w, &mut draw_h);
            draw_w = draw_w.max(1);
            draw_h = draw_h.max(1);
            (self.gl.viewport)(0, 0, draw_w, draw_h);
            (self.gl.active_texture)(GL_TEXTURE0);
            (self.gl.bind_texture)(GL_TEXTURE_2D, self.texture);
            (self.gl.pixel_store_i)(GL_UNPACK_ALIGNMENT, 1);
        }

        if frame.seq != self.last_uploaded_seq {
            let bpp = if frame.format == 16 { 2usize } else { 4usize };
            let tight_pitch = frame.width as usize * bpp;
            let upload_bytes: &[u8] = if frame.pitch as usize == tight_pitch {
                &frame.pixels[..tight_pitch * frame.height as usize]
            } else {
                self.scratch.resize(tight_pitch * frame.height as usize, 0);
                for y in 0..frame.height as usize {
                    let src_off = y * frame.pitch as usize;
                    let dst_off = y * tight_pitch;
                    self.scratch[dst_off..dst_off + tight_pitch]
                        .copy_from_slice(&frame.pixels[src_off..src_off + tight_pitch]);
                }
                &self.scratch
            };

            let (gl_fmt, gl_type) = if frame.format == 16 {
                (GL_RGB, GL_UNSIGNED_SHORT_5_6_5)
            } else {
                (GL_RGBA, GL_UNSIGNED_BYTE)
            };

            unsafe {
                if frame.width != self.tex_w
                    || frame.height != self.tex_h
                    || frame.format != self.tex_fmt
                {
                    (self.gl.tex_image_2d)(
                        GL_TEXTURE_2D,
                        0,
                        gl_fmt as i32,
                        frame.width as i32,
                        frame.height as i32,
                        0,
                        gl_fmt,
                        gl_type,
                        upload_bytes.as_ptr() as *const c_void,
                    );
                    self.tex_w = frame.width;
                    self.tex_h = frame.height;
                    self.tex_fmt = frame.format;
                } else {
                    (self.gl.tex_sub_image_2d)(
                        GL_TEXTURE_2D,
                        0,
                        0,
                        0,
                        frame.width as i32,
                        frame.height as i32,
                        gl_fmt,
                        gl_type,
                        upload_bytes.as_ptr() as *const c_void,
                    );
                }
            }
            self.last_uploaded_seq = frame.seq;
        }

        let curved_shift = compute_curved_pan_shift(
            pan,
            frame.world_pixels.is_some() && frame.hud_mask.is_some(),
            frame.format,
            frame.width,
            frame.height,
            frame.world_height,
        );

        let stride = (4 * std::mem::size_of::<f32>()) as i32;
        let uv_offset = (2 * std::mem::size_of::<f32>()) as *const c_void;

        unsafe {
            (self.gl.disable)(GL_BLEND);
            (self.gl.use_program)(self.program);
            (self.gl.uniform_4f)(
                self.u_uv_rect,
                uv_rect[0],
                uv_rect[1],
                uv_rect[2],
                uv_rect[3],
            );
            (self.gl.bind_buffer)(GL_ARRAY_BUFFER, self.vbo);
            if self.a_pos >= 0 {
                (self.gl.vertex_attrib_pointer)(self.a_pos as u32, 2, GL_FLOAT, 0, stride, std::ptr::null());
            }
            if self.a_uv >= 0 {
                (self.gl.vertex_attrib_pointer)(self.a_uv as u32, 2, GL_FLOAT, 0, stride, uv_offset);
            }

            if let Some([du, dv, v_max]) = curved_shift {
                let world_bytes = frame.world_pixels.as_ref().unwrap();
                let mask_bytes = frame.hud_mask.as_ref().unwrap();
                // Upload world_tex (unit 1) and mask_tex (unit 2) lazily only when actively panning.
                (self.gl.active_texture)(GL_TEXTURE1);
                (self.gl.bind_texture)(GL_TEXTURE_2D, self.world_tex);
                if frame.seq != self.last_world_uploaded_seq {
                    (self.gl.pixel_store_i)(GL_UNPACK_ALIGNMENT, 1);
                    if frame.width != self.world_tex_w || frame.height != self.world_tex_h {
                        (self.gl.tex_image_2d)(
                            GL_TEXTURE_2D,
                            0,
                            GL_RGB as i32,
                            frame.width as i32,
                            frame.height as i32,
                            0,
                            GL_RGB,
                            GL_UNSIGNED_SHORT_5_6_5,
                            world_bytes.as_ptr() as *const c_void,
                        );
                        self.world_tex_w = frame.width;
                        self.world_tex_h = frame.height;
                    } else {
                        (self.gl.tex_sub_image_2d)(
                            GL_TEXTURE_2D,
                            0,
                            0,
                            0,
                            frame.width as i32,
                            frame.height as i32,
                            GL_RGB,
                            GL_UNSIGNED_SHORT_5_6_5,
                            world_bytes.as_ptr() as *const c_void,
                        );
                    }
                }

                (self.gl.active_texture)(GL_TEXTURE2);
                (self.gl.bind_texture)(GL_TEXTURE_2D, self.mask_tex);
                if frame.seq != self.last_world_uploaded_seq {
                    (self.gl.pixel_store_i)(GL_UNPACK_ALIGNMENT, 1);
                    if frame.width != self.mask_tex_w || frame.height != self.mask_tex_h {
                        (self.gl.tex_image_2d)(
                            GL_TEXTURE_2D,
                            0,
                            GL_LUMINANCE as i32,
                            frame.width as i32,
                            frame.height as i32,
                            0,
                            GL_LUMINANCE,
                            GL_UNSIGNED_BYTE,
                            mask_bytes.as_ptr() as *const c_void,
                        );
                        self.mask_tex_w = frame.width;
                        self.mask_tex_h = frame.height;
                    } else {
                        (self.gl.tex_sub_image_2d)(
                            GL_TEXTURE_2D,
                            0,
                            0,
                            0,
                            frame.width as i32,
                            frame.height as i32,
                            GL_LUMINANCE,
                            GL_UNSIGNED_BYTE,
                            mask_bytes.as_ptr() as *const c_void,
                        );
                    }
                    self.last_world_uploaded_seq = frame.seq;
                }

                if self.u_pan_shift >= 0 {
                    (self.gl.uniform_4f)(self.u_pan_shift, du, dv, v_max, 0.0);
                }
                if self.u_edge_params >= 0 {
                    (self.gl.uniform_4f)(self.u_edge_params, 1.0, 0.025, 0.0, 0.0);
                }
                (self.gl.draw_arrays)(GL_TRIANGLE_STRIP, 0, 4);

                // Restore GLES2 state strictly before cursor/OSK/OSD overlays.
                (self.gl.active_texture)(GL_TEXTURE0);
                if self.u_edge_params >= 0 {
                    (self.gl.uniform_4f)(self.u_edge_params, 0.0, 0.025, 0.0, 0.0);
                }
            } else {
                if self.u_edge_params >= 0 {
                    (self.gl.uniform_4f)(self.u_edge_params, 0.0, 0.025, 0.0, 0.0);
                }
                (self.gl.draw_arrays)(GL_TRIANGLE_STRIP, 0, 4);
            }
        }

        if let Some(cur) = cursor {
            self.draw_cursor_overlay(cur, uv_rect, draw_w, draw_h, frame.width, frame.height);
        }

        if let Some(panel) = osk {
            self.draw_osk_overlay(panel);
        }

        if !self.fps_text.is_empty() && self.fps_tex_w > 0 && self.fps_tex_h > 0 {
            self.draw_osd_badge(self.fps_tex, self.fps_tex_w, self.fps_tex_h, draw_w, draw_h, true);
        }

        if !self.status_text.is_empty() && self.status_tex_w > 0 && self.status_tex_h > 0 {
            self.draw_osd_badge(
                self.status_tex,
                self.status_tex_w,
                self.status_tex_h,
                draw_w,
                draw_h,
                false,
            );
        }

        unsafe {
            (self.sdl.gl_swap_window)(self.window);
        }
    }

    /// Update the top-right hardware-composited FPS badge texture (only uploads when text changes).
    pub fn set_fps_overlay(&mut self, text: Option<&str>) {
        let Some(s) = text else {
            self.fps_text.clear();
            return;
        };
        if self.fps_text == s {
            return;
        }
        self.fps_text.clear();
        self.fps_text.push_str(s);

        let (w, h, rgba) = render_osd_badge(s);
        self.fps_tex_w = w;
        self.fps_tex_h = h;
        unsafe {
            (self.gl.bind_texture)(GL_TEXTURE_2D, self.fps_tex);
            (self.gl.pixel_store_i)(GL_UNPACK_ALIGNMENT, 1);
            (self.gl.tex_image_2d)(
                GL_TEXTURE_2D,
                0,
                GL_RGBA as i32,
                w as i32,
                h as i32,
                0,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                rgba.as_ptr() as *const c_void,
            );
        }
    }

    /// Update the top-left hardware-composited status badge (e.g. `SAVING...` / `SNAP ERR`).
    pub fn set_status_overlay(&mut self, text: Option<&str>) {
        let Some(s) = text else {
            self.status_text.clear();
            return;
        };
        if self.status_text == s {
            return;
        }
        self.status_text.clear();
        self.status_text.push_str(s);

        let (w, h, rgba) = render_osd_badge(s);
        self.status_tex_w = w;
        self.status_tex_h = h;
        unsafe {
            (self.gl.bind_texture)(GL_TEXTURE_2D, self.status_tex);
            (self.gl.pixel_store_i)(GL_UNPACK_ALIGNMENT, 1);
            (self.gl.tex_image_2d)(
                GL_TEXTURE_2D,
                0,
                GL_RGBA as i32,
                w as i32,
                h as i32,
                0,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                rgba.as_ptr() as *const c_void,
            );
        }
    }

    fn draw_osd_badge(
        &mut self,
        tex: u32,
        tex_w: u32,
        tex_h: u32,
        draw_w: i32,
        draw_h: i32,
        align_right: bool,
    ) {
        let dw = draw_w.max(1) as f32;
        let dh = draw_h.max(1) as f32;
        let scale = 2.0f32;
        let bw = tex_w as f32 * scale;
        let bh = tex_h as f32 * scale;
        let (x0, x1) = if align_right {
            let x1 = dw - 6.0;
            (x1 - bw, x1)
        } else {
            (6.0, 6.0 + bw)
        };
        let y0 = 6.0;
        let y1 = y0 + bh;

        let ndc_x0 = (x0 / dw) * 2.0 - 1.0;
        let ndc_x1 = (x1 / dw) * 2.0 - 1.0;
        let ndc_y0 = 1.0 - (y0 / dh) * 2.0;
        let ndc_y1 = 1.0 - (y1 / dh) * 2.0;

        #[rustfmt::skip]
        let verts: [f32; 16] = [
            ndc_x0, ndc_y1, 0.0, 1.0,
            ndc_x1, ndc_y1, 1.0, 1.0,
            ndc_x0, ndc_y0, 0.0, 0.0,
            ndc_x1, ndc_y0, 1.0, 0.0,
        ];

        let stride = (4 * std::mem::size_of::<f32>()) as i32;
        let uv_offset = (2 * std::mem::size_of::<f32>()) as *const c_void;

        unsafe {
            (self.gl.bind_texture)(GL_TEXTURE_2D, tex);
            (self.gl.enable)(GL_BLEND);
            (self.gl.blend_func)(GL_SRC_ALPHA, GL_ONE_MINUS_SRC_ALPHA);
            (self.gl.uniform_4f)(self.u_uv_rect, 0.0, 0.0, 1.0, 1.0);
            (self.gl.bind_buffer)(GL_ARRAY_BUFFER, self.cursor_vbo);
            (self.gl.buffer_sub_data)(
                GL_ARRAY_BUFFER,
                0,
                std::mem::size_of_val(&verts) as isize,
                verts.as_ptr() as *const c_void,
            );
            if self.a_pos >= 0 {
                (self.gl.vertex_attrib_pointer)(self.a_pos as u32, 2, GL_FLOAT, 0, stride, std::ptr::null());
            }
            if self.a_uv >= 0 {
                (self.gl.vertex_attrib_pointer)(self.a_uv as u32, 2, GL_FLOAT, 0, stride, uv_offset);
            }
            (self.gl.draw_arrays)(GL_TRIANGLE_STRIP, 0, 4);
            (self.gl.disable)(GL_BLEND);
        }
    }

    fn draw_cursor_overlay(
        &mut self,
        cur: CursorOverlay<'_>,
        uv_rect: [f32; 4],
        draw_w: i32,
        draw_h: i32,
        game_w: u32,
        game_h: u32,
    ) {
        let gw = game_w.max(1) as f32;
        let gh = game_h.max(1) as f32;
        let dw = draw_w.max(1) as f32;
        let dh = draw_h.max(1) as f32;

        // Map game-space cursor coordinates through active uv_rect (normal 0.8x OR 1:1 Zoom)
        // into exact physical screen pixels, snapped to integer pixels for razor-sharp 1:1 edges.
        let u_span = (uv_rect[2] - uv_rect[0]).max(0.0001);
        let v_span = (uv_rect[3] - uv_rect[1]).max(0.0001);
        let sx = ((cur.game_x / gw) - uv_rect[0]) / u_span;
        let sy = ((cur.game_y / gh) - uv_rect[1]) / v_span;

        let scale = cur.scale.clamp(0.5, 4.0);
        let px_x = (sx * dw).round();
        let px_y = (sy * dh).round();
        let x0 = px_x - (cur.sprite.hotspot_x as f32 * scale).round();
        let y0 = px_y - (cur.sprite.hotspot_y as f32 * scale).round();
        let x1 = x0 + (cur.sprite.width as f32 * scale).round();
        let y1 = y0 + (cur.sprite.height as f32 * scale).round();

        let ndc_x0 = (x0 / dw) * 2.0 - 1.0;
        let ndc_x1 = (x1 / dw) * 2.0 - 1.0;
        let ndc_y0 = 1.0 - (y0 / dh) * 2.0; // top
        let ndc_y1 = 1.0 - (y1 / dh) * 2.0; // bottom

        #[rustfmt::skip]
        let verts: [f32; 16] = [
            ndc_x0, ndc_y1, 0.0, 1.0,
            ndc_x1, ndc_y1, 1.0, 1.0,
            ndc_x0, ndc_y0, 0.0, 0.0,
            ndc_x1, ndc_y0, 1.0, 0.0,
        ];

        let stride = (4 * std::mem::size_of::<f32>()) as i32;
        let uv_offset = (2 * std::mem::size_of::<f32>()) as *const c_void;

        unsafe {
            (self.gl.bind_texture)(GL_TEXTURE_2D, self.cursor_tex);
            if cur.version != self.cursor_tex_version {
                (self.gl.pixel_store_i)(GL_UNPACK_ALIGNMENT, 1);
                (self.gl.tex_image_2d)(
                    GL_TEXTURE_2D,
                    0,
                    GL_RGBA as i32,
                    cur.sprite.width as i32,
                    cur.sprite.height as i32,
                    0,
                    GL_RGBA,
                    GL_UNSIGNED_BYTE,
                    cur.sprite.rgba.as_ptr() as *const c_void,
                );
                self.cursor_tex_version = cur.version;
            }

            (self.gl.enable)(GL_BLEND);
            (self.gl.blend_func)(GL_SRC_ALPHA, GL_ONE_MINUS_SRC_ALPHA);
            (self.gl.uniform_4f)(self.u_uv_rect, 0.0, 0.0, 1.0, 1.0);
            (self.gl.bind_buffer)(GL_ARRAY_BUFFER, self.cursor_vbo);
            (self.gl.buffer_sub_data)(
                GL_ARRAY_BUFFER,
                0,
                std::mem::size_of_val(&verts) as isize,
                verts.as_ptr() as *const c_void,
            );
            if self.a_pos >= 0 {
                (self.gl.vertex_attrib_pointer)(self.a_pos as u32, 2, GL_FLOAT, 0, stride, std::ptr::null());
            }
            if self.a_uv >= 0 {
                (self.gl.vertex_attrib_pointer)(self.a_uv as u32, 2, GL_FLOAT, 0, stride, uv_offset);
            }
            (self.gl.draw_arrays)(GL_TRIANGLE_STRIP, 0, 4);
            (self.gl.disable)(GL_BLEND);
        }
    }

    fn draw_osk_overlay(&mut self, osk: OskOverlay<'_>) {
        // Virtual 640x480 layout (matches NFSU2 vkbd): x=20..620, bottom y=236..470 or top y=10..244.
        let virt_w = 640.0f32;
        let virt_h = 480.0f32;
        let x0 = 20.0f32;
        let x1 = x0 + osk.width as f32;
        let y0 = if osk.top_docked { 10.0f32 } else { 236.0f32 };
        let y1 = y0 + osk.height as f32;

        let ndc_x0 = (x0 / virt_w) * 2.0 - 1.0;
        let ndc_x1 = (x1 / virt_w) * 2.0 - 1.0;
        let ndc_y0 = 1.0 - (y0 / virt_h) * 2.0; // top
        let ndc_y1 = 1.0 - (y1 / virt_h) * 2.0; // bottom

        #[rustfmt::skip]
        let verts: [f32; 16] = [
            ndc_x0, ndc_y1, 0.0, 1.0,
            ndc_x1, ndc_y1, 1.0, 1.0,
            ndc_x0, ndc_y0, 0.0, 0.0,
            ndc_x1, ndc_y0, 1.0, 0.0,
        ];

        let stride = (4 * std::mem::size_of::<f32>()) as i32;
        let uv_offset = (2 * std::mem::size_of::<f32>()) as *const c_void;

        unsafe {
            (self.gl.bind_texture)(GL_TEXTURE_2D, self.osk_tex);
            if osk.version != self.osk_tex_version {
                (self.gl.pixel_store_i)(GL_UNPACK_ALIGNMENT, 1);
                (self.gl.tex_image_2d)(
                    GL_TEXTURE_2D,
                    0,
                    GL_RGBA as i32,
                    osk.width as i32,
                    osk.height as i32,
                    0,
                    GL_RGBA,
                    GL_UNSIGNED_BYTE,
                    osk.rgba.as_ptr() as *const c_void,
                );
                self.osk_tex_version = osk.version;
            }

            if self.u_edge_params >= 0 {
                (self.gl.uniform_4f)(self.u_edge_params, 0.0, 0.025, 0.0, 0.0);
            }
            (self.gl.enable)(GL_BLEND);
            (self.gl.blend_func)(GL_SRC_ALPHA, GL_ONE_MINUS_SRC_ALPHA);
            (self.gl.uniform_4f)(self.u_uv_rect, 0.0, 0.0, 1.0, 1.0);
            (self.gl.bind_buffer)(GL_ARRAY_BUFFER, self.cursor_vbo);
            (self.gl.buffer_sub_data)(
                GL_ARRAY_BUFFER,
                0,
                std::mem::size_of_val(&verts) as isize,
                verts.as_ptr() as *const c_void,
            );
            if self.a_pos >= 0 {
                (self.gl.vertex_attrib_pointer)(self.a_pos as u32, 2, GL_FLOAT, 0, stride, std::ptr::null());
            }
            if self.a_uv >= 0 {
                (self.gl.vertex_attrib_pointer)(self.a_uv as u32, 2, GL_FLOAT, 0, stride, uv_offset);
            }
            (self.gl.draw_arrays)(GL_TRIANGLE_STRIP, 0, 4);
            (self.gl.disable)(GL_BLEND);
        }
    }
}

impl Drop for SdlGlesDisplay {
    fn drop(&mut self) {
        unsafe {
            (self.gl.delete_textures)(1, &self.texture);
            (self.gl.delete_textures)(1, &self.world_tex);
            (self.gl.delete_textures)(1, &self.mask_tex);
            (self.gl.delete_textures)(1, &self.cursor_tex);
            (self.gl.delete_textures)(1, &self.fps_tex);
            (self.gl.delete_textures)(1, &self.status_tex);
            (self.gl.delete_textures)(1, &self.osk_tex);
            (self.gl.delete_buffers)(1, &self.vbo);
            (self.gl.delete_buffers)(1, &self.cursor_vbo);
            (self.gl.delete_program)(self.program);
            (self.sdl.gl_delete_context)(self.gl_ctx);
            (self.sdl.destroy_window)(self.window);
        }
    }
}

fn compile_shader(gl: &Gles2, kind: u32, src: &str) -> Result<u32> {
    let cstr = CString::new(src)?;
    let ptr = cstr.as_ptr();
    unsafe {
        let sh = (gl.create_shader)(kind);
        (gl.shader_source)(sh, 1, &ptr, std::ptr::null());
        (gl.compile_shader)(sh);
        let mut ok = 0i32;
        (gl.get_shader_iv)(sh, GL_COMPILE_STATUS, &mut ok);
        if ok == 0 {
            let mut buf = vec![0u8; 1024];
            let mut len = 0i32;
            (gl.get_shader_info_log)(sh, buf.len() as i32, &mut len, buf.as_mut_ptr() as *mut _);
            (gl.delete_shader)(sh);
            let msg = String::from_utf8_lossy(&buf[..len.max(0) as usize]);
            anyhow::bail!("GLES2 shader compile failed: {msg}");
        }
        Ok(sh)
    }
}

struct GlesPipeline {
    program: u32,
    a_pos: i32,
    a_uv: i32,
    vbo: u32,
    cursor_vbo: u32,
    texture: u32,
    world_tex: u32,
    mask_tex: u32,
    cursor_tex: u32,
    fps_tex: u32,
    status_tex: u32,
    osk_tex: u32,
    u_uv_rect: i32,
    u_pan_shift: i32,
    u_edge_params: i32,
}

fn init_gles_pipeline(gl: &Gles2, linear_filter: bool) -> Result<GlesPipeline> {
    let vs = compile_shader(gl, GL_VERTEX_SHADER, VERTEX_SHADER_SRC)?;
    let fs = compile_shader(gl, GL_FRAGMENT_SHADER, FRAGMENT_SHADER_SRC)?;
    unsafe {
        let prog = (gl.create_program)();
        (gl.attach_shader)(prog, vs);
        (gl.attach_shader)(prog, fs);
        (gl.link_program)(prog);
        (gl.delete_shader)(vs);
        (gl.delete_shader)(fs);

        let mut ok = 0i32;
        (gl.get_program_iv)(prog, GL_LINK_STATUS, &mut ok);
        if ok == 0 {
            let mut buf = vec![0u8; 1024];
            let mut len = 0i32;
            (gl.get_program_info_log)(prog, buf.len() as i32, &mut len, buf.as_mut_ptr() as *mut _);
            (gl.delete_program)(prog);
            let msg = String::from_utf8_lossy(&buf[..len.max(0) as usize]);
            anyhow::bail!("GLES2 program link failed: {msg}");
        }

        (gl.use_program)(prog);
        let a_pos = (gl.get_attrib_location)(prog, c"a_pos".as_ptr());
        let a_uv = (gl.get_attrib_location)(prog, c"a_uv".as_ptr());
        let u_tex = (gl.get_uniform_location)(prog, c"u_tex".as_ptr());
        let u_world_tex = (gl.get_uniform_location)(prog, c"u_world_tex".as_ptr());
        let u_mask_tex = (gl.get_uniform_location)(prog, c"u_mask_tex".as_ptr());
        let u_uv_rect = (gl.get_uniform_location)(prog, c"u_uv_rect".as_ptr());
        let u_pan_shift = (gl.get_uniform_location)(prog, c"u_pan_shift".as_ptr());
        let u_edge_params = (gl.get_uniform_location)(prog, c"u_edge_params".as_ptr());
        (gl.uniform_1i)(u_tex, 0);
        if u_world_tex >= 0 {
            (gl.uniform_1i)(u_world_tex, 1);
        }
        if u_mask_tex >= 0 {
            (gl.uniform_1i)(u_mask_tex, 2);
        }
        if u_pan_shift >= 0 {
            (gl.uniform_4f)(u_pan_shift, 0.0, 0.0, 0.0, 0.0);
        }
        if u_edge_params >= 0 {
            (gl.uniform_4f)(u_edge_params, 0.0, 0.025, 0.0, 0.0);
        }

        // Fullscreen quad with DirectDraw top-to-bottom UV orientation:
        // top-left (-1, 1) -> (0, 0), bottom-right (1, -1) -> (1, 1).
        #[rustfmt::skip]
        let verts: [f32; 16] = [
            -1.0, -1.0,  0.0, 1.0,
             1.0, -1.0,  1.0, 1.0,
            -1.0,  1.0,  0.0, 0.0,
             1.0,  1.0,  1.0, 0.0,
        ];
        let mut vbo = 0u32;
        (gl.gen_buffers)(1, &mut vbo);
        (gl.bind_buffer)(GL_ARRAY_BUFFER, vbo);
        (gl.buffer_data)(
            GL_ARRAY_BUFFER,
            std::mem::size_of_val(&verts) as isize,
            verts.as_ptr() as *const c_void,
            GL_STATIC_DRAW,
        );

        let mut cursor_vbo = 0u32;
        (gl.gen_buffers)(1, &mut cursor_vbo);
        (gl.bind_buffer)(GL_ARRAY_BUFFER, cursor_vbo);
        (gl.buffer_data)(
            GL_ARRAY_BUFFER,
            std::mem::size_of_val(&verts) as isize,
            verts.as_ptr() as *const c_void,
            GL_DYNAMIC_DRAW,
        );

        (gl.bind_buffer)(GL_ARRAY_BUFFER, vbo);
        let stride = (4 * std::mem::size_of::<f32>()) as i32;
        if a_pos >= 0 {
            (gl.enable_vertex_attrib_array)(a_pos as u32);
            (gl.vertex_attrib_pointer)(a_pos as u32, 2, GL_FLOAT, 0, stride, std::ptr::null());
        }
        if a_uv >= 0 {
            (gl.enable_vertex_attrib_array)(a_uv as u32);
            (gl.vertex_attrib_pointer)(
                a_uv as u32,
                2,
                GL_FLOAT,
                0,
                stride,
                (2 * std::mem::size_of::<f32>()) as *const c_void,
            );
        }

        let mut tex = 0u32;
        (gl.gen_textures)(1, &mut tex);
        (gl.bind_texture)(GL_TEXTURE_2D, tex);
        let mode = if linear_filter { GL_LINEAR } else { GL_NEAREST };
        (gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, mode);
        (gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, mode);
        (gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
        (gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);

        let mut world_tex = 0u32;
        (gl.gen_textures)(1, &mut world_tex);
        (gl.bind_texture)(GL_TEXTURE_2D, world_tex);
        (gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, mode);
        (gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, mode);
        (gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
        (gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);

        let mut mask_tex = 0u32;
        (gl.gen_textures)(1, &mut mask_tex);
        (gl.bind_texture)(GL_TEXTURE_2D, mask_tex);
        (gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
        (gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
        (gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
        (gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);

        let mut cursor_tex = 0u32;
        (gl.gen_textures)(1, &mut cursor_tex);
        (gl.bind_texture)(GL_TEXTURE_2D, cursor_tex);
        (gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
        (gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
        (gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
        (gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);

        let mut fps_tex = 0u32;
        (gl.gen_textures)(1, &mut fps_tex);
        (gl.bind_texture)(GL_TEXTURE_2D, fps_tex);
        (gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
        (gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
        (gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
        (gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);

        let mut status_tex = 0u32;
        (gl.gen_textures)(1, &mut status_tex);
        (gl.bind_texture)(GL_TEXTURE_2D, status_tex);
        (gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
        (gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
        (gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
        (gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);

        let mut osk_tex = 0u32;
        (gl.gen_textures)(1, &mut osk_tex);
        (gl.bind_texture)(GL_TEXTURE_2D, osk_tex);
        (gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
        (gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
        (gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
        (gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);

        (gl.clear_color)(0.0, 0.0, 0.0, 1.0);
        (gl.clear)(GL_COLOR_BUFFER_BIT);

        Ok(GlesPipeline {
            program: prog,
            a_pos,
            a_uv,
            vbo,
            cursor_vbo,
            texture: tex,
            world_tex,
            mask_tex,
            cursor_tex,
            fps_tex,
            status_tex,
            osk_tex,
            u_uv_rect,
            u_pan_shift,
            u_edge_params,
        })
    }
}

/// Tiny crisp 5x7 bitmap font renderer for the GPU FPS badge (zero external deps).
fn render_osd_badge(text: &str) -> (u32, u32, Vec<u8>) {
    let chars: Vec<char> = text.chars().collect();
    let pad_x = 3usize;
    let pad_y = 2usize;
    let w = (chars.len() * 6).saturating_sub(1) + pad_x * 2;
    let h = 7 + pad_y * 2;
    let mut rgba = vec![0u8; w * h * 4];

    // Semi-transparent dark backdrop (60% opacity).
    for px in rgba.chunks_exact_mut(4) {
        px[0] = 0;
        px[1] = 0;
        px[2] = 0;
        px[3] = 153;
    }

    for (ci, &ch) in chars.iter().enumerate() {
        let rows = glyph_5x7(ch);
        let ox = pad_x + ci * 6;
        for (ry, &bits) in rows.iter().enumerate() {
            for rx in 0..5usize {
                if (bits & (1 << (4 - rx))) != 0 {
                    let x = ox + rx;
                    let y = pad_y + ry;
                    if x < w && y < h {
                        let o = (y * w + x) * 4;
                        rgba[o] = 255;
                        rgba[o + 1] = 240;
                        rgba[o + 2] = 64;
                        rgba[o + 3] = 255;
                    }
                }
            }
        }
    }

    (w as u32, h as u32, rgba)
}

fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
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
        'G' => [0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110],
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
        '.' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b01100, 0b01100],
        '/' => [0b00001, 0b00010, 0b00010, 0b00100, 0b01000, 0b01000, 0b10000],
        '-' => [0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000],
        '!' => [0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00000, 0b00100],
        _ => [0; 7],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    fn make_packed(fill: u8, len: usize) -> PackedFrame {
        PackedFrame {
            width: 4,
            height: 2,
            pitch: 8,
            format: 16,
            pixels: Rc::new(vec![fill; len]),
        }
    }

    #[test]
    fn frame_mailbox_recycles_buffers_without_reallocation() {
        let mb = FrameMailbox::new();
        let meta = FrameCameraMeta {
            in_lot: true,
            cam_x: 120,
            cam_y: 80,
            zoom: 2,
            rotation: 1,
            hud_top_y: 500,
        };
        mb.publish(make_packed(0x11, 16), meta);
        let (f1, _) = mb.try_take_frame();
        let f1 = f1.expect("frame 1");
        let ptr1 = f1.pixels.as_ptr();
        assert_eq!(f1.cam, meta);

        mb.publish(make_packed(0x22, 16), FrameCameraMeta::default());
        let (f2, _) = mb.try_take_frame();
        let f2 = f2.expect("frame 2");
        let ptr2 = f2.pixels.as_ptr();

        // Recycle f1, then publish f3 -> must reuse f1's Vec allocation.
        mb.recycle(f1);
        mb.publish(make_packed(0x33, 16), meta);
        let (f3, _) = mb.try_take_frame();
        let f3 = f3.expect("frame 3");
        assert_eq!(f3.pixels.as_ptr(), ptr1);
        assert_eq!(f3.pixels, vec![0x33; 16]);

        // Overwriting an unconsumed pending frame reuses its buffer without reallocating.
        mb.recycle(f2);
        mb.publish(make_packed(0x44, 16), meta);
        mb.publish(make_packed(0x55, 16), meta);
        let (f5, _) = mb.try_take_frame();
        let f5 = f5.expect("frame 5");
        assert_eq!(f5.pixels.as_ptr(), ptr2);
        assert_eq!(f5.pixels, vec![0x55; 16]);
    }

    #[test]
    fn curved_pan_shift_computes_uv_delta_and_falls_back_cleanly_without_world_mask() {
        let pan = GpuPanParams {
            active: true,
            shift_x: 16.0,
            shift_y: -12.0,
            hud_top_y: 500,
        };
        // Valid clean world_fb + hud_mask + RGB565 (Compact HUD 600/600) -> exact UV delta + v_max.
        let shift = compute_curved_pan_shift(pan, true, 16, 800, 600, 600).expect("curved shift");
        assert!((shift[0] - 0.02).abs() < 1e-6);
        assert!((shift[1] - (-0.02)).abs() < 1e-6);
        assert!((shift[2] - (599.5 / 600.0)).abs() < 1e-6);

        // Full Live HUD (500/600) & Buy/Build HUD (450/600) clamp v_max strictly inside clean world.
        let full_live = compute_curved_pan_shift(pan, true, 16, 800, 600, 500).expect("full live");
        assert!((full_live[2] - (499.5 / 600.0)).abs() < 1e-6);
        let full_tall = compute_curved_pan_shift(pan, true, 16, 800, 600, 450).expect("full tall");
        assert!((full_tall[2] - (449.5 / 600.0)).abs() < 1e-6);

        // Missing world_fb/hud_mask (e.g. legacy guest binary or before world_fb_valid) -> None (safe unshifted fallback).
        assert!(compute_curved_pan_shift(pan, false, 16, 800, 600, 600).is_none());
        // Non-RGB565 (32-bit) -> None.
        assert!(compute_curved_pan_shift(pan, true, 32, 800, 600, 600).is_none());
        // Inactive pan -> None.
        let idle = GpuPanParams { active: false, ..pan };
        assert!(compute_curved_pan_shift(idle, true, 16, 800, 600, 600).is_none());
    }

    #[test]
    fn osd_badge_renders_slash_for_fps_cap_format() {
        let (w, h, rgba) = render_osd_badge("FPS 30.0/30");
        assert!(w > 50 && h == 11);
        assert_eq!(rgba.len(), (w * h * 4) as usize);
        // Verify '/' glyph has lit yellow pixels (not blank fallback).
        let slash_rows = glyph_5x7('/');
        assert!(slash_rows.iter().any(|&r| r != 0));
    }

    #[test]
    fn osd_badge_renders_snapshot_status_messages() {
        for msg in ["SAVING...", "SNAP ERR"] {
            let (w, h, rgba) = render_osd_badge(msg);
            assert!(w > 30 && h == 11);
            assert_eq!(rgba.len(), (w * h * 4) as usize);
            for ch in msg.chars().filter(|c| !c.is_whitespace()) {
                assert!(
                    glyph_5x7(ch).iter().any(|&r| r != 0),
                    "missing 5x7 glyph for '{ch}' in '{msg}'"
                );
            }
            // Verify lit yellow pixels exist in RGBA output.
            assert!(rgba.chunks_exact(4).any(|px| px[0] == 255 && px[1] == 240));
        }
    }
}
