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
use anyhow::Result;
use sims_compiler::ModuleMetadata;
use sims_runtime::kernel::{ExceptionAction, ExecutionDescriptor, Kernel, ScheduleOutcome};
use sims_runtime::{CallOutcome, Process};
use std::cell::UnsafeCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use wasmtime::{
    AsContextMut, Caller, Engine, Func, Global, GlobalType, Instance, Linker, Memory, MemoryType,
    Module, Mutability, Ref, RefType, Store, StoreContextMut, Table, TableType, TypedFunc, Val,
    ValType,
};

/// Cooperative execution slice for main thread before polling host services (audio/events).
const SLICE_MS: u64 = 8;
const WAIT_POLL_MS: u64 = 5;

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

/// Shared host state accessible by all guest thread `Store`s.
pub struct SharedHost {
    pub engine: Engine,
    pub module: Module,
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
    turn_lock: Mutex<TurnState>,
    turn_cv: Condvar,
    core: UnsafeCell<RuntimeCore>,
}

unsafe impl Send for SharedHost {}
unsafe impl Sync for SharedHost {}

impl SharedHost {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        engine: Engine,
        module: Module,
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
        Arc::new(Self {
            engine,
            module,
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
            turn_lock: Mutex::new(TurnState {
                active_thread: None,
                ready_queue: VecDeque::new(),
                completed_waits: HashMap::new(),
                parked_threads: HashMap::new(),
                active_worker_count: 0,
                abort_reason: None,
            }),
            turn_cv: Condvar::new(),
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
        let mut st = self.turn_lock.lock().unwrap();
        if st.abort_reason.is_none() {
            st.abort_reason = Some(msg);
        }
        self.turn_cv.notify_all();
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
    unsafe fn pace_guest_frame(self: &Arc<Self>, tid: u32) -> wasmtime::Result<()> {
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

    pub fn check_abort(&self) -> wasmtime::Result<()> {
        if self.is_aborted() {
            let reason = self
                .turn_lock
                .lock()
                .unwrap()
                .abort_reason
                .clone()
                .unwrap_or_else(|| "shutdown".into());
            return Err(wasmtime::Error::new(GuestAborted(reason)));
        }
        Ok(())
    }

    /// Acquire exclusive cooperative turn for `thread_id`.
    pub fn acquire_turn(&self, thread_id: u32) -> wasmtime::Result<()> {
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
                return Err(wasmtime::Error::new(GuestAborted(reason)));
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
    unsafe fn service_host_locked(self: &Arc<Self>, current_tid: u32) -> wasmtime::Result<()> {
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
            if host.acquire_turn(tid).is_ok() {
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
        unsafe {
            let core = self.core_mut();
            if let Err(e) = core.storage.compact_if_large(&mut core.kernel) {
                eprintln!("[storage] shutdown flush warning: {e}");
            }
        }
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
}

fn get_reg(regs: &[Global; 16], ctx: &mut StoreContextMut<'_, ThreadStoreData>, idx: usize) -> i32 {
    match regs[idx].get(ctx) {
        Val::I32(v) => v,
        _ => 0,
    }
}

fn snapshot_regs_i32(
    regs: &[Global; 16],
    ctx: &mut StoreContextMut<'_, ThreadStoreData>,
) -> [i32; 16] {
    let mut out = [0i32; 16];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = get_reg(regs, ctx, i);
    }
    out
}

fn snapshot_regs_u32(
    regs: &[Global; 16],
    ctx: &mut StoreContextMut<'_, ThreadStoreData>,
) -> [u32; 16] {
    let mut out = [0u32; 16];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = get_reg(regs, ctx, i) as u32;
    }
    out
}

struct ThreadExecution {
    store: Store<ThreadStoreData>,
    run: TypedFunc<i32, ()>,
    run_at: TypedFunc<i32, ()>,
}

fn create_thread_execution(
    host: &Arc<SharedHost>,
    thread_id: u32,
    teb: u32,
    stack_base: u32,
) -> Result<ThreadExecution> {
    let mut store = Store::new(
        &host.engine,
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
        },
    );

    let mem_ty = MemoryType::new(INITIAL_PAGES, Some(MAX_PAGES))
        .map_err(|e| anyhow::anyhow!("MemoryType::new: {e:?}"))?;
    let memory = Memory::new(&mut store, mem_ty)
        .map_err(|e| anyhow::anyhow!("Memory::new: {e:?}"))?;
    host.shared_mem.sync_store_memory(store.as_context_mut(), &memory)?;

    let table_len = host.metadata.tramp_base + TRAMPOLINE_CAPACITY;
    let table_ty = TableType::new(RefType::FUNCREF, table_len, None)
        .map_err(|e| anyhow::anyhow!("TableType::new: {e:?}"))?;
    let table = Table::new(&mut store, table_ty, Ref::Func(None))
        .map_err(|e| anyhow::anyhow!("Table::new({table_len}): {e:?}"))?;

    let mut init_values = [0i32; 16];
    let mut regs_vec = Vec::with_capacity(16);
    for (i, &name) in REGISTER_NAMES.iter().enumerate() {
        let init = match name {
            "esp" => stack_base.wrapping_sub(16) as i32,
            "fp_top" => 7,
            "teb_base" => teb as i32,
            _ => 0,
        };
        init_values[i] = init;
        let g = Global::new(
            &mut store,
            GlobalType::new(ValType::I32, Mutability::Var),
            Val::I32(init),
        )
        .map_err(|e| anyhow::anyhow!("Global::new({name}): {e:?}"))?;
        regs_vec.push(g);
    }
    let regs: [Global; 16] = regs_vec.try_into().unwrap();

    // Populate Store data before instantiation.
    {
        let data = store.data_mut();
        data.memory = Some(memory);
        data.regs = Some(regs);
    }

    let mut linker = Linker::<ThreadStoreData>::new(&host.engine);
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
            handle_dispatch(&mut caller, slot as u32)
        },
    );
    let block_trace_fn = Func::wrap(
        &mut store,
        |mut caller: Caller<'_, ThreadStoreData>, guest_va: i32| -> wasmtime::Result<()> {
            handle_checkpoint(&mut caller, guest_va as u32)
        },
    );
    let native_kernel_fn = Func::wrap(
        &mut store,
        |mut caller: Caller<'_, ThreadStoreData>, op: i32, a0: i32, a1: i32, a2: i32| -> i32 {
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
        .instantiate(&mut store, &host.module)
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
    }

    Ok(ThreadExecution { store, run, run_at })
}

/// Execute main guest thread (thread 1): initialize DLLs (`gimex.dll`, `ijl10.dll`)
/// and invoke `Sims.exe` entry point (`run(metadata.entry)`).
pub fn run_main_thread(host: &Arc<SharedHost>, images: &[ModuleMetadata]) -> Result<()> {
    host.acquire_turn(1)
        .map_err(|e| anyhow::anyhow!("acquire main turn: {e:?}"))?;

    let mut exec = create_thread_execution(host, 1, MAIN_TEB, MAIN_STACK_BASE)?;

    // 1. Initialize loaded DLLs in topological dependency order (`DllMain(base, DLL_PROCESS_ATTACH, 0)`).
    for (name, base, entry) in initialization_order(images) {
        println!("[boot] initializing {name} @ {entry:#010x} (base {base:#010x})...");
        let ok = call_guest_on_store(
            &mut exec.store,
            exec.run_at.clone(),
            entry,
            &[base, 1, 0],
        )
        .map_err(|e| anyhow::anyhow!("DLL init {name} failed: {e:?}"))?;
        if ok == 0 {
            anyhow::bail!("DLL initialization returned FALSE for {name}");
        }
    }

    println!(
        "[boot] entering Sims.exe @ {:#010x} ({} functions, {} bindings)...",
        host.metadata.entry,
        host.metadata.func_count,
        host.imports.bindings.len()
    );

    let main_mem = exec.store.data().memory();
    host.shared_mem
        .sync_store_memory(exec.store.as_context_mut(), &main_mem)?;

    let entry = host.metadata.entry as i32;
    let result = exec.run.call(&mut exec.store, entry);

    host.release_turn(1, false);

    match result {
        Ok(()) => {
            println!("[guest] main entry returned cleanly.");
            Ok(())
        }
        Err(err) => {
            if let Some(exit) = err.downcast_ref::<GuestThreadExit>() {
                println!("[guest] main thread exited cleanly with code {}", exit.0);
                return Ok(());
            }
            if let Some(abort) = err.downcast_ref::<GuestAborted>() {
                println!("[guest] stopped: {}", abort.0);
                return Ok(());
            }
            let mut ctx = exec.store.as_context_mut();
            let reg_handles = ctx.data().regs();
            let trap_va = get_reg(&reg_handles, &mut ctx, 11) as u32;
            let call_target = get_reg(&reg_handles, &mut ctx, 12) as u32;
            let esp = get_reg(&reg_handles, &mut ctx, 4) as u32;
            let last_slot = ctx.data().last_call_slot;
            let last = last_slot
                .checked_sub(16)
                .and_then(|i| host.imports.bindings.get(i as usize))
                .map(|b| b.label.as_str())
                .unwrap_or("<none>");
            Err(anyhow::anyhow!(
                "guest execution failed: {err:?}; last={last}, trap_va={trap_va:#x}, target={call_target:#x}, esp={esp:#x}"
            ))
        }
    }
}

fn run_worker_thread(host: &Arc<SharedHost>, desc: ExecutionDescriptor) -> Result<u32> {
    host.acquire_turn(desc.id)
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let mut exec = create_thread_execution(host, desc.id, desc.teb, desc.stack_base)?;
    let res = call_guest_on_store(
        &mut exec.store,
        exec.run_at,
        desc.entry,
        &[desc.parameter],
    );
    host.release_turn(desc.id, false);
    match res {
        Ok(code) => Ok(code),
        Err(err) => {
            if let Some(exit) = err.downcast_ref::<GuestThreadExit>() {
                Ok(exit.0)
            } else if err.downcast_ref::<GuestAborted>().is_some() {
                Ok(0)
            } else {
                Err(anyhow::anyhow!("{err:?}"))
            }
        }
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
    restore_thread_regs(&mut exec.store, &main_snap);
    let main_mem = exec.store.data().memory();
    host.shared_mem
        .sync_store_memory(exec.store.as_context_mut(), &main_mem)?;
    exec.store.data_mut().synced_committed = host.shared_mem.committed_bytes();

    println!(
        "[snapshot] resuming main thread (tid=1) @ {:#010x} (esp={:#010x})...",
        main_snap.resume_va, main_snap.regs[4] as u32
    );

    let result = run_resumed_loop(host, resume_map, &mut exec, main_snap.resume_va);
    host.release_turn(1, false);

    match result {
        Ok(()) => {
            println!("[guest] resumed main thread returned cleanly.");
            Ok(())
        }
        Err(err) => {
            if let Some(exit) = err.downcast_ref::<GuestThreadExit>() {
                println!("[guest] main thread exited cleanly with code {}", exit.0);
                return Ok(());
            }
            if let Some(abort) = err.downcast_ref::<GuestAborted>() {
                println!("[guest] stopped: {}", abort.0);
                return Ok(());
            }
            Err(anyhow::anyhow!("resumed guest execution failed: {err:?}"))
        }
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
    restore_thread_regs(&mut exec.store, &snap);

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
        let mut ctx = exec.store.as_context_mut();
        let regs = ctx.data().regs();
        let _ = regs[0].set(&mut ctx, Val::I32(wait_val as i32));
        let _ = regs[14].set(&mut ctx, Val::I32(snap.resume_va as i32));
        let new_esp = pw.stack.wrapping_add(4 + pw.stack_args * 4);
        let _ = regs[4].set(&mut ctx, Val::I32(new_esp as i32));
    }

    let mem = exec.store.data().memory();
    host.shared_mem
        .sync_store_memory(exec.store.as_context_mut(), &mem)?;
    exec.store.data_mut().synced_committed = host.shared_mem.committed_bytes();

    let res = run_resumed_loop(host, resume_map, &mut exec, snap.resume_va);
    host.release_turn(tid, false);
    match res {
        Ok(()) => Ok(0),
        Err(err) => {
            if let Some(exit) = err.downcast_ref::<GuestThreadExit>() {
                Ok(exit.0)
            } else if err.downcast_ref::<GuestAborted>().is_some() {
                Ok(0)
            } else {
                Err(anyhow::anyhow!("{err:?}"))
            }
        }
    }
}

fn restore_thread_regs(store: &mut Store<ThreadStoreData>, snap: &ThreadSnapshot) {
    let mut ctx = store.as_context_mut();
    let regs = ctx.data().regs();
    for (i, &val) in snap.regs.iter().enumerate() {
        let _ = regs[i].set(&mut ctx, Val::I32(val));
    }
    if let Some(g) = ctx.data().fpu_control {
        let _ = g.set(&mut ctx, Val::I32(snap.fpu_control));
    }
}

fn run_resumed_loop(
    host: &Arc<SharedHost>,
    resume_map: &ResumeMap,
    exec: &mut ThreadExecution,
    initial_va: u32,
) -> wasmtime::Result<()> {
    let mut next_va = initial_va;
    while next_va != 0 {
        let Some((func_va, block_id)) = resume_map.lookup(next_va) else {
            return Err(wasmtime::Error::msg(format!(
                "ResumeMap missing target VA {next_va:#010x}"
            )));
        };
        {
            let mut ctx = exec.store.as_context_mut();
            let regs = ctx.data().regs();
            let _ = regs[13].set(&mut ctx, Val::I32(block_id)); // resume_next
            let _ = regs[14].set(&mut ctx, Val::I32(0)); // actual_return
        }
        let mem = exec.store.data().memory();
        host.shared_mem
            .sync_store_memory(exec.store.as_context_mut(), &mem)
            .map_err(|e| wasmtime::Error::msg(e.to_string()))?;
        exec.store.data_mut().synced_committed = host.shared_mem.committed_bytes();

        exec.run_at.call(&mut exec.store, func_va as i32)?;

        let mut ctx = exec.store.as_context_mut();
        let regs = ctx.data().regs();
        let ret = get_reg(&regs, &mut ctx, 14) as u32;
        if ret == u32::MAX || ret == 0 {
            break;
        }
        next_va = ret;
    }
    Ok(())
}

/// Cooperative checkpoint invoked from translated guest code (`env.blockTrace`).
fn handle_checkpoint(caller: &mut Caller<'_, ThreadStoreData>, guest_va: u32) -> wasmtime::Result<()> {
    {
        let data = caller.data();
        data.host.profiler.record_checkpoint(data.thread_id, guest_va);
    }
    let now = Instant::now();
    if now < caller.data().slice_deadline {
        if caller.data().host.is_aborted() {
            return caller.data().host.check_abort();
        }
        return Ok(());
    }

    let host = Arc::clone(&caller.data().host);
    let tid = caller.data().thread_id;
    let mem = caller.data().memory();
    host.check_abort()?;

    unsafe {
        host.service_host_locked(tid)?;
    }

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
        host.shared_mem
            .sync_store_memory(caller.as_context_mut(), &mem)
            .map_err(|e| wasmtime::Error::msg(e.to_string()))?;
        unsafe {
            let _ = host.core_mut().kernel.set_thread(tid);
        }
    }

    let slice_ms = if tid > 1 { 50 } else { SLICE_MS };
    caller.data_mut().slice_deadline = Instant::now() + Duration::from_millis(slice_ms);
    Ok(())
}

/// Main Win32 / CPU-helper trampoline dispatcher (`env.dispatch`).
fn handle_dispatch(caller: &mut Caller<'_, ThreadStoreData>, slot: u32) -> wasmtime::Result<()> {
    let host = Arc::clone(&caller.data().host);
    let tid = caller.data().thread_id;
    let mem = caller.data().memory();
    host.check_abort()?;

    // Slots 1..=10: x87 FPU / RDTSC / CPUID helpers (`Process::cpu_helper`).
    if (1..=10).contains(&slot) {
        let mut ctx = caller.as_context_mut();
        let regs_handles = ctx.data().regs();
        let regs = snapshot_regs_i32(&regs_handles, &mut ctx);
        let result = unsafe {
            let now_ms = host.monotonic_ms_locked();
            let core = host.core_mut();
            let _ = core.kernel.set_thread(tid);
            core.process
                .cpu_helper(slot, regs, now_ms)
                .map_err(|e| wasmtime::Error::msg(format!("cpu_helper({slot}): {e}")))?
        };
        for (i, &val) in result.iter().enumerate() {
            let _ = regs_handles[i].set(&mut ctx, Val::I32(val));
        }
        return Ok(());
    }

    let binding_opt = slot
        .checked_sub(16)
        .and_then(|i| host.imports.bindings.get(i as usize));
    let Some(binding) = binding_opt else {
        let mut ctx = caller.as_context_mut();
        let reg_handles = ctx.data().regs();
        let target = get_reg(&reg_handles, &mut ctx, 12) as u32;
        let trap = get_reg(&reg_handles, &mut ctx, 11) as u32;
        let eax = get_reg(&reg_handles, &mut ctx, 0) as u32;
        let esp = get_reg(&reg_handles, &mut ctx, 4) as u32;
        return Err(wasmtime::Error::msg(format!(
            "Unknown guest call slot={slot} target={target:#x} at {trap:#x} (eax={eax:#x}, esp={esp:#x})"
        )));
    };

    let Some(api) = binding.api else {
        let mut ctx = caller.as_context_mut();
        let reg_handles = ctx.data().regs();
        let esp = get_reg(&reg_handles, &mut ctx, 4) as u32;
        let mut words = Vec::with_capacity(5);
        for i in 0..5u32 {
            if let Ok(w) = host.shared_mem.read_u32(esp.wrapping_add(i * 4)) {
                words.push(format!("{w:#x}"));
            }
        }
        return Err(wasmtime::Error::msg(format!(
            "Unimplemented import: {}; return/stack={}",
            binding.label,
            words.join(",")
        )));
    };

    caller.data_mut().last_call_slot = slot;

    // Pump due WinMM media timers before media-flagged APIs (`PeekMessageA`, `GetMessageA`, `mmio*`).
    if api.media {
        pump_media_timers(caller, &host, tid)?;
    }

    // Read guest stack frame: `[esp] = return_addr`, `[esp+4 + i*4] = arg[i]`.
    let stack = {
        let mut ctx = caller.as_context_mut();
        let reg_handles = ctx.data().regs();
        get_reg(&reg_handles, &mut ctx, 4) as u32
    };
    let return_addr = host
        .shared_mem
        .read_u32(stack)
        .map_err(|e| wasmtime::Error::msg(format!("read return addr @ {stack:#x}: {e}")))?;

    let mut args_buf = [0u32; 16];
    let mut arg_len = api.arity as usize;
    for i in 0..arg_len {
        args_buf[i] = host
            .shared_mem
            .read_u32(stack.wrapping_add(4 + (i as u32) * 4))
            .map_err(|e| wasmtime::Error::msg(format!("read arg[{i}] @ {stack:#x}: {e}")))?;
    }
    if api.variadic {
        args_buf[arg_len] = stack.wrapping_add(4 + api.arity * 4);
        arg_len += 1;
    }
    let args = &args_buf[..arg_len];

    // Fast-path for ultra-hot lock-free Interlocked* leaf APIs (~6M calls during boot).
    // Safe because cooperative TurnScheduler guarantees single-threaded guest execution.
    if api.dll == "kernel32.dll" {
        let fast_val = match api.name {
            "InterlockedExchange" => {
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
            "InterlockedIncrement" => {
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
            "InterlockedDecrement" => {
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
            "InterlockedCompareExchange" => {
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
            "EnterCriticalSection" => {
                let acquired = unsafe {
                    let core = host.core_mut();
                    core.kernel
                        .try_enter_critical_section_fast(&mut core.process, tid, args[0])
                };
                if acquired { Some(0) } else { None }
            }
            "LeaveCriticalSection" => {
                let released = unsafe {
                    let core = host.core_mut();
                    core.kernel
                        .try_leave_critical_section_fast(&mut core.process, tid, args[0])
                };
                if released { Some(0) } else { None }
            }
            _ => None,
        };
        if let Some(val) = fast_val {
            let mut ctx = caller.as_context_mut();
            let regs = ctx.data().regs();
            let _ = regs[0].set(&mut ctx, Val::I32(val as i32));
            let _ = regs[14].set(&mut ctx, Val::I32(return_addr as i32));
            let new_esp = stack.wrapping_add(4 + api.stack_args * 4);
            let _ = regs[4].set(&mut ctx, Val::I32(new_esp as i32));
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
            let mut ctx = caller.as_context_mut();
            let regs = ctx.data().regs();
            let _ = regs[0].set(&mut ctx, Val::I32(val as i32));
            let _ = regs[14].set(&mut ctx, Val::I32(return_addr as i32));
            let new_esp = stack.wrapping_add(4 + api.stack_args * 4);
            let _ = regs[4].set(&mut ctx, Val::I32(new_esp as i32));
            host.calls_count.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
    }

    unsafe {
        let core = host.core_mut();
        core.kernel
            .set_thread(tid)
            .map_err(|e| wasmtime::Error::msg(format!("set_thread({tid}): {e}")))?;
    }

    // 1. Exception APIs (`RaiseException`, `RtlUnwind`).
    if api.exception {
        return dispatch_exception(caller, &host, tid, api.id, args);
    }

    // 2. Scheduled blocking/yielding APIs (`Sleep`, `WaitFor*`, `EnterCriticalSection`, `ExitThread`).
    if api.schedule {
        let prof_t0 = host.profiler.is_enabled().then(Instant::now);
        if api.name == "Sleep" && !args.is_empty() {
            host.profiler.record_sleep(args[0]);
        }
        let (value, wait_ns) = dispatch_scheduled(caller, &host, tid, api.id, args, binding, stack, return_addr)?;
        if let Some(t) = prof_t0 {
            let total_ns = t.elapsed().as_nanos() as u64;
            host.profiler.record_api(tid, &binding.label, total_ns.saturating_sub(wait_ns), wait_ns);
        }
        return finish_call(caller, &host, tid, &mem, binding, stack, return_addr, value);
    }

    // 3. Re-entrant callback APIs (`CreateWindowExA`, `DispatchMessageA`, `SendMessageA`, `_initterm`, `Enum*`, ...).
    if api.callback {
        let prof_t0 = host.profiler.is_enabled().then(Instant::now);
        let value = dispatch_callback(caller, &host, tid, api.id, args, binding, return_addr)?;
        if let Some(t) = prof_t0 {
            host.profiler.record_api(tid, &binding.label, t.elapsed().as_nanos() as u64, 0);
        }
        return finish_call(caller, &host, tid, &mem, binding, stack, return_addr, value);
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
                    .map_err(|e| wasmtime::Error::msg(format!("{}: set_wall_time: {e}", binding.label)))?;
            }
            if api.clock {
                let now = host.monotonic_ms_locked();
                core.kernel
                    .set_monotonic_time(now)
                    .map_err(|e| wasmtime::Error::msg(format!("{}: set_monotonic_time: {e}", binding.label)))?;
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

    finish_call(caller, &host, tid, &mem, binding, stack, return_addr, value)
}

#[allow(clippy::too_many_arguments)]
fn finish_call(
    caller: &mut Caller<'_, ThreadStoreData>,
    host: &Arc<SharedHost>,
    tid: u32,
    mem: &Memory,
    binding: &Binding,
    stack: u32,
    return_addr: u32,
    value: u32,
) -> wasmtime::Result<()> {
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
        if api.dll == "ddraw.dll" && host.mailbox.should_accept_frame_with_min(min_publish) {
            if let Some(frame) = core.kernel.take_packed_frame() {
                // Fallback for tight loops that never hit a `PeekMessageA(0)` idle boundary:
                // pace BEFORE publishing so `last_publish` is stamped after sleep and any
                // follow-up dirty-rect `Surface_Blt`s in the same game frame still coalesce.
                if tid == 1 && core.frame_published_since_pace {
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
            && api.name == "PeekMessageA"
            && value == 0
            && core.frame_published_since_pace
        {
            core.frame_published_since_pace = false;
            host.pace_guest_frame(tid)?;
        }
    }

    // Sync Wasmtime `Store` memory view only if linear memory actually grew (`VirtualAlloc`/`HeapAlloc`).
    let committed = host.shared_mem.committed_bytes();
    if caller.data().synced_committed != committed {
        host.shared_mem
            .sync_store_memory(caller.as_context_mut(), mem)
            .map_err(|e| wasmtime::Error::msg(e.to_string()))?;
        caller.data_mut().synced_committed = committed;
    }

    // Publish EAX, actual_return, and adjusted ESP (matching `web/runtime/dispatch.js:finish`).
    let mut ctx = caller.as_context_mut();
    let regs = ctx.data().regs();
    let _ = regs[0].set(&mut ctx, Val::I32(value as i32)); // eax
    let _ = regs[14].set(&mut ctx, Val::I32(return_addr as i32)); // actual_return
    let new_esp = stack.wrapping_add(4 + api.stack_args * 4);
    let _ = regs[4].set(&mut ctx, Val::I32(new_esp as i32)); // esp

    // Warm-start snapshot capture:
    // (A) Manual hotkey (`Select + L2`): capture immediately regardless of screen.
    // (B) Initial capture after cold boot once loader finishes + Neighborhood 1 renders >= 3 frames
    //     with no transient modal dialog open (top-level Neighborhood vtables are allowed).
    // (C) Post-save auto-refresh ~1.2s after a real house/family save (`save_journal.sms1` changed
    //     beyond `options.iff` / cancelled temp files), ONLY when no transient modal dialog is open
    //     (never on Select-A-Family, Create-A-Family, Create-A-Sim, or confirmation dialogs).
    if tid == 1
        && api.name == "PeekMessageA"
        && host.snapshot_cfg.is_some()
        && host.loader_finished.load(Ordering::Acquire)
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
                let main_regs = snapshot_regs_i32(&regs, &mut ctx);
                let fpu_val = ctx
                    .data()
                    .fpu_control
                    .and_then(|g| match g.get(&mut ctx) {
                        Val::I32(v) => Some(v),
                        _ => None,
                    })
                    .unwrap_or(0x027f);
                let main_snap = ThreadSnapshot {
                    thread_id: 1,
                    teb: ctx.data().teb,
                    stack_base: ctx.data().stack_base,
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

fn dispatch_scheduled(
    caller: &mut Caller<'_, ThreadStoreData>,
    host: &Arc<SharedHost>,
    tid: u32,
    api_id: u32,
    args: &[u32],
    binding: &Binding,
    stack: u32,
    return_addr: u32,
) -> wasmtime::Result<(u32, u64)> {
    let outcome = unsafe {
        let now_ms = host.monotonic_ms_locked();
        let core = host.core_mut();
        core.kernel
            .schedule_call(&mut core.process, api_id, args, now_ms)
            .map_err(|e| format_api_error(binding, args, return_addr, e))?
    };

    match outcome {
        ScheduleOutcome::Return { value } => Ok((value, 0)),
        ScheduleOutcome::Exit { code } => Err(wasmtime::Error::new(GuestThreadExit(code))),
        ScheduleOutcome::Wait { token, deadline_ms } => {
            // Record parked thread snapshot for warm-start capture while sleeping.
            if tid > 1 && host.snapshot_cfg.is_some() {
                let mut ctx = caller.as_context_mut();
                let regs_handles = ctx.data().regs();
                let regs = snapshot_regs_i32(&regs_handles, &mut ctx);
                let fpu_val = ctx
                    .data()
                    .fpu_control
                    .and_then(|g| match g.get(&mut ctx) {
                        Val::I32(v) => Some(v),
                        _ => None,
                    })
                    .unwrap_or(0x027f);
                let snap = ThreadSnapshot {
                    thread_id: tid,
                    teb: ctx.data().teb,
                    stack_base: ctx.data().stack_base,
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

                // Check if our wait token has already completed.
                {
                    let mut st = host.turn_lock.lock().unwrap();
                    if let Some(val) = st.completed_waits.remove(&token) {
                        st.parked_threads.remove(&tid);
                        return Ok((val, total_wait_ns));
                    }
                    // Release turn while sleeping so other threads can run.
                    if st.active_thread == Some(tid) {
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

                // Re-acquire turn to re-check wait completion & advance timers.
                if let Err(abort_err) = host.acquire_turn(tid) {
                    host.turn_lock.lock().unwrap().parked_threads.remove(&tid);
                    if host.acquire_turn(tid).is_ok() {
                        unsafe {
                            host.core_mut().kernel.cancel_wait(token);
                        }
                        host.release_turn(tid, false);
                    }
                    return Err(abort_err);
                }

                let mem = caller.data().memory();
                host.shared_mem
                    .sync_store_memory(caller.as_context_mut(), &mem)
                    .map_err(|e| wasmtime::Error::msg(e.to_string()))?;
            }
        }
    }
}

fn dispatch_callback(
    caller: &mut Caller<'_, ThreadStoreData>,
    host: &Arc<SharedHost>,
    tid: u32,
    api_id: u32,
    args: &[u32],
    binding: &Binding,
    return_addr: u32,
) -> wasmtime::Result<u32> {
    let mut outcome = unsafe {
        let core = host.core_mut();
        core.kernel
            .begin_call(&mut core.process, api_id, args)
            .map_err(|e| format_api_error(binding, args, return_addr, e))?
    };

    loop {
        match outcome {
            CallOutcome::Return { value } => return Ok(value),
            CallOutcome::Callback {
                address,
                args: cb_args,
                token,
            } => match call_guest_on_caller(caller, address, &cb_args) {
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
            },
        }
    }
}

fn dispatch_exception(
    caller: &mut Caller<'_, ThreadStoreData>,
    host: &Arc<SharedHost>,
    tid: u32,
    api_id: u32,
    args: &[u32],
) -> wasmtime::Result<()> {
    let regs_u32 = {
        let mut ctx = caller.as_context_mut();
        let reg_handles = ctx.data().regs();
        snapshot_regs_u32(&reg_handles, &mut ctx)
    };
    let mut action = unsafe {
        let core = host.core_mut();
        core.kernel
            .begin_exception(&mut core.process, api_id, args, &regs_u32)
            .map_err(|e| wasmtime::Error::msg(format!("begin_exception: {e}")))?
    };

    let run_at = caller
        .data()
        .run_at
        .clone()
        .expect("runAt initialized before guest execution");
    let mem = caller.data().memory();

    loop {
        match action {
            ExceptionAction::Complete { registers } => {
                let mut ctx = caller.as_context_mut();
                let reg_handles = ctx.data().regs();
                for (i, &val) in registers.iter().enumerate() {
                    let _ = reg_handles[i].set(&mut ctx, Val::I32(val as i32));
                }
                return Ok(());
            }
            ExceptionAction::Invoke {
                token,
                address,
                registers,
            } => {
                {
                    let mut ctx = caller.as_context_mut();
                    let reg_handles = ctx.data().regs();
                    for (i, &val) in registers.iter().enumerate() {
                        let _ = reg_handles[i].set(&mut ctx, Val::I32(val as i32));
                    }
                }
                host.shared_mem
                    .sync_store_memory(caller.as_context_mut(), &mem)
                    .map_err(|e| wasmtime::Error::msg(e.to_string()))?;

                match run_at.call(&mut *caller, address as i32) {
                    Ok(()) => {
                        let next_regs = {
                            let mut ctx = caller.as_context_mut();
                            let reg_handles = ctx.data().regs();
                            snapshot_regs_u32(&reg_handles, &mut ctx)
                        };
                        action = unsafe {
                            let core = host.core_mut();
                            let _ = core.kernel.set_thread(tid);
                            core.kernel
                                .resume_exception(&mut core.process, token, &next_regs)
                                .map_err(|e| wasmtime::Error::msg(format!("resume_exception: {e}")))?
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

fn pump_media_timers(
    caller: &mut Caller<'_, ThreadStoreData>,
    host: &Arc<SharedHost>,
    tid: u32,
) -> wasmtime::Result<()> {
    let now_ms = unsafe { host.monotonic_ms_locked() };
    loop {
        let cb_opt = unsafe {
            let core = host.core_mut();
            let _ = core.kernel.set_thread(tid);
            core.kernel
                .next_media_timer(now_ms)
                .map_err(|e| wasmtime::Error::msg(format!("next_media_timer: {e}")))?
        };
        let Some(cb) = cb_opt else {
            return Ok(());
        };
        let _ = call_guest_on_caller(caller, cb.address, &cb.args)?;
    }
}

/// Re-entrantly invoke a guest stdcall function (`WndProc`, `Enum*`, WinMM timer)
/// inside an active `Caller`, saving/restoring all 16 registers and `fpuControl`.
fn call_guest_on_caller(
    caller: &mut Caller<'_, ThreadStoreData>,
    address: u32,
    args: &[u32],
) -> wasmtime::Result<u32> {
    let run_at = caller
        .data()
        .run_at
        .clone()
        .expect("runAt initialized before callback");
    call_guest_inner(caller.as_context_mut(), run_at, address, args)
}

fn call_guest_on_store(
    store: &mut Store<ThreadStoreData>,
    run_at: TypedFunc<i32, ()>,
    address: u32,
    args: &[u32],
) -> wasmtime::Result<u32> {
    call_guest_inner(store.as_context_mut(), run_at, address, args)
}

fn call_guest_inner(
    mut ctx: StoreContextMut<'_, ThreadStoreData>,
    run_at: TypedFunc<i32, ()>,
    address: u32,
    args: &[u32],
) -> wasmtime::Result<u32> {
    let host = Arc::clone(&ctx.data().host);
    let mem = ctx.data().memory();
    let reg_handles = ctx.data().regs();
    let fpu_ctrl_handle = ctx.data().fpu_control;

    let saved = snapshot_regs_i32(&reg_handles, &mut ctx);
    let saved_fpu = fpu_ctrl_handle.map(|g| g.get(&mut ctx));
    let original_stack = saved[4] as u32;
    let new_stack = original_stack.wrapping_sub((args.len() as u32 + 1) * 4);

    host.shared_mem
        .write_u32(new_stack, 0)
        .map_err(|e| wasmtime::Error::msg(format!("callback push ret @ {new_stack:#x}: {e}")))?;
    for (i, &arg) in args.iter().enumerate() {
        host.shared_mem
            .write_u32(new_stack.wrapping_add((i as u32 + 1) * 4), arg)
            .map_err(|e| wasmtime::Error::msg(format!("callback push arg[{i}]: {e}")))?;
    }

    let _ = reg_handles[4].set(&mut ctx, Val::I32(new_stack as i32)); // esp
    let _ = reg_handles[13].set(&mut ctx, Val::I32(0)); // resume_next
    let _ = reg_handles[14].set(&mut ctx, Val::I32(0)); // actual_return

    host.shared_mem
        .sync_store_memory(ctx.as_context_mut(), &mem)
        .map_err(|e| wasmtime::Error::msg(e.to_string()))?;

    let call_res = run_at.call(&mut ctx, address as i32);

    let result = match call_res {
        Ok(()) => {
            let eax = match reg_handles[0].get(&mut ctx) {
                Val::I32(v) => v as u32,
                _ => 0,
            };
            let post_esp = match reg_handles[4].get(&mut ctx) {
                Val::I32(v) => v as u32,
                _ => 0,
            };
            if post_esp != original_stack {
                Err(wasmtime::Error::msg(format!(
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
        let _ = reg_handles[i].set(&mut ctx, Val::I32(val));
    }
    if let (Some(g), Some(val)) = (fpu_ctrl_handle, saved_fpu) {
        let _ = g.set(&mut ctx, val);
    }

    result
}

fn format_api_error(
    binding: &Binding,
    args: &[u32],
    return_addr: u32,
    error: sims_runtime::Error,
) -> wasmtime::Error {
    let args_str = args
        .iter()
        .map(|v| format!("{v:#x}"))
        .collect::<Vec<_>>()
        .join(",");
    wasmtime::Error::msg(format!(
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
}
