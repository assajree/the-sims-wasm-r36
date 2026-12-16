//! Persistent hybrid-spin horizontal-band worker pool for multi-core 2D isometric kernels
//! (`op=43/44` IsoFloorTile, `op=28/29` IsoSpriteZBlit, `op=41` IsoZMaskDrawWhole).
//!
//! Design goals for RK3326 (4× Cortex-A35 @ 1.3 GHz, shared L2, 1 GB RAM):
//! - Zero mutex / zero syscall on the hot path when workers are warm (lock-free atomic
//!   generation counter + short `spin_loop()` window before `Condvar` park).
//! - Automatic fallback to 1-core execution when `available_parallelism() <= 1` or when
//!   `--parallel-iso` is disabled (default off until parity + R36H A/B benchmark pass).
//! - Strictly synchronous per-call Fork-Join: all workers finish before returning to guest
//!   WASM/wasm2c code, guaranteeing 100% immunity to interleaved C overrides, non-lifted
//!   guest framebuffer writes, struct reuse, `Surface_Blt`, and snapshots.
//! - Panic-safe RAII `DispatchGuard` ensures `remaining == 0` before any stack-borrowed
//!   closure or guest memory slice goes out of scope.

use std::cell::UnsafeCell;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;

/// Maximum persistent worker threads (3 workers + 1 calling thread = 4 bands on RK3326).
const MAX_WORKERS: usize = 3;

/// Worker spin iterations before parking on `Condvar` (~150–300 us on 1.3 GHz Cortex-A35).
/// Long enough to keep workers hot across consecutive iso kernel calls within a frame,
/// short enough to park cleanly during frame idle / VSync / sleep.
const WORKER_SPIN_ITERS: u32 = 8192;

/// Main thread spin iterations waiting for workers before parking on `done_cv`.
const MAIN_SPIN_ITERS: u32 = 4096;

static PARALLEL_ISO_ENABLED: AtomicBool = AtomicBool::new(false);
static PAR_FLOOR_CALLS: AtomicU64 = AtomicU64::new(0);
static PAR_SPRITE_CALLS: AtomicU64 = AtomicU64::new(0);
static PAR_ZMASK_CALLS: AtomicU64 = AtomicU64::new(0);
static PAR_SMALL_FALLBACKS: AtomicU64 = AtomicU64::new(0);

#[inline(always)]
pub fn set_parallel_iso_enabled(enabled: bool) {
    PARALLEL_ISO_ENABLED.store(enabled, Ordering::Relaxed);
}

#[inline(always)]
pub fn is_parallel_iso_enabled() -> bool {
    PARALLEL_ISO_ENABLED.load(Ordering::Relaxed)
}

#[inline(always)]
pub fn record_floor_parallel() {
    PAR_FLOOR_CALLS.fetch_add(1, Ordering::Relaxed);
}

#[inline(always)]
pub fn record_sprite_parallel() {
    PAR_SPRITE_CALLS.fetch_add(1, Ordering::Relaxed);
}

#[inline(always)]
pub fn record_zmask_parallel() {
    PAR_ZMASK_CALLS.fetch_add(1, Ordering::Relaxed);
}

#[inline(always)]
pub fn record_small_fallback() {
    PAR_SMALL_FALLBACKS.fetch_add(1, Ordering::Relaxed);
}

pub fn parallel_iso_stats() -> (u64, u64, u64, u64) {
    (
        PAR_FLOOR_CALLS.load(Ordering::Relaxed),
        PAR_SPRITE_CALLS.load(Ordering::Relaxed),
        PAR_ZMASK_CALLS.load(Ordering::Relaxed),
        PAR_SMALL_FALLBACKS.load(Ordering::Relaxed),
    )
}

/// Wrapper for raw guest memory base pointer shared across disjoint horizontal bands.
///
/// # Safety
/// Callers MUST prove that every band `0..active_bands` writes only to strictly disjoint
/// horizontal rows of `dst_fb` and `z_buf` and never aliases any read-only inputs.
#[derive(Clone, Copy)]
pub struct SendSyncPtr(pub *mut u8);

impl SendSyncPtr {
    #[inline(always)]
    pub fn as_ptr(self) -> *mut u8 {
        self.0
    }
}

unsafe impl Send for SendSyncPtr {}
unsafe impl Sync for SendSyncPtr {}

#[derive(Clone, Copy)]
struct JobDesc {
    fn_ptr: Option<unsafe fn(*const (), usize)>,
    ctx_ptr: *const (),
}

impl JobDesc {
    const EMPTY: Self = Self {
        fn_ptr: None,
        ctx_ptr: std::ptr::null(),
    };
}

struct PoolShared {
    worker_gen: [AtomicU64; MAX_WORKERS],
    remaining: AtomicUsize,
    sleeping_workers: AtomicUsize,
    main_waiting: AtomicBool,
    job: UnsafeCell<JobDesc>,
    park_mu: Mutex<()>,
    park_cv: Condvar,
    done_mu: Mutex<()>,
    done_cv: Condvar,
}

// Safety: `job` is written only by the caller holding `IsoPool::dispatch_lock` while
// `remaining == 0` (before `worker_gen[0..worker_active]` increment with `SeqCst`).
// Idle workers (`worker_idx >= worker_active`) never observe a `worker_gen` change and
// never touch `job`. Active workers read `job` strictly before decrementing `remaining`.
unsafe impl Send for PoolShared {}
unsafe impl Sync for PoolShared {}

struct IsoPool {
    worker_count: usize,
    dispatch_lock: Mutex<()>,
    shared: Arc<PoolShared>,
}

static POOL: OnceLock<IsoPool> = OnceLock::new();

fn get_pool() -> &'static IsoPool {
    POOL.get_or_init(|| {
        let cpus = thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        let target_workers = cpus.saturating_sub(1).min(MAX_WORKERS);
        let shared = Arc::new(PoolShared {
            worker_gen: [const { AtomicU64::new(0) }; MAX_WORKERS],
            remaining: AtomicUsize::new(0),
            sleeping_workers: AtomicUsize::new(0),
            main_waiting: AtomicBool::new(false),
            job: UnsafeCell::new(JobDesc::EMPTY),
            park_mu: Mutex::new(()),
            park_cv: Condvar::new(),
            done_mu: Mutex::new(()),
            done_cv: Condvar::new(),
        });
        let mut spawned = 0usize;
        for worker_idx in 0..target_workers {
            let s = Arc::clone(&shared);
            if thread::Builder::new()
                .name(format!("iso-band-{worker_idx}"))
                .spawn(move || worker_loop(worker_idx, s))
                .is_ok()
            {
                spawned += 1;
            } else {
                break;
            }
        }
        IsoPool {
            worker_count: spawned,
            dispatch_lock: Mutex::new(()),
            shared,
        }
    })
}

/// Maximum number of horizontal bands available (`1` on single-core, up to `4` on quad-core).
#[inline]
pub fn pool_max_bands() -> usize {
    get_pool().worker_count + 1
}

fn worker_loop(worker_idx: usize, shared: Arc<PoolShared>) {
    let band_idx = worker_idx + 1;
    let my_gen = &shared.worker_gen[worker_idx];
    let mut seen_gen = 0u64;

    loop {
        // 1. Hot-path lock-free spin for WORKER_SPIN_ITERS before parking on Condvar.
        let mut cur_gen = my_gen.load(Ordering::Acquire);
        if cur_gen == seen_gen {
            let mut spins = 0u32;
            while cur_gen == seen_gen && spins < WORKER_SPIN_ITERS {
                std::hint::spin_loop();
                spins += 1;
                cur_gen = my_gen.load(Ordering::Acquire);
            }
            if cur_gen == seen_gen {
                // SeqCst handshake prevents lost wakeup with main thread's publish.
                let mut g = shared.park_mu.lock().unwrap_or_else(|e| e.into_inner());
                shared.sleeping_workers.fetch_add(1, Ordering::SeqCst);
                loop {
                    cur_gen = my_gen.load(Ordering::SeqCst);
                    if cur_gen != seen_gen {
                        break;
                    }
                    g = shared.park_cv.wait(g).unwrap_or_else(|e| e.into_inner());
                }
                shared.sleeping_workers.fetch_sub(1, Ordering::SeqCst);
            }
        }
        seen_gen = cur_gen;

        // 2. Read published job descriptor (immutable until all active workers finish).
        let job = unsafe { *shared.job.get() };
        if let Some(f) = job.fn_ptr {
            let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
                f(job.ctx_ptr, band_idx);
            }));
        }

        // 3. Signal completion; only acquire `done_mu` if main thread parked.
        if shared.remaining.fetch_sub(1, Ordering::SeqCst) == 1
            && shared.main_waiting.load(Ordering::SeqCst)
        {
            let _g = shared.done_mu.lock().unwrap_or_else(|e| e.into_inner());
            shared.done_cv.notify_one();
        }
    }
}

struct DispatchGuard<'a> {
    shared: &'a PoolShared,
    finished: bool,
}

impl DispatchGuard<'_> {
    fn wait_and_clear(&mut self) {
        if self.finished {
            return;
        }
        let mut spins = 0u32;
        while self.shared.remaining.load(Ordering::Acquire) != 0 {
            if spins < MAIN_SPIN_ITERS {
                std::hint::spin_loop();
                spins += 1;
            } else {
                let mut g = self.shared.done_mu.lock().unwrap_or_else(|e| e.into_inner());
                self.shared.main_waiting.store(true, Ordering::SeqCst);
                while self.shared.remaining.load(Ordering::SeqCst) != 0 {
                    g = self.shared.done_cv.wait(g).unwrap_or_else(|e| e.into_inner());
                }
                self.shared.main_waiting.store(false, Ordering::SeqCst);
                break;
            }
        }
        unsafe {
            *self.shared.job.get() = JobDesc::EMPTY;
        }
        self.finished = true;
    }
}

impl Drop for DispatchGuard<'_> {
    fn drop(&mut self) {
        self.wait_and_clear();
    }
}

unsafe fn invoke_band<F: Fn(usize) + Sync>(ctx: *const (), band_idx: usize) {
    let f = &*(ctx as *const F);
    f(band_idx);
}

/// Execute `f(band_idx)` across `0..active_bands` in parallel (Band 0 on the calling thread,
/// Bands `1..active_bands` on persistent workers), blocking until all bands complete.
#[inline]
pub fn dispatch_bands<F: Fn(usize) + Sync>(requested_bands: usize, f: &F) {
    let pool = get_pool();
    let active_bands = requested_bands.clamp(1, pool.worker_count + 1);
    if active_bands < 2 {
        f(0);
        return;
    }

    let _dispatch_lock = pool.dispatch_lock.lock().unwrap_or_else(|e| e.into_inner());
    let worker_active = active_bands - 1;

    unsafe {
        *pool.shared.job.get() = JobDesc {
            fn_ptr: Some(invoke_band::<F>),
            ctx_ptr: (f as *const F).cast::<()>(),
        };
    }
    pool.shared.remaining.store(worker_active, Ordering::Relaxed);

    // Publish with SeqCst per active worker so idle workers never wake or read `job`,
    // and any worker that incremented `sleeping_workers` before this store is guaranteed
    // to be seen by our `sleeping_workers.load(SeqCst)`.
    for w in 0..worker_active {
        pool.shared.worker_gen[w].fetch_add(1, Ordering::SeqCst);
    }
    if pool.shared.sleeping_workers.load(Ordering::SeqCst) > 0 {
        let _g = pool.shared.park_mu.lock().unwrap_or_else(|e| e.into_inner());
        pool.shared.park_cv.notify_all();
    }

    let mut guard = DispatchGuard {
        shared: &pool.shared,
        finished: false,
    };

    // Execute Band 0 on calling thread while workers run Bands 1..active_bands.
    f(0);

    guard.wait_and_clear();
}

/// Compute `[band_y0, band_y1)` for `band_idx` out of `active_bands` partitioning `[y_min, y_max)`.
#[inline(always)]
pub fn band_range_i32(y_min: i32, y_max: i32, active_bands: usize, band_idx: usize) -> (i32, i32) {
    let span = i64::from(y_max) - i64::from(y_min);
    let bands = active_bands as i64;
    let base = span / bands;
    let extra = span % bands;
    let bi = band_idx as i64;
    let start = i64::from(y_min) + bi * base + bi.min(extra);
    let len = base + i64::from(bi < extra);
    (start as i32, (start + len) as i32)
}

/// Compute `[r0, r1)` for `band_idx` out of `active_bands` partitioning `0..total`.
#[inline(always)]
pub fn band_range_usize(total: usize, active_bands: usize, band_idx: usize) -> (usize, usize) {
    let base = total / active_bands;
    let extra = total % active_bands;
    let start = band_idx * base + band_idx.min(extra);
    let len = base + usize::from(band_idx < extra);
    (start, start + len)
}
