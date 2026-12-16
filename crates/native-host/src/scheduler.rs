//! Cooperative multi-thread runtime scheduler, Win32 API dispatcher,
//! re-entrant callbacks (`WndProc`, `Enum*`, WinMM timers), and SEH handler.
//!
//! Architecture:
//! - Guest threads run on OS threads (each with its own `wasmtime::Store` + 16 register
//!   globals + `Table`, all sharing ONE `SharedGuestMemory` `mmap` via `MemoryCreator`).
//! - A cooperative `TurnScheduler` ensures AT MOST ONE guest thread executes WASM or
//!   accesses `sims_runtime::{Process, Kernel}` at a time, preserving x86 memory ordering
//!   on weak-memory-model ARM64 and keeping `Kernel`'s internal `Rc`s 100% race-free.

use crate::audio::{AudioRingBuffer, AUDIO_BLOCK_FRAMES};
use crate::cursor::CursorState;
use crate::display::FrameMailbox;
use crate::files::SaveStorage;
use crate::host_memory::{HostMemory, SharedGuestMemory, INITIAL_PAGES, MAX_PAGES};
use crate::input::{InputEvent, InputQueue};
use crate::linker::{
    attach_imports, initialization_order, resolve_register_globals, Binding, PreparedImports,
    RuntimeMetadata, MAIN_STACK_BASE, MAIN_TEB, REGISTER_NAMES, TRAMPOLINE_CAPACITY,
};
use crate::profiler::BootProfiler;
use crate::smooth_pan::SmoothPanState;
use crate::snapshot::{
    journal_is_compatible, save_journal_stamp, save_warm_snapshot, PendingWaitSnapshot, ResumeMap,
    ThreadSnapshot,
};
use crate::wasm2c_backend::{
    SimsGuestCtx, SimsGuestThread, SimsHostCallbacks, Wasm2cGuestLib, Wasm2cKernelHost,
    SIMS_EXEC_HOST_ERROR, SIMS_EXEC_OK,
};
use anyhow::Result;
use sims_compiler::ModuleMetadata;
use sims_runtime::kernel::{ExceptionAction, ExecutionDescriptor, Kernel, ScheduleOutcome};
use sims_runtime::{CallOutcome, Process};
use std::cell::{Cell, UnsafeCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::os::raw::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use wasmtime::{
    AsContextMut, Caller, Engine, Func, Global, GlobalType, Instance, Linker, Memory, MemoryType,
    Module, Mutability, Ref, RefType, Store, Table, TableType, TypedFunc, Val,
    ValType,
};

/// Cooperative execution slice for main thread before polling host services (audio/events).
const SLICE_MS: u64 = 8;
/// Post-boot slice for background worker threads (`tid > 1`).
const POST_BOOT_BG_SLICE_MS: u64 = 50;
const WAIT_POLL_MS: u64 = 5;

/// Cold-boot cooperative scheduling preset controlling loading-screen smoothness vs boot speed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColdBootMode {
    /// Fastest cold boot (`main=8 ms`, `bg=50 ms`).
    #[default]
    Fast,
    /// Balanced (`main=12 ms`, `bg=20 ms`).
    Balanced,
    /// Smooth loading screen (`main=16 ms`, `bg=8 ms`, ~20-30+ FPS; loads slightly slower).
    Smooth,
}

impl ColdBootMode {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "smooth" => Self::Smooth,
            "balanced" => Self::Balanced,
            _ => Self::Fast,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::Balanced => "balanced",
            Self::Smooth => "smooth",
        }
    }

    #[inline]
    pub const fn slices(self) -> (u64, u64) {
        match self {
            Self::Fast => (SLICE_MS, POST_BOOT_BG_SLICE_MS),
            Self::Balanced => (12, 20),
            Self::Smooth => (16, 8),
        }
    }
}

#[inline]
fn thread_slice_ms(tid: u32, loader_finished: bool, mode: ColdBootMode) -> u64 {
    if !loader_finished {
        let (main_ms, bg_ms) = mode.slices();
        if tid > 1 { bg_ms } else { main_ms }
    } else if tid > 1 {
        POST_BOOT_BG_SLICE_MS
    } else {
        SLICE_MS
    }
}

/// Global `gWinMgr` pointer in `Sims.exe` (Complete Collection v1.9.1.0).
/// Inside `gWinMgr::DoModal` (`0x5daa44`), active modal windows — BOTH top-level neighborhood
/// screens (`cWinNeighborhood`, `cWinDowntown`, `cWinVacation`, `cWinStudiotown`, `cWinMagicland`)
/// AND transient modals/dialogs — are stored at `gWinMgr + 0x24` and `gWinMgr + 0x28`.
const G_WIN_MGR_PTR: u32 = 0x006f_e8f4;
const G_WIN_MGR_MODAL_CUR_OFF: u32 = 0x24;
const G_WIN_MGR_MODAL_ROOT_OFF: u32 = 0x28;

/// Verified `Sims.exe` vtables for transient modal UI screens and confirmation dialogs where
/// auto-refresh snapshots must be deferred (Select-A-Family, Create-A-Family, Create-A-Sim,
/// Pet Select, and modal dialogs). Top-level neighborhood maps (`0x670714`, `0x6708c4`,
/// `0x667060`, `0x670064`, `0x670fb8`, `0x670e10`, `0x670564`) and In-Lot (`0`) are allowed.
const BLOCKED_MODAL_VTABLES: &[u32] = &[
    0x0067_0c70, 0x0067_0c40, // cWinPickFamily (Select-A-Family)
    0x0066_fd08, 0x0066_fcd8, // cWinDesignFamily (Create-A-Family)
    0x0066_fb24, 0x0066_faf4, // cWinDesignCharacter (Create-A-Sim)
    0x0066_c990, 0x0066_c980, // cWinPetSelectDlg (Pet Select)
    0x0066_a9e0, 0x0066_a9d0, // cWinClothingChoiceDlg
    0x0066_ed40, 0x0066_ed30, // cWinTransformMeDlg
    0x0067_41a4, 0x0067_4194, // cTSWinMsgBox
    0x0066_ad20, 0x0066_ab80, // cTSWinDlg
    0x0067_45e8, 0x0067_45b8, // cTSWinGenDlg
    0x0066_cd10, 0x0066_cd00, // cWinPictureDialog
    0x0066_d074, 0x0066_d064, // cWinPictureSplashDialog
    0x0066_d224, 0x0066_d214, // cWinProgressPictureDialog
    0x0066_d3d4, 0x0066_d3c4, // cWinRadioDialogBox
    0x0066_9fd4,              // cWinBudgetDlg
    0x0066_b59c,              // cWinEditDTLotDesc
];

pub const SNAP_OSD_IDLE: u8 = 0;
pub const SNAP_OSD_SAVING: u8 = 1;
pub const SNAP_OSD_OK: u8 = 2;
pub const SNAP_OSD_ERR: u8 = 3;

/// Return the vtable of the active `gWinMgr::DoModal` window (`modal_cur`, falling back to
/// `modal_root`), or `0` when no modal window is active (e.g. In-Lot or pre-init).
fn active_modal_vtable(shared_mem: &SharedGuestMemory) -> u32 {
    let Ok(win_mgr) = shared_mem.read_u32(G_WIN_MGR_PTR) else {
        return 0;
    };
    if win_mgr == 0 {
        return 0;
    }
    let modal_cur = shared_mem
        .read_u32(win_mgr.wrapping_add(G_WIN_MGR_MODAL_CUR_OFF))
        .unwrap_or(0);
    let ptr = if modal_cur != 0 {
        modal_cur
    } else {
        shared_mem
            .read_u32(win_mgr.wrapping_add(G_WIN_MGR_MODAL_ROOT_OFF))
            .unwrap_or(0)
    };
    if ptr == 0 {
        return 0;
    }
    shared_mem.read_u32(ptr).unwrap_or(0)
}

/// Check both `gWinMgr + 0x24` (`modal_cur`) and `gWinMgr + 0x28` (`modal_root`) against
/// `BLOCKED_MODAL_VTABLES`, returning the matching transient modal vtable if present.
fn blocked_modal_vtable(shared_mem: &SharedGuestMemory) -> Option<u32> {
    let Ok(win_mgr) = shared_mem.read_u32(G_WIN_MGR_PTR) else {
        return None;
    };
    if win_mgr == 0 {
        return None;
    }
    for off in [G_WIN_MGR_MODAL_CUR_OFF, G_WIN_MGR_MODAL_ROOT_OFF] {
        let ptr = shared_mem.read_u32(win_mgr.wrapping_add(off)).unwrap_or(0);
        if ptr != 0 {
            let vt = shared_mem.read_u32(ptr).unwrap_or(0);
            if BLOCKED_MODAL_VTABLES.contains(&vt) {
                return Some(vt);
            }
        }
    }
    None
}

#[inline]
fn advance_virtual_clock_ms(
    mono_offset_ms: f64,
    elapsed_ms: f64,
    clock_pause_ms: f64,
    last_mono_ms: &mut f64,
) -> f64 {
    let raw = mono_offset_ms + elapsed_ms - clock_pause_ms;
    if raw < *last_mono_ms {
        *last_mono_ms
    } else {
        *last_mono_ms = raw;
        raw
    }
}

fn read_utf16_z(process: &Process<HostMemory>, addr: u32, max_units: usize) -> String {
    if addr == 0 {
        return String::new();
    }
    let mut units = Vec::new();
    for off in 0..max_units as u32 {
        let mut bytes = [0u8; 2];
        if process.read(addr.wrapping_add(off * 2), &mut bytes).is_err() {
            break;
        }
        let unit = u16::from_le_bytes(bytes);
        if unit == 0 {
            break;
        }
        units.push(unit);
    }
    String::from_utf16_lossy(&units)
}

/// Returns `true` when `Sims.exe` currently has a transient modal screen or dialog open
/// (Select-A-Family, Create-A-Family, Create-A-Sim, Pet Select, or confirmation dialog).
/// Top-level neighborhood maps and In-Lot return `false`.
fn is_transient_modal_open(shared_mem: &SharedGuestMemory) -> bool {
    blocked_modal_vtable(shared_mem).is_some()
}

#[derive(Debug)]
pub struct GuestThreadExit(pub u32);

impl fmt::Display for GuestThreadExit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Guest thread exited ({})", self.0)
    }
}

impl std::error::Error for GuestThreadExit {}

#[derive(Debug)]
pub struct GuestAborted(pub String);

impl fmt::Display for GuestAborted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Guest aborted: {}", self.0)
    }
}

impl std::error::Error for GuestAborted {}

/// Exclusive process/kernel bundle protected by the cooperative turn lock.
/// Safety: Only the single OS thread holding `TurnScheduler`'s active turn
/// ever accesses `RuntimeCore`, so `Kernel`/`Process` `Rc` refcounts are never
/// accessed concurrently from two OS threads.
pub struct RuntimeCore {
    pub process: Process<HostMemory>,
    pub kernel: Kernel,
    pub storage: SaveStorage,
    last_mono_ms: f64,
    clock_pause_ms: f64,
    last_audio_mix_ms: f64,
    next_frame_deadline: Option<Instant>,
    frame_published_since_pace: bool,
    looping_ds_buffers: HashSet<u32>,
}

#[derive(Clone)]
pub struct SnapshotConfig {
    pub path: PathBuf,
    pub save_dir: PathBuf,
    pub lang: String,
    pub blocks_crc32: u32,
}

struct TurnState {
    active_thread: Option<u32>,
    ready_queue: VecDeque<u32>,
    completed_waits: HashMap<u32, u32>,
    parked_threads: HashMap<u32, ThreadSnapshot>,
    active_worker_count: usize,
    abort_reason: Option<String>,
}

/// Guest execution backend selected at startup (`.cwasm`/`.wasm` via Wasmtime, or `.so` via sharded `wasm2c`).
pub enum GuestBackend {
    Wasmtime { engine: Engine, module: Module },
    Wasm2c(Arc<Wasm2cGuestLib>),
}

#[derive(Debug)]
enum ExecError {
    Exit(u32),
    Aborted(String),
    Other(String),
}

type ExecResult<T> = std::result::Result<T, ExecError>;

impl ExecError {
    fn into_wasmtime(self) -> wasmtime::Error {
        match self {
            Self::Exit(code) => wasmtime::Error::new(GuestThreadExit(code)),
            Self::Aborted(reason) => wasmtime::Error::new(GuestAborted(reason)),
            Self::Other(msg) => wasmtime::Error::msg(msg),
        }
    }

    fn from_wasmtime(err: wasmtime::Error) -> Self {
        if let Some(exit) = err.downcast_ref::<GuestThreadExit>() {
            Self::Exit(exit.0)
        } else if let Some(abort) = err.downcast_ref::<GuestAborted>() {
            Self::Aborted(abort.0.clone())
        } else {
            Self::Other(format!("{err:?}"))
        }
    }
}

/// Shared host state accessible by all guest thread `Store`s / `wasm2c` instances.
pub struct SharedHost {
    pub backend: GuestBackend,
    pub metadata: RuntimeMetadata,
    pub imports: PreparedImports,
    pub shared_mem: Arc<SharedGuestMemory>,
    pub mailbox: Arc<FrameMailbox>,
    pub input: Arc<InputQueue>,
    pub cursor: Arc<CursorState>,
    pub smooth_pan: Arc<SmoothPanState>,
    pub audio_ring: Option<Arc<AudioRingBuffer>>,
    pub profiler: Arc<BootProfiler>,
    pub snapshot_cfg: Option<SnapshotConfig>,
    fps_cap_interval: Option<Duration>,
    cold_boot_mode: ColdBootMode,
    parallel_cold_boot: bool,
    parallel_active: AtomicBool,
    parallel_cs_restored: AtomicBool,
    parallel_unparked_guests: AtomicU32,
    mono_offset_ms: f64,
    start_instant: Instant,
    aborted: AtomicBool,
    loader_finished: AtomicBool,
    post_loader_frames: AtomicU32,
    snapshot_saved: AtomicBool,
    dirty_since_snap: AtomicBool,
    manual_snap_requested: AtomicBool,
    snap_osd_state: AtomicU8,
    last_write_instant: Mutex<Option<Instant>>,
    last_snap_journal: Mutex<(u64, u32)>,
    calls_count: AtomicU64,
    yields_count: AtomicU64,
    last_atomic_publish_ms: AtomicU64,
    turn_lock: Mutex<TurnState>,
    turn_cv: Condvar,
    core_lock: Mutex<()>,
    core: UnsafeCell<RuntimeCore>,
}

/// Exclusive access guard for `SharedHost::core` (`RuntimeCore`).
/// - `Cooperative`: caller holds `TurnScheduler`'s exclusive turn (`active_thread == Some(tid)`).
/// - `Parallel`: during `--parallel-cold-boot` (`!loader_finished`), caller holds `core_lock`
///   only across host-side operations while guest code runs freely on separate CPU cores.
enum HostGuard<'a> {
    Cooperative,
    #[allow(dead_code)]
    Parallel(MutexGuard<'a, ()>),
}

unsafe impl Send for SharedHost {}
unsafe impl Sync for SharedHost {}

impl SharedHost {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        backend: GuestBackend,
        metadata: RuntimeMetadata,
        imports: PreparedImports,
        shared_mem: Arc<SharedGuestMemory>,
        process: Process<HostMemory>,
        kernel: Kernel,
        storage: SaveStorage,
        mailbox: Arc<FrameMailbox>,
        input: Arc<InputQueue>,
        cursor: Arc<CursorState>,
        smooth_pan: Arc<SmoothPanState>,
        audio_ring: Option<Arc<AudioRingBuffer>>,
        profiler: Arc<BootProfiler>,
        snapshot_cfg: Option<SnapshotConfig>,
        fps_cap_hz: Option<u32>,
        cold_boot_mode: ColdBootMode,
        parallel_cold_boot: bool,
        mono_offset_ms: f64,
        already_restored: bool,
    ) -> Arc<Self> {
        let init_journal = snapshot_cfg
            .as_ref()
            .map(|c| save_journal_stamp(&c.save_dir))
            .unwrap_or((0, 0));
        let fps_cap_interval = fps_cap_hz
            .filter(|&hz| hz > 0)
            .map(|hz| Duration::from_secs_f64(1.0 / f64::from(hz)));
        let start_parallel = parallel_cold_boot && !already_restored;
        Arc::new(Self {
            backend,
            metadata,
            imports,
            shared_mem,
            mailbox,
            input,
            cursor,
            smooth_pan,
            audio_ring,
            profiler,
            snapshot_cfg,
            fps_cap_interval,
            cold_boot_mode,
            parallel_cold_boot,
            parallel_active: AtomicBool::new(start_parallel),
            parallel_cs_restored: AtomicBool::new(!start_parallel),
            parallel_unparked_guests: AtomicU32::new(0),
            mono_offset_ms,
            start_instant: Instant::now(),
            aborted: AtomicBool::new(false),
            loader_finished: AtomicBool::new(already_restored),
            post_loader_frames: AtomicU32::new(0),
            snapshot_saved: AtomicBool::new(already_restored),
            dirty_since_snap: AtomicBool::new(false),
            manual_snap_requested: AtomicBool::new(false),
            snap_osd_state: AtomicU8::new(SNAP_OSD_IDLE),
            last_write_instant: Mutex::new(None),
            last_snap_journal: Mutex::new(init_journal),
            calls_count: AtomicU64::new(0),
            yields_count: AtomicU64::new(0),
            last_atomic_publish_ms: AtomicU64::new(0),
            turn_lock: Mutex::new(TurnState {
                active_thread: None,
                ready_queue: VecDeque::new(),
                completed_waits: HashMap::new(),
                parked_threads: HashMap::new(),
                active_worker_count: 0,
                abort_reason: None,
            }),
            turn_cv: Condvar::new(),
            core_lock: Mutex::new(()),
            core: UnsafeCell::new(RuntimeCore {
                process,
                kernel,
                storage,
                last_mono_ms: mono_offset_ms,
                clock_pause_ms: 0.0,
                last_audio_mix_ms: 0.0,
                next_frame_deadline: None,
                frame_published_since_pace: false,
                looping_ds_buffers: HashSet::new(),
            }),
        })
    }

    pub fn request_abort(&self, reason: impl Into<String>) {
        let msg = reason.into();
        self.aborted.store(true, Ordering::Release);
        self.parallel_active.store(false, Ordering::Release);
        let mut st = self.turn_lock.lock().unwrap();
        if st.abort_reason.is_none() {
            st.abort_reason = Some(msg);
        }
        self.turn_cv.notify_all();
    }

    #[inline]
    pub fn is_parallel_active(&self) -> bool {
        self.parallel_cold_boot && self.parallel_active.load(Ordering::Acquire)
    }

    #[inline]
    fn parallel_guest_enter(&self) {
        self.parallel_unparked_guests.fetch_add(1, Ordering::AcqRel);
    }

    fn parallel_guest_leave(&self) {
        let prev = self.parallel_unparked_guests.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(prev > 0, "parallel_unparked_guests underflow");
        if prev == 1 {
            let _st = self.turn_lock.lock().unwrap();
            self.turn_cv.notify_all();
        }
    }

    #[inline]
    fn leave_parallel_guest_if_counted<C: GuestThreadCtx>(&self, ctx: &mut C) {
        if ctx.parallel_counted() {
            ctx.set_parallel_counted(false);
            self.parallel_guest_leave();
        }
    }

    /// Acquire exclusive host access to `RuntimeCore`.
    /// - When `--parallel-cold-boot` is off (or this thread already holds the cooperative turn),
    ///   returns `HostGuard::Cooperative` with zero locking overhead.
    /// - When parallel cold boot is active (`!ctx.holds_turn()`), acquires `core_lock`.
    /// - If the loader finished while this thread was running in parallel mode (`parallel_active`
    ///   flipped to `false`), seamlessly leaves parallel accounting, acquires `turn_lock`, sets
    ///   `holds_turn = true`, syncs guest memory, and (on `tid=1`) waits for any remaining
    ///   unparked parallel guest threads to stop before re-enabling the inline CS mirror.
    fn enter_host<C: GuestThreadCtx>(&self, ctx: &mut C) -> ExecResult<HostGuard<'_>> {
        if !self.parallel_cold_boot || ctx.holds_turn() {
            return Ok(HostGuard::Cooperative);
        }
        if self.parallel_active.load(Ordering::Acquire) {
            let guard = self.core_lock.lock().unwrap();
            if self.parallel_active.load(Ordering::Acquire) {
                return Ok(HostGuard::Parallel(guard));
            }
            drop(guard);
        }
        // Handoff from parallel cold-boot mode back to cooperative TurnScheduler.
        // Decrement parallel_unparked_guests BEFORE acquire_turn so tid=1's quiesce barrier
        // cannot deadlock waiting on a thread blocked in acquire_turn.
        self.leave_parallel_guest_if_counted(ctx);
        self.check_abort()?;
        let tid = ctx.thread_id();
        self.acquire_turn(tid)?;
        ctx.set_holds_turn(true);
        ctx.sync_memory()?;
        if tid == 1 && !self.parallel_cs_restored.swap(true, Ordering::AcqRel) {
            // Quiesce any other unparked parallel guest threads before re-enabling non-atomic
            // `cs_mirror` and cooperative assumptions.
            if self.parallel_unparked_guests.load(Ordering::Acquire) > 0 {
                let deadline = Instant::now() + Duration::from_millis(500);
                let mut st = self.turn_lock.lock().unwrap();
                while self.parallel_unparked_guests.load(Ordering::Acquire) > 0
                    && !self.is_aborted()
                    && Instant::now() < deadline
                {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    let (g, _) = self.turn_cv.wait_timeout(st, rem).unwrap();
                    st = g;
                }
            }
            unsafe {
                let core = self.core_mut();
                core.kernel.set_cs_mirror(true);
                core.kernel.sync_cs_to_guest(&mut core.process);
            }
            println!(
                "[parallel-boot] t={:.2}s tid=1 handed off cleanly to cooperative TurnScheduler (cs_mirror re-enabled)",
                self.start_instant.elapsed().as_secs_f64()
            );
        }
        unsafe {
            let _ = self.core_mut().kernel.set_thread(tid);
        }
        Ok(HostGuard::Cooperative)
    }

    /// Pace `tid=1` outside `core_lock` during parallel cold boot so the loading-screen loop
    /// never spins and starves the background loader's `core_lock` / DDR3L memory bandwidth.
    /// Wakes immediately via `turn_cv` if loading finishes (`!parallel_active`) or host aborts.
    fn pace_parallel_cold_boot_main<C: GuestThreadCtx>(&self, ctx: &mut C, published: bool) {
        if !self.is_parallel_active() || self.is_aborted() {
            return;
        }
        let now = Instant::now();
        let sleep_dur = if published {
            let interval = Duration::from_millis(16);
            let mut dl = ctx.cold_boot_frame_deadline();
            match plan_frame_pace(&mut dl, now, interval) {
                Some(target) => {
                    ctx.set_cold_boot_frame_deadline(Some(advance_frame_deadline(
                        target,
                        target,
                        interval,
                    )));
                    target.saturating_duration_since(now)
                }
                None => {
                    ctx.set_cold_boot_frame_deadline(dl);
                    Duration::ZERO
                }
            }
        } else {
            Duration::from_millis(1)
        };
        if sleep_dur.is_zero() {
            return;
        }
        let st = self.turn_lock.lock().unwrap();
        if self.is_parallel_active() && !self.is_aborted() {
            let _ = self.turn_cv.wait_timeout(st, sleep_dur).unwrap();
        }
    }

    /// Trigger an immediate manual `warmboot.snap` capture (e.g. `Select + L2`).
    /// Returns `true` if the snapshot subsystem is ready and accepted the request.
    pub fn request_manual_snapshot(&self) -> bool {
        if self.snapshot_cfg.is_none() || !self.loader_finished.load(Ordering::Acquire) {
            return false;
        }
        self.snap_osd_state.store(SNAP_OSD_SAVING, Ordering::Release);
        self.manual_snap_requested.store(true, Ordering::Release);
        true
    }

    /// Current snapshot OSD state (`SNAP_OSD_IDLE` / `SAVING` / `OK` / `ERR`).
    #[inline]
    pub fn snap_osd_state(&self) -> u8 {
        self.snap_osd_state.load(Ordering::Acquire)
    }

    /// Acknowledge a terminal `SNAP_OSD_OK` / `SNAP_OSD_ERR` state without clobbering a new save.
    pub fn clear_snap_osd_done(&self) {
        let _ = self.snap_osd_state.compare_exchange(
            SNAP_OSD_OK,
            SNAP_OSD_IDLE,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        let _ = self.snap_osd_state.compare_exchange(
            SNAP_OSD_ERR,
            SNAP_OSD_IDLE,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    /// Pace the main guest thread (`tid == 1`) after publishing a frame to honor `--fps-cap`.
    /// Auto-bypasses during cold-boot loading (`!loader_finished`) and whenever a frame naturally
    /// exceeds the cap interval (e.g. heavy Lot rendering or synchronous Lot loading). Releases
    /// the cooperative turn in <=8 ms chunks so background guest threads (such as `tid=2` audio
    /// streaming) run freely while `tid=1` waits without resetting or aborting the frame deadline,
    /// wakes immediately on abort, and reports sleep time to `SmoothPanState` so `DynamicPanLOD`
    /// measures real render cost rather than intentional cap sleep.
    unsafe fn pace_guest_frame(self: &Arc<Self>, tid: u32) -> ExecResult<()> {
        let Some(interval) = self.fps_cap_interval else {
            return Ok(());
        };
        if !self.loader_finished.load(Ordering::Acquire) {
            self.core_mut().next_frame_deadline = None;
            return Ok(());
        }

        let now = Instant::now();
        let Some(deadline) = plan_frame_pace(&mut self.core_mut().next_frame_deadline, now, interval)
        else {
            return Ok(());
        };

        let sleep_t0 = now;
        loop {
            self.check_abort()?;
            let cur = Instant::now();
            if cur >= deadline || self.manual_snap_requested.load(Ordering::Acquire) {
                break;
            }
            let chunk = deadline
                .saturating_duration_since(cur)
                .min(Duration::from_millis(8));
            {
                let mut st = self.turn_lock.lock().unwrap();
                if st.active_thread == Some(tid) {
                    st.active_thread = st.ready_queue.pop_front();
                    self.turn_cv.notify_all();
                }
                if !self.is_aborted() {
                    let _ = self.turn_cv.wait_timeout(st, chunk).unwrap();
                }
            }
            self.acquire_turn(tid)?;
            let _ = self.core_mut().kernel.set_thread(tid);
            // Keep audio mixer & USER32 input queue serviced during long 20/30 FPS waits.
            self.service_host_locked(tid)?;
        }

        self.smooth_pan.record_pacing_sleep(sleep_t0.elapsed());
        let after = Instant::now();
        self.core_mut().next_frame_deadline =
            Some(advance_frame_deadline(deadline, after, interval));
        Ok(())
    }

    #[inline]
    pub fn is_aborted(&self) -> bool {
        self.aborted.load(Ordering::Acquire)
    }

    fn check_abort(&self) -> ExecResult<()> {
        if self.is_aborted() {
            let reason = self
                .turn_lock
                .lock()
                .unwrap()
                .abort_reason
                .clone()
                .unwrap_or_else(|| "shutdown".into());
            return Err(ExecError::Aborted(reason));
        }
        Ok(())
    }

    /// Acquire exclusive cooperative turn for `thread_id`.
    fn acquire_turn(&self, thread_id: u32) -> ExecResult<()> {
        let mut st = self.turn_lock.lock().unwrap();
        if st.active_thread == Some(thread_id) {
            return Ok(());
        }
        if st.active_thread.is_none() && st.ready_queue.is_empty() {
            st.active_thread = Some(thread_id);
            return Ok(());
        }
        if !st.ready_queue.contains(&thread_id) {
            st.ready_queue.push_back(thread_id);
        }
        loop {
            if st.active_thread == Some(thread_id) {
                return Ok(());
            }
            if st.active_thread.is_none() && st.ready_queue.front() == Some(&thread_id) {
                st.ready_queue.pop_front();
                st.active_thread = Some(thread_id);
                return Ok(());
            }
            if self.is_aborted() {
                st.ready_queue.retain(|&id| id != thread_id);
                let reason = st
                    .abort_reason
                    .clone()
                    .unwrap_or_else(|| "shutdown".into());
                return Err(ExecError::Aborted(reason));
            }
            st = self.turn_cv.wait(st).unwrap();
        }
    }

    /// Release cooperative turn and hand off to next ready thread (if any).
    pub fn release_turn(&self, thread_id: u32, requeue_self: bool) {
        let mut st = self.turn_lock.lock().unwrap();
        if st.active_thread == Some(thread_id) {
            if requeue_self && !st.ready_queue.contains(&thread_id) {
                st.ready_queue.push_back(thread_id);
            }
            st.active_thread = st.ready_queue.pop_front();
            self.turn_cv.notify_all();
        }
    }

    /// Safety: Caller MUST currently hold the cooperative turn (`active_thread == Some(tid)`).
    #[allow(clippy::mut_from_ref)]
    unsafe fn core_mut(&self) -> &mut RuntimeCore {
        &mut *self.core.get()
    }

    /// Strictly non-decreasing monotonic milliseconds since host start (preserving warm-snapshot offset
    /// and excluding wall time spent paused inside `save_warm_snapshot`).
    /// Caller must hold cooperative turn.
    unsafe fn monotonic_ms_locked(&self) -> f64 {
        let core = self.core_mut();
        advance_virtual_clock_ms(
            self.mono_offset_ms,
            self.start_instant.elapsed().as_secs_f64() * 1000.0,
            core.clock_pause_ms,
            &mut core.last_mono_ms,
        )
    }

    /// Perform periodic host housekeeping while holding the cooperative turn:
    /// drain input events, pump audio mixer, advance wait deadlines, spawn new threads.
    unsafe fn service_host_locked(self: &Arc<Self>, current_tid: u32) -> ExecResult<()> {
        let svc_t0 = self.profiler.is_enabled().then(Instant::now);
        let core = self.core_mut();

        // 1. Drain mouse/keyboard/gamepad events into USER32 message queue.
        for ev in self.input.drain_all() {
            match ev {
                InputEvent::Mouse { x, y, buttons } => {
                    let _ = core.kernel.mouse_input(x, y, buttons);
                }
                InputEvent::Key { vk, down, repeat } => {
                    let _ = core.kernel.key_input(vk, down, repeat);
                }
            }
        }

        // 2. Refill SDL2 audio ring buffer if needed.
        if let Some(ring) = &self.audio_ring {
            let now_ms = self.monotonic_ms_locked();
            if ring.needs_refill() && (now_ms - core.last_audio_mix_ms >= 5.0 || core.last_audio_mix_ms == 0.0) {
                core.last_audio_mix_ms = now_ms;
                let mut mixed = 0;
                while ring.needs_refill() && mixed < 2 {
                    let mix_t0 = self.profiler.is_enabled().then(Instant::now);
                    match core
                        .kernel
                        .mix_audio(AUDIO_BLOCK_FRAMES, f64::from(ring.sample_rate()), now_ms)
                    {
                        Ok(block) => {
                            if let Some(t) = mix_t0 {
                                self.profiler.record_audio_mix(t.elapsed().as_nanos() as u64);
                            }
                            ring.push_block(&block);
                            mixed += 1;
                        }
                        Err(e) => {
                            eprintln!("[audio] mix_audio warning: {e}");
                            break;
                        }
                    }
                }
            }
        }

        // 3. Advance wait deadlines & collect completed waits.
        let now_ms = self.monotonic_ms_locked();
        let _ = core.kernel.advance_time(now_ms);
        let ready = core.kernel.take_ready_waits();
        if !ready.is_empty() {
            let mut st = self.turn_lock.lock().unwrap();
            for rw in ready {
                st.completed_waits.insert(rw.token, rw.value);
            }
            self.turn_cv.notify_all();
        }

        // 4. Spawn any newly runnable guest worker threads (`CreateThread` / `ResumeThread`).
        let runnable = core.kernel.take_runnable_threads();
        if !runnable.is_empty() {
            for desc in runnable {
                self.spawn_guest_thread(desc);
            }
        }

        // Keep selected thread consistent.
        let _ = core.kernel.set_thread(current_tid);
        if let Some(t) = svc_t0 {
            self.profiler.record_service_host(t.elapsed().as_nanos() as u64);
        }
        Ok(())
    }

    fn spawn_guest_thread(self: &Arc<Self>, desc: ExecutionDescriptor) {
        {
            let mut st = self.turn_lock.lock().unwrap();
            st.active_worker_count += 1;
        }
        let tid = desc.id;
        if self.profiler.is_enabled() {
            println!(
                "[trace] t={:.2}s spawn_guest_thread tid={tid} entry={:#010x} teb={:#010x} stack={:#010x}",
                self.start_instant.elapsed().as_secs_f64(),
                desc.entry,
                desc.teb,
                desc.stack_base
            );
        }
        let host = Arc::clone(self);
        let name = format!("sims-guest-t{tid}");
        let builder = thread::Builder::new().name(name).stack_size(8 * 1024 * 1024);
        if let Err(e) = builder.spawn(move || {
            let res = run_worker_thread(&host, desc.clone());
            // Finish thread lifecycle under cooperative turn.
            let exit_code = match &res {
                Ok(code) => *code,
                Err(err) => {
                    if !host.is_aborted() {
                        eprintln!("[thread {tid}] error: {err:?}");
                        host.request_abort(format!("guest thread {tid} failed: {err}"));
                    }
                    0xc000_0005
                }
            };
            if host.is_parallel_active() {
                if tid >= 3 && exit_code == 0 {
                    // Never block on `turn_cv` while holding `core_lock` (avoids lock-order
                    // inversion against `shutdown_and_flush` or cooperative callers).
                    let claimed_turn_under_core = {
                        let core_guard = host.core_lock.lock().unwrap();
                        if host.parallel_active.load(Ordering::Acquire) {
                            let claimed = {
                                let mut st = host.turn_lock.lock().unwrap();
                                host.loader_finished.store(true, Ordering::Release);
                                host.parallel_active.store(false, Ordering::Release);
                                let ok = if st.active_thread.is_none() && !host.is_aborted() {
                                    st.active_thread = Some(tid);
                                    true
                                } else {
                                    false
                                };
                                host.turn_cv.notify_all();
                                ok
                            };
                            if claimed {
                                println!(
                                    "[parallel-boot] t={:.2}s loader tid={tid} finished; initiating handoff to cooperative TurnScheduler",
                                    host.start_instant.elapsed().as_secs_f64()
                                );
                                if host.profiler.is_enabled() {
                                    println!(
                                        "[trace] t={:.2}s finish_thread tid={tid} exit_code={exit_code:#x}",
                                        host.start_instant.elapsed().as_secs_f64()
                                    );
                                }
                                unsafe {
                                    let core = host.core_mut();
                                    let _ = core.kernel.finish_thread(tid, exit_code);
                                    let _ = host.service_host_locked(tid);
                                }
                                drop(core_guard);
                                host.release_turn(tid, false);
                                true
                            } else {
                                drop(core_guard);
                                false
                            }
                        } else {
                            drop(core_guard);
                            false
                        }
                    };
                    if !claimed_turn_under_core && host.acquire_turn(tid).is_ok() {
                        unsafe {
                            let core = host.core_mut();
                            let _ = core.kernel.finish_thread(tid, exit_code);
                            let _ = host.service_host_locked(tid);
                        }
                        host.release_turn(tid, false);
                    }
                } else {
                    let core_guard = host.core_lock.lock().unwrap();
                    if host.parallel_active.load(Ordering::Acquire) {
                        if host.profiler.is_enabled() {
                            println!(
                                "[trace] t={:.2}s finish_thread tid={tid} exit_code={exit_code:#x}",
                                host.start_instant.elapsed().as_secs_f64()
                            );
                        }
                        unsafe {
                            let core = host.core_mut();
                            let _ = core.kernel.finish_thread(tid, exit_code);
                            let _ = host.service_host_locked(tid);
                        }
                        drop(core_guard);
                    } else {
                        drop(core_guard);
                        if host.acquire_turn(tid).is_ok() {
                            unsafe {
                                let core = host.core_mut();
                                let _ = core.kernel.finish_thread(tid, exit_code);
                                let _ = host.service_host_locked(tid);
                            }
                            host.release_turn(tid, false);
                        }
                    }
                }
            } else if host.acquire_turn(tid).is_ok() {
                if tid >= 3 && exit_code == 0 {
                    host.loader_finished.store(true, Ordering::Release);
                }
                if host.profiler.is_enabled() {
                    println!(
                        "[trace] t={:.2}s finish_thread tid={tid} exit_code={exit_code:#x}",
                        host.start_instant.elapsed().as_secs_f64()
                    );
                }
                unsafe {
                    let core = host.core_mut();
                    let _ = core.kernel.finish_thread(tid, exit_code);
                    let _ = host.service_host_locked(tid);
                }
                host.release_turn(tid, false);
            }
            let mut st = host.turn_lock.lock().unwrap();
            st.active_worker_count = st.active_worker_count.saturating_sub(1);
            host.turn_cv.notify_all();
        }) {
            eprintln!("[threads] failed to spawn OS thread for guest tid={tid}: {e}");
            let mut st = self.turn_lock.lock().unwrap();
            st.active_worker_count = st.active_worker_count.saturating_sub(1);
        }
    }

    /// Called by `op = 47` (`GraphicSystem::UpdateScreen` `0x5c8eb0`) after all dirty-rect
    /// blits finish so `primary_fb` and `world_fb` (from `op = 46`) are published atomically.
    /// Safety: Caller is a guest thread currently holding `TurnScheduler`'s exclusive turn.
    pub(crate) fn on_atomic_frame_publish(&self, tid: u32) {
        // During cold-boot loading (and until parallel handoff completes), let the `ddraw.dll`
        // path handle frame publish + loader pacing safely.
        if !self.loader_finished.load(Ordering::Acquire)
            || self.parallel_active.load(Ordering::Acquire)
            || !self.parallel_cs_restored.load(Ordering::Acquire)
        {
            return;
        }
        let now_ms = self.start_instant.elapsed().as_millis().max(1) as u64;
        self.last_atomic_publish_ms.store(now_ms, Ordering::Release);

        let min_publish = if self.fps_cap_interval.is_some() {
            Duration::from_millis(8)
        } else {
            Duration::from_millis(10)
        };
        if !self.mailbox.should_accept_frame_with_min(min_publish) {
            return;
        }

        unsafe {
            let core = self.core_mut();
            let Some(frame) = core.kernel.take_packed_frame() else {
                return;
            };
            let dd_t0 = self.profiler.is_enabled().then(Instant::now);
            let live_cam = (|| -> Option<(i32, i32)> {
                let mut buf = [0u8; 8];
                core.process.read(crate::kernels::GLOBAL_CAM_X, &mut buf).ok()?;
                let cx = i32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
                let cy = i32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
                Some((cx, cy))
            })();
            let cam_meta = self.smooth_pan.on_guest_frame_published(live_cam);
            self.mailbox.publish_with_world(frame, cam_meta, &self.smooth_pan);
            self.post_loader_frames.fetch_add(1, Ordering::Release);
            if let Some(t) = dd_t0 {
                self.profiler.record_ddraw_frame(t.elapsed().as_nanos() as u64);
            }
            if tid == 1 && self.fps_cap_interval.is_some() {
                core.frame_published_since_pace = true;
            }
        }
    }

    #[inline]
    fn is_atomic_publish_active(&self) -> bool {
        let last = self.last_atomic_publish_ms.load(Ordering::Acquire);
        if last == 0 {
            return false;
        }
        let now = self.start_instant.elapsed().as_millis() as u64;
        now.saturating_sub(last) < 500
    }

    /// Wait briefly for worker threads to unwind and compact/flush save storage.
    pub fn shutdown_and_flush(&self) {
        self.request_abort("shutdown");
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut st = self.turn_lock.lock().unwrap();
        while (st.active_worker_count > 0 || st.active_thread.is_some())
            && Instant::now() < deadline
        {
            let rem = deadline.saturating_duration_since(Instant::now());
            let (g, _) = self.turn_cv.wait_timeout(st, rem).unwrap();
            st = g;
        }
        st.active_thread = Some(0);
        drop(st);
        let _core_guard = self.core_lock.lock().unwrap();
        unsafe {
            let core = self.core_mut();
            if let Err(e) = core.storage.compact_if_large(&mut core.kernel) {
                eprintln!("[storage] shutdown flush warning: {e}");
            }
        }
        drop(_core_guard);
        self.release_turn(0, false);
    }
}

/// Per-thread Wasmtime `Store` state holding that thread's private register globals & entry points.
pub(crate) struct ThreadStoreData {
    host: Arc<SharedHost>,
    thread_id: u32,
    teb: u32,
    stack_base: u32,
    memory: Option<Memory>,
    regs: Option<[Global; 16]>,
    fpu_control: Option<Global>,
    run_at: Option<TypedFunc<i32, ()>>,
    slice_deadline: Instant,
    last_call_slot: u32,
    synced_committed: usize,
    holds_turn: bool,
    parallel_counted: bool,
    cold_boot_frame_deadline: Option<Instant>,
    cold_boot_published: bool,
}

impl ThreadStoreData {
    #[inline]
    pub(crate) fn memory(&self) -> Memory {
        self.memory.expect("thread memory initialized")
    }

    #[inline]
    pub(crate) fn regs(&self) -> [Global; 16] {
        self.regs.expect("thread registers initialized")
    }

    #[inline]
    pub(crate) fn smooth_pan(&self) -> Arc<SmoothPanState> {
        Arc::clone(&self.host.smooth_pan)
    }

    #[inline]
    pub(crate) fn publish_atomic_frame(&self) {
        self.host.on_atomic_frame_publish(self.thread_id);
    }
}

/// Backend-agnostic guest thread execution context shared by Wasmtime and `wasm2c`.
trait GuestThreadCtx {
    fn host(&self) -> Arc<SharedHost>;
    fn thread_id(&self) -> u32;
    fn teb(&self) -> u32;
    fn stack_base(&self) -> u32;
    fn slice_deadline(&self) -> Instant;
    fn set_slice_deadline(&mut self, deadline: Instant);
    fn last_call_slot(&self) -> u32;
    fn set_last_call_slot(&mut self, slot: u32);
    fn synced_committed(&self) -> usize;
    fn holds_turn(&self) -> bool;
    fn set_holds_turn(&mut self, held: bool);
    fn parallel_counted(&self) -> bool;
    fn set_parallel_counted(&mut self, counted: bool);
    fn cold_boot_frame_deadline(&self) -> Option<Instant>;
    fn set_cold_boot_frame_deadline(&mut self, dl: Option<Instant>);
    fn cold_boot_published(&self) -> bool;
    fn set_cold_boot_published(&mut self, published: bool);
    fn get_reg(&mut self, idx: usize) -> i32;
    fn set_reg(&mut self, idx: usize, val: i32);
    fn get_fpu_control(&mut self) -> Option<i32>;
    fn set_fpu_control(&mut self, val: i32);
    fn sync_memory(&mut self) -> ExecResult<()>;
    fn run_at(&mut self, func_va: u32) -> ExecResult<()>;

    fn snapshot_regs_i32(&mut self) -> [i32; 16] {
        let mut out = [0i32; 16];
        for (i, slot) in out.iter_mut().enumerate() {
            *slot = self.get_reg(i);
        }
        out
    }

    fn snapshot_regs_u32(&mut self) -> [u32; 16] {
        let mut out = [0u32; 16];
        for (i, slot) in out.iter_mut().enumerate() {
            *slot = self.get_reg(i) as u32;
        }
        out
    }
}

impl GuestThreadCtx for Caller<'_, ThreadStoreData> {
    #[inline]
    fn host(&self) -> Arc<SharedHost> {
        Arc::clone(&self.data().host)
    }
    #[inline]
    fn thread_id(&self) -> u32 {
        self.data().thread_id
    }
    #[inline]
    fn teb(&self) -> u32 {
        self.data().teb
    }
    #[inline]
    fn stack_base(&self) -> u32 {
        self.data().stack_base
    }
    #[inline]
    fn slice_deadline(&self) -> Instant {
        self.data().slice_deadline
    }
    #[inline]
    fn set_slice_deadline(&mut self, deadline: Instant) {
        self.data_mut().slice_deadline = deadline;
    }
    #[inline]
    fn last_call_slot(&self) -> u32 {
        self.data().last_call_slot
    }
    #[inline]
    fn set_last_call_slot(&mut self, slot: u32) {
        self.data_mut().last_call_slot = slot;
    }
    #[inline]
    fn synced_committed(&self) -> usize {
        self.data().synced_committed
    }
    #[inline]
    fn holds_turn(&self) -> bool {
        self.data().holds_turn
    }
    #[inline]
    fn set_holds_turn(&mut self, held: bool) {
        self.data_mut().holds_turn = held;
    }
    #[inline]
    fn parallel_counted(&self) -> bool {
        self.data().parallel_counted
    }
    #[inline]
    fn set_parallel_counted(&mut self, counted: bool) {
        self.data_mut().parallel_counted = counted;
    }
    #[inline]
    fn cold_boot_frame_deadline(&self) -> Option<Instant> {
        self.data().cold_boot_frame_deadline
    }
    #[inline]
    fn set_cold_boot_frame_deadline(&mut self, dl: Option<Instant>) {
        self.data_mut().cold_boot_frame_deadline = dl;
    }
    #[inline]
    fn cold_boot_published(&self) -> bool {
        self.data().cold_boot_published
    }
    #[inline]
    fn set_cold_boot_published(&mut self, published: bool) {
        self.data_mut().cold_boot_published = published;
    }
    #[inline]
    fn get_reg(&mut self, idx: usize) -> i32 {
        let g = self.data().regs()[idx];
        match g.get(self.as_context_mut()) {
            Val::I32(v) => v,
            _ => 0,
        }
    }
    #[inline]
    fn set_reg(&mut self, idx: usize, val: i32) {
        let g = self.data().regs()[idx];
        let _ = g.set(self.as_context_mut(), Val::I32(val));
    }
    #[inline]
    fn get_fpu_control(&mut self) -> Option<i32> {
        let g = self.data().fpu_control?;
        match g.get(self.as_context_mut()) {
            Val::I32(v) => Some(v),
            _ => None,
        }
    }
    #[inline]
    fn set_fpu_control(&mut self, val: i32) {
        if let Some(g) = self.data().fpu_control {
            let _ = g.set(self.as_context_mut(), Val::I32(val));
        }
    }
    fn sync_memory(&mut self) -> ExecResult<()> {
        let host = Arc::clone(&self.data().host);
        let mem = self.data().memory();
        host.shared_mem
            .sync_store_memory(self.as_context_mut(), &mem)
            .map_err(|e| ExecError::Other(e.to_string()))?;
        self.data_mut().synced_committed = host.shared_mem.committed_bytes();
        Ok(())
    }
    fn run_at(&mut self, func_va: u32) -> ExecResult<()> {
        let run_at = self
            .data()
            .run_at
            .clone()
            .expect("runAt initialized before guest execution");
        run_at
            .call(self.as_context_mut(), func_va as i32)
            .map_err(ExecError::from_wasmtime)
    }
}

struct StoreThreadCtx<'a> {
    store: &'a mut Store<ThreadStoreData>,
    run_at: TypedFunc<i32, ()>,
}

impl GuestThreadCtx for StoreThreadCtx<'_> {
    #[inline]
    fn host(&self) -> Arc<SharedHost> {
        Arc::clone(&self.store.data().host)
    }
    #[inline]
    fn thread_id(&self) -> u32 {
        self.store.data().thread_id
    }
    #[inline]
    fn teb(&self) -> u32 {
        self.store.data().teb
    }
    #[inline]
    fn stack_base(&self) -> u32 {
        self.store.data().stack_base
    }
    #[inline]
    fn slice_deadline(&self) -> Instant {
        self.store.data().slice_deadline
    }
    #[inline]
    fn set_slice_deadline(&mut self, deadline: Instant) {
        self.store.data_mut().slice_deadline = deadline;
    }
    #[inline]
    fn last_call_slot(&self) -> u32 {
        self.store.data().last_call_slot
    }
    #[inline]
    fn set_last_call_slot(&mut self, slot: u32) {
        self.store.data_mut().last_call_slot = slot;
    }
    #[inline]
    fn synced_committed(&self) -> usize {
        self.store.data().synced_committed
    }
    #[inline]
    fn holds_turn(&self) -> bool {
        self.store.data().holds_turn
    }
    #[inline]
    fn set_holds_turn(&mut self, held: bool) {
        self.store.data_mut().holds_turn = held;
    }
    #[inline]
    fn parallel_counted(&self) -> bool {
        self.store.data().parallel_counted
    }
    #[inline]
    fn set_parallel_counted(&mut self, counted: bool) {
        self.store.data_mut().parallel_counted = counted;
    }
    #[inline]
    fn cold_boot_frame_deadline(&self) -> Option<Instant> {
        self.store.data().cold_boot_frame_deadline
    }
    #[inline]
    fn set_cold_boot_frame_deadline(&mut self, dl: Option<Instant>) {
        self.store.data_mut().cold_boot_frame_deadline = dl;
    }
    #[inline]
    fn cold_boot_published(&self) -> bool {
        self.store.data().cold_boot_published
    }
    #[inline]
    fn set_cold_boot_published(&mut self, published: bool) {
        self.store.data_mut().cold_boot_published = published;
    }
    #[inline]
    fn get_reg(&mut self, idx: usize) -> i32 {
        let g = self.store.data().regs()[idx];
        match g.get(self.store.as_context_mut()) {
            Val::I32(v) => v,
            _ => 0,
        }
    }
    #[inline]
    fn set_reg(&mut self, idx: usize, val: i32) {
        let g = self.store.data().regs()[idx];
        let _ = g.set(self.store.as_context_mut(), Val::I32(val));
    }
    #[inline]
    fn get_fpu_control(&mut self) -> Option<i32> {
        let g = self.store.data().fpu_control?;
        match g.get(self.store.as_context_mut()) {
            Val::I32(v) => Some(v),
            _ => None,
        }
    }
    #[inline]
    fn set_fpu_control(&mut self, val: i32) {
        if let Some(g) = self.store.data().fpu_control {
            let _ = g.set(self.store.as_context_mut(), Val::I32(val));
        }
    }
    fn sync_memory(&mut self) -> ExecResult<()> {
        let host = Arc::clone(&self.store.data().host);
        let mem = self.store.data().memory();
        host.shared_mem
            .sync_store_memory(self.store.as_context_mut(), &mem)
            .map_err(|e| ExecError::Other(e.to_string()))?;
        self.store.data_mut().synced_committed = host.shared_mem.committed_bytes();
        Ok(())
    }
    fn run_at(&mut self, func_va: u32) -> ExecResult<()> {
        self.run_at
            .call(&mut *self.store, func_va as i32)
            .map_err(ExecError::from_wasmtime)
    }
}

/// Per-thread state for a `wasm2c` guest thread, kept at a stable heap address (`Box`)
/// and accessed via `Cell` / short-lived raw field borrows so re-entrant C callbacks
/// (`WndProc`, `Enum*`, SEH) never create overlapping `&mut` aliases.
struct Wasm2cThreadState {
    host: Arc<SharedHost>,
    lib: Arc<Wasm2cGuestLib>,
    handle: Cell<*mut SimsGuestThread>,
    ctx: Cell<*mut SimsGuestCtx>,
    thread_id: u32,
    teb: u32,
    stack_base: u32,
    slice_deadline: Cell<Instant>,
    last_call_slot: Cell<u32>,
    synced_committed: Cell<usize>,
    holds_turn: Cell<bool>,
    parallel_counted: Cell<bool>,
    cold_boot_frame_deadline: Cell<Option<Instant>>,
    cold_boot_published: Cell<bool>,
    pending_error: UnsafeCell<Option<ExecError>>,
}

struct Wasm2cThreadRef {
    state: *mut Wasm2cThreadState,
}

impl Wasm2cThreadRef {
    #[inline]
    fn state(&self) -> &Wasm2cThreadState {
        unsafe { &*self.state }
    }

    fn take_pending_error(&self) -> Option<ExecError> {
        unsafe { (*self.state().pending_error.get()).take() }
    }

    fn set_pending_error(&self, err: ExecError) {
        unsafe {
            *self.state().pending_error.get() = Some(err);
        }
    }

    fn run(&mut self, entry_va: u32) -> ExecResult<()> {
        let st = self.state();
        let lib = Arc::clone(&st.lib);
        let handle = st.handle.get();
        let rc = unsafe { lib.run(handle, entry_va) };
        self.decode_exec_rc(&lib, rc)
    }

    fn decode_exec_rc(&self, lib: &Wasm2cGuestLib, rc: i32) -> ExecResult<()> {
        if rc == SIMS_EXEC_OK {
            return Ok(());
        }
        if rc == SIMS_EXEC_HOST_ERROR {
            if let Some(err) = self.take_pending_error() {
                return Err(err);
            }
            return Err(ExecError::Other("wasm2c host callback aborted without error".into()));
        }
        Err(ExecError::Other(format!(
            "wasm2c trap ({rc}): {}",
            lib.trap_str(rc)
        )))
    }
}

impl GuestThreadCtx for Wasm2cThreadRef {
    #[inline]
    fn host(&self) -> Arc<SharedHost> {
        Arc::clone(&self.state().host)
    }
    #[inline]
    fn thread_id(&self) -> u32 {
        self.state().thread_id
    }
    #[inline]
    fn teb(&self) -> u32 {
        self.state().teb
    }
    #[inline]
    fn stack_base(&self) -> u32 {
        self.state().stack_base
    }
    #[inline]
    fn slice_deadline(&self) -> Instant {
        self.state().slice_deadline.get()
    }
    #[inline]
    fn set_slice_deadline(&mut self, deadline: Instant) {
        self.state().slice_deadline.set(deadline);
    }
    #[inline]
    fn last_call_slot(&self) -> u32 {
        self.state().last_call_slot.get()
    }
    #[inline]
    fn set_last_call_slot(&mut self, slot: u32) {
        self.state().last_call_slot.set(slot);
    }
    #[inline]
    fn synced_committed(&self) -> usize {
        self.state().synced_committed.get()
    }
    #[inline]
    fn holds_turn(&self) -> bool {
        self.state().holds_turn.get()
    }
    #[inline]
    fn set_holds_turn(&mut self, held: bool) {
        self.state().holds_turn.set(held);
    }
    #[inline]
    fn parallel_counted(&self) -> bool {
        self.state().parallel_counted.get()
    }
    #[inline]
    fn set_parallel_counted(&mut self, counted: bool) {
        self.state().parallel_counted.set(counted);
    }
    #[inline]
    fn cold_boot_frame_deadline(&self) -> Option<Instant> {
        self.state().cold_boot_frame_deadline.get()
    }
    #[inline]
    fn set_cold_boot_frame_deadline(&mut self, dl: Option<Instant>) {
        self.state().cold_boot_frame_deadline.set(dl);
    }
    #[inline]
    fn cold_boot_published(&self) -> bool {
        self.state().cold_boot_published.get()
    }
    #[inline]
    fn set_cold_boot_published(&mut self, published: bool) {
        self.state().cold_boot_published.set(published);
    }
    #[inline]
    fn get_reg(&mut self, idx: usize) -> i32 {
        unsafe { *(*self.state().ctx.get()).regs[idx] as i32 }
    }
    #[inline]
    fn set_reg(&mut self, idx: usize, val: i32) {
        unsafe {
            *(*self.state().ctx.get()).regs[idx] = val as u32;
        }
    }
    #[inline]
    fn get_fpu_control(&mut self) -> Option<i32> {
        unsafe {
            let p = (*self.state().ctx.get()).fpu_control;
            if p.is_null() {
                None
            } else {
                Some(*p as i32)
            }
        }
    }
    #[inline]
    fn set_fpu_control(&mut self, val: i32) {
        unsafe {
            let p = (*self.state().ctx.get()).fpu_control;
            if !p.is_null() {
                *p = val as u32;
            }
        }
    }
    fn sync_memory(&mut self) -> ExecResult<()> {
        let st = self.state();
        let committed = st.host.shared_mem.committed_bytes();
        unsafe {
            st.lib.sync_memory(st.handle.get(), committed);
        }
        st.synced_committed.set(committed);
        Ok(())
    }
    fn run_at(&mut self, func_va: u32) -> ExecResult<()> {
        let st = self.state();
        let lib = Arc::clone(&st.lib);
        let handle = st.handle.get();
        let rc = unsafe { lib.run_at(handle, func_va) };
        self.decode_exec_rc(&lib, rc)
    }
}

struct Wasm2cThreadOwned {
    state: Box<Wasm2cThreadState>,
}

impl Wasm2cThreadOwned {
    fn as_ref(&mut self) -> Wasm2cThreadRef {
        Wasm2cThreadRef {
            state: &mut *self.state as *mut Wasm2cThreadState,
        }
    }
}

impl Drop for Wasm2cThreadOwned {
    fn drop(&mut self) {
        let handle = self.state.handle.get();
        if !handle.is_null() {
            unsafe {
                self.state.lib.destroy_thread(handle);
            }
            self.state.handle.set(std::ptr::null_mut());
            self.state.ctx.set(std::ptr::null_mut());
        }
    }
}

unsafe extern "C" fn w2c_dispatch_cb(user_data: *mut c_void, slot: u32) -> i32 {
    let mut tref = Wasm2cThreadRef {
        state: user_data as *mut Wasm2cThreadState,
    };
    match handle_dispatch(&mut tref, slot) {
        Ok(()) => 0,
        Err(err) => {
            tref.set_pending_error(err);
            -1
        }
    }
}

unsafe extern "C" fn w2c_block_trace_cb(user_data: *mut c_void, guest_va: u32) -> i32 {
    let mut tref = Wasm2cThreadRef {
        state: user_data as *mut Wasm2cThreadState,
    };
    match handle_checkpoint(&mut tref, guest_va) {
        Ok(()) => 0,
        Err(err) => {
            tref.set_pending_error(err);
            -1
        }
    }
}

unsafe extern "C" fn w2c_native_kernel_cb(
    user_data: *mut c_void,
    op: u32,
    a0: u32,
    a1: u32,
    a2: u32,
) -> u32 {
    let st = &*(user_data as *const Wasm2cThreadState);
    let committed = st.host.shared_mem.committed_bytes();
    let mut kh = Wasm2cKernelHost::new_with_host(st.ctx.get(), committed, &st.host, st.thread_id);
    crate::kernels::handle_native_kernel(&mut kh, op as i32, a0 as i32, a1 as i32, a2 as i32) as u32
}

unsafe extern "C" fn w2c_grow_memory_cb(user_data: *mut c_void, new_bytes: u64) -> i32 {
    let st = &*(user_data as *const Wasm2cThreadState);
    match st.host.shared_mem.ensure_bytes(new_bytes) {
        Ok(()) => {
            st.synced_committed.set(st.host.shared_mem.committed_bytes());
            0
        }
        Err(_) => -1,
    }
}

enum ThreadExecution {
    Wasmtime {
        store: Store<ThreadStoreData>,
        run: TypedFunc<i32, ()>,
        run_at: TypedFunc<i32, ()>,
    },
    Wasm2c(Wasm2cThreadOwned),
}

impl ThreadExecution {
    fn holds_turn(&self) -> bool {
        match self {
            Self::Wasmtime { store, .. } => store.data().holds_turn,
            Self::Wasm2c(owned) => owned.state.holds_turn.get(),
        }
    }

    fn set_holds_turn(&mut self, held: bool) {
        match self {
            Self::Wasmtime { store, .. } => store.data_mut().holds_turn = held,
            Self::Wasm2c(owned) => owned.state.holds_turn.set(held),
        }
    }

    fn parallel_counted(&self) -> bool {
        match self {
            Self::Wasmtime { store, .. } => store.data().parallel_counted,
            Self::Wasm2c(owned) => owned.state.parallel_counted.get(),
        }
    }

    fn set_parallel_counted(&mut self, counted: bool) {
        match self {
            Self::Wasmtime { store, .. } => store.data_mut().parallel_counted = counted,
            Self::Wasm2c(owned) => owned.state.parallel_counted.set(counted),
        }
    }

    fn sync_memory(&mut self) -> ExecResult<()> {
        match self {
            Self::Wasmtime { store, run_at, .. } => {
                let mut ctx = StoreThreadCtx {
                    store,
                    run_at: run_at.clone(),
                };
                ctx.sync_memory()
            }
            Self::Wasm2c(owned) => owned.as_ref().sync_memory(),
        }
    }

    fn call_guest(&mut self, address: u32, args: &[u32]) -> ExecResult<u32> {
        match self {
            Self::Wasmtime { store, run_at, .. } => {
                let mut ctx = StoreThreadCtx {
                    store,
                    run_at: run_at.clone(),
                };
                call_guest_inner(&mut ctx, address, args)
            }
            Self::Wasm2c(owned) => {
                let mut ctx = owned.as_ref();
                call_guest_inner(&mut ctx, address, args)
            }
        }
    }

    fn run_entry(&mut self, entry: u32) -> ExecResult<()> {
        match self {
            Self::Wasmtime { store, run, .. } => run
                .call(store, entry as i32)
                .map_err(ExecError::from_wasmtime),
            Self::Wasm2c(owned) => owned.as_ref().run(entry),
        }
    }

    fn restore_thread_regs(&mut self, snap: &ThreadSnapshot) {
        match self {
            Self::Wasmtime { store, run_at, .. } => {
                let mut ctx = StoreThreadCtx {
                    store,
                    run_at: run_at.clone(),
                };
                restore_thread_regs_ctx(&mut ctx, snap);
            }
            Self::Wasm2c(owned) => {
                let mut ctx = owned.as_ref();
                restore_thread_regs_ctx(&mut ctx, snap);
            }
        }
    }

    fn finish_pending_wait(&mut self, wait_val: u32, resume_va: u32, new_esp: u32) {
        match self {
            Self::Wasmtime { store, run_at, .. } => {
                let mut ctx = StoreThreadCtx {
                    store,
                    run_at: run_at.clone(),
                };
                ctx.set_reg(0, wait_val as i32);
                ctx.set_reg(14, resume_va as i32);
                ctx.set_reg(4, new_esp as i32);
            }
            Self::Wasm2c(owned) => {
                let mut ctx = owned.as_ref();
                ctx.set_reg(0, wait_val as i32);
                ctx.set_reg(14, resume_va as i32);
                ctx.set_reg(4, new_esp as i32);
            }
        }
    }

    fn run_resumed_loop(&mut self, resume_map: &ResumeMap, initial_va: u32) -> ExecResult<()> {
        match self {
            Self::Wasmtime { store, run_at, .. } => {
                let mut ctx = StoreThreadCtx {
                    store,
                    run_at: run_at.clone(),
                };
                run_resumed_loop_ctx(resume_map, &mut ctx, initial_va)
            }
            Self::Wasm2c(owned) => {
                let mut ctx = owned.as_ref();
                run_resumed_loop_ctx(resume_map, &mut ctx, initial_va)
            }
        }
    }

    fn diagnostic_state(&mut self) -> (u32, u32, u32, u32) {
        match self {
            Self::Wasmtime { store, run_at, .. } => {
                let mut ctx = StoreThreadCtx {
                    store,
                    run_at: run_at.clone(),
                };
                (
                    ctx.get_reg(11) as u32,
                    ctx.get_reg(12) as u32,
                    ctx.get_reg(4) as u32,
                    ctx.last_call_slot(),
                )
            }
            Self::Wasm2c(owned) => {
                let mut ctx = owned.as_ref();
                (
                    ctx.get_reg(11) as u32,
                    ctx.get_reg(12) as u32,
                    ctx.get_reg(4) as u32,
                    ctx.last_call_slot(),
                )
            }
        }
    }
}

fn create_thread_execution(
    host: &Arc<SharedHost>,
    thread_id: u32,
    teb: u32,
    stack_base: u32,
) -> Result<ThreadExecution> {
    let mut init_values = [0i32; 16];
    for (i, &name) in REGISTER_NAMES.iter().enumerate() {
        init_values[i] = match name {
            "esp" => stack_base.wrapping_sub(16) as i32,
            "fp_top" => 7,
            "teb_base" => teb as i32,
            _ => 0,
        };
    }

    match &host.backend {
        GuestBackend::Wasm2c(lib) => {
            let committed = host.shared_mem.committed_bytes();
            let mut state = Box::new(Wasm2cThreadState {
                host: Arc::clone(host),
                lib: Arc::clone(lib),
                handle: Cell::new(std::ptr::null_mut()),
                ctx: Cell::new(std::ptr::null_mut()),
                thread_id,
                teb,
                stack_base,
                slice_deadline: Cell::new(Instant::now() + Duration::from_millis(SLICE_MS)),
                last_call_slot: Cell::new(0),
                synced_committed: Cell::new(committed),
                holds_turn: Cell::new(true),
                parallel_counted: Cell::new(false),
                cold_boot_frame_deadline: Cell::new(None),
                cold_boot_published: Cell::new(false),
                pending_error: UnsafeCell::new(None),
            });
            let callbacks = SimsHostCallbacks {
                dispatch: w2c_dispatch_cb,
                block_trace: w2c_block_trace_cb,
                native_kernel: w2c_native_kernel_cb,
                grow_memory: w2c_grow_memory_cb,
            };
            let user_data = (&mut *state as *mut Wasm2cThreadState) as *mut c_void;
            let (handle, ctx) = unsafe {
                lib.create_thread(
                    &host.shared_mem,
                    &host.metadata,
                    &host.imports,
                    &init_values,
                    thread_id,
                    user_data,
                    &callbacks,
                )?
            };
            state.handle.set(handle);
            state.ctx.set(ctx);
            Ok(ThreadExecution::Wasm2c(Wasm2cThreadOwned { state }))
        }
        GuestBackend::Wasmtime { engine, module } => {
            let mut store = Store::new(
                engine,
                ThreadStoreData {
                    host: Arc::clone(host),
                    thread_id,
                    teb,
                    stack_base,
                    memory: None,
                    regs: None,
                    fpu_control: None,
                    run_at: None,
                    slice_deadline: Instant::now() + Duration::from_millis(SLICE_MS),
                    last_call_slot: 0,
                    synced_committed: 0,
                    holds_turn: true,
                    parallel_counted: false,
                    cold_boot_frame_deadline: None,
                    cold_boot_published: false,
                },
            );

            let mem_ty = MemoryType::new(INITIAL_PAGES, Some(MAX_PAGES))
                .map_err(|e| anyhow::anyhow!("MemoryType::new: {e:?}"))?;
            let memory = Memory::new(&mut store, mem_ty)
                .map_err(|e| anyhow::anyhow!("Memory::new: {e:?}"))?;
            host.shared_mem
                .sync_store_memory(store.as_context_mut(), &memory)?;

            let table_len = host.metadata.tramp_base + TRAMPOLINE_CAPACITY;
            let table_ty = TableType::new(RefType::FUNCREF, table_len, None)
                .map_err(|e| anyhow::anyhow!("TableType::new: {e:?}"))?;
            let table = Table::new(&mut store, table_ty, Ref::Func(None))
                .map_err(|e| anyhow::anyhow!("Table::new({table_len}): {e:?}"))?;

            let mut regs_vec = Vec::with_capacity(16);
            for (i, &name) in REGISTER_NAMES.iter().enumerate() {
                let g = Global::new(
                    &mut store,
                    GlobalType::new(ValType::I32, Mutability::Var),
                    Val::I32(init_values[i]),
                )
                .map_err(|e| anyhow::anyhow!("Global::new({name}): {e:?}"))?;
                regs_vec.push(g);
            }
            let regs: [Global; 16] = regs_vec.try_into().unwrap();

            {
                let data = store.data_mut();
                data.memory = Some(memory);
                data.regs = Some(regs);
            }

            let mut linker = Linker::<ThreadStoreData>::new(engine);
            linker
                .define(&store, "env", "memory", memory)
                .map_err(|e| anyhow::anyhow!("define memory: {e:?}"))?;
            linker
                .define(&store, "env", "table", table)
                .map_err(|e| anyhow::anyhow!("define table: {e:?}"))?;
            for (i, &name) in REGISTER_NAMES.iter().enumerate() {
                linker
                    .define(&store, "env", name, regs[i])
                    .map_err(|e| anyhow::anyhow!("define global {name}: {e:?}"))?;
            }

            let dispatch_fn = Func::wrap(
                &mut store,
                |mut caller: Caller<'_, ThreadStoreData>, slot: i32| -> wasmtime::Result<()> {
                    handle_dispatch(&mut caller, slot as u32).map_err(ExecError::into_wasmtime)
                },
            );
            let block_trace_fn = Func::wrap(
                &mut store,
                |mut caller: Caller<'_, ThreadStoreData>, guest_va: i32| -> wasmtime::Result<()> {
                    handle_checkpoint(&mut caller, guest_va as u32)
                        .map_err(ExecError::into_wasmtime)
                },
            );
            let native_kernel_fn = Func::wrap(
                &mut store,
                |mut caller: Caller<'_, ThreadStoreData>,
                 op: i32,
                 a0: i32,
                 a1: i32,
                 a2: i32|
                 -> i32 {
                    let committed = caller.data().host.shared_mem.committed_bytes();
                    if caller.data().synced_committed != committed {
                        let _ = caller.sync_memory();
                    }
                    crate::kernels::handle_native_kernel(&mut caller, op, a0, a1, a2)
                },
            );
            linker
                .define(&store, "env", "dispatch", dispatch_fn)
                .map_err(|e| anyhow::anyhow!("define dispatch: {e:?}"))?;
            linker
                .define(&store, "env", "blockTrace", block_trace_fn)
                .map_err(|e| anyhow::anyhow!("define blockTrace: {e:?}"))?;
            linker
                .define(&store, "env", "nativeKernel", native_kernel_fn)
                .map_err(|e| anyhow::anyhow!("define nativeKernel: {e:?}"))?;

            let instance: Instance = linker
                .instantiate(&mut store, module)
                .map_err(|e| anyhow::anyhow!("instantiate guest module: {e:?}"))?;

            // Phase C2.1: prefer module-defined exported register globals (1-load inline VMContext),
            // falling back seamlessly to imported `env.*` globals for legacy/upstream `.cwasm`.
            let resolved_regs =
                resolve_register_globals(store.as_context_mut(), &instance, regs, init_values)?;

            attach_imports(store.as_context_mut(), &table, &host.imports)?;

            let run = instance
                .get_typed_func::<i32, ()>(&mut store, "run")
                .map_err(|e| anyhow::anyhow!("missing export `run`: {e:?}"))?;
            let run_at = instance
                .get_typed_func::<i32, ()>(&mut store, "runAt")
                .map_err(|e| anyhow::anyhow!("missing export `runAt`: {e:?}"))?;
            let fpu_control = instance.get_global(&mut store, "fpuControl");

            {
                let data = store.data_mut();
                data.regs = Some(resolved_regs);
                data.fpu_control = fpu_control;
                data.run_at = Some(run_at.clone());
                data.synced_committed = host.shared_mem.committed_bytes();
            }

            Ok(ThreadExecution::Wasmtime { store, run, run_at })
        }
    }
}

/// Execute main guest thread (thread 1): initialize DLLs (`gimex.dll`, `ijl10.dll`)
/// and invoke `Sims.exe` entry point (`run(metadata.entry)`).
pub fn run_main_thread(host: &Arc<SharedHost>, images: &[ModuleMetadata]) -> Result<()> {
    let start_parallel = host.is_parallel_active();
    if !start_parallel {
        host.acquire_turn(1)
            .map_err(|e| anyhow::anyhow!("acquire main turn: {e:?}"))?;
    }

    let mut exec = create_thread_execution(host, 1, MAIN_TEB, MAIN_STACK_BASE)?;
    exec.set_holds_turn(!start_parallel);
    if start_parallel {
        host.parallel_guest_enter();
        exec.set_parallel_counted(true);
    }

    // 1. Initialize loaded DLLs in topological dependency order (`DllMain(base, DLL_PROCESS_ATTACH, 0)`).
    for (name, base, entry) in initialization_order(images) {
        println!("[boot] initializing {name} @ {entry:#010x} (base {base:#010x})...");
        let ok = match exec.call_guest(entry, &[base, 1, 0]) {
            Ok(v) => v,
            Err(e) => {
                if exec.parallel_counted() {
                    exec.set_parallel_counted(false);
                    host.parallel_guest_leave();
                }
                if exec.holds_turn() {
                    host.release_turn(1, false);
                }
                anyhow::bail!("DLL init {name} failed: {e:?}");
            }
        };
        if ok == 0 {
            if exec.parallel_counted() {
                exec.set_parallel_counted(false);
                host.parallel_guest_leave();
            }
            if exec.holds_turn() {
                host.release_turn(1, false);
            }
            anyhow::bail!("DLL initialization returned FALSE for {name}");
        }
    }

    println!(
        "[boot] entering Sims.exe @ {:#010x} ({} functions, {} bindings)...",
        host.metadata.entry,
        host.metadata.func_count,
        host.imports.bindings.len()
    );

    if let Err(e) = exec.sync_memory() {
        if exec.parallel_counted() {
            exec.set_parallel_counted(false);
            host.parallel_guest_leave();
        }
        if exec.holds_turn() {
            host.release_turn(1, false);
        }
        anyhow::bail!("sync main memory: {e:?}");
    }

    let result = exec.run_entry(host.metadata.entry);

    if exec.parallel_counted() {
        exec.set_parallel_counted(false);
        host.parallel_guest_leave();
    }
    if exec.holds_turn() {
        host.release_turn(1, false);
    }

    match result {
        Ok(()) => {
            println!("[guest] main entry returned cleanly.");
            Ok(())
        }
        Err(ExecError::Exit(code)) => {
            println!("[guest] main thread exited cleanly with code {code}");
            Ok(())
        }
        Err(ExecError::Aborted(reason)) => {
            println!("[guest] stopped: {reason}");
            Ok(())
        }
        Err(ExecError::Other(msg)) => {
            let (trap_va, call_target, esp, last_slot) = exec.diagnostic_state();
            let last = last_slot
                .checked_sub(16)
                .and_then(|i| host.imports.bindings.get(i as usize))
                .map(|b| b.label.as_str())
                .unwrap_or("<none>");
            Err(anyhow::anyhow!(
                "guest execution failed: {msg}; last={last}, trap_va={trap_va:#x}, target={call_target:#x}, esp={esp:#x}"
            ))
        }
    }
}

fn run_worker_thread(host: &Arc<SharedHost>, desc: ExecutionDescriptor) -> Result<u32> {
    let start_parallel = host.is_parallel_active();
    if !start_parallel {
        host.acquire_turn(desc.id)
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    }
    let mut exec = create_thread_execution(host, desc.id, desc.teb, desc.stack_base)?;
    exec.set_holds_turn(!start_parallel);
    if start_parallel {
        host.parallel_guest_enter();
        exec.set_parallel_counted(true);
    }
    let res = exec.call_guest(desc.entry, &[desc.parameter]);
    if exec.parallel_counted() {
        exec.set_parallel_counted(false);
        host.parallel_guest_leave();
    }
    if exec.holds_turn() {
        host.release_turn(desc.id, false);
    }
    match res {
        Ok(code) => Ok(code),
        Err(ExecError::Exit(code)) => Ok(code),
        Err(ExecError::Aborted(_)) => Ok(0),
        Err(ExecError::Other(msg)) => Err(anyhow::anyhow!("{msg}")),
    }
}

/// Resume execution from a captured warm-start snapshot using `RESUME_NEXT` + `runAt`.
pub fn run_resumed_main_thread(
    host: &Arc<SharedHost>,
    resume_map: &Arc<ResumeMap>,
    threads: Vec<ThreadSnapshot>,
) -> Result<()> {
    let mut main_snap = None;
    let mut workers = Vec::new();
    for t in threads {
        if t.thread_id == 1 {
            main_snap = Some(t);
        } else {
            workers.push(t);
        }
    }
    let main_snap = main_snap.ok_or_else(|| anyhow::anyhow!("snapshot missing main thread (tid=1)"))?;

    // Spawn any parked worker threads (e.g. audio/WinMM tid=2) before starting main thread.
    for w in workers {
        {
            let mut st = host.turn_lock.lock().unwrap();
            st.active_worker_count += 1;
        }
        let tid = w.thread_id;
        let host_c = Arc::clone(host);
        let rmap_c = Arc::clone(resume_map);
        let builder = thread::Builder::new()
            .name(format!("sims-resumed-t{tid}"))
            .stack_size(8 * 1024 * 1024);
        let _ = builder.spawn(move || {
            let res = run_resumed_worker_thread(&host_c, &rmap_c, w);
            let exit_code = match &res {
                Ok(code) => *code,
                Err(err) => {
                    if !host_c.is_aborted() {
                        eprintln!("[resumed thread {tid}] error: {err:?}");
                        host_c.request_abort(format!("resumed thread {tid} failed: {err}"));
                    }
                    0xc000_0005
                }
            };
            if host_c.acquire_turn(tid).is_ok() {
                unsafe {
                    let core = host_c.core_mut();
                    let _ = core.kernel.finish_thread(tid, exit_code);
                    let _ = host_c.service_host_locked(tid);
                }
                host_c.release_turn(tid, false);
            }
            let mut st = host_c.turn_lock.lock().unwrap();
            st.active_worker_count = st.active_worker_count.saturating_sub(1);
            host_c.turn_cv.notify_all();
        });
    }

    host.acquire_turn(1)
        .map_err(|e| anyhow::anyhow!("acquire main turn: {e:?}"))?;
    let mut exec = create_thread_execution(host, 1, main_snap.teb, main_snap.stack_base)?;
    exec.restore_thread_regs(&main_snap);
    exec.sync_memory()
        .map_err(|e| anyhow::anyhow!("sync resumed main memory: {e:?}"))?;

    println!(
        "[snapshot] resuming main thread (tid=1) @ {:#010x} (esp={:#010x})...",
        main_snap.resume_va, main_snap.regs[4] as u32
    );

    let result = exec.run_resumed_loop(resume_map, main_snap.resume_va);
    host.release_turn(1, false);

    match result {
        Ok(()) => {
            println!("[guest] resumed main thread returned cleanly.");
            Ok(())
        }
        Err(ExecError::Exit(code)) => {
            println!("[guest] main thread exited cleanly with code {code}");
            Ok(())
        }
        Err(ExecError::Aborted(reason)) => {
            println!("[guest] stopped: {reason}");
            Ok(())
        }
        Err(ExecError::Other(msg)) => Err(anyhow::anyhow!("resumed guest execution failed: {msg}")),
    }
}

fn run_resumed_worker_thread(
    host: &Arc<SharedHost>,
    resume_map: &Arc<ResumeMap>,
    snap: ThreadSnapshot,
) -> Result<u32> {
    let tid = snap.thread_id;
    host.acquire_turn(tid)
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let mut exec = create_thread_execution(host, tid, snap.teb, snap.stack_base)?;
    exec.restore_thread_regs(&snap);

    // If this worker was parked in a Wait/Sleep, finish waiting before resuming guest code.
    if let Some(pw) = &snap.pending_wait {
        let wait_val = loop {
            host.check_abort().map_err(|e| anyhow::anyhow!("{e:?}"))?;
            unsafe {
                host.service_host_locked(tid)
                    .map_err(|e| anyhow::anyhow!("{e:?}"))?;
            }
            {
                let mut st = host.turn_lock.lock().unwrap();
                if let Some(val) = st.completed_waits.remove(&pw.token) {
                    break val;
                }
                if st.active_thread == Some(tid) {
                    st.active_thread = st.ready_queue.pop_front();
                    host.turn_cv.notify_all();
                }
                let wait_dur = match pw.deadline_ms {
                    Some(dl) => {
                        let now = host.mono_offset_ms
                            + host.start_instant.elapsed().as_secs_f64() * 1000.0;
                        let rem = (dl - now).max(0.0);
                        Duration::from_secs_f64((rem / 1000.0).min(WAIT_POLL_MS as f64 / 1000.0))
                    }
                    None => Duration::from_millis(WAIT_POLL_MS),
                };
                if !wait_dur.is_zero() {
                    let _ = host.turn_cv.wait_timeout(st, wait_dur).unwrap();
                }
            }
            host.acquire_turn(tid)
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        };
        let new_esp = pw.stack.wrapping_add(4 + pw.stack_args * 4);
        exec.finish_pending_wait(wait_val, snap.resume_va, new_esp);
    }

    exec.sync_memory()
        .map_err(|e| anyhow::anyhow!("sync resumed worker memory: {e:?}"))?;

    let res = exec.run_resumed_loop(resume_map, snap.resume_va);
    host.release_turn(tid, false);
    match res {
        Ok(()) => Ok(0),
        Err(ExecError::Exit(code)) => Ok(code),
        Err(ExecError::Aborted(_)) => Ok(0),
        Err(ExecError::Other(msg)) => Err(anyhow::anyhow!("{msg}")),
    }
}

fn restore_thread_regs_ctx<C: GuestThreadCtx>(ctx: &mut C, snap: &ThreadSnapshot) {
    for (i, &val) in snap.regs.iter().enumerate() {
        ctx.set_reg(i, val);
    }
    ctx.set_fpu_control(snap.fpu_control);
}

fn run_resumed_loop_ctx<C: GuestThreadCtx>(
    resume_map: &ResumeMap,
    ctx: &mut C,
    initial_va: u32,
) -> ExecResult<()> {
    let mut next_va = initial_va;
    while next_va != 0 {
        let Some((func_va, block_id)) = resume_map.lookup(next_va) else {
            return Err(ExecError::Other(format!(
                "ResumeMap missing target VA {next_va:#010x}"
            )));
        };
        ctx.set_reg(13, block_id); // resume_next
        ctx.set_reg(14, 0); // actual_return
        ctx.sync_memory()?;

        ctx.run_at(func_va)?;

        let ret = ctx.get_reg(14) as u32;
        if ret == u32::MAX || ret == 0 {
            break;
        }
        next_va = ret;
    }
    Ok(())
}

/// Cooperative checkpoint invoked from translated guest code (`env.blockTrace`).
fn handle_checkpoint<C: GuestThreadCtx>(ctx: &mut C, guest_va: u32) -> ExecResult<()> {
    let host = ctx.host();
    let tid = ctx.thread_id();
    host.profiler.record_checkpoint(tid, guest_va);
    let now = Instant::now();
    if now < ctx.slice_deadline() {
        if host.is_aborted() {
            return host.check_abort();
        }
        return Ok(());
    }

    host.check_abort()?;

    let guard = host.enter_host(ctx)?;
    unsafe {
        host.service_host_locked(tid)?;
    }

    if !ctx.holds_turn() {
        // Parallel cold-boot mode: release `core_lock` without cooperative turn yield,
        // sync memory metadata if another thread grew guest RAM, and set next housekeeping slice.
        drop(guard);
        let committed = host.shared_mem.committed_bytes();
        if ctx.synced_committed() != committed {
            ctx.sync_memory()?;
        }
        let slice_ms = if tid > 1 { 20 } else { 16 };
        ctx.set_slice_deadline(Instant::now() + Duration::from_millis(slice_ms));
        return Ok(());
    }
    drop(guard);

    // Yield turn if another guest thread is ready to run.
    let should_yield = {
        let st = host.turn_lock.lock().unwrap();
        !st.ready_queue.is_empty()
    };
    if should_yield {
        host.yields_count.fetch_add(1, Ordering::Relaxed);
        host.release_turn(tid, true);
        host.acquire_turn(tid)?;
        host.check_abort()?;
        ctx.sync_memory()?;
        unsafe {
            let _ = host.core_mut().kernel.set_thread(tid);
        }
    }

    let loader_finished = host.loader_finished.load(Ordering::Acquire);
    let slice_ms = thread_slice_ms(tid, loader_finished, host.cold_boot_mode);
    ctx.set_slice_deadline(Instant::now() + Duration::from_millis(slice_ms));
    Ok(())
}

/// Main Win32 / CPU-helper trampoline dispatcher (`env.dispatch`).
fn handle_dispatch<C: GuestThreadCtx>(ctx: &mut C, slot: u32) -> ExecResult<()> {
    let host = ctx.host();
    let tid = ctx.thread_id();
    host.check_abort()?;

    // Slots 1..=10: x87 FPU / RDTSC / CPUID helpers (`Process::cpu_helper`).
    if (1..=10).contains(&slot) {
        let regs = ctx.snapshot_regs_i32();
        let result = {
            let _guard = host.enter_host(ctx)?;
            unsafe {
                let now_ms = host.monotonic_ms_locked();
                let core = host.core_mut();
                let _ = core.kernel.set_thread(tid);
                core.process
                    .cpu_helper(slot, regs, now_ms)
                    .map_err(|e| ExecError::Other(format!("cpu_helper({slot}): {e}")))?
            }
        };
        for (i, &val) in result.iter().enumerate() {
            ctx.set_reg(i, val);
        }
        return Ok(());
    }

    let binding_opt = slot
        .checked_sub(16)
        .and_then(|i| host.imports.bindings.get(i as usize));
    let Some(binding) = binding_opt else {
        let target = ctx.get_reg(12) as u32;
        let trap = ctx.get_reg(11) as u32;
        let eax = ctx.get_reg(0) as u32;
        let esp = ctx.get_reg(4) as u32;
        return Err(ExecError::Other(format!(
            "Unknown guest call slot={slot} target={target:#x} at {trap:#x} (eax={eax:#x}, esp={esp:#x})"
        )));
    };

    let Some(api) = binding.api else {
        let esp = ctx.get_reg(4) as u32;
        let mut words = Vec::with_capacity(5);
        for i in 0..5u32 {
            if let Ok(w) = host.shared_mem.read_u32(esp.wrapping_add(i * 4)) {
                words.push(format!("{w:#x}"));
            }
        }
        return Err(ExecError::Other(format!(
            "Unimplemented import: {}; return/stack={}",
            binding.label,
            words.join(",")
        )));
    };

    ctx.set_last_call_slot(slot);

    // Pump due WinMM media timers before media-flagged APIs (`PeekMessageA`, `GetMessageA`, `mmio*`).
    if api.media {
        pump_media_timers(ctx, &host, tid)?;
    }

    // Read guest stack frame: `[esp] = return_addr`, `[esp+4 + i*4] = arg[i]`.
    let stack = ctx.get_reg(4) as u32;
    let return_addr = host
        .shared_mem
        .read_u32(stack)
        .map_err(|e| ExecError::Other(format!("read return addr @ {stack:#x}: {e}")))?;

    let mut args_buf = [0u32; 16];
    let mut arg_len = api.arity as usize;
    for i in 0..arg_len {
        args_buf[i] = host
            .shared_mem
            .read_u32(stack.wrapping_add(4 + (i as u32) * 4))
            .map_err(|e| ExecError::Other(format!("read arg[{i}] @ {stack:#x}: {e}")))?;
    }
    if api.variadic {
        args_buf[arg_len] = stack.wrapping_add(4 + api.arity * 4);
        arg_len += 1;
    }
    let args = &args_buf[..arg_len];

    // Fast-path for ultra-hot Interlocked* & uncontended CriticalSection leaf APIs.
    // In cooperative mode (`holds_turn == true`), non-atomic guest RAM access is race-free;
    // in parallel cold-boot mode (`holds_turn == false`), use hardware `SeqCst` atomics for
    // `Interlocked*` and serialize `CriticalSection` under `core_lock`.
    if api.dll == "kernel32.dll" {
        let is_parallel = !ctx.holds_turn();
        let fast_val = match api.name {
            "InterlockedExchange" => {
                if is_parallel {
                    host.shared_mem.swap_atomic_u32(args[0], args[1], Ordering::SeqCst)
                } else {
                    let prev = host.shared_mem.read_u32(args[0]).ok();
                    if let Some(p) = prev {
                        if host.shared_mem.write_u32(args[0], args[1]).is_ok() {
                            Some(p)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                }
            }
            "InterlockedIncrement" => {
                if is_parallel {
                    host.shared_mem
                        .fetch_add_atomic_u32(args[0], 1, Ordering::SeqCst)
                        .map(|prev| prev.wrapping_add(1))
                } else {
                    let prev = host.shared_mem.read_u32(args[0]).ok();
                    if let Some(p) = prev {
                        let next = p.wrapping_add(1);
                        if host.shared_mem.write_u32(args[0], next).is_ok() {
                            Some(next)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                }
            }
            "InterlockedDecrement" => {
                if is_parallel {
                    host.shared_mem
                        .fetch_sub_atomic_u32(args[0], 1, Ordering::SeqCst)
                        .map(|prev| prev.wrapping_sub(1))
                } else {
                    let prev = host.shared_mem.read_u32(args[0]).ok();
                    if let Some(p) = prev {
                        let next = p.wrapping_sub(1);
                        if host.shared_mem.write_u32(args[0], next).is_ok() {
                            Some(next)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                }
            }
            "InterlockedCompareExchange" => {
                if is_parallel {
                    host.shared_mem.compare_exchange_atomic_u32(
                        args[0],
                        args[2],
                        args[1],
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    )
                } else {
                    let prev = host.shared_mem.read_u32(args[0]).ok();
                    if let Some(p) = prev {
                        if p == args[2] {
                            if host.shared_mem.write_u32(args[0], args[1]).is_ok() {
                                Some(p)
                            } else {
                                None
                            }
                        } else {
                            Some(p)
                        }
                    } else {
                        None
                    }
                }
            }
            "EnterCriticalSection" => {
                let acquired = {
                    let _guard = host.enter_host(ctx)?;
                    unsafe {
                        let core = host.core_mut();
                        core.kernel
                            .try_enter_critical_section_fast(&mut core.process, tid, args[0])
                    }
                };
                if acquired { Some(0) } else { None }
            }
            "LeaveCriticalSection" => {
                let released = {
                    let _guard = host.enter_host(ctx)?;
                    unsafe {
                        let core = host.core_mut();
                        core.kernel
                            .try_leave_critical_section_fast(&mut core.process, tid, args[0])
                    }
                };
                if released { Some(0) } else { None }
            }
            _ => None,
        };
        if let Some(val) = fast_val {
            ctx.set_reg(0, val as i32);
            ctx.set_reg(14, return_addr as i32);
            let new_esp = stack.wrapping_add(4 + api.stack_args * 4);
            ctx.set_reg(4, new_esp as i32);
            host.calls_count.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
    } else if api.dll == "user32.dll" {
        let fast_val = match api.name {
            "OffsetRect" => {
                let p = args[0];
                if p == 0 {
                    Some(0)
                } else if let (Ok(l), Ok(t), Ok(r), Ok(b)) = (
                    host.shared_mem.read_u32(p),
                    host.shared_mem.read_u32(p.wrapping_add(4)),
                    host.shared_mem.read_u32(p.wrapping_add(8)),
                    host.shared_mem.read_u32(p.wrapping_add(12)),
                ) {
                    let dx = args[1];
                    let dy = args[2];
                    if host.shared_mem.write_u32(p, l.wrapping_add(dx)).is_ok()
                        && host.shared_mem.write_u32(p.wrapping_add(4), t.wrapping_add(dy)).is_ok()
                        && host.shared_mem.write_u32(p.wrapping_add(8), r.wrapping_add(dx)).is_ok()
                        && host.shared_mem.write_u32(p.wrapping_add(12), b.wrapping_add(dy)).is_ok()
                    {
                        Some(1)
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            "InflateRect" => {
                let p = args[0];
                if p == 0 {
                    Some(0)
                } else if let (Ok(l), Ok(t), Ok(r), Ok(b)) = (
                    host.shared_mem.read_u32(p),
                    host.shared_mem.read_u32(p.wrapping_add(4)),
                    host.shared_mem.read_u32(p.wrapping_add(8)),
                    host.shared_mem.read_u32(p.wrapping_add(12)),
                ) {
                    let dx = args[1];
                    let dy = args[2];
                    if host.shared_mem.write_u32(p, l.wrapping_sub(dx)).is_ok()
                        && host.shared_mem.write_u32(p.wrapping_add(4), t.wrapping_sub(dy)).is_ok()
                        && host.shared_mem.write_u32(p.wrapping_add(8), r.wrapping_add(dx)).is_ok()
                        && host.shared_mem.write_u32(p.wrapping_add(12), b.wrapping_add(dy)).is_ok()
                    {
                        Some(1)
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            "SetRect" => {
                let p = args[0];
                if p == 0 {
                    Some(0)
                } else if host.shared_mem.write_u32(p, args[1]).is_ok()
                    && host.shared_mem.write_u32(p.wrapping_add(4), args[2]).is_ok()
                    && host.shared_mem.write_u32(p.wrapping_add(8), args[3]).is_ok()
                    && host.shared_mem.write_u32(p.wrapping_add(12), args[4]).is_ok()
                {
                    Some(1)
                } else {
                    None
                }
            }
            "SetRectEmpty" => {
                let p = args[0];
                if p == 0 {
                    Some(0)
                } else if host.shared_mem.write_u32(p, 0).is_ok()
                    && host.shared_mem.write_u32(p.wrapping_add(4), 0).is_ok()
                    && host.shared_mem.write_u32(p.wrapping_add(8), 0).is_ok()
                    && host.shared_mem.write_u32(p.wrapping_add(12), 0).is_ok()
                {
                    Some(1)
                } else {
                    None
                }
            }
            "CopyRect" => {
                let dst = args[0];
                let src = args[1];
                if dst == 0 || src == 0 {
                    Some(0)
                } else if let (Ok(l), Ok(t), Ok(r), Ok(b)) = (
                    host.shared_mem.read_u32(src),
                    host.shared_mem.read_u32(src.wrapping_add(4)),
                    host.shared_mem.read_u32(src.wrapping_add(8)),
                    host.shared_mem.read_u32(src.wrapping_add(12)),
                ) {
                    if host.shared_mem.write_u32(dst, l).is_ok()
                        && host.shared_mem.write_u32(dst.wrapping_add(4), t).is_ok()
                        && host.shared_mem.write_u32(dst.wrapping_add(8), r).is_ok()
                        && host.shared_mem.write_u32(dst.wrapping_add(12), b).is_ok()
                    {
                        Some(1)
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            "IntersectRect" => {
                let dst = args[0];
                let s1 = args[1];
                let s2 = args[2];
                if dst == 0 || s1 == 0 || s2 == 0 {
                    Some(0)
                } else if let (Ok(l1), Ok(t1), Ok(r1), Ok(b1), Ok(l2), Ok(t2), Ok(r2), Ok(b2)) = (
                    host.shared_mem.read_u32(s1),
                    host.shared_mem.read_u32(s1.wrapping_add(4)),
                    host.shared_mem.read_u32(s1.wrapping_add(8)),
                    host.shared_mem.read_u32(s1.wrapping_add(12)),
                    host.shared_mem.read_u32(s2),
                    host.shared_mem.read_u32(s2.wrapping_add(4)),
                    host.shared_mem.read_u32(s2.wrapping_add(8)),
                    host.shared_mem.read_u32(s2.wrapping_add(12)),
                ) {
                    let l = (l1 as i32).max(l2 as i32);
                    let t = (t1 as i32).max(t2 as i32);
                    let r = (r1 as i32).min(r2 as i32);
                    let b = (b1 as i32).min(b2 as i32);
                    let non_empty = l < r && t < b;
                    let (wl, wt, wr, wb) = if non_empty {
                        (l as u32, t as u32, r as u32, b as u32)
                    } else {
                        (0, 0, 0, 0)
                    };
                    if host.shared_mem.write_u32(dst, wl).is_ok()
                        && host.shared_mem.write_u32(dst.wrapping_add(4), wt).is_ok()
                        && host.shared_mem.write_u32(dst.wrapping_add(8), wr).is_ok()
                        && host.shared_mem.write_u32(dst.wrapping_add(12), wb).is_ok()
                    {
                        Some(u32::from(non_empty))
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            "IsRectEmpty" => {
                let p = args[0];
                if p == 0 {
                    Some(1)
                } else if let (Ok(l), Ok(t), Ok(r), Ok(b)) = (
                    host.shared_mem.read_u32(p),
                    host.shared_mem.read_u32(p.wrapping_add(4)),
                    host.shared_mem.read_u32(p.wrapping_add(8)),
                    host.shared_mem.read_u32(p.wrapping_add(12)),
                ) {
                    Some(u32::from((l as i32) >= (r as i32) || (t as i32) >= (b as i32)))
                } else {
                    None
                }
            }
            "PtInRect" => {
                let p = args[0];
                if p == 0 {
                    Some(0)
                } else if let (Ok(l), Ok(t), Ok(r), Ok(b)) = (
                    host.shared_mem.read_u32(p),
                    host.shared_mem.read_u32(p.wrapping_add(4)),
                    host.shared_mem.read_u32(p.wrapping_add(8)),
                    host.shared_mem.read_u32(p.wrapping_add(12)),
                ) {
                    let x = args[1] as i32;
                    let y = args[2] as i32;
                    Some(u32::from(
                        x >= (l as i32) && x < (r as i32) && y >= (t as i32) && y < (b as i32),
                    ))
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some(val) = fast_val {
            ctx.set_reg(0, val as i32);
            ctx.set_reg(14, return_addr as i32);
            let new_esp = stack.wrapping_add(4 + api.stack_args * 4);
            ctx.set_reg(4, new_esp as i32);
            host.calls_count.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
    }

    let guard = host.enter_host(ctx)?;
    unsafe {
        let core = host.core_mut();
        core.kernel
            .set_thread(tid)
            .map_err(|e| ExecError::Other(format!("set_thread({tid}): {e}")))?;
    }

    // 1. Exception APIs (`RaiseException`, `RtlUnwind`).
    if api.exception {
        return dispatch_exception(ctx, &host, tid, api.id, args, guard);
    }

    // 2. Scheduled blocking/yielding APIs (`Sleep`, `WaitFor*`, `EnterCriticalSection`, `ExitThread`).
    if api.schedule {
        let prof_t0 = host.profiler.is_enabled().then(Instant::now);
        if api.name == "Sleep" && !args.is_empty() {
            host.profiler.record_sleep(args[0]);
        }
        let (value, wait_ns, guard) =
            dispatch_scheduled(ctx, &host, tid, api.id, args, binding, stack, return_addr, guard)?;
        if let Some(t) = prof_t0 {
            let total_ns = t.elapsed().as_nanos() as u64;
            host.profiler
                .record_api(tid, &binding.label, total_ns.saturating_sub(wait_ns), wait_ns);
        }
        return finish_call(ctx, &host, tid, binding, stack, return_addr, value, guard);
    }

    // 3. Re-entrant callback APIs (`CreateWindowExA`, `DispatchMessageA`, `SendMessageA`, `_initterm`, `Enum*`, ...).
    if api.callback {
        let prof_t0 = host.profiler.is_enabled().then(Instant::now);
        let (value, guard) =
            dispatch_callback(ctx, &host, tid, api.id, args, binding, return_addr, guard)?;
        if let Some(t) = prof_t0 {
            host.profiler
                .record_api(tid, &binding.label, t.elapsed().as_nanos() as u64, 0);
        }
        return finish_call(ctx, &host, tid, binding, stack, return_addr, value, guard);
    }

    // 4. Ordinary synchronous Win32 / DirectDraw / Direct3D / DirectSound / File / Registry call.
    let prof_t0 = host.profiler.is_enabled().then(Instant::now);
    let value = unsafe {
        let core = host.core_mut();
        if api.dll == "user32.dll" && api.name == "LoadCursorFromFileA" {
            let path = if args[0] != 0 {
                core.process
                    .read_c_string(args[0], 4096)
                    .map(|b| String::from_utf8_lossy(&b).into_owned())
                    .unwrap_or_default()
            } else {
                String::new()
            };
            host.cursor.load_cursor_from_file(&path)
        } else {
            if let Some(kind) = api.wall_clock {
                let wall = wall_time_ms(kind);
                core.kernel
                    .set_wall_time(wall)
                    .map_err(|e| ExecError::Other(format!("{}: set_wall_time: {e}", binding.label)))?;
            }
            if api.clock {
                let now = host.monotonic_ms_locked();
                core.kernel
                    .set_monotonic_time(now)
                    .map_err(|e| ExecError::Other(format!("{}: set_monotonic_time: {e}", binding.label)))?;
            }
            let out = core
                .kernel
                .call(&mut core.process, api.id, args)
                .map_err(|e| format_api_error(binding, args, return_addr, e))?;
            if host.profiler.is_enabled()
                && api.dll == "kernel32.dll"
                && matches!(api.name, "CreateFileA" | "FindFirstFileA")
                && args[0] != 0
            {
                if let Ok(raw) = core.process.read_c_string(args[0], 260) {
                    let s = String::from_utf8_lossy(&raw);
                    if s.to_ascii_lowercase().contains("userdata") {
                        static UD_COUNT: std::sync::atomic::AtomicU32 =
                            std::sync::atomic::AtomicU32::new(0);
                        let n = UD_COUNT.fetch_add(1, Ordering::Relaxed);
                        if n < 15 {
                            println!(
                                "[trace] t={:.2}s tid={tid} {}({:?}) ret={return_addr:#010x}",
                                host.start_instant.elapsed().as_secs_f64(),
                                api.name,
                                s
                            );
                        }
                    }
                }
            }
            if api.dll == "user32.dll" {
                match api.name {
                    "SetCursor" => host.cursor.set_cursor(args[0]),
                    "ShowCursor" => host.cursor.set_show_count(out as i32),
                    _ => {}
                }
            } else if api.dll == "quartz.dll" {
                match api.name {
                    "DG_Render" => {
                        let path = read_utf16_z(&core.process, args[1], 260);
                        println!(
                            "[audio-track] t={:.2}s DG_Render obj={:#x} path={:?} rc={out:#x}",
                            host.start_instant.elapsed().as_secs_f64(),
                            args[0],
                            path
                        );
                    }
                    "DG_Run" | "DG_Pause" | "DG_Stop" => {
                        println!(
                            "[audio-track] t={:.2}s {} obj={:#x} rc={out:#x}",
                            host.start_instant.elapsed().as_secs_f64(),
                            api.name,
                            args[0]
                        );
                    }
                    "DG_Release" if out == 0 => {
                        println!(
                            "[audio-track] t={:.2}s DG_Release obj={:#x} (freed)",
                            host.start_instant.elapsed().as_secs_f64(),
                            args[0]
                        );
                    }
                    _ => {}
                }
            } else if api.dll == "dsound.dll" {
                match api.name {
                    "DS_Buffer_12" if (args[3] & 1) != 0 => {
                        if core.looping_ds_buffers.insert(args[0]) {
                            println!(
                                "[audio-track] t={:.2}s DS_Play(loop) buf={:#x} tid={tid} rc={out:#x} (active_loops={})",
                                host.start_instant.elapsed().as_secs_f64(),
                                args[0],
                                core.looping_ds_buffers.len()
                            );
                        }
                    }
                    "DS_Buffer_18" => {
                        if core.looping_ds_buffers.remove(&args[0]) {
                            println!(
                                "[audio-track] t={:.2}s DS_Stop(loop) buf={:#x} tid={tid} (active_loops={})",
                                host.start_instant.elapsed().as_secs_f64(),
                                args[0],
                                core.looping_ds_buffers.len()
                            );
                        }
                    }
                    "DS_Buffer_2" if out == 0 => {
                        if core.looping_ds_buffers.remove(&args[0]) {
                            println!(
                                "[audio-track] t={:.2}s DS_Release(loop) buf={:#x} tid={tid} (active_loops={})",
                                host.start_instant.elapsed().as_secs_f64(),
                                args[0],
                                core.looping_ds_buffers.len()
                            );
                        }
                    }
                    _ => {}
                }
            }
            out
        }
    };
    if let Some(t) = prof_t0 {
        host.profiler.record_api(tid, &binding.label, t.elapsed().as_nanos() as u64, 0);
    }

    finish_call(ctx, &host, tid, binding, stack, return_addr, value, guard)
}

#[allow(clippy::too_many_arguments)]
fn finish_call<C: GuestThreadCtx>(
    ctx: &mut C,
    host: &Arc<SharedHost>,
    tid: u32,
    binding: &Binding,
    stack: u32,
    return_addr: u32,
    value: u32,
    guard: HostGuard<'_>,
) -> ExecResult<()> {
    let api = binding.api.unwrap();

    unsafe {
        let core = host.core_mut();
        let _ = core.kernel.set_thread(tid);

        if api.storage {
            match core.storage.flush_files(&mut core.kernel) {
                Ok(n) if n > 0 => {
                    if host.snapshot_saved.load(Ordering::Acquire) {
                        host.dirty_since_snap.store(true, Ordering::Release);
                        *host.last_write_instant.lock().unwrap() = Some(Instant::now());
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    eprintln!("[storage] flush_files error on {}: {e}", binding.label);
                }
            }
        }
        if api.dll == "advapi32.dll" {
            if let Err(e) = core.storage.flush_registry(&mut core.kernel) {
                eprintln!("[storage] flush_registry error on {}: {e}", binding.label);
            }
        }
        let min_publish = if host.fps_cap_interval.is_some()
            && host.loader_finished.load(Ordering::Acquire)
        {
            Duration::from_millis(10)
        } else {
            Duration::from_millis(16)
        };
        if api.dll == "ddraw.dll"
            && !host.is_atomic_publish_active()
            && host.mailbox.should_accept_frame_with_min(min_publish)
        {
            if let Some(frame) = core.kernel.take_packed_frame() {
                // Fallback for tight loops that never hit a `PeekMessageA(0)` idle boundary:
                // pace BEFORE publishing so `last_publish` is stamped after sleep and any
                // follow-up dirty-rect `Surface_Blt`s in the same game frame still coalesce.
                if tid == 1 && ctx.holds_turn() && core.frame_published_since_pace {
                    core.frame_published_since_pace = false;
                    host.pace_guest_frame(tid)?;
                }
                let dd_t0 = host.profiler.is_enabled().then(Instant::now);
                let live_cam = (|| -> Option<(i32, i32)> {
                    let mut buf = [0u8; 8];
                    core.process.read(crate::kernels::GLOBAL_CAM_X, &mut buf).ok()?;
                    let cx = i32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
                    let cy = i32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
                    Some((cx, cy))
                })();
                let cam_meta = host.smooth_pan.on_guest_frame_published(live_cam);
                host.mailbox.publish(frame, cam_meta);
                if host.loader_finished.load(Ordering::Acquire) {
                    host.post_loader_frames.fetch_add(1, Ordering::Release);
                }
                if let Some(t) = dd_t0 {
                    host.profiler.record_ddraw_frame(t.elapsed().as_nanos() as u64);
                }
                if ctx.holds_turn() {
                    // When background worker threads are active (e.g. Sims 1 loading screen
                    // reading .far archives on a worker thread), yield immediately after
                    // presenting a frame so the loader thread gets CPU priority.
                    let has_ready_bg = {
                        let st = host.turn_lock.lock().unwrap();
                        tid == 1 && !st.ready_queue.is_empty()
                    };
                    if has_ready_bg {
                        host.yields_count.fetch_add(1, Ordering::Relaxed);
                        host.release_turn(tid, true);
                        host.acquire_turn(tid)?;
                        let _ = core.kernel.set_thread(tid);
                    }
                    if tid == 1 && host.fps_cap_interval.is_some() {
                        core.frame_published_since_pace = true;
                    }
                } else if tid == 1 {
                    ctx.set_cold_boot_published(true);
                }
            }
        }
        if api.wake {
            if api.name == "LeaveCriticalSection" {
                // Fast-path: 99.99% of LeaveCriticalSection calls are uncontended.
                // Only collect ready waits if any waiter actually became ready; avoid
                // running full service_host_locked (audio/input/timers) 2.5M times!
                let ready = core.kernel.take_ready_waits();
                if !ready.is_empty() {
                    let mut st = host.turn_lock.lock().unwrap();
                    for rw in ready {
                        st.completed_waits.insert(rw.token, rw.value);
                    }
                    host.turn_cv.notify_all();
                }
            } else {
                host.service_host_locked(tid)?;
            }
        }
        // Pace at the Win32 idle message-pump boundary (`PeekMessageA` returning 0 = queue empty)
        // rather than mid-draw between dirty-rect `Surface_Blt` calls, so multi-Blt frames never
        // double-sleep (half-speed bug) or expose half-drawn frames while waiting for the deadline.
        if tid == 1
            && ctx.holds_turn()
            && api.name == "PeekMessageA"
            && value == 0
            && core.frame_published_since_pace
        {
            core.frame_published_since_pace = false;
            host.pace_guest_frame(tid)?;
        }
    }

    // Sync guest memory metadata only if linear memory actually grew (`VirtualAlloc`/`HeapAlloc`).
    let committed = host.shared_mem.committed_bytes();
    if ctx.synced_committed() != committed {
        ctx.sync_memory()?;
    }

    // Publish EAX, actual_return, and adjusted ESP (matching `web/runtime/dispatch.js:finish`).
    ctx.set_reg(0, value as i32); // eax
    ctx.set_reg(14, return_addr as i32); // actual_return
    let new_esp = stack.wrapping_add(4 + api.stack_args * 4);
    ctx.set_reg(4, new_esp as i32); // esp

    // Release `core_lock` before snapshot/logging or parallel cold-boot pacing.
    // Note: while `HostGuard::Parallel` is held, `loader_finished` is guaranteed `false`,
    // so warm-start snapshot capture below only ever executes under `HostGuard::Cooperative`.
    let parallel_mode = !ctx.holds_turn();
    drop(guard);

    if parallel_mode && tid == 1 {
        if api.name == "PeekMessageA" && value == 0 {
            let published = ctx.cold_boot_published();
            if published {
                ctx.set_cold_boot_published(false);
            }
            host.pace_parallel_cold_boot_main(ctx, published);
        } else if api.dll == "ddraw.dll" && ctx.cold_boot_published() {
            ctx.set_cold_boot_published(false);
            host.pace_parallel_cold_boot_main(ctx, true);
        }
    }

    // Warm-start snapshot capture:
    // (A) Manual hotkey (`Select + L2`): capture immediately regardless of screen.
    // (B) Initial capture after cold boot once loader finishes + Neighborhood 1 renders >= 3 frames
    //     with no transient modal dialog open (top-level Neighborhood vtables are allowed).
    // (C) Post-save auto-refresh ~1.2s after a real house/family save (`save_journal.sms1` changed
    //     beyond `options.iff` / cancelled temp files), ONLY when no transient modal dialog is open
    //     (never on Select-A-Family, Create-A-Family, Create-A-Sim, or confirmation dialogs).
    if tid == 1
        && !parallel_mode
        && api.name == "PeekMessageA"
        && host.snapshot_cfg.is_some()
        && host.loader_finished.load(Ordering::Acquire)
        && host.parallel_cs_restored.load(Ordering::Acquire)
    {
        let manual = host.manual_snap_requested.swap(false, Ordering::AcqRel);
        let should_capture = if manual {
            true
        } else if !host.snapshot_saved.load(Ordering::Acquire) {
            host.post_loader_frames.load(Ordering::Acquire) >= 3
                && !is_transient_modal_open(&host.shared_mem)
        } else if host.dirty_since_snap.load(Ordering::Acquire) {
            if is_transient_modal_open(&host.shared_mem) {
                // Keep resetting the 1.2s settle window while a transient modal (Create/Select-A-Family,
                // dialog) is open so closing the modal always lets Neighborhood render cleanly on screen
                // for 1.2s before auto-refresh begins.
                *host.last_write_instant.lock().unwrap() = Some(Instant::now());
                false
            } else {
                let settled = host
                    .last_write_instant
                    .lock()
                    .unwrap()
                    .map(|t| t.elapsed() >= Duration::from_millis(1200))
                    .unwrap_or(false);
                if settled {
                    if let Some(cfg) = host.snapshot_cfg.as_ref() {
                        let (prev_len, prev_crc) = *host.last_snap_journal.lock().unwrap();
                        if journal_is_compatible(&cfg.save_dir, prev_len, prev_crc, 8_192) {
                            // Only options.iff or cancelled temporary files — no need to rewrite snapshot.
                            host.dirty_since_snap.store(false, Ordering::Release);
                            false
                        } else {
                            true
                        }
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
        } else {
            false
        };

        if should_capture {
            if let Some(cfg) = host.snapshot_cfg.as_ref() {
                let is_refresh = host.snapshot_saved.load(Ordering::Acquire);
                let modal_vt = active_modal_vtable(&host.shared_mem);
                host.snap_osd_state.store(SNAP_OSD_SAVING, Ordering::Release);
                let main_regs = ctx.snapshot_regs_i32();
                let fpu_val = ctx.get_fpu_control().unwrap_or(0x027f);
                let main_snap = ThreadSnapshot {
                    thread_id: 1,
                    teb: ctx.teb(),
                    stack_base: ctx.stack_base(),
                    regs: main_regs,
                    fpu_control: fpu_val,
                    resume_va: return_addr,
                    pending_wait: None,
                };
                let mut threads = vec![main_snap];
                {
                    let st = host.turn_lock.lock().unwrap();
                    for parked in st.parked_threads.values() {
                        threads.push(parked.clone());
                    }
                }
                unsafe {
                    let core = host.core_mut();
                    let _ = core.storage.flush_files(&mut core.kernel);
                    let _ = core.storage.flush_registry(&mut core.kernel);
                    let _ = core.kernel.sync_graphics_surfaces(&core.process);
                    core.kernel.sync_cs_from_guest(&core.process);
                    let mono_ms = host.monotonic_ms_locked();
                    let snap_wall_t0 = Instant::now();
                    if let Some(ring) = &host.audio_ring {
                        ring.clear();
                    }
                    let snap_res = save_warm_snapshot(
                        &cfg.path,
                        &cfg.save_dir,
                        &cfg.lang,
                        host.metadata.entry,
                        host.metadata.func_count,
                        cfg.blocks_crc32,
                        mono_ms,
                        threads,
                        host.cursor.export_snapshot(),
                        &host.shared_mem,
                        &core.process,
                        &core.kernel,
                    );
                    core.clock_pause_ms += snap_wall_t0.elapsed().as_secs_f64() * 1000.0;
                    core.next_frame_deadline = None;
                    core.last_audio_mix_ms = 0.0;
                    match snap_res {
                        Ok(()) => {
                            let new_stamp = save_journal_stamp(&cfg.save_dir);
                            *host.last_snap_journal.lock().unwrap() = new_stamp;
                            host.snapshot_saved.store(true, Ordering::Release);
                            host.dirty_since_snap.store(false, Ordering::Release);
                            host.snap_osd_state.store(SNAP_OSD_OK, Ordering::Release);
                            if manual {
                                println!(
                                    "[snapshot] manual snapshot saved via Select+L2 (modal_vt={modal_vt:#x}, journal={}B:{:#x})",
                                    new_stamp.0, new_stamp.1
                                );
                            } else if is_refresh {
                                println!(
                                    "[snapshot] auto-refreshed after save (modal_vt={modal_vt:#x}, journal={}B:{:#x})",
                                    new_stamp.0, new_stamp.1
                                );
                            } else {
                                println!(
                                    "[snapshot] initial cold-boot snapshot captured (modal_vt={modal_vt:#x}, journal={}B:{:#x})",
                                    new_stamp.0, new_stamp.1
                                );
                            }
                        }
                        Err(e) => {
                            eprintln!("[snapshot] save failed: {e:?}");
                            host.snapshot_saved.store(true, Ordering::Release);
                            host.dirty_since_snap.store(false, Ordering::Release);
                            host.snap_osd_state.store(SNAP_OSD_ERR, Ordering::Release);
                        }
                    }
                }
            }
        }
    }

    let calls = host.calls_count.fetch_add(1, Ordering::Relaxed) + 1;
    if calls <= 20 || calls % 250_000 == 0 {
        let yields = host.yields_count.load(Ordering::Relaxed);
        let rss = crate::host_memory::current_rss_mib()
            .map(|v| format!("{v:.1} MiB"))
            .unwrap_or_else(|| "?".into());
        println!(
            "[guest] calls={calls} last={} yields={yields} RSS={rss}",
            binding.label
        );
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn dispatch_scheduled<'a, C: GuestThreadCtx>(
    ctx: &mut C,
    host: &'a Arc<SharedHost>,
    tid: u32,
    api_id: u32,
    args: &[u32],
    binding: &Binding,
    stack: u32,
    return_addr: u32,
    mut guard: HostGuard<'a>,
) -> ExecResult<(u32, u64, HostGuard<'a>)> {
    let outcome = unsafe {
        let now_ms = host.monotonic_ms_locked();
        let core = host.core_mut();
        core.kernel
            .schedule_call(&mut core.process, api_id, args, now_ms)
            .map_err(|e| format_api_error(binding, args, return_addr, e))?
    };

    match outcome {
        ScheduleOutcome::Return { value } => Ok((value, 0, guard)),
        ScheduleOutcome::Exit { code } => Err(ExecError::Exit(code)),
        ScheduleOutcome::Wait { token, deadline_ms } => {
            // Record parked thread snapshot for warm-start capture while sleeping.
            if tid > 1 && host.snapshot_cfg.is_some() {
                let regs = ctx.snapshot_regs_i32();
                let fpu_val = ctx.get_fpu_control().unwrap_or(0x027f);
                let snap = ThreadSnapshot {
                    thread_id: tid,
                    teb: ctx.teb(),
                    stack_base: ctx.stack_base(),
                    regs,
                    fpu_control: fpu_val,
                    resume_va: return_addr,
                    pending_wait: Some(PendingWaitSnapshot {
                        token,
                        deadline_ms,
                        stack,
                        stack_args: binding.api.map(|a| a.stack_args).unwrap_or(0),
                    }),
                };
                host.turn_lock.lock().unwrap().parked_threads.insert(tid, snap);
            }

            let mut total_wait_ns: u64 = 0;
            loop {
                host.check_abort()?;
                unsafe {
                    host.service_host_locked(tid)?;
                }

                let was_cooperative = ctx.holds_turn();

                // Check if our wait token has already completed.
                {
                    let mut st = host.turn_lock.lock().unwrap();
                    if let Some(val) = st.completed_waits.remove(&token) {
                        st.parked_threads.remove(&tid);
                        return Ok((val, total_wait_ns, guard));
                    }
                    // Release `core_lock` (if parallel) or cooperative turn while sleeping so
                    // other threads can run freely with zero lost wakeups.
                    drop(guard);
                    if !was_cooperative && ctx.parallel_counted() {
                        ctx.set_parallel_counted(false);
                        let prev = host.parallel_unparked_guests.fetch_sub(1, Ordering::AcqRel);
                        debug_assert!(prev > 0, "parallel_unparked_guests underflow on park");
                        if prev == 1 {
                            host.turn_cv.notify_all();
                        }
                    }
                    if was_cooperative && st.active_thread == Some(tid) {
                        st.active_thread = st.ready_queue.pop_front();
                        host.turn_cv.notify_all();
                    }

                    let wait_dur = match deadline_ms {
                        Some(dl) => {
                            let now = host.mono_offset_ms
                                + host.start_instant.elapsed().as_secs_f64() * 1000.0;
                            let rem = (dl - now).max(0.0);
                            Duration::from_secs_f64((rem / 1000.0).min(WAIT_POLL_MS as f64 / 1000.0))
                        }
                        None => Duration::from_millis(WAIT_POLL_MS),
                    };

                    if !wait_dur.is_zero() {
                        let w_t0 = Instant::now();
                        let _ = host.turn_cv.wait_timeout(st, wait_dur).unwrap();
                        total_wait_ns += w_t0.elapsed().as_nanos() as u64;
                    }
                }

                // Re-acquire host access (turn in cooperative mode, or `core_lock`/handoff in parallel mode).
                let reacquire = if was_cooperative {
                    host.acquire_turn(tid).map(|()| HostGuard::Cooperative)
                } else {
                    host.enter_host(ctx)
                };
                match reacquire {
                    Ok(new_guard) => {
                        if !was_cooperative && !ctx.holds_turn() && !ctx.parallel_counted() {
                            host.parallel_guest_enter();
                            ctx.set_parallel_counted(true);
                        }
                        guard = new_guard;
                    }
                    Err(abort_err) => {
                        host.turn_lock.lock().unwrap().parked_threads.remove(&tid);
                        if was_cooperative {
                            if host.acquire_turn(tid).is_ok() {
                                unsafe {
                                    host.core_mut().kernel.cancel_wait(token);
                                }
                                host.release_turn(tid, false);
                            }
                        } else if host.is_parallel_active() {
                            let _g = host.core_lock.lock().unwrap();
                            if host.parallel_active.load(Ordering::Acquire) {
                                unsafe {
                                    host.core_mut().kernel.cancel_wait(token);
                                }
                            }
                        }
                        return Err(abort_err);
                    }
                }

                ctx.sync_memory()?;
                unsafe {
                    let _ = host.core_mut().kernel.set_thread(tid);
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn dispatch_callback<'a, C: GuestThreadCtx>(
    ctx: &mut C,
    host: &'a Arc<SharedHost>,
    tid: u32,
    api_id: u32,
    args: &[u32],
    binding: &Binding,
    return_addr: u32,
    mut guard: HostGuard<'a>,
) -> ExecResult<(u32, HostGuard<'a>)> {
    let mut outcome = unsafe {
        let core = host.core_mut();
        core.kernel
            .begin_call(&mut core.process, api_id, args)
            .map_err(|e| format_api_error(binding, args, return_addr, e))?
    };

    loop {
        match outcome {
            CallOutcome::Return { value } => return Ok((value, guard)),
            CallOutcome::Callback {
                address,
                args: cb_args,
                token,
            } => {
                // Release `core_lock` before invoking guest callback code so nested
                // `handle_dispatch` calls on this thread never deadlock and other threads run.
                drop(guard);
                let cb_res = call_guest_inner(ctx, address, &cb_args);
                guard = host.enter_host(ctx)?;
                match cb_res {
                    Ok(cb_result) => {
                        outcome = unsafe {
                            let core = host.core_mut();
                            let _ = core.kernel.set_thread(tid);
                            core.kernel
                                .resume_call(&mut core.process, token, cb_result)
                                .map_err(|e| format_api_error(binding, args, return_addr, e))?
                        };
                    }
                    Err(err) => {
                        unsafe {
                            let core = host.core_mut();
                            let _ = core.kernel.set_thread(tid);
                            core.kernel.cancel_call(token);
                        }
                        return Err(err);
                    }
                }
            }
        }
    }
}

fn dispatch_exception<'a, C: GuestThreadCtx>(
    ctx: &mut C,
    host: &'a Arc<SharedHost>,
    tid: u32,
    api_id: u32,
    args: &[u32],
    mut guard: HostGuard<'a>,
) -> ExecResult<()> {
    let regs_u32 = ctx.snapshot_regs_u32();
    let mut action = unsafe {
        let core = host.core_mut();
        core.kernel
            .begin_exception(&mut core.process, api_id, args, &regs_u32)
            .map_err(|e| ExecError::Other(format!("begin_exception: {e}")))?
    };

    loop {
        match action {
            ExceptionAction::Complete { registers } => {
                for (i, &val) in registers.iter().enumerate() {
                    ctx.set_reg(i, val as i32);
                }
                drop(guard);
                return Ok(());
            }
            ExceptionAction::Invoke {
                token,
                address,
                registers,
            } => {
                for (i, &val) in registers.iter().enumerate() {
                    ctx.set_reg(i, val as i32);
                }
                ctx.sync_memory()?;
                drop(guard);

                let run_res = ctx.run_at(address);
                guard = host.enter_host(ctx)?;
                match run_res {
                    Ok(()) => {
                        let next_regs = ctx.snapshot_regs_u32();
                        action = unsafe {
                            let core = host.core_mut();
                            let _ = core.kernel.set_thread(tid);
                            core.kernel
                                .resume_exception(&mut core.process, token, &next_regs)
                                .map_err(|e| ExecError::Other(format!("resume_exception: {e}")))?
                        };
                    }
                    Err(err) => {
                        unsafe {
                            let core = host.core_mut();
                            let _ = core.kernel.set_thread(tid);
                            core.kernel.cancel_exception(token);
                        }
                        return Err(err);
                    }
                }
            }
        }
    }
}

fn pump_media_timers<C: GuestThreadCtx>(
    ctx: &mut C,
    host: &Arc<SharedHost>,
    tid: u32,
) -> ExecResult<()> {
    let now_ms = {
        let _guard = host.enter_host(ctx)?;
        unsafe { host.monotonic_ms_locked() }
    };
    loop {
        let cb_opt = {
            let _guard = host.enter_host(ctx)?;
            unsafe {
                let core = host.core_mut();
                let _ = core.kernel.set_thread(tid);
                core.kernel
                    .next_media_timer(now_ms)
                    .map_err(|e| ExecError::Other(format!("next_media_timer: {e}")))?
            }
        };
        let Some(cb) = cb_opt else {
            return Ok(());
        };
        let _ = call_guest_inner(ctx, cb.address, &cb.args)?;
    }
}

/// Re-entrantly invoke a guest stdcall function (`WndProc`, `Enum*`, WinMM timer, `DllMain`)
/// saving and restoring all 16 registers and `fpuControl`.
fn call_guest_inner<C: GuestThreadCtx>(
    ctx: &mut C,
    address: u32,
    args: &[u32],
) -> ExecResult<u32> {
    let host = ctx.host();

    let saved = ctx.snapshot_regs_i32();
    let saved_fpu = ctx.get_fpu_control();
    let original_stack = saved[4] as u32;
    let new_stack = original_stack.wrapping_sub((args.len() as u32 + 1) * 4);

    host.shared_mem
        .write_u32(new_stack, 0)
        .map_err(|e| ExecError::Other(format!("callback push ret @ {new_stack:#x}: {e}")))?;
    for (i, &arg) in args.iter().enumerate() {
        host.shared_mem
            .write_u32(new_stack.wrapping_add((i as u32 + 1) * 4), arg)
            .map_err(|e| ExecError::Other(format!("callback push arg[{i}]: {e}")))?;
    }

    ctx.set_reg(4, new_stack as i32); // esp
    ctx.set_reg(13, 0); // resume_next
    ctx.set_reg(14, 0); // actual_return
    ctx.sync_memory()?;

    let call_res = ctx.run_at(address);

    let result = match call_res {
        Ok(()) => {
            let eax = ctx.get_reg(0) as u32;
            let post_esp = ctx.get_reg(4) as u32;
            if post_esp != original_stack {
                Err(ExecError::Other(format!(
                    "Guest callback {address:#x} returned with unbalanced stack (got {post_esp:#x}, expected {original_stack:#x})"
                )))
            } else {
                Ok(eax)
            }
        }
        Err(err) => Err(err),
    };

    // Always restore saved register frame and FPU control word.
    for (i, &val) in saved.iter().enumerate() {
        ctx.set_reg(i, val);
    }
    if let Some(val) = saved_fpu {
        ctx.set_fpu_control(val);
    }

    result
}

fn format_api_error(
    binding: &Binding,
    args: &[u32],
    return_addr: u32,
    error: sims_runtime::Error,
) -> ExecError {
    let args_str = args
        .iter()
        .map(|v| format!("{v:#x}"))
        .collect::<Vec<_>>()
        .join(",");
    ExecError::Other(format!(
        "{}: {error}; args={args_str} (caller {return_addr:#x})",
        binding.label
    ))
}

fn plan_frame_pace(
    next_deadline: &mut Option<Instant>,
    now: Instant,
    interval: Duration,
) -> Option<Instant> {
    let deadline = match *next_deadline {
        Some(dl) => dl,
        None => {
            *next_deadline = Some(now + interval);
            return None;
        }
    };
    if now >= deadline {
        // Frame ran longer than the cap interval: advance cleanly with zero catch-up burst.
        *next_deadline = Some(now + interval);
        return None;
    }
    Some(deadline)
}

fn advance_frame_deadline(deadline: Instant, after: Instant, interval: Duration) -> Instant {
    let next = deadline + interval;
    if after > next {
        after + interval
    } else {
        next
    }
}

fn wall_time_ms(kind: &str) -> f64 {
    let utc_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
        * 1000.0;
    if kind == "local" {
        let now_secs = (utc_ms / 1000.0) as libc::time_t;
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        unsafe {
            libc::localtime_r(&now_secs, &mut tm);
        }
        utc_ms + (tm.tm_gmtoff as f64) * 1000.0
    } else {
        utc_ms
    }
}

#[cfg(test)]
mod frame_pacer_tests {
    use super::*;

    #[test]
    fn paces_fast_frames_to_exact_cap_without_drift() {
        let interval = Duration::from_secs_f64(1.0 / 30.0);
        let t0 = Instant::now();
        let mut next_dl: Option<Instant> = None;

        // Frame 0 initializes the deadline without sleeping.
        assert_eq!(plan_frame_pace(&mut next_dl, t0, interval), None);
        assert_eq!(next_dl, Some(t0 + interval));

        // Simulate 30 fast frames (each renders in 5 ms + 0.5 ms OS wake jitter + 0.5 ms bg thread).
        let mut now = t0;
        for _ in 0..30 {
            now += Duration::from_millis(5);
            let dl = plan_frame_pace(&mut next_dl, now, interval)
                .expect("fast frame under 30 FPS cap must sleep until deadline");
            // Wake slightly past deadline (simulating Linux timer slack + tid=2 handoff).
            let after = dl + Duration::from_micros(500);
            next_dl = Some(advance_frame_deadline(dl, after, interval));
            now = after;
        }
        let total = now.duration_since(t0).as_secs_f64();
        let fps = 30.0 / total;
        assert!(
            (29.5..=30.5).contains(&fps),
            "expected ~30.0 FPS over 30 paced frames, got {fps:.2} FPS (total={total:.4}s)"
        );
    }

    #[test]
    fn overrunning_frame_or_lot_load_has_zero_sleep_and_zero_catchup_burst() {
        let interval = Duration::from_secs_f64(1.0 / 30.0);
        let t0 = Instant::now();
        let mut next_dl = Some(t0 + interval);

        // Simulate a 500 ms synchronous Lot loading stall.
        let after_load = t0 + Duration::from_millis(500);
        assert_eq!(plan_frame_pace(&mut next_dl, after_load, interval), None);
        assert_eq!(next_dl, Some(after_load + interval));

        // The very next fast frame (4 ms later) must still wait a full interval (no catch-up burst).
        let next_fast = after_load + Duration::from_millis(4);
        let dl = plan_frame_pace(&mut next_dl, next_fast, interval)
            .expect("fast frame after stall must still be capped");
        assert_eq!(dl, after_load + interval);
    }

    #[test]
    fn long_preemption_during_sleep_resets_phase_cleanly() {
        let interval = Duration::from_secs_f64(1.0 / 30.0);
        let t0 = Instant::now();
        let dl = t0 + interval;
        // Suppose background thread / OS preempted us for 80 ms past `dl`.
        let after = dl + Duration::from_millis(80);
        let next = advance_frame_deadline(dl, after, interval);
        assert_eq!(next, after + interval);
    }

    #[test]
    fn multi_blt_dirty_rects_coalesce_and_pace_once_per_game_frame() {
        // Simulate 30 game frames where each game frame issues 3 primary-surface `Surface_Blt`
        // calls 0.2 ms apart (world + HUD + tooltip), followed by `PeekMessageA(0)`.
        let interval = Duration::from_secs_f64(1.0 / 30.0);
        let min_publish = Duration::from_millis(10);
        let t0 = Instant::now();
        let mut now = t0;
        let mut last_publish: Option<Instant> = None;
        let mut next_dl: Option<Instant> = None;
        let mut pending_pace = false;
        let mut published_frames = 0u32;

        // Warmup frame 0 + 30 paced game frames.
        for _game_frame in 0..31 {
            // Render work (3 ms) before dirty-rect blits.
            now += Duration::from_millis(3);
            for _blt in 0..3 {
                now += Duration::from_micros(200);
                let accept = match last_publish {
                    None => true,
                    Some(lp) => now.saturating_duration_since(lp) >= min_publish,
                };
                if accept {
                    if pending_pace {
                        if let Some(dl) = plan_frame_pace(&mut next_dl, now, interval) {
                            now = dl;
                            next_dl = Some(advance_frame_deadline(dl, now, interval));
                        }
                    }
                    last_publish = Some(now);
                    published_frames += 1;
                    pending_pace = true;
                }
            }
            // Idle message-pump boundary (`PeekMessageA` returning 0).
            if pending_pace {
                pending_pace = false;
                if let Some(dl) = plan_frame_pace(&mut next_dl, now, interval) {
                    now = dl;
                    next_dl = Some(advance_frame_deadline(dl, now, interval));
                }
            }
        }
        // Frame 0 doesn't sleep so the first 1-2 ultra-fast warmup frames may coalesce within
        // `min_publish = 10 ms`; steady state must publish 1 frame per multi-Blt game tick (~30 FPS)
        // rather than double-sleeping to 10–15 FPS.
        let total = now.duration_since(t0).as_secs_f64();
        let fps = f64::from(published_frames.saturating_sub(1)) / total;
        assert!(
            published_frames >= 28 && (29.0..=31.0).contains(&fps),
            "expected ~30 FPS (1 pace per multi-Blt frame), got {fps:.2} FPS (published={published_frames}, total={total:.4}s)"
        );
    }

    #[test]
    fn tight_loop_without_peek_message_still_caps_and_coalesces() {
        // Simulate an inner animation loop that never hits `PeekMessageA(0)` and issues
        // 2 `Surface_Blt`s per 12 ms tick. Pre-publish fallback must cap at 30 FPS AND
        // keep the 2nd Blt coalesced because `last_publish` is stamped after sleep.
        let interval = Duration::from_secs_f64(1.0 / 30.0);
        let min_publish = Duration::from_millis(10);
        let t0 = Instant::now();
        let mut now = t0;
        let mut last_publish: Option<Instant> = None;
        let mut next_dl: Option<Instant> = None;
        let mut pending_pace = false;
        let mut published_frames = 0u32;

        for _tick in 0..31 {
            now += Duration::from_millis(12);
            for _blt in 0..2 {
                now += Duration::from_micros(200);
                let accept = match last_publish {
                    None => true,
                    Some(lp) => now.saturating_duration_since(lp) >= min_publish,
                };
                if accept {
                    if pending_pace {
                        if let Some(dl) = plan_frame_pace(&mut next_dl, now, interval) {
                            now = dl;
                            next_dl = Some(advance_frame_deadline(dl, now, interval));
                        }
                    }
                    last_publish = Some(now);
                    published_frames += 1;
                    pending_pace = true;
                }
            }
        }
        let total = now.duration_since(t0).as_secs_f64();
        let fps = f64::from(published_frames.saturating_sub(1)) / total;
        assert!(
            published_frames == 31 && (29.0..=31.0).contains(&fps),
            "expected 31 published frames at ~30 FPS, got published={published_frames}, fps={fps:.2}"
        );
    }

    #[test]
    fn cooperative_pacing_holds_30fps_under_50hz_bg_thread_contention() {
        use std::sync::atomic::{AtomicBool, AtomicU32};

        let turn_lock = Arc::new(Mutex::new(TurnState {
            active_thread: Some(1),
            ready_queue: VecDeque::new(),
            completed_waits: HashMap::new(),
            parked_threads: HashMap::new(),
            active_worker_count: 1,
            abort_reason: None,
        }));
        let turn_cv = Arc::new(Condvar::new());
        let done = Arc::new(AtomicBool::new(false));
        let bg_runs = Arc::new(AtomicU32::new(0));

        // Spawn a background thread simulating `tid=2` audio streaming waking at ~50 Hz.
        let lock_bg = Arc::clone(&turn_lock);
        let cv_bg = Arc::clone(&turn_cv);
        let done_bg = Arc::clone(&done);
        let runs_bg = Arc::clone(&bg_runs);
        let bg = thread::spawn(move || {
            while !done_bg.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(18));
                if done_bg.load(Ordering::Acquire) {
                    break;
                }
                // Acquire cooperative turn as tid=2.
                {
                    let mut st = lock_bg.lock().unwrap();
                    if st.active_thread.is_none() && st.ready_queue.is_empty() {
                        st.active_thread = Some(2);
                    } else {
                        if !st.ready_queue.contains(&2) {
                            st.ready_queue.push_back(2);
                        }
                        while st.active_thread != Some(2) {
                            if st.active_thread.is_none() && st.ready_queue.front() == Some(&2) {
                                st.ready_queue.pop_front();
                                st.active_thread = Some(2);
                                break;
                            }
                            st = cv_bg.wait(st).unwrap();
                        }
                    }
                }
                runs_bg.fetch_add(1, Ordering::Relaxed);
                // Short 0.5 ms audio refill work.
                thread::sleep(Duration::from_micros(500));
                // Release turn.
                {
                    let mut st = lock_bg.lock().unwrap();
                    if st.active_thread == Some(2) {
                        st.active_thread = st.ready_queue.pop_front();
                        cv_bg.notify_all();
                    }
                }
            }
        });

        let interval = Duration::from_secs_f64(1.0 / 30.0);
        let mut next_dl: Option<Instant> = None;
        let t0 = Instant::now();
        let frames = 12u32; // ~0.40s wall time
        for _ in 0..=frames {
            // Simulate fast 2 ms Neighborhood/Pause render.
            thread::sleep(Duration::from_millis(2));
            let now = Instant::now();
            if let Some(deadline) = plan_frame_pace(&mut next_dl, now, interval) {
                loop {
                    let cur = Instant::now();
                    if cur >= deadline {
                        break;
                    }
                    let chunk = deadline
                        .saturating_duration_since(cur)
                        .min(Duration::from_millis(8));
                    {
                        let mut st = turn_lock.lock().unwrap();
                        if st.active_thread == Some(1) {
                            st.active_thread = st.ready_queue.pop_front();
                            turn_cv.notify_all();
                        }
                        let _ = turn_cv.wait_timeout(st, chunk).unwrap();
                    }
                    // Re-acquire turn as tid=1.
                    let mut st = turn_lock.lock().unwrap();
                    if st.active_thread.is_none() && st.ready_queue.is_empty() {
                        st.active_thread = Some(1);
                    } else if st.active_thread != Some(1) {
                        if !st.ready_queue.contains(&1) {
                            st.ready_queue.push_back(1);
                        }
                        while st.active_thread != Some(1) {
                            if st.active_thread.is_none() && st.ready_queue.front() == Some(&1) {
                                st.ready_queue.pop_front();
                                st.active_thread = Some(1);
                                break;
                            }
                            st = turn_cv.wait(st).unwrap();
                        }
                    }
                }
                let after = Instant::now();
                next_dl = Some(advance_frame_deadline(deadline, after, interval));
            }
        }
        let elapsed = t0.elapsed().as_secs_f64();
        done.store(true, Ordering::Release);
        {
            let mut st = turn_lock.lock().unwrap();
            st.active_thread = None;
            turn_cv.notify_all();
        }
        bg.join().unwrap();

        let fps = f64::from(frames) / elapsed;
        let bg_count = bg_runs.load(Ordering::Relaxed);
        assert!(
            (26.0..=31.5).contains(&fps),
            "expected ~30 FPS under 50 Hz bg contention, got {fps:.2} FPS (elapsed={elapsed:.4}s)"
        );
        assert!(
            bg_count >= 10,
            "expected bg thread tid=2 to run freely during 30 FPS pacing, only ran {bg_count} times"
        );
    }

    #[test]
    fn modal_dialog_guard_reads_g_win_mgr_modal_slots() {
        let mem = SharedGuestMemory::new(16 * 1024 * 1024).unwrap();
        mem.ensure_bytes(10 * 1024 * 1024).unwrap();

        let win_mgr = 0x0080_0000u32;
        let obj_cur = 0x0081_0000u32;
        let obj_root = 0x0082_0000u32;

        // 1. gWinMgr == 0 (uninitialized) -> not transient modal.
        mem.write_u32(G_WIN_MGR_PTR, 0).unwrap();
        assert!(!is_transient_modal_open(&mem));
        assert_eq!(active_modal_vtable(&mem), 0);

        // 2. gWinMgr valid, both modal slots 0 (In-Lot) -> allowed.
        mem.write_u32(G_WIN_MGR_PTR, win_mgr).unwrap();
        mem.write_u32(win_mgr + G_WIN_MGR_MODAL_CUR_OFF, 0).unwrap();
        mem.write_u32(win_mgr + G_WIN_MGR_MODAL_ROOT_OFF, 0).unwrap();
        assert!(!is_transient_modal_open(&mem));
        assert_eq!(active_modal_vtable(&mem), 0);

        // 3. Top-level neighborhood/town maps via DoModal -> ALLOWED!
        for nhood_vt in [0x0067_0714u32, 0x0067_0564u32] {
            mem.write_u32(obj_cur, nhood_vt).unwrap();
            mem.write_u32(win_mgr + G_WIN_MGR_MODAL_CUR_OFF, obj_cur).unwrap();
            mem.write_u32(win_mgr + G_WIN_MGR_MODAL_ROOT_OFF, obj_cur).unwrap();
            assert!(!is_transient_modal_open(&mem));
            assert_eq!(active_modal_vtable(&mem), nhood_vt);
        }

        // 4. cWinPickFamily (0x0067_0c70) active in +0x24 -> BLOCKED!
        mem.write_u32(obj_cur, 0x0067_0c70).unwrap();
        mem.write_u32(win_mgr + G_WIN_MGR_MODAL_CUR_OFF, obj_cur).unwrap();
        mem.write_u32(win_mgr + G_WIN_MGR_MODAL_ROOT_OFF, 0).unwrap();
        assert!(is_transient_modal_open(&mem));

        // 5. cWinDesignFamily (0x0066_fd08) active in +0x24 -> BLOCKED!
        mem.write_u32(obj_cur, 0x0066_fd08).unwrap();
        assert!(is_transient_modal_open(&mem));

        // 6. cTSWinMsgBox (0x0067_41a4) active in +0x28 -> BLOCKED!
        mem.write_u32(obj_cur, 0x0067_0714).unwrap(); // cWinNeighborhood in +0x24
        mem.write_u32(obj_root, 0x0067_41a4).unwrap(); // MsgBox in +0x28
        mem.write_u32(win_mgr + G_WIN_MGR_MODAL_ROOT_OFF, obj_root).unwrap();
        assert!(is_transient_modal_open(&mem));

        // 7. Return back to cWinNeighborhood (0x0067_0714) -> ALLOWED!
        mem.write_u32(win_mgr + G_WIN_MGR_MODAL_CUR_OFF, obj_cur).unwrap();
        mem.write_u32(win_mgr + G_WIN_MGR_MODAL_ROOT_OFF, obj_cur).unwrap();
        assert!(!is_transient_modal_open(&mem));
    }

    #[test]
    fn virtual_clock_pause_keeps_monotonic_time_across_snapshot_stall() {
        let offset = 10_000.0;
        let mut last = offset;
        let mut pause = 0.0;

        // Normal advance to +500 ms.
        let t1 = advance_virtual_clock_ms(offset, 500.0, pause, &mut last);
        assert_eq!(t1, 10_500.0);

        // Snapshot writes for 1,800 ms wall time -> clock_pause_ms absorbs exact stall.
        pause += 1_800.0;
        let t2 = advance_virtual_clock_ms(offset, 2_300.0, pause, &mut last);
        assert_eq!(t2, 10_500.0);

        // Even if measured elapsed is slightly noisy (< last_mono_ms), clock stays monotonic.
        let t3 = advance_virtual_clock_ms(offset, 2_295.0, pause, &mut last);
        assert_eq!(t3, 10_500.0);

        // Next 20 ms advances cleanly from 10_500 -> 10_520.
        let t4 = advance_virtual_clock_ms(offset, 2_320.0, pause, &mut last);
        assert_eq!(t4, 10_520.0);
    }

    #[test]
    fn cold_boot_slice_tuning_preserves_post_boot_defaults() {
        assert_eq!(ColdBootMode::parse("smooth"), ColdBootMode::Smooth);
        assert_eq!(ColdBootMode::parse("BALANCED"), ColdBootMode::Balanced);
        assert_eq!(ColdBootMode::parse("fast"), ColdBootMode::Fast);
        assert_eq!(ColdBootMode::parse("unknown"), ColdBootMode::Fast);

        assert_eq!(thread_slice_ms(1, false, ColdBootMode::Fast), SLICE_MS);
        assert_eq!(thread_slice_ms(2, false, ColdBootMode::Fast), POST_BOOT_BG_SLICE_MS);
        assert_eq!(thread_slice_ms(1, false, ColdBootMode::Balanced), 12);
        assert_eq!(thread_slice_ms(2, false, ColdBootMode::Balanced), 20);
        assert_eq!(thread_slice_ms(1, false, ColdBootMode::Smooth), 16);
        assert_eq!(thread_slice_ms(2, false, ColdBootMode::Smooth), 8);

        for mode in [ColdBootMode::Fast, ColdBootMode::Balanced, ColdBootMode::Smooth] {
            assert_eq!(thread_slice_ms(1, true, mode), SLICE_MS);
            assert_eq!(thread_slice_ms(2, true, mode), POST_BOOT_BG_SLICE_MS);
        }
    }

    #[test]
    fn shared_mem_interlocked_atomics_are_race_free_under_parallel_contention() {
        let mem = SharedGuestMemory::new(16 * 1024 * 1024).unwrap();
        let addr_inc = 0x0010_0000u32;
        let addr_cas = 0x0010_0004u32;
        mem.write_u32(addr_inc, 0).unwrap();
        mem.write_u32(addr_cas, 0).unwrap();

        // Unaligned addresses must return None so caller falls back safely.
        assert_eq!(mem.fetch_add_atomic_u32(addr_inc + 1, 1, Ordering::SeqCst), None);
        assert_eq!(mem.fetch_sub_atomic_u32(addr_inc + 2, 1, Ordering::SeqCst), None);
        assert_eq!(
            mem.compare_exchange_atomic_u32(addr_inc + 3, 0, 1, Ordering::SeqCst, Ordering::SeqCst),
            None
        );

        let threads = 4u32;
        let iters = 25_000u32;
        let mut handles = Vec::new();
        for _ in 0..threads {
            let m = Arc::clone(&mem);
            handles.push(thread::spawn(move || {
                for _ in 0..iters {
                    m.fetch_add_atomic_u32(addr_inc, 1, Ordering::SeqCst).unwrap();
                    loop {
                        let cur = m.load_atomic_u32(addr_cas, Ordering::SeqCst).unwrap();
                        let prev = m
                            .compare_exchange_atomic_u32(
                                addr_cas,
                                cur,
                                cur.wrapping_add(1),
                                Ordering::SeqCst,
                                Ordering::SeqCst,
                            )
                            .unwrap();
                        if prev == cur {
                            break;
                        }
                    }
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(mem.load_atomic_u32(addr_inc, Ordering::SeqCst), Some(threads * iters));
        assert_eq!(mem.load_atomic_u32(addr_cas, Ordering::SeqCst), Some(threads * iters));

        // Verify fetch_sub decrements accurately.
        let prev = mem
            .fetch_sub_atomic_u32(addr_inc, threads * iters, Ordering::SeqCst)
            .unwrap();
        assert_eq!(prev, threads * iters);
        assert_eq!(mem.load_atomic_u32(addr_inc, Ordering::SeqCst), Some(0));
    }
}
