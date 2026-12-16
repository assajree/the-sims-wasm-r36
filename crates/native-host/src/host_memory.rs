//! Wasmtime linear memory adapter implementing `sims_runtime::GuestMemory`
//! over a single shared `mmap` region so multiple guest thread `Store`s see the
//! exact same 32-bit guest address space without copying.

use sims_runtime::{Error as RtError, GuestMemory, Result as RtResult};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use wasmtime::{LinearMemory, Memory, MemoryCreator, MemoryKind, MemoryRequest, StoreContextMut};

/// Wasm page size (64 KiB).
pub const WASM_PAGE_SIZE: usize = 65_536;
/// Initial guest linear memory: 256 pages = 16 MiB (matches `web/runtime/machine.js`).
pub const INITIAL_PAGES: u32 = 256;
/// Maximum guest linear memory: 32768 pages = 2 GiB (matches `web/runtime/machine.js`).
pub const MAX_PAGES: u32 = 32_768;
pub const MAX_BYTES: usize = MAX_PAGES as usize * WASM_PAGE_SIZE;

/// Single process-wide `mmap` backing shared between `sims_runtime::Process`
/// and every Wasmtime `Store` created for guest threads.
pub struct SharedGuestMemory {
    base: NonNull<u8>,
    /// Total virtual address reservation (`mmap` length, including guard region).
    reserved_total: usize,
    /// Maximum usable guest address space (`MAX_BYTES` = 2 GiB).
    usable_limit: usize,
    /// Currently committed (`PROT_READ | PROT_WRITE`) byte length.
    committed: AtomicUsize,
    grow_lock: Mutex<()>,
}

// Safety: Access to guest RAM is serialized by the cooperative execution turn lock;
// `committed` and `grow_lock` synchronize growth across threads.
unsafe impl Send for SharedGuestMemory {}
unsafe impl Sync for SharedGuestMemory {}

impl SharedGuestMemory {
    /// Reserve a contiguous virtual address space (`usable_limit` + guard room)
    /// and commit the initial `INITIAL_PAGES` (16 MiB).
    ///
    /// We reserve 4 GiB + 64 MiB of `PROT_NONE` virtual address space by default
    /// so it satisfies Wasmtime's default static memory reservation (`4 GiB`)
    /// plus guard pages (`32 MiB`) on both x86_64 and ARM64 (39-bit VA = 512 GiB).
    pub fn new(min_reserve_bytes: usize) -> anyhow::Result<Arc<Self>> {
        let page_size = host_page_size();
        let default_reserve = (4usize << 30) + (64usize << 20);
        let reserved_total = align_up(min_reserve_bytes.max(default_reserve), page_size);
        let initial_bytes = INITIAL_PAGES as usize * WASM_PAGE_SIZE;

        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                reserved_total,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(anyhow::anyhow!(
                "mmap({reserved_total} bytes) failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        let base = NonNull::new(ptr as *mut u8).expect("mmap returned null");

        let rc = unsafe {
            libc::mprotect(
                base.as_ptr() as *mut libc::c_void,
                initial_bytes,
                libc::PROT_READ | libc::PROT_WRITE,
            )
        };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            unsafe {
                libc::munmap(base.as_ptr() as *mut libc::c_void, reserved_total);
            }
            return Err(anyhow::anyhow!(
                "mprotect initial {initial_bytes} bytes failed: {err}"
            ));
        }

        Ok(Arc::new(Self {
            base,
            reserved_total,
            usable_limit: MAX_BYTES,
            committed: AtomicUsize::new(initial_bytes),
            grow_lock: Mutex::new(()),
        }))
    }

    #[inline]
    pub fn as_ptr(&self) -> *mut u8 {
        self.base.as_ptr()
    }

    #[inline]
    pub fn committed_bytes(&self) -> usize {
        self.committed.load(Ordering::Acquire)
    }

    /// Direct pointer to the live committed-bytes counter for `wasm2c` glue & C overrides.
    #[inline]
    pub fn committed_ptr(&self) -> *const usize {
        self.committed.as_ptr() as *const usize
    }

    #[inline]
    pub fn reserved_total(&self) -> usize {
        self.reserved_total
    }

    /// Ensure at least `end` bytes are committed (`PROT_READ | PROT_WRITE`).
    pub fn ensure_bytes(&self, end: u64) -> RtResult<()> {
        if end <= self.committed.load(Ordering::Acquire) as u64 {
            return Ok(());
        }
        if end > self.usable_limit as u64 {
            return Err(RtError::OutOfMemory);
        }
        let target = align_up(end as usize, WASM_PAGE_SIZE).min(self.usable_limit);

        let _guard = self.grow_lock.lock().unwrap();
        let current = self.committed.load(Ordering::Relaxed);
        if target <= current {
            return Ok(());
        }
        let delta = target - current;
        let rc = unsafe {
            libc::mprotect(
                self.base.as_ptr().add(current) as *mut libc::c_void,
                delta,
                libc::PROT_READ | libc::PROT_WRITE,
            )
        };
        if rc != 0 {
            return Err(RtError::OutOfMemory);
        }
        self.committed.store(target, Ordering::Release);
        Ok(())
    }

    #[inline]
    fn check_range(&self, address: u32, len: usize) -> RtResult<usize> {
        let start = address as usize;
        let end = start.checked_add(len).ok_or(RtError::Unmapped)?;
        if end > self.committed.load(Ordering::Acquire) {
            return Err(RtError::Unmapped);
        }
        Ok(start)
    }

    /// Direct u32 read helper for host trampolines / linker.
    pub fn read_u32(&self, address: u32) -> RtResult<u32> {
        let start = self.check_range(address, 4)?;
        let mut buf = [0u8; 4];
        unsafe {
            std::ptr::copy_nonoverlapping(self.base.as_ptr().add(start), buf.as_mut_ptr(), 4);
        }
        Ok(u32::from_le_bytes(buf))
    }

    /// Direct u32 write helper for host trampolines / linker.
    pub fn write_u32(&self, address: u32, value: u32) -> RtResult<()> {
        let start = self.check_range(address, 4)?;
        let buf = value.to_le_bytes();
        unsafe {
            std::ptr::copy_nonoverlapping(buf.as_ptr(), self.base.as_ptr().add(start), 4);
        }
        Ok(())
    }

    /// Atomic aligned `u32` store into committed guest memory (used for shared `HOST_FLAGS_ADDR`).
    #[inline]
    pub fn store_atomic_u32(&self, address: u32, value: u32, order: Ordering) -> bool {
        if (address & 3) != 0 || self.check_range(address, 4).is_err() {
            return false;
        }
        let ptr = unsafe { self.base.as_ptr().add(address as usize) as *mut u32 };
        let atom = unsafe { AtomicU32::from_ptr(ptr) };
        atom.store(value.to_le(), order);
        true
    }

    /// Atomic aligned `u32` load from committed guest memory (used for shared `HOST_FLAGS_ADDR`).
    #[inline]
    pub fn load_atomic_u32(&self, address: u32, order: Ordering) -> Option<u32> {
        if (address & 3) != 0 || self.check_range(address, 4).is_err() {
            return None;
        }
        let ptr = unsafe { self.base.as_ptr().add(address as usize) as *mut u32 };
        let atom = unsafe { AtomicU32::from_ptr(ptr) };
        Some(u32::from_le(atom.load(order)))
    }

    /// Atomic aligned `u32` swap in committed guest memory (used to drain inline Wasm counters
    /// and for parallel-safe `InterlockedExchange`).
    #[inline]
    pub fn swap_atomic_u32(&self, address: u32, value: u32, order: Ordering) -> Option<u32> {
        if (address & 3) != 0 || self.check_range(address, 4).is_err() {
            return None;
        }
        let ptr = unsafe { self.base.as_ptr().add(address as usize) as *mut u32 };
        let atom = unsafe { AtomicU32::from_ptr(ptr) };
        Some(u32::from_le(atom.swap(value.to_le(), order)))
    }

    /// Atomic aligned `u32` fetch-add in committed guest memory (parallel-safe `InterlockedIncrement`).
    /// Returns the *previous* value before adding `delta`.
    #[inline]
    pub fn fetch_add_atomic_u32(&self, address: u32, delta: u32, order: Ordering) -> Option<u32> {
        if (address & 3) != 0 || self.check_range(address, 4).is_err() {
            return None;
        }
        let ptr = unsafe { self.base.as_ptr().add(address as usize) as *mut u32 };
        let atom = unsafe { AtomicU32::from_ptr(ptr) };
        Some(u32::from_le(atom.fetch_add(delta.to_le(), order)))
    }

    /// Atomic aligned `u32` fetch-sub in committed guest memory (parallel-safe `InterlockedDecrement`).
    /// Returns the *previous* value before subtracting `delta`.
    #[inline]
    pub fn fetch_sub_atomic_u32(&self, address: u32, delta: u32, order: Ordering) -> Option<u32> {
        if (address & 3) != 0 || self.check_range(address, 4).is_err() {
            return None;
        }
        let ptr = unsafe { self.base.as_ptr().add(address as usize) as *mut u32 };
        let atom = unsafe { AtomicU32::from_ptr(ptr) };
        Some(u32::from_le(atom.fetch_sub(delta.to_le(), order)))
    }

    /// Atomic aligned `u32` compare-exchange in committed guest memory (parallel-safe
    /// `InterlockedCompareExchange`). Returns the *previous* value at `address`.
    #[inline]
    pub fn compare_exchange_atomic_u32(
        &self,
        address: u32,
        comparand: u32,
        exchange: u32,
        success: Ordering,
        failure: Ordering,
    ) -> Option<u32> {
        if (address & 3) != 0 || self.check_range(address, 4).is_err() {
            return None;
        }
        let ptr = unsafe { self.base.as_ptr().add(address as usize) as *mut u32 };
        let atom = unsafe { AtomicU32::from_ptr(ptr) };
        let prev = match atom.compare_exchange(
            comparand.to_le(),
            exchange.to_le(),
            success,
            failure,
        ) {
            Ok(v) | Err(v) => v,
        };
        Some(u32::from_le(prev))
    }

    /// Direct slice write helper for mapping PE image spans during boot.
    pub fn write_bytes(&self, address: u32, bytes: &[u8]) -> RtResult<()> {
        let start = self.check_range(address, bytes.len())?;
        if !bytes.is_empty() {
            unsafe {
                std::ptr::copy_nonoverlapping(
                    bytes.as_ptr(),
                    self.base.as_ptr().add(start),
                    bytes.len(),
                );
            }
        }
        Ok(())
    }

    /// Synchronize a thread `Store`'s Wasmtime `Memory` metadata (`current_length`)
    /// with any growth performed by `Process` or another thread.
    pub fn sync_store_memory<T>(
        &self,
        mut store: StoreContextMut<'_, T>,
        memory: &Memory,
    ) -> anyhow::Result<()> {
        let shared_len = self.committed_bytes();
        let store_len = memory.data_size(&store);
        if shared_len > store_len {
            let delta_pages = (shared_len - store_len) / WASM_PAGE_SIZE;
            if delta_pages > 0 {
                memory
                    .grow(&mut store, delta_pages as u64)
                    .map_err(|e| anyhow::anyhow!("sync_store_memory grow({delta_pages}): {e:?}"))?;
            }
        }
        Ok(())
    }
}

impl Drop for SharedGuestMemory {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.base.as_ptr() as *mut libc::c_void, self.reserved_total);
        }
    }
}

/// `sims_runtime::GuestMemory` backed directly by `SharedGuestMemory`.
#[derive(Clone)]
pub struct HostMemory {
    shared: Arc<SharedGuestMemory>,
}

impl HostMemory {
    pub fn new(shared: Arc<SharedGuestMemory>) -> Self {
        Self { shared }
    }
}

impl GuestMemory for HostMemory {
    fn ensure(&mut self, end: u64) -> RtResult<()> {
        self.shared.ensure_bytes(end)
    }

    fn read(&self, address: u32, bytes: &mut [u8]) -> RtResult<()> {
        let start = self.shared.check_range(address, bytes.len())?;
        if !bytes.is_empty() {
            unsafe {
                std::ptr::copy_nonoverlapping(
                    self.shared.as_ptr().add(start),
                    bytes.as_mut_ptr(),
                    bytes.len(),
                );
            }
        }
        Ok(())
    }

    fn write(&mut self, address: u32, bytes: &[u8]) -> RtResult<()> {
        self.shared.write_bytes(address, bytes)
    }

    fn fill(&mut self, address: u32, size: u32, value: u8) -> RtResult<()> {
        let start = self.shared.check_range(address, size as usize)?;
        if size > 0 {
            unsafe {
                std::ptr::write_bytes(self.shared.as_ptr().add(start), value, size as usize);
            }
        }
        Ok(())
    }

    fn copy(&mut self, destination: u32, source: u32, size: u32) -> RtResult<()> {
        let src = self.shared.check_range(source, size as usize)?;
        let dst = self.shared.check_range(destination, size as usize)?;
        if size > 0 {
            unsafe {
                std::ptr::copy(
                    self.shared.as_ptr().add(src),
                    self.shared.as_ptr().add(dst),
                    size as usize,
                );
            }
        }
        Ok(())
    }

    fn slice(&self, address: u32, len: usize) -> Option<&[u8]> {
        let start = self.shared.check_range(address, len).ok()?;
        unsafe { Some(std::slice::from_raw_parts(self.shared.as_ptr().add(start), len)) }
    }

    fn slice_mut(&mut self, address: u32, len: usize) -> Option<&mut [u8]> {
        let start = self.shared.check_range(address, len).ok()?;
        unsafe {
            Some(std::slice::from_raw_parts_mut(
                self.shared.as_ptr().add(start),
                len,
            ))
        }
    }

    fn slices_mut_pair(
        &mut self,
        a_addr: u32,
        a_len: usize,
        b_addr: u32,
        b_len: usize,
    ) -> Option<(&mut [u8], &mut [u8])> {
        let a_start = self.shared.check_range(a_addr, a_len).ok()?;
        let b_start = self.shared.check_range(b_addr, b_len).ok()?;
        let a_end = a_start.checked_add(a_len)?;
        let b_end = b_start.checked_add(b_len)?;
        if a_end > b_start && b_end > a_start {
            return None;
        }
        unsafe {
            let base = self.shared.as_ptr();
            Some((
                std::slice::from_raw_parts_mut(base.add(a_start), a_len),
                std::slice::from_raw_parts_mut(base.add(b_start), b_len),
            ))
        }
    }
}

/// Wasmtime `MemoryCreator` that binds every guest thread's `env.memory`
/// to the same `SharedGuestMemory` base address.
pub struct SharedMemoryCreator {
    shared: Arc<SharedGuestMemory>,
}

impl SharedMemoryCreator {
    pub fn new(shared: Arc<SharedGuestMemory>) -> Self {
        Self { shared }
    }
}

struct SharedLinearMemoryView {
    shared: Arc<SharedGuestMemory>,
    view_len: usize,
    capacity: usize,
}

unsafe impl LinearMemory for SharedLinearMemoryView {
    fn byte_size(&self) -> usize {
        self.view_len
    }

    fn byte_capacity(&self) -> usize {
        self.capacity
    }

    fn grow_to(&mut self, new_size: usize) -> wasmtime::Result<()> {
        if new_size > self.capacity {
            return Err(wasmtime::Error::msg(format!(
                "linear memory growth {new_size} exceeds capacity {}",
                self.capacity
            )));
        }
        self.shared
            .ensure_bytes(new_size as u64)
            .map_err(|e| wasmtime::Error::msg(format!("ensure_bytes({new_size}): {e}")))?;
        self.view_len = new_size;
        Ok(())
    }

    fn as_ptr(&self) -> *mut u8 {
        self.shared.as_ptr()
    }
}

unsafe impl MemoryCreator for SharedMemoryCreator {
    fn new_memory(&self, request: &MemoryRequest<'_>) -> wasmtime::Result<Box<dyn LinearMemory>> {
        if request.kind() != MemoryKind::LinearMemory {
            return Err(wasmtime::Error::msg(
                "SharedMemoryCreator only supports standard linear memory",
            ));
        }
        let minimum = request.minimum();
        let reserved = request.reserved_size_in_bytes();
        let guard = request.guard_size_in_bytes();
        let required_total = reserved.max(minimum).saturating_add(guard);
        if required_total > self.shared.reserved_total() {
            return Err(wasmtime::Error::msg(format!(
                "Wasmtime requested {required_total} bytes (reserved={reserved}, guard={guard}), exceeding mmap reservation {}",
                self.shared.reserved_total()
            )));
        }

        // Ensure at least `minimum` bytes are committed.
        self.shared
            .ensure_bytes(minimum as u64)
            .map_err(|e| wasmtime::Error::msg(format!("initial ensure_bytes({minimum}): {e}")))?;

        let capacity = request
            .maximum()
            .unwrap_or(self.shared.usable_limit)
            .min(self.shared.usable_limit);

        Ok(Box::new(SharedLinearMemoryView {
            shared: Arc::clone(&self.shared),
            view_len: minimum,
            capacity,
        }))
    }
}

fn host_page_size() -> usize {
    let ps = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if ps > 0 {
        ps as usize
    } else {
        4096
    }
}

#[inline]
fn align_up(value: usize, align: usize) -> usize {
    debug_assert!(align.is_power_of_two());
    (value + align - 1) & !(align - 1)
}

/// Read current process resident set size (VmRSS) from `/proc/self/status` in MiB.
pub fn current_rss_mib() -> Option<f64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kb: f64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some(kb / 1024.0);
        }
    }
    None
}
