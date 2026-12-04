//! Display presenter:
//! - Headless PNG capture for fast x86_64 verification (`--headless-out`).
//! - SDL2 KMSDRM + OpenGL ES 2.0 renderer scaling `800x600` RGB565/RGBA -> `640x480`
//!   with `GL_LINEAR`/`GL_NEAREST` toggle and UV crop uniform ready for Phase 2 1:1 Zoom.

use crate::cursor::CursorSprite;
use crate::sdl2_ffi::*;
use anyhow::{Context, Result};
use sims_runtime::PackedFrame;
use std::ffi::{c_void, CString};
use std::fs::{self, File};
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Owned, Send-safe snapshot of a completed DirectDraw frame (`format` = 16 RGB565 or 32 RGBA8).
pub struct HostFrame {
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub format: u32,
    pub pixels: Vec<u8>,
    pub seq: u64,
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
                seq: 0,
                finished: false,
                last_publish: None,
            }),
            notify: Condvar::new(),
        })
    }

    /// Returns `true` if enough time (~16ms) has elapsed to warrant copying a new framebuffer.
    /// Avoids cloning 960 KiB frames 600+ times/sec during unthrottled loading screens.
    pub fn should_accept_frame(&self) -> bool {
        let guard = self.state.lock().unwrap();
        match guard.last_publish {
            None => true,
            Some(last) => last.elapsed() >= Duration::from_millis(16),
        }
    }

    pub fn publish(&self, packed: PackedFrame) -> u64 {
        let mut buf = {
            let mut guard = self.state.lock().unwrap();
            guard
                .recycled
                .take()
                .or_else(|| guard.pending.take().map(|f| f.pixels))
                .unwrap_or_default()
        };
        buf.clear();
        buf.extend_from_slice(&packed.pixels);
        let mut guard = self.state.lock().unwrap();
        guard.seq += 1;
        let seq = guard.seq;
        let prev = guard.pending.replace(HostFrame {
            width: packed.width,
            height: packed.height,
            pitch: packed.pitch,
            format: packed.format,
            pixels: buf,
            seq,
        });
        if let Some(prev) = prev {
            if guard.recycled.is_none() {
                guard.recycled = Some(prev.pixels);
            }
        }
        guard.last_publish = Some(Instant::now());
        self.notify.notify_all();
        seq
    }

    /// Return a consumed frame's pixel buffer for double-buffered reuse (eliminates
    /// 960 KiB `malloc`/`free` churn on every published frame).
    pub fn recycle(&self, frame: HostFrame) {
        let mut guard = self.state.lock().unwrap();
        if guard.recycled.is_none() {
            guard.recycled = Some(frame.pixels);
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
varying vec2 v_uv;\n\
void main() {\n\
    gl_FragColor = texture2D(u_tex, v_uv);\n\
}\n";

/// SDL2 + OpenGL ES 2.0 fullscreen/windowed display presenter (`800x600` -> `640x480`)
/// with hardware-composited 60 FPS `.cur` mouse cursor overlay.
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
    cursor_tex: u32,
    cursor_tex_version: u64,
    fps_tex: u32,
    fps_tex_w: u32,
    fps_tex_h: u32,
    fps_text: String,
    u_uv_rect: i32,
    tex_w: u32,
    tex_h: u32,
    tex_fmt: u32,
    last_uploaded_seq: u64,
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

        let (program, a_pos, a_uv, vbo, cursor_vbo, texture, cursor_tex, fps_tex, u_uv_rect) =
            init_gles_pipeline(&gl, linear_filter)?;

        Ok(Self {
            sdl,
            window,
            gl_ctx,
            gl,
            program,
            a_pos,
            a_uv,
            vbo,
            cursor_vbo,
            texture,
            cursor_tex,
            cursor_tex_version: 0,
            fps_tex,
            fps_tex_w: 0,
            fps_tex_h: 0,
            fps_text: String::new(),
            u_uv_rect,
            tex_w: 0,
            tex_h: 0,
            tex_fmt: 0,
            last_uploaded_seq: 0,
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
            (self.gl.bind_texture)(GL_TEXTURE_2D, self.texture);
            (self.gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, mode);
            (self.gl.tex_parameter_i)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, mode);
        }
    }

    /// Upload `frame` to GLES 2.0 texture (only when `frame.seq` advances) and draw the
    /// fullscreen game quad + optional 60 FPS hardware-composited `.cur` cursor overlay.
    pub fn present(
        &mut self,
        frame: &HostFrame,
        uv_rect: [f32; 4],
        cursor: Option<CursorOverlay<'_>>,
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
            (self.gl.draw_arrays)(GL_TRIANGLE_STRIP, 0, 4);
        }

        if let Some(cur) = cursor {
            self.draw_cursor_overlay(cur, uv_rect, draw_w, draw_h, frame.width, frame.height);
        }

        if !self.fps_text.is_empty() && self.fps_tex_w > 0 && self.fps_tex_h > 0 {
            self.draw_fps_overlay(draw_w, draw_h);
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

    fn draw_fps_overlay(&mut self, draw_w: i32, draw_h: i32) {
        let dw = draw_w.max(1) as f32;
        let dh = draw_h.max(1) as f32;
        let scale = 2.0f32;
        let bw = self.fps_tex_w as f32 * scale;
        let bh = self.fps_tex_h as f32 * scale;
        let x1 = dw - 6.0;
        let x0 = x1 - bw;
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
            (self.gl.bind_texture)(GL_TEXTURE_2D, self.fps_tex);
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
}

impl Drop for SdlGlesDisplay {
    fn drop(&mut self) {
        unsafe {
            (self.gl.delete_textures)(1, &self.texture);
            (self.gl.delete_textures)(1, &self.cursor_tex);
            (self.gl.delete_textures)(1, &self.fps_tex);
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

fn init_gles_pipeline(
    gl: &Gles2,
    linear_filter: bool,
) -> Result<(u32, i32, i32, u32, u32, u32, u32, u32, i32)> {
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
        let a_pos = (gl.get_attrib_location)(prog, b"a_pos\0".as_ptr() as *const _);
        let a_uv = (gl.get_attrib_location)(prog, b"a_uv\0".as_ptr() as *const _);
        let u_tex = (gl.get_uniform_location)(prog, b"u_tex\0".as_ptr() as *const _);
        let u_uv_rect = (gl.get_uniform_location)(prog, b"u_uv_rect\0".as_ptr() as *const _);
        (gl.uniform_1i)(u_tex, 0);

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

        (gl.clear_color)(0.0, 0.0, 0.0, 1.0);
        (gl.clear)(GL_COLOR_BUFFER_BIT);

        Ok((prog, a_pos, a_uv, vbo, cursor_vbo, tex, cursor_tex, fps_tex, u_uv_rect))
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
        'F' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
        'P' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
        'S' => [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
        '.' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b01100, 0b01100],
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
        mb.publish(make_packed(0x11, 16));
        let (f1, _) = mb.try_take_frame();
        let f1 = f1.expect("frame 1");
        let ptr1 = f1.pixels.as_ptr();

        mb.publish(make_packed(0x22, 16));
        let (f2, _) = mb.try_take_frame();
        let f2 = f2.expect("frame 2");
        let ptr2 = f2.pixels.as_ptr();

        // Recycle f1, then publish f3 -> must reuse f1's Vec allocation.
        mb.recycle(f1);
        mb.publish(make_packed(0x33, 16));
        let (f3, _) = mb.try_take_frame();
        let f3 = f3.expect("frame 3");
        assert_eq!(f3.pixels.as_ptr(), ptr1);
        assert_eq!(f3.pixels, vec![0x33; 16]);

        // Overwriting an unconsumed pending frame reuses its buffer without reallocating.
        mb.recycle(f2);
        mb.publish(make_packed(0x44, 16));
        mb.publish(make_packed(0x55, 16));
        let (f5, _) = mb.try_take_frame();
        let f5 = f5.expect("frame 5");
        assert_eq!(f5.pixels.as_ptr(), ptr2);
        assert_eq!(f5.pixels, vec![0x55; 16]);
    }
}
