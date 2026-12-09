//! Hybrid Analog Smooth Pan (`SIMS_PAN_MODE=smooth|classic`) & 60 FPS Dual-Layer
//! GPU Smooth Pan state machine.
//!
//! Coordinates three subsystems cleanly without cursor hijacking or Right-Click conflicts:
//! 1. `input.rs` (60 Hz): feeds raw Right Stick `(rx, ry)` + `dt_secs` into `SmoothPanState`
//!    and advances `target_cam` smoothly; automatically falls back to classic arrow keys when
//!    outside a Lot (`!is_lot_active()`) or when `PanMode::Classic` is configured.
//! 2. `kernels.rs` (`op = 31` at `HouseViewer::Draw` `0x4a8d7c`): reports live Lot camera
//!    telemetry `(cam_x, cam_y, zoom, rotation, hud_top_y)` and applies clamped 4-px-aligned
//!    direct-deltas via `HouseViewer::SetScrollPos` (`0x4a83dc`) while keeping `g_scrolling = 1`
//!    continuously until the stick is released (avoiding `StopScrolling`/`InvalidateAll` thrashing).
//! 3. `display.rs` (60 Hz VSync): computes `gpu_shift = target_cam - frame.cam` so Mali-G31
//!    slides only the isometric World viewport (`y = 0..hud_top_y`) at 60 FPS while locking
//!    the bottom HUD (`y = hud_top_y..600`) motionless, snapping back to `(0, 0)` immediately
//!    on stick release, zoom/rotation/camera-jump, or leaving the Lot.

use crate::host_memory::SharedGuestMemory;
use crate::linker::{
    HOST_FLAGS_ADDR, HOST_FLAG_LOD_SHADOW_SKIP_COUNT_OFFSET, HOST_FLAG_PAN_LOD_OFFSET,
};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Dynamic Pan LOD enter threshold: engage when Lot pan frame time exceeds `50 ms` (`< 20 FPS`).
pub const LOD_ENTER_FRAME_MS: f32 = 50.0;
/// Severe hitch threshold: engage LOD on the very first pan frame at or above `85 ms`.
pub const LOD_SEVERE_ENTER_FRAME_MS: f32 = 85.0;
/// Dynamic Pan LOD exit threshold (hysteresis): disengage mid-pan only once frame time drops below `34 ms`.
pub const LOD_EXIT_FRAME_MS: f32 = 34.0;
/// Consecutive slow pan frames (`> 50 ms`) required to enter Dynamic Pan LOD.
pub const LOD_ENTER_CONSECUTIVE: u32 = 2;
/// Consecutive fast pan frames (`< 34 ms`) required to exit Dynamic Pan LOD while still panning.
pub const LOD_EXIT_CONSECUTIVE: u32 = 4;

/// Right-stick deadzone for Analog Smooth Pan.
pub const STICK_DEADZONE: f32 = 0.18;

/// Maximum GPU World-viewport shift (in guest `800x600` pixels) to keep edge-reveal strips tight.
pub const MAX_GPU_SHIFT_X: f32 = 64.0;
pub const MAX_GPU_SHIFT_Y: f32 = 48.0;

/// Maximum guest camera delta applied per `HouseViewer::Draw` frame (keeps L-strip redraws small).
/// `MAX_GUEST_STEP_X` is a multiple of 4 to match `HouseViewer::SetScrollPos` (`0x4a8433`).
pub const MAX_GUEST_STEP_X: i32 = 48;
pub const MAX_GUEST_STEP_Y: i32 = 36;

/// Camera jump threshold (guest px) that triggers an immediate GPU re-anchor (e.g. Sim portrait click).
const CAMERA_JUMP_THRESHOLD: i32 = 160;

/// Heartbeat expiry for detecting non-Lot screens when `HouseViewer::Draw` stops arriving.
/// Must comfortably exceed worst-case densely furnished Lot frame times (~160–1200 ms) so
/// multiple `Surface_Blt` publishes inside one slow Lot frame never drop `in_lot`.
const LOT_HEARTBEAT_TIMEOUT: Duration = Duration::from_millis(1800);

/// Default bottom HUD top-Y in `800x600` Live Mode (`PanelBack.bmp` = `100 px`).
pub const HUD_TOP_LIVE: u32 = 500;
/// Bottom HUD top-Y in `800x600` Buy/Build/Options Mode (`TallSubPanel.TGA` = `150 px`).
pub const HUD_TOP_TALL: u32 = 450;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanMode {
    Smooth,
    Classic,
}

impl PanMode {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "classic" | "arrows" | "arrow" | "legacy" => Self::Classic,
            _ => Self::Smooth,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Smooth => "smooth",
            Self::Classic => "classic",
        }
    }
}

/// Dynamic Pan Level-of-Detail policy (`SIMS_PAN_LOD=auto|off`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanLodMode {
    Auto,
    Off,
}

impl PanLodMode {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "0" | "false" | "disabled" | "none" => Self::Off,
            _ => Self::Auto,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Off => "off",
        }
    }
}

/// Diagnostic counters for Dynamic Pan LOD (`--profile-boot`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PanLodStats {
    pub activations: u64,
    pub deactivations: u64,
    pub shadow_skips: u64,
    pub gc_defers: u64,
    pub invalidates: u64,
}

/// Camera & Lot metadata stamped onto every published `HostFrame`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameCameraMeta {
    pub in_lot: bool,
    pub cam_x: i32,
    pub cam_y: i32,
    pub zoom: u32,
    pub rotation: u32,
    pub hud_top_y: u32,
}

impl Default for FrameCameraMeta {
    fn default() -> Self {
        Self {
            in_lot: false,
            cam_x: 0,
            cam_y: 0,
            zoom: 0,
            rotation: 0,
            hud_top_y: HUD_TOP_LIVE,
        }
    }
}

/// Per-VSync GPU Dual-Layer Smooth Pan parameters consumed by `SdlGlesDisplay::present`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GpuPanParams {
    pub active: bool,
    /// Horizontal camera lead in guest pixels (`target_cam_x - frame.cam_x`).
    pub shift_x: f32,
    /// Vertical camera lead in guest pixels (`target_cam_y - frame.cam_y`).
    pub shift_y: f32,
    /// Guest Y coordinate separating World (`0..hud_top_y`) from locked HUD (`hud_top_y..guest_h`).
    pub hud_top_y: u32,
}

/// Action returned by `SmoothPanState::guest_house_viewer_tick` to `op = 31`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuestPanAction {
    /// Leave `HouseViewer::Draw` untouched (fall through to `0x4a8d7c`).
    None,
    /// Advance camera smoothly via `0x4a83dc(new_x, new_y, false)` (jump to `0x4a8d72`).
    ScrollTo {
        new_x: i32,
        new_y: i32,
        start_scrolling: bool,
    },
    /// Stick released after host-owned scroll: set `[HouseViewer+0x17a] = 1` and fall through
    /// to `0x4a8d7c` so `HouseViewer::Draw` calls `0x4b0542` (`StopScrolling`) cleanly.
    StopScrolling,
    /// Dynamic Pan LOD exited after skipping transient ground shadows while `g_scrolling == false`:
    /// trigger a clean `HouseViewer::StopScrolling -> InvalidateAll()` full redraw so shadows
    /// return immediately without lingering unshaded ground tiles.
    ForceInvalidate,
}

struct PanInner {
    mode: PanMode,
    pan_speed: f32,
    gpu_smooth_enabled: bool,
    lod_mode: PanLodMode,

    // Live Lot detection & latest guest camera state
    lot_heartbeat: Option<Instant>,
    last_hv_tick: Option<Instant>,
    last_frame_ms: f32,
    in_lot: bool,
    cam_x: i32,
    cam_y: i32,
    zoom: u32,
    rotation: u32,
    hud_top_y: u32,

    // Dynamic Pan LOD hysteresis & clean restore state
    lod_active: bool,
    lod_was_panning: bool,
    lod_slow_streak: u32,
    lod_fast_streak: u32,
    lod_needs_invalidate: bool,

    // Display-side continuous target camera (advanced at 60 Hz while stick is tilted)
    stick_rx: f32,
    stick_ry: f32,
    stick_active: bool,
    target_x: f32,
    target_y: f32,
    target_initialized: bool,

    // Guest-side scroll ownership & Lot-edge clamp detection
    host_owns_scroll: bool,
    last_req_x_dir: i8,
    last_req_y_dir: i8,
    last_prev_x: i32,
    last_prev_y: i32,
    clamped_neg_x: bool,
    clamped_pos_x: bool,
    clamped_neg_y: bool,
    clamped_pos_y: bool,

    // Previous display frame camera for discontinuous jump detection
    last_disp_meta: Option<FrameCameraMeta>,
}

/// Thread-safe coordinator connecting `input.rs`, `kernels.rs`, `scheduler.rs`, and `display.rs`.
pub struct SmoothPanState {
    inner: Mutex<PanInner>,
    /// Lock-free hot-path mirror of `inner.lod_active` read by `op = 16` and `op = 21`.
    lod_active_fast: AtomicBool,
    /// Set whenever `op = 21` skips a shadow span under Dynamic Pan LOD so exit guarantees a redraw.
    lod_shadow_skipped: AtomicBool,
    lod_activations: AtomicU64,
    lod_deactivations: AtomicU64,
    lod_shadow_skips: AtomicU64,
    lod_gc_defers: AtomicU64,
    lod_invalidates: AtomicU64,
    /// Accumulated intentional FPS-cap sleep (microseconds) since the last `HouseViewer::Draw`
    /// tick, subtracted from `frame_ms` so 20/30 FPS pacing never falsely triggers Dynamic Pan LOD.
    pacing_sleep_us: AtomicU64,
    /// Optional shared guest RAM handle so `pan_lod_active` is mirrored into `HOST_FLAGS_ADDR + 0`
    /// for 0-FFI inline Wasm shadow-LOD skips (`0x4b14c7`) and inline skip counts at `+8` are drained.
    guest_mem: OnceLock<Arc<SharedGuestMemory>>,
}

impl SmoothPanState {
    #[cfg(test)]
    pub fn new(mode: PanMode, pan_speed: f32, gpu_smooth_enabled: bool) -> Arc<Self> {
        Self::new_with_lod(mode, pan_speed, gpu_smooth_enabled, PanLodMode::Auto)
    }

    pub fn new_with_lod(
        mode: PanMode,
        pan_speed: f32,
        gpu_smooth_enabled: bool,
        lod_mode: PanLodMode,
    ) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(PanInner {
                mode,
                pan_speed: pan_speed.clamp(120.0, 800.0),
                gpu_smooth_enabled,
                lod_mode,
                lot_heartbeat: None,
                last_hv_tick: None,
                last_frame_ms: 0.0,
                in_lot: false,
                cam_x: 0,
                cam_y: 0,
                zoom: 0,
                rotation: 0,
                hud_top_y: HUD_TOP_LIVE,
                lod_active: false,
                lod_was_panning: false,
                lod_slow_streak: 0,
                lod_fast_streak: 0,
                lod_needs_invalidate: false,
                stick_rx: 0.0,
                stick_ry: 0.0,
                stick_active: false,
                target_x: 0.0,
                target_y: 0.0,
                target_initialized: false,
                host_owns_scroll: false,
                last_req_x_dir: 0,
                last_req_y_dir: 0,
                last_prev_x: 0,
                last_prev_y: 0,
                clamped_neg_x: false,
                clamped_pos_x: false,
                clamped_neg_y: false,
                clamped_pos_y: false,
                last_disp_meta: None,
            }),
            lod_active_fast: AtomicBool::new(false),
            lod_shadow_skipped: AtomicBool::new(false),
            lod_activations: AtomicU64::new(0),
            lod_deactivations: AtomicU64::new(0),
            lod_shadow_skips: AtomicU64::new(0),
            lod_gc_defers: AtomicU64::new(0),
            lod_invalidates: AtomicU64::new(0),
            pacing_sleep_us: AtomicU64::new(0),
            guest_mem: OnceLock::new(),
        })
    }

    /// Attach guest linear memory so `pan_lod_active` mirrors into `HOST_FLAGS_ADDR + 0`
    /// and inline shadow-skip counts at `HOST_FLAGS_ADDR + 8` are drained cleanly.
    pub fn attach_guest_memory(&self, mem: Arc<SharedGuestMemory>) {
        let _ = self.guest_mem.set(mem);
        self.sync_guest_pan_lod_flag(self.lod_active_fast.load(Ordering::Acquire));
    }

    #[inline]
    fn sync_guest_pan_lod_flag(&self, active: bool) {
        if let Some(mem) = self.guest_mem.get() {
            mem.store_atomic_u32(
                HOST_FLAGS_ADDR + HOST_FLAG_PAN_LOD_OFFSET,
                u32::from(active),
                Ordering::Release,
            );
        }
    }

    /// Drain inline Wasm shadow-LOD skip count (`HOST_FLAGS_ADDR + 8`, written only by `tid=1`
    /// inside `0x4b14c7`) into host counters and `lod_shadow_skipped`. Call on `tid=1` (`op=31`).
    pub fn drain_inline_lod_shadow_skips(&self) {
        if let Some(mem) = self.guest_mem.get() {
            if let Some(delta) = mem.swap_atomic_u32(
                HOST_FLAGS_ADDR + HOST_FLAG_LOD_SHADOW_SKIP_COUNT_OFFSET,
                0,
                Ordering::AcqRel,
            ) {
                if delta > 0 {
                    self.lod_shadow_skipped.store(true, Ordering::Release);
                    self.lod_shadow_skips.fetch_add(u64::from(delta), Ordering::Relaxed);
                }
            }
        }
    }

    /// Record intentional guest FPS-cap pacing sleep so Dynamic Pan LOD evaluates real render time.
    #[inline(always)]
    pub fn record_pacing_sleep(&self, slept: Duration) {
        let us = slept.as_micros().min(u64::MAX as u128) as u64;
        if us > 0 {
            self.pacing_sleep_us.fetch_add(us, Ordering::Relaxed);
        }
    }

    /// Lock-free hot-path query used by `op = 16` (`CacheGcSweep`) and `op = 21` (`IsoShadowSpan`).
    #[inline(always)]
    pub fn is_pan_lod_active(&self) -> bool {
        self.lod_active_fast.load(Ordering::Relaxed)
    }

    /// Record that `op = 21` skipped a transient ground shadow span while Dynamic Pan LOD was active.
    #[inline(always)]
    pub fn record_lod_shadow_skipped(&self) {
        self.lod_shadow_skipped.store(true, Ordering::Release);
        self.lod_shadow_skips.fetch_add(1, Ordering::Relaxed);
    }

    /// Record that `op = 16` deferred a cache GC sweep while Dynamic Pan LOD was active.
    #[inline(always)]
    pub fn record_lod_gc_deferred(&self) {
        self.lod_gc_defers.fetch_add(1, Ordering::Relaxed);
    }

    /// Read undrained inline Wasm shadow-LOD skip count from `HOST_FLAGS_ADDR + 8`.
    #[inline]
    fn pending_inline_lod_shadow_skips(&self) -> u32 {
        self.guest_mem
            .get()
            .and_then(|mem| {
                mem.load_atomic_u32(
                    HOST_FLAGS_ADDR + HOST_FLAG_LOD_SHADOW_SKIP_COUNT_OFFSET,
                    Ordering::Acquire,
                )
            })
            .unwrap_or(0)
    }

    /// Snapshot Dynamic Pan LOD counters for `--profile-boot`.
    pub fn lod_stats(&self) -> PanLodStats {
        PanLodStats {
            activations: self.lod_activations.load(Ordering::Relaxed),
            deactivations: self.lod_deactivations.load(Ordering::Relaxed),
            shadow_skips: self.lod_shadow_skips.load(Ordering::Relaxed)
                + u64::from(self.pending_inline_lod_shadow_skips()),
            gc_defers: self.lod_gc_defers.load(Ordering::Relaxed),
            invalidates: self.lod_invalidates.load(Ordering::Relaxed),
        }
    }

    fn deactivate_lod(&self, st: &mut PanInner) {
        if st.lod_active {
            st.lod_active = false;
            self.lod_active_fast.store(false, Ordering::Release);
            self.sync_guest_pan_lod_flag(false);
            self.lod_deactivations.fetch_add(1, Ordering::Relaxed);
        }
        st.lod_slow_streak = 0;
        st.lod_fast_streak = 0;
        let inline_skipped = self.pending_inline_lod_shadow_skips() > 0;
        if self.lod_shadow_skipped.swap(false, Ordering::AcqRel) || inline_skipped {
            st.lod_needs_invalidate = true;
        }
    }

    /// Returns `true` when `input.rs` should emit classic arrow keys (`PanMode::Classic`
    /// OR automatic fallback when outside a Lot / using a `.cwasm` without `op = 31`).
    #[cfg(test)]
    pub fn uses_classic_arrows(&self) -> bool {
        let st = self.inner.lock().unwrap();
        st.mode == PanMode::Classic || !st.is_lot_active_at(Instant::now())
    }

    /// Update raw Right Stick axes at 60 Hz from `SdlInputState::poll`.
    /// Returns `true` if `input.rs` should use classic arrow keys for this tick.
    pub fn update_stick(&self, rx: f32, ry: f32, dt_secs: f32) -> bool {
        self.update_stick_at(rx, ry, dt_secs, Instant::now())
    }

    fn update_stick_at(&self, rx: f32, ry: f32, dt_secs: f32, now: Instant) -> bool {
        let mut st = self.inner.lock().unwrap();
        st.stick_rx = rx;
        st.stick_ry = ry;

        let lot_active = st.is_lot_active_at(now);
        if !lot_active {
            st.in_lot = false;
            st.lod_was_panning = false;
            self.deactivate_lod(&mut st);
            // Preserve `host_owns_scroll` across heartbeat expiry so a >1.8s modal pause
            // or heavy hitch inside a Lot still emits `StopScrolling` on resume instead of
            // leaving guest `GLOBAL_SCROLLING = 1` permanently wedged. If we genuinely left
            // the Lot, the next Lot's first tick has `g_scrolling == false`, which clears it.
        }
        if st.mode == PanMode::Classic || !lot_active {
            st.stick_active = false;
            if st.target_initialized {
                st.target_x = st.cam_x as f32;
                st.target_y = st.cam_y as f32;
            }
            return true;
        }

        let mag = (rx * rx + ry * ry).sqrt();
        if mag <= STICK_DEADZONE {
            st.stick_active = false;
            st.lod_was_panning = false;
            self.deactivate_lod(&mut st);
            st.clamped_neg_x = false;
            st.clamped_pos_x = false;
            st.clamped_neg_y = false;
            st.clamped_pos_y = false;
            // Snap target back to latest guest camera immediately on release.
            st.target_x = st.cam_x as f32;
            st.target_y = st.cam_y as f32;
            st.target_initialized = true;
            return false;
        }

        // Release edge-clamp flags immediately when steering away from a clamped edge.
        if rx < 0.0 {
            st.clamped_pos_x = false;
        } else if rx > 0.0 {
            st.clamped_neg_x = false;
        }
        if ry < 0.0 {
            st.clamped_pos_y = false;
        } else if ry > 0.0 {
            st.clamped_neg_y = false;
        }

        if !st.stick_active || !st.target_initialized {
            st.target_x = st.cam_x as f32;
            st.target_y = st.cam_y as f32;
            st.target_initialized = true;
        }
        st.stick_active = true;

        let clamped = mag.min(1.0);
        let t = ((clamped - STICK_DEADZONE) / (1.0 - STICK_DEADZONE)).clamp(0.0, 1.0);
        let gain = 0.25 * t + 0.75 * t * t;
        let speed = st.pan_speed * gain;
        let dt = dt_secs.clamp(0.0, 0.1);
        let mut vx = (rx / mag) * speed * dt;
        let mut vy = (ry / mag) * speed * dt;

        if (vx > 0.0 && st.clamped_pos_x) || (vx < 0.0 && st.clamped_neg_x) {
            vx = 0.0;
        }
        if (vy > 0.0 && st.clamped_pos_y) || (vy < 0.0 && st.clamped_neg_y) {
            vy = 0.0;
        }

        // Advance target_cam, bounded relative to latest guest cam so GPU lead never runs away.
        let cam_xf = st.cam_x as f32;
        let cam_yf = st.cam_y as f32;
        st.target_x = (st.target_x + vx).clamp(cam_xf - MAX_GPU_SHIFT_X, cam_xf + MAX_GPU_SHIFT_X);
        st.target_y = (st.target_y + vy).clamp(cam_yf - MAX_GPU_SHIFT_Y, cam_yf + MAX_GPU_SHIFT_Y);

        false
    }

    /// Snapshot camera metadata when `scheduler.rs` publishes a completed DirectDraw frame.
    /// Accepts live `(cam_x, cam_y)` read directly from guest RAM (`0x6f0080`, `0x6f0084`)
    /// so the frame's metadata reflects the exact post-scroll camera rendered into its pixels.
    pub fn on_guest_frame_published(&self, live_cam: Option<(i32, i32)>) -> FrameCameraMeta {
        self.on_guest_frame_published_at(live_cam, Instant::now())
    }

    fn on_guest_frame_published_at(
        &self,
        live_cam: Option<(i32, i32)>,
        now: Instant,
    ) -> FrameCameraMeta {
        let mut st = self.inner.lock().unwrap();
        if !st.is_lot_active_at(now) {
            st.in_lot = false;
            st.lod_was_panning = false;
            self.deactivate_lod(&mut st);
        }
        if st.in_lot {
            if let Some((cx, cy)) = live_cam {
                st.cam_x = cx;
                st.cam_y = cy;
            }
        }
        FrameCameraMeta {
            in_lot: st.in_lot,
            cam_x: st.cam_x,
            cam_y: st.cam_y,
            zoom: st.zoom,
            rotation: st.rotation,
            hud_top_y: st.hud_top_y,
        }
    }

    /// Notify the display-side tracker when a new `HostFrame` is dequeued from `FrameMailbox`.
    /// Immediately re-anchors `target_cam` on zoom, rotation, leaving Lot, or discontinuous jumps.
    pub fn on_display_frame_received(&self, meta: FrameCameraMeta) {
        let mut st = self.inner.lock().unwrap();
        let prev = st.last_disp_meta.replace(meta);
        if !meta.in_lot {
            st.target_x = meta.cam_x as f32;
            st.target_y = meta.cam_y as f32;
            st.target_initialized = false;
            return;
        }
        let discontinuous = match prev {
            None => true,
            Some(p) => {
                !p.in_lot
                    || p.zoom != meta.zoom
                    || p.rotation != meta.rotation
                    || (meta.cam_x - p.cam_x).abs() > CAMERA_JUMP_THRESHOLD
                    || (meta.cam_y - p.cam_y).abs() > CAMERA_JUMP_THRESHOLD
            }
        };
        if discontinuous || !st.stick_active {
            st.target_x = meta.cam_x as f32;
            st.target_y = meta.cam_y as f32;
            st.target_initialized = true;
        }
    }

    /// Compute Dual-Layer GPU Smooth Pan parameters for the currently displayed `HostFrame`.
    /// Always snaps to `(0.0, 0.0)` immediately when stopped, outside Lot, in Classic mode,
    /// or when GPU smooth pan is disabled.
    pub fn gpu_pan_params(&self, frame_meta: FrameCameraMeta) -> GpuPanParams {
        self.gpu_pan_params_at(frame_meta, Instant::now())
    }

    fn gpu_pan_params_at(&self, frame_meta: FrameCameraMeta, now: Instant) -> GpuPanParams {
        let st = self.inner.lock().unwrap();
        if !st.gpu_smooth_enabled
            || st.mode != PanMode::Smooth
            || !frame_meta.in_lot
            || !st.stick_active
            || !st.target_initialized
            || !st.is_lot_active_at(now)
        {
            return GpuPanParams {
                active: false,
                shift_x: 0.0,
                shift_y: 0.0,
                hud_top_y: frame_meta.hud_top_y,
            };
        }
        let shift_x = (st.target_x - frame_meta.cam_x as f32).clamp(-MAX_GPU_SHIFT_X, MAX_GPU_SHIFT_X);
        let shift_y = (st.target_y - frame_meta.cam_y as f32).clamp(-MAX_GPU_SHIFT_Y, MAX_GPU_SHIFT_Y);
        let active = shift_x.abs() >= 0.25 || shift_y.abs() >= 0.25;
        GpuPanParams {
            active,
            shift_x: if active { shift_x } else { 0.0 },
            shift_y: if active { shift_y } else { 0.0 },
            hud_top_y: frame_meta.hud_top_y.clamp(200, 600),
        }
    }

    /// Called once per Lot frame inside `HouseViewer::Draw` (`op = 31` at `0x4a8d7c`).
    #[allow(clippy::too_many_arguments)]
    pub fn guest_house_viewer_tick(
        &self,
        cam_x: i32,
        cam_y: i32,
        pending_dx: i32,
        pending_dy: i32,
        zoom: u32,
        rotation: u32,
        hud_top_y: u32,
        g_scrolling: bool,
    ) -> GuestPanAction {
        self.guest_house_viewer_tick_at(
            cam_x,
            cam_y,
            pending_dx,
            pending_dy,
            zoom,
            rotation,
            hud_top_y,
            g_scrolling,
            Instant::now(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn guest_house_viewer_tick_at(
        &self,
        cam_x: i32,
        cam_y: i32,
        pending_dx: i32,
        pending_dy: i32,
        zoom: u32,
        rotation: u32,
        hud_top_y: u32,
        g_scrolling: bool,
        now: Instant,
    ) -> GuestPanAction {
        let mut st = self.inner.lock().unwrap();
        let cur_x = cam_x.wrapping_add(pending_dx);
        let cur_y = cam_y.wrapping_add(pending_dy);

        // Update Lot heartbeat and live telemetry (excluding intentional FPS-cap pacing sleep).
        let prev_hv_tick = st.last_hv_tick.replace(now);
        let pacing_ms = (self.pacing_sleep_us.swap(0, Ordering::AcqRel) as f32) * 0.001;
        let frame_ms = prev_hv_tick.map(|t| {
            (now.saturating_duration_since(t).as_secs_f32() * 1000.0 - pacing_ms).max(0.0)
        });
        st.lot_heartbeat = Some(now);
        st.in_lot = true;
        if !g_scrolling {
            st.host_owns_scroll = false;
        }

        // Update Dynamic Pan LOD (`SIMS_PAN_LOD=auto|off`) using real HouseViewer::Draw frame time
        // with hysteresis: enter when panning in Lot and frame time > 50 ms (< 20 FPS), exit
        // immediately on pan stop (or after sustained < 34 ms frames) and schedule clean redraw.
        // Only evaluate `frame_ms` across consecutive panning ticks (`was_panning && panning_now`)
        // so sitting idle/paused for >=85 ms before starting a pan never falsely trips LOD on frame 0.
        let stopping_smooth = st.mode == PanMode::Smooth && !st.stick_active && st.host_owns_scroll;
        let panning_now = !stopping_smooth && (st.stick_active || g_scrolling);
        let was_panning = st.lod_was_panning;
        st.lod_was_panning = panning_now;
        if st.lod_mode == PanLodMode::Off || !panning_now {
            self.deactivate_lod(&mut st);
        } else if was_panning {
            if let Some(ms) = frame_ms.filter(|&m| m <= 1800.0) {
                st.last_frame_ms = ms;
                if !st.lod_active {
                    if ms > LOD_ENTER_FRAME_MS {
                        st.lod_slow_streak = st.lod_slow_streak.saturating_add(1);
                        st.lod_fast_streak = 0;
                        if st.lod_slow_streak >= LOD_ENTER_CONSECUTIVE
                            || ms >= LOD_SEVERE_ENTER_FRAME_MS
                        {
                            st.lod_active = true;
                            self.lod_active_fast.store(true, Ordering::Release);
                            self.sync_guest_pan_lod_flag(true);
                            self.lod_activations.fetch_add(1, Ordering::Relaxed);
                        }
                    } else {
                        st.lod_slow_streak = 0;
                    }
                } else if ms < LOD_EXIT_FRAME_MS {
                    st.lod_fast_streak = st.lod_fast_streak.saturating_add(1);
                    if st.lod_fast_streak >= LOD_EXIT_CONSECUTIVE {
                        self.deactivate_lod(&mut st);
                    }
                } else {
                    st.lod_fast_streak = 0;
                }
            }
        } else {
            // First panning tick after idle/pause: start fresh hysteresis baseline.
            st.lod_slow_streak = 0;
            st.lod_fast_streak = 0;
        }
        if !st.lod_active && self.lod_shadow_skipped.swap(false, Ordering::AcqRel) {
            st.lod_needs_invalidate = true;
        }

        // Detect discontinuous camera changes (zoom/rotation/jump).
        let jumped = st.zoom != zoom
            || st.rotation != rotation
            || (st.target_initialized
                && ((cur_x - st.cam_x).abs() > CAMERA_JUMP_THRESHOLD
                    || (cur_y - st.cam_y).abs() > CAMERA_JUMP_THRESHOLD));
        st.cam_x = cur_x;
        st.cam_y = cur_y;
        st.zoom = zoom;
        st.rotation = rotation;
        st.hud_top_y = hud_top_y;

        // Detect Lot-edge clamping from previous requested step.
        if st.last_req_x_dir > 0 && cur_x <= st.last_prev_x {
            st.clamped_pos_x = true;
            st.target_x = cur_x as f32;
        } else if st.last_req_x_dir < 0 && cur_x >= st.last_prev_x {
            st.clamped_neg_x = true;
            st.target_x = cur_x as f32;
        }
        if st.last_req_y_dir > 0 && cur_y <= st.last_prev_y {
            st.clamped_pos_y = true;
            st.target_y = cur_y as f32;
        } else if st.last_req_y_dir < 0 && cur_y >= st.last_prev_y {
            st.clamped_neg_y = true;
            st.target_y = cur_y as f32;
        }
        st.last_req_x_dir = 0;
        st.last_req_y_dir = 0;

        if jumped || !st.target_initialized {
            st.target_x = cur_x as f32;
            st.target_y = cur_y as f32;
            st.target_initialized = true;
            st.clamped_neg_x = false;
            st.clamped_pos_x = false;
            st.clamped_neg_y = false;
            st.clamped_pos_y = false;
        }

        if st.mode != PanMode::Smooth {
            if st.host_owns_scroll {
                st.host_owns_scroll = false;
                if st.lod_needs_invalidate {
                    st.lod_needs_invalidate = false;
                    self.lod_invalidates.fetch_add(1, Ordering::Relaxed);
                }
                return GuestPanAction::StopScrolling;
            }
            if !st.lod_active && st.lod_needs_invalidate && !g_scrolling {
                st.lod_needs_invalidate = false;
                self.lod_invalidates.fetch_add(1, Ordering::Relaxed);
                return GuestPanAction::ForceInvalidate;
            }
            return GuestPanAction::None;
        }

        // Stick released: if we owned the scroll session, cleanly stop it now.
        if !st.stick_active {
            st.target_x = cur_x as f32;
            st.target_y = cur_y as f32;
            if st.host_owns_scroll {
                st.host_owns_scroll = false;
                if g_scrolling {
                    if st.lod_needs_invalidate {
                        st.lod_needs_invalidate = false;
                        self.lod_invalidates.fetch_add(1, Ordering::Relaxed);
                    }
                    return GuestPanAction::StopScrolling;
                }
            }
            if !st.lod_active && st.lod_needs_invalidate && !g_scrolling {
                st.lod_needs_invalidate = false;
                self.lod_invalidates.fetch_add(1, Ordering::Relaxed);
                return GuestPanAction::ForceInvalidate;
            }
            return GuestPanAction::None;
        }

        // Do not interfere if the user is manually Right-Mouse-Dragging or Alt-Dragging.
        if g_scrolling && !st.host_owns_scroll {
            return GuestPanAction::None;
        }

        let start_scrolling = !g_scrolling;
        st.host_owns_scroll = true;

        let diff_x = st.target_x - cur_x as f32;
        let diff_y = st.target_y - cur_y as f32;

        // Round X delta to multiple of 4 (`0x4a8433: and ecx, 0xfffffffc`) once |diff_x| >= 2 px.
        let step_x = round_step_x_align4(diff_x, MAX_GUEST_STEP_X);
        let step_y = round_step_y(diff_y, MAX_GUEST_STEP_Y);

        if step_x == 0 && step_y == 0 {
            // Keep scroll active while tiny sub-pixel lead accumulates on GPU.
            if start_scrolling {
                return GuestPanAction::ScrollTo {
                    new_x: cur_x,
                    new_y: cur_y,
                    start_scrolling: true,
                };
            }
            return GuestPanAction::None;
        }

        st.last_prev_x = cur_x;
        st.last_prev_y = cur_y;
        st.last_req_x_dir = step_x.signum() as i8;
        st.last_req_y_dir = step_y.signum() as i8;

        GuestPanAction::ScrollTo {
            new_x: cur_x.wrapping_add(step_x),
            new_y: cur_y.wrapping_add(step_y),
            start_scrolling,
        }
    }
}

impl PanInner {
    fn is_lot_active_at(&self, now: Instant) -> bool {
        if !self.in_lot {
            return false;
        }
        match self.lot_heartbeat {
            Some(ts) => now.saturating_duration_since(ts) <= LOT_HEARTBEAT_TIMEOUT,
            None => false,
        }
    }
}

/// Round horizontal scroll delta to a multiple of 4 pixels (matching `0x4a8433`),
/// bounded to `[-max_step, +max_step]`.
fn round_step_x_align4(diff: f32, max_step: i32) -> i32 {
    if diff.abs() < 2.0 {
        return 0;
    }
    let mag = (((diff.abs() + 2.0) as i32) & !3).clamp(4, max_step);
    if diff < 0.0 {
        -mag
    } else {
        mag
    }
}

fn round_step_y(diff: f32, max_step: i32) -> i32 {
    if diff.abs() < 0.75 {
        return 0;
    }
    (diff.round() as i32).clamp(-max_step, max_step)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classic_mode_always_uses_arrows_and_disables_gpu_pan() {
        let pan = SmoothPanState::new(PanMode::Classic, 320.0, true);
        let t0 = Instant::now();
        assert_eq!(
            pan.guest_house_viewer_tick_at(1000, 500, 0, 0, 2, 0, HUD_TOP_LIVE, false, t0),
            GuestPanAction::None
        );
        assert!(pan.update_stick_at(1.0, 0.0, 0.016, t0));
        let meta = pan.on_guest_frame_published(Some((1000, 500)));
        assert!(meta.in_lot);
        let gpu = pan.gpu_pan_params_at(meta, t0);
        assert!(!gpu.active);
        assert_eq!(gpu.shift_x, 0.0);
        assert_eq!(gpu.shift_y, 0.0);
    }

    #[test]
    fn outside_lot_falls_back_to_classic_arrows_and_snaps_gpu_zero() {
        let pan = SmoothPanState::new(PanMode::Smooth, 320.0, true);
        let t0 = Instant::now();
        // Before any HouseViewer::Draw tick, we are outside a Lot.
        assert!(pan.uses_classic_arrows());
        assert!(pan.update_stick_at(1.0, 0.0, 0.016, t0));

        // Enter Lot, then stop calling HouseViewer::Draw (e.g. returned to Neighborhood).
        let _ = pan.guest_house_viewer_tick_at(800, 400, 0, 0, 2, 0, HUD_TOP_LIVE, false, t0);
        let m1 = pan.on_guest_frame_published_at(Some((800, 400)), t0);
        assert!(m1.in_lot);
        assert!(!pan.update_stick_at(1.0, 0.0, 0.016, t0));

        // Once LOT_HEARTBEAT_TIMEOUT elapses without HouseViewer::Draw -> leaves Lot cleanly.
        let t_expired = t0 + LOT_HEARTBEAT_TIMEOUT + Duration::from_millis(50);
        let m3 = pan.on_guest_frame_published_at(None, t_expired);
        assert!(!m3.in_lot);
        assert!(pan.update_stick_at(1.0, 0.0, 0.016, t_expired));
        assert!(!pan.gpu_pan_params_at(m3, t_expired).active);
    }

    #[test]
    fn multi_blt_within_slow_lot_frame_keeps_in_lot_and_scroll_active() {
        let pan = SmoothPanState::new(PanMode::Smooth, 320.0, true);
        let t0 = Instant::now();

        // Single HouseViewer::Draw tick starts a heavily furnished Lot frame (~160 ms+).
        let _ = pan.guest_house_viewer_tick_at(1000, 500, 0, 0, 2, 0, HUD_TOP_LIVE, false, t0);
        let f0 = pan.on_guest_frame_published_at(Some((1000, 500)), t0);
        pan.on_display_frame_received(f0);
        assert!(f0.in_lot);

        // Tilt stick right and start host-owned smooth scroll.
        assert!(!pan.update_stick_at(1.0, 0.0, 0.05, t0 + Duration::from_millis(20)));
        let act = pan.guest_house_viewer_tick_at(
            1000,
            500,
            0,
            0,
            2,
            0,
            HUD_TOP_LIVE,
            false,
            t0 + Duration::from_millis(20),
        );
        assert!(matches!(
            act,
            GuestPanAction::ScrollTo {
                start_scrolling: true,
                ..
            }
        ));

        // Simulate 6 Surface_Blt publishes spaced 40 ms apart (~240 ms) within the SAME
        // slow Lot frame (no new HouseViewer::Draw tick yet). Must NEVER drop `in_lot`
        // or fall back to classic arrow keys!
        for i in 1..=6u64 {
            let now = t0 + Duration::from_millis(20 + i * 40);
            let meta = pan.on_guest_frame_published_at(Some((1016, 500)), now);
            assert!(meta.in_lot, "publish #{i} at +{}ms dropped in_lot!", i * 40);
            assert!(
                !pan.update_stick_at(1.0, 0.0, 0.016, now),
                "publish #{i} fell back to classic arrows mid-frame!"
            );
            let gpu = pan.gpu_pan_params_at(meta, now);
            assert!(gpu.active, "publish #{i} snapped gpu_shift to 0 mid-frame!");
        }

        // Even a severe 1200 ms furnished-mansion frame hitch stays safely in_lot.
        let t_hitch = t0 + Duration::from_millis(1200);
        let m_hitch = pan.on_guest_frame_published_at(Some((1016, 500)), t_hitch);
        assert!(m_hitch.in_lot);
        assert!(!pan.update_stick_at(1.0, 0.0, 0.016, t_hitch));

        // Next HouseViewer::Draw refreshes heartbeat; releasing stick still triggers StopScrolling
        // because `host_owns_scroll` was never clobbered mid-frame.
        let t_rel = t0 + Duration::from_millis(1220);
        assert!(!pan.update_stick_at(0.0, 0.0, 0.016, t_rel));
        assert_eq!(
            pan.guest_house_viewer_tick_at(1016, 500, 0, 0, 2, 0, HUD_TOP_LIVE, true, t_rel),
            GuestPanAction::StopScrolling
        );
    }

    #[test]
    fn smooth_pan_maintains_continuous_60hz_world_position_across_guest_frames() {
        let pan = SmoothPanState::new(PanMode::Smooth, 240.0, true);
        let t0 = Instant::now();

        // Initial Lot frame at cam=(1000, 500).
        let _ = pan.guest_house_viewer_tick_at(1000, 500, 0, 0, 2, 0, HUD_TOP_LIVE, false, t0);
        let f0 = pan.on_guest_frame_published(Some((1000, 500)));
        pan.on_display_frame_received(f0);

        // Full right tilt at 240 px/s -> 4.0 px per 1/60s VSync tick.
        let dt = 1.0 / 60.0;
        for step in 1..=3 {
            let now = t0 + Duration::from_millis(step * 16);
            assert!(!pan.update_stick_at(1.0, 0.0, dt, now));
            let g = pan.gpu_pan_params_at(f0, now);
            assert!(g.active);
            let world_x = f0.cam_x as f32 + g.shift_x;
            assert!((world_x - (1000.0 + 4.0 * step as f32)).abs() < 0.05);
        }

        // Guest renders Frame 1 after 3 VSyncs (~12 px accumulated): must align to 4 px (+12).
        let t3 = t0 + Duration::from_millis(48);
        let act = pan.guest_house_viewer_tick_at(1000, 500, 0, 0, 2, 0, HUD_TOP_LIVE, false, t3);
        assert_eq!(
            act,
            GuestPanAction::ScrollTo {
                new_x: 1012,
                new_y: 500,
                start_scrolling: true
            }
        );

        // Two more VSyncs while Frame 1 is still rendering on CPU (f0 still displayed).
        for step in 4..=5 {
            let now = t0 + Duration::from_millis(step * 16);
            assert!(!pan.update_stick_at(1.0, 0.0, dt, now));
        }

        // Frame 1 finishes and arrives at display (cam_x = 1012); VSync 6 advances target to 1024.
        let t6 = t0 + Duration::from_millis(96);
        let f1 = pan.on_guest_frame_published(Some((1012, 500)));
        pan.on_display_frame_received(f1);
        assert!(!pan.update_stick_at(1.0, 0.0, dt, t6));
        let g6 = pan.gpu_pan_params_at(f1, t6);
        assert!(g6.active);
        // World coordinate is seamlessly 1012 + 12 = 1024 (no double-shift, no jump!).
        assert!((f1.cam_x as f32 + g6.shift_x - 1024.0).abs() < 0.05);

        // Release stick -> immediate 100% snap to (0, 0) on GPU & StopScrolling on Guest!
        let t7 = t0 + Duration::from_millis(112);
        assert!(!pan.update_stick_at(0.0, 0.0, dt, t7));
        let g7 = pan.gpu_pan_params_at(f1, t7);
        assert!(!g7.active);
        assert_eq!(g7.shift_x, 0.0);
        assert_eq!(
            pan.guest_house_viewer_tick_at(1012, 500, 0, 0, 2, 0, HUD_TOP_LIVE, true, t7),
            GuestPanAction::StopScrolling
        );
    }

    #[test]
    fn lot_edge_clamp_stops_gpu_drift_and_manual_drag_is_not_hijacked() {
        let pan = SmoothPanState::new(PanMode::Smooth, 320.0, true);
        let t0 = Instant::now();

        // Manual Right-Drag already active (`g_scrolling=true`, `!host_owns_scroll`) -> untouched.
        let _ = pan.guest_house_viewer_tick_at(500, 300, 0, 0, 2, 0, HUD_TOP_LIVE, false, t0);
        let _ = pan.update_stick_at(1.0, 0.0, 0.05, t0);
        assert_eq!(
            pan.guest_house_viewer_tick_at(500, 300, 0, 0, 2, 0, HUD_TOP_LIVE, true, t0),
            GuestPanAction::None
        );

        // Normal host scroll attempts to move right from 500 -> 516, but Lot clamps cam_x at 500.
        let act = pan.guest_house_viewer_tick_at(500, 300, 0, 0, 2, 0, HUD_TOP_LIVE, false, t0);
        assert!(matches!(act, GuestPanAction::ScrollTo { new_x, .. } if new_x > 500));

        // Next tick still sees cam_x == 500 -> edge clamp engages and zeroes GPU lead.
        let t1 = t0 + Duration::from_millis(50);
        let _ = pan.guest_house_viewer_tick_at(500, 300, 0, 0, 2, 0, HUD_TOP_LIVE, true, t1);
        let f = pan.on_guest_frame_published(Some((500, 300)));
        assert!(!pan.update_stick_at(1.0, 0.0, 0.016, t1));
        let g = pan.gpu_pan_params_at(f, t1);
        assert_eq!(g.shift_x, 0.0);

        // Steering left immediately releases the right-edge clamp.
        let t2 = t1 + Duration::from_millis(16);
        assert!(!pan.update_stick_at(-1.0, 0.0, 0.05, t2));
        let g2 = pan.gpu_pan_params_at(f, t2);
        assert!(g2.active && g2.shift_x < -1.0);
    }

    #[test]
    fn zoom_change_and_step_cap_behave_safely() {
        let pan = SmoothPanState::new(PanMode::Smooth, 800.0, true);
        let t0 = Instant::now();
        let _ = pan.guest_house_viewer_tick_at(1000, 500, 0, 0, 2, 0, HUD_TOP_TALL, false, t0);
        let f0 = pan.on_guest_frame_published(Some((1000, 500)));
        assert_eq!(f0.hud_top_y, HUD_TOP_TALL);
        pan.on_display_frame_received(f0);

        // Large accumulated lead -> GPU shift capped to MAX_GPU_SHIFT_X, guest step capped to MAX_GUEST_STEP_X.
        for i in 1..=10 {
            let _ = pan.update_stick_at(1.0, 1.0, 0.05, t0 + Duration::from_millis(i * 16));
        }
        let g = pan.gpu_pan_params_at(f0, t0 + Duration::from_millis(160));
        assert!(g.shift_x <= MAX_GPU_SHIFT_X + 0.01);
        assert!(g.shift_y <= MAX_GPU_SHIFT_Y + 0.01);
        let act = pan.guest_house_viewer_tick_at(
            1000,
            500,
            0,
            0,
            2,
            0,
            HUD_TOP_TALL,
            false,
            t0 + Duration::from_millis(160),
        );
        assert_eq!(
            act,
            GuestPanAction::ScrollTo {
                new_x: 1000 + MAX_GUEST_STEP_X,
                new_y: 500 + MAX_GUEST_STEP_Y,
                start_scrolling: true
            }
        );

        // Zoom level changes (2 -> 1) -> display immediately re-anchors target to new frame camera.
        let f_zoom = FrameCameraMeta {
            in_lot: true,
            cam_x: 420,
            cam_y: 210,
            zoom: 1,
            rotation: 0,
            hud_top_y: HUD_TOP_TALL,
        };
        pan.on_display_frame_received(f_zoom);
        let g_zoom = pan.gpu_pan_params_at(f_zoom, t0 + Duration::from_millis(170));
        assert!(!g_zoom.active);
    }

    #[test]
    fn modal_pause_beyond_heartbeat_recovers_scroll_cleanly_without_wedging() {
        let pan = SmoothPanState::new(PanMode::Smooth, 320.0, true);
        let t0 = Instant::now();

        // Enter Lot and begin host-owned smooth scroll (guest sets GLOBAL_SCROLLING = 1).
        let _ = pan.guest_house_viewer_tick_at(1000, 500, 0, 0, 2, 0, HUD_TOP_LIVE, false, t0);
        assert!(!pan.update_stick_at(1.0, 0.0, 0.05, t0 + Duration::from_millis(20)));
        assert!(matches!(
            pan.guest_house_viewer_tick_at(
                1000,
                500,
                0,
                0,
                2,
                0,
                HUD_TOP_LIVE,
                false,
                t0 + Duration::from_millis(20),
            ),
            GuestPanAction::ScrollTo {
                start_scrolling: true,
                ..
            }
        ));

        // Simulate a 2.5s modal dialog / severe hitch while stick is held, exceeding
        // LOT_HEARTBEAT_TIMEOUT so `in_lot` temporarily expires.
        let t_pause = t0 + LOT_HEARTBEAT_TIMEOUT + Duration::from_millis(700);
        let m_pause = pan.on_guest_frame_published_at(Some((1016, 500)), t_pause);
        assert!(!m_pause.in_lot);
        assert!(pan.update_stick_at(1.0, 0.0, 0.016, t_pause));

        // Dialog closes while guest RAM still has `g_scrolling = true`:
        // 1) First tick must emit `StopScrolling` instead of leaking `g_scrolling = 1`!
        let t_resume = t_pause + Duration::from_millis(50);
        assert_eq!(
            pan.guest_house_viewer_tick_at(1016, 500, 0, 0, 2, 0, HUD_TOP_LIVE, true, t_resume),
            GuestPanAction::StopScrolling
        );
        // 2) Next 60 Hz stick update sees `in_lot = true` again and resumes smooth scroll cleanly!
        let t_next = t_resume + Duration::from_millis(16);
        assert!(!pan.update_stick_at(1.0, 0.0, 0.05, t_next));
        assert!(matches!(
            pan.guest_house_viewer_tick_at(1016, 500, 0, 0, 2, 0, HUD_TOP_LIVE, false, t_next),
            GuestPanAction::ScrollTo {
                start_scrolling: true,
                ..
            }
        ));

        // 3) Genuine Lot exit -> new Lot entry (`g_scrolling = false`) resets `host_owns_scroll`
        //    so a manual Right-Mouse-Drag in the new Lot is never hijacked.
        let t_exit = t_next + LOT_HEARTBEAT_TIMEOUT + Duration::from_millis(500);
        assert!(pan.update_stick_at(0.0, 0.0, 0.016, t_exit));
        let t_new_lot = t_exit + Duration::from_millis(100);
        assert_eq!(
            pan.guest_house_viewer_tick_at(500, 300, 0, 0, 2, 0, HUD_TOP_LIVE, false, t_new_lot),
            GuestPanAction::None
        );
        assert!(!pan.update_stick_at(1.0, 0.0, 0.05, t_new_lot + Duration::from_millis(16)));
        assert_eq!(
            pan.guest_house_viewer_tick_at(
                500,
                300,
                0,
                0,
                2,
                0,
                HUD_TOP_LIVE,
                true,
                t_new_lot + Duration::from_millis(16)
            ),
            GuestPanAction::None
        );
    }

    #[test]
    fn dynamic_pan_lod_hysteresis_and_immediate_restore_on_pan_stop() {
        let pan = SmoothPanState::new_with_lod(PanMode::Smooth, 320.0, false, PanLodMode::Auto);
        let t0 = Instant::now();

        // Idle in Lot with slow frames (> 50 ms) must NEVER trigger Pan LOD while not panning.
        let _ = pan.guest_house_viewer_tick_at(1000, 500, 0, 0, 2, 0, HUD_TOP_LIVE, false, t0);
        let _ = pan.guest_house_viewer_tick_at(
            1000,
            500,
            0,
            0,
            2,
            0,
            HUD_TOP_LIVE,
            false,
            t0 + Duration::from_millis(70),
        );
        let _ = pan.guest_house_viewer_tick_at(
            1000,
            500,
            0,
            0,
            2,
            0,
            HUD_TOP_LIVE,
            false,
            t0 + Duration::from_millis(160),
        );
        assert!(!pan.is_pan_lod_active());
        assert_eq!(pan.lod_stats().activations, 0);

        // Start panning after a 250 ms idle/pause gap (>= 85 ms severe threshold):
        // frame 0 measures idle inter-frame time, NOT pan render time, so LOD MUST NOT engage!
        let t1 = t0 + Duration::from_millis(410);
        assert!(!pan.update_stick_at(1.0, 0.0, 0.016, t1));
        let _ = pan.guest_house_viewer_tick_at(1000, 500, 0, 0, 2, 0, HUD_TOP_LIVE, false, t1);
        assert!(
            !pan.is_pan_lod_active(),
            "idle-to-pan transition gap must not falsely engage LOD on pan frame 0"
        );
        let t2 = t1 + Duration::from_millis(35);
        assert!(!pan.update_stick_at(1.0, 0.0, 0.035, t2));
        let _ = pan.guest_house_viewer_tick_at(1012, 500, 0, 0, 2, 0, HUD_TOP_LIVE, true, t2);
        assert!(!pan.is_pan_lod_active());

        // 1st moderately slow pan frame (60 ms > 50 ms): hysteresis holds off (needs 2 consecutive).
        let t3 = t2 + Duration::from_millis(60);
        assert!(!pan.update_stick_at(1.0, 0.0, 0.05, t3));
        let _ = pan.guest_house_viewer_tick_at(1024, 500, 0, 0, 2, 0, HUD_TOP_LIVE, true, t3);
        assert!(!pan.is_pan_lod_active());

        // 2nd consecutive slow pan frame (60 ms > 50 ms): LOD engages!
        let t4 = t3 + Duration::from_millis(60);
        assert!(!pan.update_stick_at(1.0, 0.0, 0.05, t4));
        let _ = pan.guest_house_viewer_tick_at(1036, 500, 0, 0, 2, 0, HUD_TOP_LIVE, true, t4);
        assert!(pan.is_pan_lod_active());
        assert_eq!(pan.lod_stats().activations, 1);

        // Simulate skipping transient ground shadows and deferring GC sweep during LOD.
        pan.record_lod_shadow_skipped();
        pan.record_lod_gc_deferred();

        // Mid-pan fast hysteresis: 3 fast frames (< 34 ms) keep LOD active; 4th exits cleanly.
        let mut cur = t4;
        for step in 1..=3 {
            cur += Duration::from_millis(28);
            assert!(!pan.update_stick_at(1.0, 0.0, 0.028, cur));
            let _ = pan.guest_house_viewer_tick_at(
                1036 + step * 8,
                500,
                0,
                0,
                2,
                0,
                HUD_TOP_LIVE,
                true,
                cur,
            );
            assert!(
                pan.is_pan_lod_active(),
                "LOD exited too early on fast frame {step}"
            );
        }
        cur += Duration::from_millis(28);
        assert!(!pan.update_stick_at(1.0, 0.0, 0.028, cur));
        let _ = pan.guest_house_viewer_tick_at(1068, 500, 0, 0, 2, 0, HUD_TOP_LIVE, true, cur);
        assert!(!pan.is_pan_lod_active());
        assert_eq!(pan.lod_stats().deactivations, 1);

        // Severe pan frame (>= 85 ms) re-engages LOD immediately on a single frame.
        cur += Duration::from_millis(95);
        assert!(!pan.update_stick_at(1.0, 0.0, 0.05, cur));
        let _ = pan.guest_house_viewer_tick_at(1076, 500, 0, 0, 2, 0, HUD_TOP_LIVE, true, cur);
        assert!(pan.is_pan_lod_active());
        assert_eq!(pan.lod_stats().activations, 2);
        pan.record_lod_shadow_skipped();

        // Release stick -> LOD MUST deactivate immediately (before even the next guest tick!),
        // and next HouseViewer::Draw emits StopScrolling (which calls InvalidateAll).
        cur += Duration::from_millis(16);
        assert!(!pan.update_stick_at(0.0, 0.0, 0.016, cur));
        assert!(!pan.is_pan_lod_active());
        assert_eq!(pan.lod_stats().deactivations, 2);
        assert_eq!(
            pan.guest_house_viewer_tick_at(1088, 500, 0, 0, 2, 0, HUD_TOP_LIVE, true, cur),
            GuestPanAction::StopScrolling
        );
        assert_eq!(pan.lod_stats().invalidates, 1);
        assert_eq!(pan.lod_stats().shadow_skips, 2);
        assert_eq!(pan.lod_stats().gc_defers, 1);
    }

    #[test]
    fn dynamic_pan_lod_classic_mode_triggers_force_invalidate_and_off_mode_never_engages() {
        // 1) Classic mode: LOD activates while `g_scrolling == true` on slow frames and triggers
        //    `ForceInvalidate` cleanly on the first frame after `g_scrolling` becomes false.
        let pan = SmoothPanState::new_with_lod(PanMode::Classic, 320.0, false, PanLodMode::Auto);
        let t0 = Instant::now();
        let _ = pan.guest_house_viewer_tick_at(800, 400, 0, 0, 2, 0, HUD_TOP_LIVE, true, t0);
        let _ = pan.guest_house_viewer_tick_at(
            864,
            400,
            0,
            0,
            2,
            0,
            HUD_TOP_LIVE,
            true,
            t0 + Duration::from_millis(95),
        );
        assert!(pan.is_pan_lod_active());
        pan.record_lod_shadow_skipped();

        // Scroll ends (`g_scrolling = false`) -> LOD turns off immediately and emits ForceInvalidate ONCE.
        let act1 = pan.guest_house_viewer_tick_at(
            864,
            400,
            0,
            0,
            2,
            0,
            HUD_TOP_LIVE,
            false,
            t0 + Duration::from_millis(130),
        );
        assert!(!pan.is_pan_lod_active());
        assert_eq!(act1, GuestPanAction::ForceInvalidate);
        assert_eq!(pan.lod_stats().invalidates, 1);

        // Next idle frame returns `None` (no repeated invalidation loop).
        let act2 = pan.guest_house_viewer_tick_at(
            864,
            400,
            0,
            0,
            2,
            0,
            HUD_TOP_LIVE,
            false,
            t0 + Duration::from_millis(160),
        );
        assert_eq!(act2, GuestPanAction::None);
        assert_eq!(pan.lod_stats().invalidates, 1);

        // 2) `PanLodMode::Off`: never activates regardless of frame time.
        let off = SmoothPanState::new_with_lod(PanMode::Smooth, 320.0, false, PanLodMode::Off);
        let _ = off.guest_house_viewer_tick_at(1000, 500, 0, 0, 2, 0, HUD_TOP_LIVE, false, t0);
        assert!(!off.update_stick_at(1.0, 0.0, 0.05, t0 + Duration::from_millis(20)));
        for i in 1..=4u64 {
            let _ = off.guest_house_viewer_tick_at(
                1000 + (i as i32) * 16,
                500,
                0,
                0,
                2,
                0,
                HUD_TOP_LIVE,
                true,
                t0 + Duration::from_millis(20 + i * 120),
            );
            assert!(!off.is_pan_lod_active());
        }
        assert_eq!(off.lod_stats(), PanLodStats::default());
        assert_eq!(PanLodMode::parse("off"), PanLodMode::Off);
        assert_eq!(PanLodMode::parse("auto"), PanLodMode::Auto);

        // 3) Intentional 20 FPS pacing sleep (25 ms render + 25 ms sleep = 50 ms wall delta)
        //    must be subtracted so Dynamic Pan LOD does not falsely trigger.
        let paced = SmoothPanState::new_with_lod(PanMode::Smooth, 320.0, false, PanLodMode::Auto);
        let _ = paced.guest_house_viewer_tick_at(1000, 500, 0, 0, 2, 0, HUD_TOP_LIVE, false, t0);
        assert!(!paced.update_stick_at(1.0, 0.0, 0.05, t0 + Duration::from_millis(20)));
        for i in 1..=5u64 {
            paced.record_pacing_sleep(Duration::from_millis(28));
            let _ = paced.guest_house_viewer_tick_at(
                1000 + (i as i32) * 16,
                500,
                0,
                0,
                2,
                0,
                HUD_TOP_LIVE,
                true,
                t0 + Duration::from_millis(20 + i * 52),
            );
            assert!(
                !paced.is_pan_lod_active(),
                "20 FPS pacing sleep should not falsely trigger Dynamic Pan LOD"
            );
        }
        assert_eq!(paced.lod_stats().activations, 0);
    }

    #[test]
    fn host_flags_mirrors_pan_lod_and_drains_inline_shadow_skips() {
        let mem = SharedGuestMemory::new(32 * 1024 * 1024).unwrap();
        mem.ensure_bytes(16 * 1024 * 1024).unwrap();
        let pan = SmoothPanState::new_with_lod(PanMode::Classic, 320.0, false, PanLodMode::Auto);
        pan.attach_guest_memory(Arc::clone(&mem));
        assert_eq!(
            mem.read_u32(HOST_FLAGS_ADDR + HOST_FLAG_PAN_LOD_OFFSET).unwrap(),
            0
        );

        let t0 = Instant::now();
        let _ = pan.guest_house_viewer_tick_at(1000, 500, 0, 0, 2, 0, HUD_TOP_LIVE, true, t0);
        // Severe pan frame >= 85 ms activates LOD and mirrors `1` into `HOST_FLAGS_ADDR + 0`.
        let _ = pan.guest_house_viewer_tick_at(
            1016,
            500,
            0,
            0,
            2,
            0,
            HUD_TOP_LIVE,
            true,
            t0 + Duration::from_millis(95),
        );
        assert!(pan.is_pan_lod_active());
        assert_eq!(
            mem.read_u32(HOST_FLAGS_ADDR + HOST_FLAG_PAN_LOD_OFFSET).unwrap(),
            1
        );

        // Simulate inline Wasm `0x4b14c7` skipping 17 shadow rows into `HOST_FLAGS_ADDR + 8`.
        mem.write_u32(HOST_FLAGS_ADDR + HOST_FLAG_LOD_SHADOW_SKIP_COUNT_OFFSET, 17)
            .unwrap();
        // `lod_stats()` reflects undrained inline skips without double-counting after drain.
        assert_eq!(pan.lod_stats().shadow_skips, 17);
        pan.drain_inline_lod_shadow_skips();
        assert_eq!(
            mem.read_u32(HOST_FLAGS_ADDR + HOST_FLAG_LOD_SHADOW_SKIP_COUNT_OFFSET)
                .unwrap(),
            0
        );
        assert_eq!(pan.lod_stats().shadow_skips, 17);

        // Stopping scroll deactivates LOD, mirrors `0` into `HOST_FLAGS_ADDR + 0`, and forces redraw.
        let act = pan.guest_house_viewer_tick_at(
            1016,
            500,
            0,
            0,
            2,
            0,
            HUD_TOP_LIVE,
            false,
            t0 + Duration::from_millis(120),
        );
        assert!(!pan.is_pan_lod_active());
        assert_eq!(
            mem.read_u32(HOST_FLAGS_ADDR + HOST_FLAG_PAN_LOD_OFFSET).unwrap(),
            0
        );
        assert_eq!(act, GuestPanAction::ForceInvalidate);
        assert_eq!(pan.lod_stats().invalidates, 1);
    }
}
