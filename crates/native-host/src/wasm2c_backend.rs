//! Dynamic `dlopen` loader and zero-overhead Rust bridge for sharded `wasm2c`
//! guest shared libraries (`sims_guest.{x86_64,aarch64}.so`) + host-side C overrides.

use crate::host_memory::SharedGuestMemory;
use crate::kernels::KernelHost;
use crate::linker::{PreparedImports, RuntimeMetadata, TRAMPOLINE_CAPACITY};
use crate::scheduler::SharedHost;
use crate::smooth_pan::SmoothPanState;
use anyhow::{Context, Result};
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::path::Path;
use std::sync::Arc;

pub const SIMS_GUEST_ABI_VERSION: u32 = 1;
pub const SIMS_EXEC_OK: i32 = 0;
pub const SIMS_EXEC_HOST_ERROR: i32 = -1;

/// Exact C ABI mirror of `overrides/include/sims_types.h::sims_guest_ctx_t`.
#[repr(C)]
pub struct SimsGuestCtx {
    pub mem_base: *mut u8,
    pub mem_committed: *const usize,
    pub regs: [*mut u32; 16],
    pub fpu_control: *mut u32,
    pub guest_instance: *mut c_void,
    pub call_guest: Option<unsafe extern "C" fn(*mut c_void, u32)>,
    pub thread_id: u32,
}

/// Exact C ABI mirror of `overrides/include/sims_types.h::sims_override_fn_t`.
pub type SimsOverrideFn = unsafe extern "C" fn(*mut SimsGuestCtx, *const c_void);

/// Exact C ABI mirror of `overrides/include/sims_types.h::sims_override_entry_t`.
#[repr(C)]
pub struct SimsOverrideEntry {
    pub va: u32,
    pub name: *const c_char,
    pub fn_ptr: Option<SimsOverrideFn>,
}

/// Exact C ABI mirror of `overrides/include/sims_types.h::sims_sample_override_stats_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SimsSampleOverrideStats {
    pub fast_hits: u64,
    pub orig_fallbacks: u64,
}

/// Exact C ABI mirror of `overrides/include/sims_types.h::sims_override_stat_entry_t`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SimsOverrideStatEntry {
    pub va: u32,
    pub name: *const c_char,
    pub fast_hits: u64,
    pub orig_fallbacks: u64,
}

/// Exact C ABI mirror of `overrides/runtime/wasm2c_glue.c::sims_host_callbacks_t`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SimsHostCallbacks {
    pub dispatch: unsafe extern "C" fn(*mut c_void, u32) -> i32,
    pub block_trace: unsafe extern "C" fn(*mut c_void, u32) -> i32,
    pub native_kernel: unsafe extern "C" fn(*mut c_void, u32, u32, u32, u32) -> u32,
    pub grow_memory: unsafe extern "C" fn(*mut c_void, u64) -> i32,
}

/// Opaque per-thread handle owned by `sims_guest.<arch>.so`.
#[repr(C)]
pub struct SimsGuestThread {
    _private: [u8; 0],
}

// Host-side C overrides compiled into `sims-r36h` by `crates/native-host/build.rs`.
#[cfg(target_os = "linux")]
extern "C" {
    fn sims_host_overrides_table(out_count: *mut usize) -> *const SimsOverrideEntry;
    #[allow(dead_code)]
    fn sims_sample_override_set_force_orig(force_orig: c_int);
    #[allow(dead_code)]
    fn sims_sample_override_get_stats(out: *mut SimsSampleOverrideStats);
    #[allow(dead_code)]
    fn sims_sample_override_reset_stats();
    fn sims_overrides_count() -> usize;
    fn sims_overrides_get_stat(idx: usize, out: *mut SimsOverrideStatEntry) -> c_int;
    #[allow(dead_code)]
    fn sims_overrides_reset_stats();
    #[allow(dead_code)]
    fn sims_overrides_set_force_orig(force_orig: c_int);
    #[allow(dead_code)]
    fn sims_overrides_set_force_orig_va(va: u32, force_orig: c_int);
}

#[allow(dead_code)]
pub fn sample_override_set_force_orig(force_orig: bool) {
    #[cfg(target_os = "linux")]
    unsafe {
        sims_sample_override_set_force_orig(if force_orig { 1 } else { 0 });
    }
    #[cfg(not(target_os = "linux"))]
    let _ = force_orig;
}

#[allow(dead_code)]
pub fn sample_override_stats() -> SimsSampleOverrideStats {
    let mut out = SimsSampleOverrideStats::default();
    #[cfg(target_os = "linux")]
    unsafe {
        sims_sample_override_get_stats(&mut out);
    }
    out
}

#[allow(dead_code)]
pub fn sample_override_reset_stats() {
    #[cfg(target_os = "linux")]
    unsafe {
        sims_sample_override_reset_stats();
    }
}

pub fn overrides_stats() -> Vec<(u32, String, u64, u64)> {
    let mut out = Vec::new();
    #[cfg(target_os = "linux")]
    unsafe {
        let count = sims_overrides_count();
        out.reserve(count);
        for i in 0..count {
            let mut entry = SimsOverrideStatEntry {
                va: 0,
                name: std::ptr::null(),
                fast_hits: 0,
                orig_fallbacks: 0,
            };
            if sims_overrides_get_stat(i, &mut entry) != 0 {
                let name = if entry.name.is_null() {
                    "<unnamed>".to_string()
                } else {
                    CStr::from_ptr(entry.name).to_string_lossy().into_owned()
                };
                out.push((entry.va, name, entry.fast_hits, entry.orig_fallbacks));
            }
        }
    }
    out
}

#[allow(dead_code)]
pub fn overrides_reset_stats() {
    #[cfg(target_os = "linux")]
    unsafe {
        sims_overrides_reset_stats();
    }
}

#[allow(dead_code)]
pub fn overrides_set_force_orig(force_orig: bool) {
    #[cfg(target_os = "linux")]
    unsafe {
        sims_overrides_set_force_orig(if force_orig { 1 } else { 0 });
    }
    #[cfg(not(target_os = "linux"))]
    let _ = force_orig;
}

#[allow(dead_code)]
pub fn overrides_set_force_orig_va(va: u32, force_orig: bool) {
    #[cfg(target_os = "linux")]
    unsafe {
        sims_overrides_set_force_orig_va(va, if force_orig { 1 } else { 0 });
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (va, force_orig);
}

type FnAbiVersion = unsafe extern "C" fn() -> u32;
type FnGlobalInit = unsafe extern "C" fn(*mut u8, usize) -> i32;
type FnOverrideSlotCount = unsafe extern "C" fn() -> u32;
type FnOverrideSlotVa = unsafe extern "C" fn(u32) -> u32;
type FnRegisterOverride = unsafe extern "C" fn(u32, Option<SimsOverrideFn>) -> i32;
type FnClearOverrides = unsafe extern "C" fn();
type FnThreadCreate = unsafe extern "C" fn(
    *mut u8,
    usize,
    *const usize,
    u32,
    u32,
    *const u32,
    u32,
    *const i32,
    u32,
    *mut c_void,
    *const SimsHostCallbacks,
) -> *mut SimsGuestThread;
type FnThreadDestroy = unsafe extern "C" fn(*mut SimsGuestThread);
type FnThreadSyncMemory = unsafe extern "C" fn(*mut SimsGuestThread, usize);
type FnThreadGetCtx = unsafe extern "C" fn(*mut SimsGuestThread) -> *mut SimsGuestCtx;
type FnRun = unsafe extern "C" fn(*mut SimsGuestThread, u32) -> i32;
type FnRunAt = unsafe extern "C" fn(*mut SimsGuestThread, u32) -> i32;
type FnTrapStr = unsafe extern "C" fn(i32) -> *const c_char;

/// Loaded `sims_guest.{x86_64,aarch64}.so` library handle and resolved C ABI symbols.
pub struct Wasm2cGuestLib {
    _handle: *mut c_void,
    pub path: String,
    pub c_overrides_enabled: bool,
    pub registered_overrides: usize,
    pub so_override_slots: u32,
    fn_global_init: FnGlobalInit,
    #[allow(dead_code)]
    fn_override_slot_count: FnOverrideSlotCount,
    #[allow(dead_code)]
    fn_override_slot_va: FnOverrideSlotVa,
    fn_register_override: FnRegisterOverride,
    fn_clear_overrides: FnClearOverrides,
    fn_thread_create: FnThreadCreate,
    fn_thread_destroy: FnThreadDestroy,
    fn_thread_sync_memory: FnThreadSyncMemory,
    fn_thread_get_ctx: FnThreadGetCtx,
    fn_run: FnRun,
    fn_run_at: FnRunAt,
    fn_trap_str: FnTrapStr,
}

unsafe impl Send for Wasm2cGuestLib {}
unsafe impl Sync for Wasm2cGuestLib {}

unsafe fn load_sym<T: Copy>(handle: *mut c_void, name: &str) -> Result<T> {
    let cname = CString::new(name)?;
    let _ = libc::dlerror();
    let ptr = libc::dlsym(handle, cname.as_ptr());
    let err = libc::dlerror();
    if ptr.is_null() || !err.is_null() {
        let msg = if err.is_null() {
            "null symbol".to_string()
        } else {
            CStr::from_ptr(err).to_string_lossy().into_owned()
        };
        anyhow::bail!("dlsym({name}) failed: {msg}");
    }
    Ok(std::mem::transmute_copy(&ptr))
}

impl Wasm2cGuestLib {
    /// Dynamically load `sims_guest.<arch>.so`, initialize guard-page signal trapping,
    /// and wire host-side C overrides unless `enable_c_overrides == false`.
    pub fn load(
        path: &Path,
        shared_mem: &SharedGuestMemory,
        enable_c_overrides: bool,
    ) -> Result<Arc<Self>> {
        let abs = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()?.join(path)
        };
        let path_str = abs.to_string_lossy().into_owned();
        let cpath = CString::new(path_str.as_str())
            .with_context(|| format!("invalid .so path: {path_str}"))?;

        // Use RTLD_NODELETE so the chaining SIGSEGV/SIGBUS guard-page handler inside the `.so`
        // can never be unmapped while the process is alive (safe across multiple tests).
        let flags = libc::RTLD_NOW | libc::RTLD_LOCAL | libc::RTLD_NODELETE;
        let handle = unsafe { libc::dlopen(cpath.as_ptr(), flags) };
        if handle.is_null() {
            let err = unsafe {
                let p = libc::dlerror();
                if p.is_null() {
                    "unknown dlopen error".to_string()
                } else {
                    CStr::from_ptr(p).to_string_lossy().into_owned()
                }
            };
            anyhow::bail!("dlopen({path_str}) failed: {err}");
        }

        let fn_abi_version: FnAbiVersion = unsafe { load_sym(handle, "sims_guest_abi_version")? };
        let abi = unsafe { fn_abi_version() };
        if abi != SIMS_GUEST_ABI_VERSION {
            anyhow::bail!(
                "sims_guest ABI mismatch in {path_str}: got {abi}, expected {SIMS_GUEST_ABI_VERSION}"
            );
        }

        let fn_global_init: FnGlobalInit = unsafe { load_sym(handle, "sims_guest_global_init")? };
        let fn_override_slot_count: FnOverrideSlotCount =
            unsafe { load_sym(handle, "sims_guest_override_slot_count")? };
        let fn_override_slot_va: FnOverrideSlotVa =
            unsafe { load_sym(handle, "sims_guest_override_slot_va")? };
        let fn_register_override: FnRegisterOverride =
            unsafe { load_sym(handle, "sims_guest_register_override")? };
        let fn_clear_overrides: FnClearOverrides =
            unsafe { load_sym(handle, "sims_guest_clear_overrides")? };
        let fn_thread_create: FnThreadCreate =
            unsafe { load_sym(handle, "sims_guest_thread_create")? };
        let fn_thread_destroy: FnThreadDestroy =
            unsafe { load_sym(handle, "sims_guest_thread_destroy")? };
        let fn_thread_sync_memory: FnThreadSyncMemory =
            unsafe { load_sym(handle, "sims_guest_thread_sync_memory")? };
        let fn_thread_get_ctx: FnThreadGetCtx =
            unsafe { load_sym(handle, "sims_guest_thread_get_ctx")? };
        let fn_run: FnRun = unsafe { load_sym(handle, "sims_guest_run")? };
        let fn_run_at: FnRunAt = unsafe { load_sym(handle, "sims_guest_run_at")? };
        let fn_trap_str: FnTrapStr = unsafe { load_sym(handle, "sims_guest_trap_str")? };

        let rc = unsafe { fn_global_init(shared_mem.as_ptr(), shared_mem.reserved_total()) };
        if rc != 0 {
            anyhow::bail!("sims_guest_global_init failed with code {rc}");
        }

        let so_override_slots = unsafe { fn_override_slot_count() };
        let mut lib = Self {
            _handle: handle,
            path: path_str,
            c_overrides_enabled: enable_c_overrides,
            registered_overrides: 0,
            so_override_slots,
            fn_global_init,
            fn_override_slot_count,
            fn_override_slot_va,
            fn_register_override,
            fn_clear_overrides,
            fn_thread_create,
            fn_thread_destroy,
            fn_thread_sync_memory,
            fn_thread_get_ctx,
            fn_run,
            fn_run_at,
            fn_trap_str,
        };

        lib.apply_host_overrides(enable_c_overrides);
        Ok(Arc::new(lib))
    }

    /// Enable or disable host-side C overrides dynamically on the loaded `.so`.
    pub fn apply_host_overrides(&mut self, enable: bool) {
        unsafe {
            (self.fn_clear_overrides)();
        }
        self.c_overrides_enabled = enable;
        self.registered_overrides = 0;
        if !enable {
            return;
        }
        #[cfg(target_os = "linux")]
        unsafe {
            let mut count: usize = 0;
            let ptr = sims_host_overrides_table(&mut count);
            if !ptr.is_null() && count > 0 {
                let entries = std::slice::from_raw_parts(ptr, count);
                for e in entries {
                    let matched = (self.fn_register_override)(e.va, e.fn_ptr);
                    if matched != 0 {
                        self.registered_overrides += 1;
                    } else {
                        let name = if e.name.is_null() {
                            "<unnamed>"
                        } else {
                            CStr::from_ptr(e.name).to_str().unwrap_or("<utf8>")
                        };
                        eprintln!(
                            "[wasm2c] notice: host override {name} @ {:#010x} has no hook slot in {}",
                            e.va, self.path
                        );
                    }
                }
            }
        }
    }

    #[allow(dead_code)]
    pub fn set_overrides_enabled_live(&self, enable: bool) -> usize {
        unsafe {
            (self.fn_clear_overrides)();
        }
        if !enable {
            return 0;
        }
        let mut reg = 0usize;
        #[cfg(target_os = "linux")]
        unsafe {
            let mut count: usize = 0;
            let ptr = sims_host_overrides_table(&mut count);
            if !ptr.is_null() && count > 0 {
                for e in std::slice::from_raw_parts(ptr, count) {
                    if (self.fn_register_override)(e.va, e.fn_ptr) != 0 {
                        reg += 1;
                    }
                }
            }
        }
        reg
    }

    #[allow(dead_code)]
    pub fn override_slot_vas(&self) -> Vec<u32> {
        let n = unsafe { (self.fn_override_slot_count)() };
        (0..n)
            .map(|i| unsafe { (self.fn_override_slot_va)(i) })
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    pub unsafe fn create_thread(
        &self,
        shared_mem: &SharedGuestMemory,
        metadata: &RuntimeMetadata,
        imports: &PreparedImports,
        init_regs: &[i32; 16],
        thread_id: u32,
        user_data: *mut c_void,
        callbacks: &SimsHostCallbacks,
    ) -> Result<(*mut SimsGuestThread, *mut SimsGuestCtx)> {
        let _ = self.fn_global_init;
        let table_len = metadata.tramp_base + TRAMPOLINE_CAPACITY;
        let mut flat_aliases = Vec::with_capacity(imports.aliases.len() * 2);
        for &(dest, src) in &imports.aliases {
            flat_aliases.push(dest);
            flat_aliases.push(src);
        }
        let handle = (self.fn_thread_create)(
            shared_mem.as_ptr(),
            shared_mem.reserved_total(),
            shared_mem.committed_ptr(),
            table_len,
            imports.trap_slot,
            if flat_aliases.is_empty() {
                std::ptr::null()
            } else {
                flat_aliases.as_ptr()
            },
            imports.aliases.len() as u32,
            init_regs.as_ptr(),
            thread_id,
            user_data,
            callbacks as *const SimsHostCallbacks,
        );
        if handle.is_null() {
            anyhow::bail!("sims_guest_thread_create(tid={thread_id}) returned NULL");
        }
        let ctx = (self.fn_thread_get_ctx)(handle);
        if ctx.is_null() {
            (self.fn_thread_destroy)(handle);
            anyhow::bail!("sims_guest_thread_get_ctx(tid={thread_id}) returned NULL");
        }
        Ok((handle, ctx))
    }

    #[inline]
    pub unsafe fn destroy_thread(&self, handle: *mut SimsGuestThread) {
        (self.fn_thread_destroy)(handle);
    }

    #[inline]
    pub unsafe fn sync_memory(&self, handle: *mut SimsGuestThread, committed_bytes: usize) {
        (self.fn_thread_sync_memory)(handle, committed_bytes);
    }

    #[inline]
    pub unsafe fn run(&self, handle: *mut SimsGuestThread, entry_va: u32) -> i32 {
        (self.fn_run)(handle, entry_va)
    }

    #[inline]
    pub unsafe fn run_at(&self, handle: *mut SimsGuestThread, func_va: u32) -> i32 {
        (self.fn_run_at)(handle, func_va)
    }

    pub fn trap_str(&self, code: i32) -> String {
        unsafe {
            let p = (self.fn_trap_str)(code);
            if p.is_null() {
                format!("trap({code})")
            } else {
                CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        }
    }
}

/// Zero-FFI `KernelHost` adapter for `wasm2c` guest threads.
/// Reads/writes the thread's 16 register globals and `SharedGuestMemory` directly via raw pointers,
/// borrowing `&Arc<SmoothPanState>` with zero atomic refcount traffic on non-pan kernels.
pub(crate) struct Wasm2cKernelHost<'a> {
    regs: [*mut u32; 16],
    mem_base: *mut u8,
    mem_len: usize,
    smooth_pan: Option<&'a Arc<SmoothPanState>>,
    host: Option<&'a Arc<SharedHost>>,
    thread_id: u32,
}

impl<'a> Wasm2cKernelHost<'a> {
    #[cfg(test)]
    #[inline(always)]
    pub(crate) unsafe fn new(
        ctx: *mut SimsGuestCtx,
        committed_bytes: usize,
        smooth_pan: Option<&'a Arc<SmoothPanState>>,
    ) -> Self {
        Self {
            regs: (*ctx).regs,
            mem_base: (*ctx).mem_base,
            mem_len: committed_bytes,
            smooth_pan,
            host: None,
            thread_id: 0,
        }
    }

    #[inline(always)]
    pub(crate) unsafe fn new_with_host(
        ctx: *mut SimsGuestCtx,
        committed_bytes: usize,
        host: &'a Arc<SharedHost>,
        thread_id: u32,
    ) -> Self {
        Self {
            regs: (*ctx).regs,
            mem_base: (*ctx).mem_base,
            mem_len: committed_bytes,
            smooth_pan: Some(&host.smooth_pan),
            host: Some(host),
            thread_id,
        }
    }
}

impl KernelHost for Wasm2cKernelHost<'_> {
    #[inline(always)]
    fn k_get_reg(&mut self, idx: usize) -> u32 {
        unsafe { *self.regs[idx] }
    }

    #[inline(always)]
    fn k_set_reg(&mut self, idx: usize, val: u32) {
        unsafe {
            *self.regs[idx] = val;
        }
    }

    #[inline(always)]
    fn k_mem(&mut self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.mem_base, self.mem_len) }
    }

    #[inline(always)]
    fn k_mem_mut(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.mem_base, self.mem_len) }
    }

    #[inline(always)]
    fn k_smooth_pan(&self) -> Option<Arc<SmoothPanState>> {
        self.smooth_pan.map(Arc::clone)
    }

    #[inline(always)]
    fn k_publish_atomic_frame(&mut self) {
        if let Some(host) = self.host {
            host.on_atomic_frame_publish(self.thread_id);
        }
    }
}
