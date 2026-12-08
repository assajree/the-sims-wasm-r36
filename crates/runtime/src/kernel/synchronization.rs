//! Thread-local storage and reentrant critical-section ownership.
use super::*;

/// Magic tag written at `[CRITICAL_SECTION + 12]` when `Kernel::cs_mirror` is enabled.
/// Matches `sims_compiler::translate::abi::CS_MIRROR_MAGIC`.
pub const CS_MIRROR_MAGIC: u32 = 0x4353_4d31;

impl Kernel {
    /// Pull `{owner_tid, depth}` from guest RAM into `self.locks[addr]` when `cs_mirror` is active.
    #[inline]
    pub(super) fn pull_cs_mirror<M: GuestMemory>(&mut self, process: &Process<M>, addr: u32) {
        if !self.cs_mirror {
            return;
        }
        if let Some(lock) = self.locks.get_mut(&addr) {
            let mut buf = [0u8; 16];
            if process.read(addr, &mut buf).is_ok() {
                let magic = u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]);
                if magic == CS_MIRROR_MAGIC {
                    let owner = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
                    let depth = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
                    lock.owner = if owner == 0 { None } else { Some(owner) };
                    lock.depth = depth;
                }
            }
        }
    }

    /// Push `{owner_tid, depth, waiters, CS_MIRROR_MAGIC}` from `self.locks[addr]` into guest RAM.
    #[inline]
    pub(super) fn push_cs_mirror<M: GuestMemory>(&self, process: &mut Process<M>, addr: u32) {
        if !self.cs_mirror {
            return;
        }
        if let Some(lock) = self.locks.get(&addr) {
            let mut buf = [0u8; 16];
            buf[0..4].copy_from_slice(&lock.owner.unwrap_or(0).to_le_bytes());
            buf[4..8].copy_from_slice(&lock.depth.to_le_bytes());
            buf[8..12].copy_from_slice(&(lock.queue.len() as u32).to_le_bytes());
            buf[12..16].copy_from_slice(&CS_MIRROR_MAGIC.to_le_bytes());
            let _ = process.write(addr, &buf);
        }
    }

    /// Pull all mirrored critical sections from guest RAM into `self.locks` (before saving snapshot).
    pub fn sync_cs_from_guest<M: GuestMemory>(&mut self, process: &Process<M>) {
        if !self.cs_mirror {
            return;
        }
        for (&addr, lock) in self.locks.iter_mut() {
            let mut buf = [0u8; 16];
            if process.read(addr, &mut buf).is_ok() {
                let magic = u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]);
                if magic == CS_MIRROR_MAGIC {
                    let owner = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
                    let depth = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
                    lock.owner = if owner == 0 { None } else { Some(owner) };
                    lock.depth = depth;
                }
            }
        }
    }

    /// Push all `self.locks` entries into guest RAM mirror (after restoring snapshot).
    pub fn sync_cs_to_guest<M: GuestMemory>(&self, process: &mut Process<M>) {
        if !self.cs_mirror {
            return;
        }
        for (&addr, lock) in self.locks.iter() {
            let mut buf = [0u8; 16];
            buf[0..4].copy_from_slice(&lock.owner.unwrap_or(0).to_le_bytes());
            buf[4..8].copy_from_slice(&lock.depth.to_le_bytes());
            buf[8..12].copy_from_slice(&(lock.queue.len() as u32).to_le_bytes());
            buf[12..16].copy_from_slice(&CS_MIRROR_MAGIC.to_le_bytes());
            let _ = process.write(addr, &buf);
        }
    }

    /// Uncontended fast-path for `EnterCriticalSection`.
    /// Returns `true` if `tid` acquired (or re-entered) the lock immediately without suspension.
    #[inline]
    pub fn try_enter_critical_section_fast<M: GuestMemory>(
        &mut self,
        process: &mut Process<M>,
        tid: u32,
        addr: u32,
    ) -> bool {
        self.pull_cs_mirror(process, addr);
        let acquired = if let Some(lock) = self.locks.get_mut(&addr) {
            if lock.owner.is_none() || lock.owner == Some(tid) {
                if let Some(next_depth) = lock.depth.checked_add(1) {
                    lock.owner = Some(tid);
                    lock.depth = next_depth;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        };
        if acquired {
            self.push_cs_mirror(process, addr);
        }
        acquired
    }

    /// Uncontended fast-path for `LeaveCriticalSection`.
    /// Returns `true` if `tid` released the lock with no waiters to wake.
    #[inline]
    pub fn try_leave_critical_section_fast<M: GuestMemory>(
        &mut self,
        process: &mut Process<M>,
        tid: u32,
        addr: u32,
    ) -> bool {
        self.pull_cs_mirror(process, addr);
        let released = if let Some(lock) = self.locks.get_mut(&addr) {
            if lock.owner == Some(tid) && lock.depth > 0 {
                if lock.depth > 1 {
                    lock.depth -= 1;
                    true
                } else if lock.queue.is_empty() {
                    lock.depth = 0;
                    lock.owner = None;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        };
        if released {
            self.push_cs_mirror(process, addr);
        }
        released
    }

    /// Atomic relative to the single guest execution worker: this call never suspends.
    /// This is not a shared-memory host atomic and must change before parallel guest threads exist.
    pub(super) fn interlocked<M: GuestMemory>(
        &mut self,
        process: &mut Process<M>,
        call: Call,
        args: &[u32],
    ) -> Result<u32> {
        if args[0] & 3 != 0 {
            return Err(Error::Host(
                "Interlocked operation requires a DWORD-aligned address".into(),
            ));
        }
        use crate::U32Update;
        let operation = match call {
            Call::InterlockedIncrement => U32Update::Add(1),
            Call::InterlockedDecrement => U32Update::Add(u32::MAX),
            Call::InterlockedExchange => U32Update::Exchange(args[1]),
            Call::InterlockedExchangeAdd => U32Update::Add(args[1]),
            Call::InterlockedCompareExchange => U32Update::CompareExchange {
                exchange: args[1],
                comparand: args[2],
            },
            _ => return Err(Error::Host("incorrect Interlocked service routing".into())),
        };
        // Validate writable ownership even when compare-exchange leaves the value unchanged.
        let previous = process.update_u32(args[0], operation)?;
        Ok(
            if matches!(
                call,
                Call::InterlockedIncrement | Call::InterlockedDecrement
            ) {
                operation.apply(previous)
            } else {
                previous
            },
        )
    }

    pub(super) fn synchronization<M: GuestMemory>(
        &mut self,
        process: &mut Process<M>,
        call: Call,
        args: &[u32],
    ) -> Result<u32> {
        let result = match call {
            Call::SetThreadPriority | Call::GetThreadPriority => {
                if args[0] != 0xffff_fffe {
                    self.fail(6); // ERROR_INVALID_HANDLE; only the current-thread pseudohandle exists.
                    return Ok(if call == Call::GetThreadPriority {
                        0x7fff_ffff
                    } else {
                        0
                    });
                }
                if call == Call::GetThreadPriority {
                    return Ok(self.thread().priority as u32);
                }
                let priority = args[1] as i32;
                if matches!(priority, 0x10000 | 0x20000) {
                    return Err(Error::Host(
                        "thread background resource scheduling is unsupported".into(),
                    ));
                }
                if !matches!(priority, -15 | -2..=2 | 15) {
                    return Ok(self.fail(87));
                }
                // One runnable guest thread: store Windows priority state, but do not
                // claim control over browser/OS scheduling or create native threads.
                self.thread().priority = priority;
                1
            }
            Call::InitializeCriticalSection => {
                let mut init = [0u8; 24];
                if self.cs_mirror {
                    init[12..16].copy_from_slice(&CS_MIRROR_MAGIC.to_le_bytes());
                }
                process.write(args[0], &init)?;
                self.locks.insert(args[0], CriticalSection::default());
                0
            }
            Call::DeleteCriticalSection => {
                if self.locks.remove(&args[0]).is_none() {
                    return Err(Error::Host("deleting unknown critical section".into()));
                }
                if self.cs_mirror {
                    let _ = process.write(args[0], &[0; 16]);
                }
                0
            }
            Call::EnterCriticalSection | Call::TryEnterCriticalSection => {
                self.pull_cs_mirror(process, args[0]);
                let lock = self
                    .locks
                    .get_mut(&args[0])
                    .ok_or_else(|| Error::Host("entering unknown critical section".into()))?;
                if lock.owner.is_some_and(|owner| owner != self.thread_id) {
                    if call == Call::TryEnterCriticalSection {
                        return Ok(0);
                    }
                    return Err(Error::Host(
                        "contended critical section requires scheduler suspension".into(),
                    ));
                }
                lock.owner = Some(self.thread_id);
                lock.depth = lock.depth.checked_add(1).ok_or(Error::InvalidRange)?;
                self.push_cs_mirror(process, args[0]);
                1
            }
            Call::LeaveCriticalSection => {
                self.pull_cs_mirror(process, args[0]);
                let lock = self
                    .locks
                    .get_mut(&args[0])
                    .ok_or_else(|| Error::Host("leaving unknown critical section".into()))?;
                if lock.owner != Some(self.thread_id) {
                    return Err(Error::Host(
                        "critical section owned by another thread".into(),
                    ));
                }
                lock.depth -= 1;
                if lock.depth == 0 {
                    if let Some((owner, token)) = lock.queue.pop_front() {
                        lock.owner = Some(owner);
                        lock.depth = 1;
                        self.events.complete(token, 0);
                    } else {
                        lock.owner = None;
                    }
                }
                self.push_cs_mirror(process, args[0]);
                0
            }
            Call::TlsAlloc => {
                if let Some(slot) = (0..64).find(|slot| !self.tls_slots.contains(slot)) {
                    self.tls_slots.insert(slot);
                    slot
                } else {
                    self.fail(8);
                    u32::MAX
                }
            }
            Call::TlsFree => {
                if !self.tls_slots.remove(&args[0]) {
                    return Ok(self.fail(87));
                }
                for thread in self.threads.values_mut() {
                    thread.tls.remove(&args[0]);
                }
                1
            }
            Call::TlsGetValue => {
                if !self.tls_slots.contains(&args[0]) {
                    return Ok(self.fail(87));
                }
                self.thread().error = 0;
                *self.thread().tls.get(&args[0]).unwrap_or(&0)
            }
            Call::TlsSetValue => {
                if !self.tls_slots.contains(&args[0]) {
                    return Ok(self.fail(87));
                }
                self.thread().tls.insert(args[0], args[1]);
                1
            }
            Call::GetCurrentThreadId => self.thread_id,
            Call::GetLastError => self.thread().error,
            Call::SetLastError => {
                self.thread().error = args[0];
                0
            }
            _ => return Err(Error::Host("incorrect kernel service routing".into())),
        };
        Ok(result)
    }
}

#[cfg(test)]
mod cs_mirror_tests {
    use super::*;
    use crate::SparseMemory;

    fn read_u32(p: &Process<SparseMemory>, addr: u32) -> u32 {
        let mut b = [0u8; 4];
        p.read(addr, &mut b).unwrap();
        u32::from_le_bytes(b)
    }

    fn write_u32(p: &mut Process<SparseMemory>, addr: u32, v: u32) {
        p.write(addr, &v.to_le_bytes()).unwrap();
    }

    #[test]
    fn cs_mirror_coherence_contention_try_enter_snapshot_and_delete() {
        let mut k = Kernel::default();
        let mut p = Process::new(SparseMemory::default(), 0x10000, 0x100_0000).unwrap();
        p.map(0x2000, &[0xaa; 24], true).unwrap();
        k.set_cs_mirror(true);

        let init = resolve("kernel32", "InitializeCriticalSection").unwrap().id;
        let enter = resolve("kernel32", "EnterCriticalSection").unwrap().id;
        let try_enter = resolve("kernel32", "TryEnterCriticalSection").unwrap().id;
        let leave = resolve("kernel32", "LeaveCriticalSection").unwrap().id;
        let delete = resolve("kernel32", "DeleteCriticalSection").unwrap().id;

        // 1. Initialize writes [0, 0, 0, CS_MIRROR_MAGIC].
        k.call(&mut p, init, &[0x2000]).unwrap();
        assert_eq!(read_u32(&p, 0x2000), 0);
        assert_eq!(read_u32(&p, 0x2004), 0);
        assert_eq!(read_u32(&p, 0x2008), 0);
        assert_eq!(read_u32(&p, 0x200c), CS_MIRROR_MAGIC);

        // 2. Simulate 0-FFI inline Wasm acquire by tid=1 (Kernel::locks still sees None).
        write_u32(&mut p, 0x2000, 1);
        write_u32(&mut p, 0x2004, 1);

        // 3. tid=2 tries TryEnterCriticalSection via host -> must pull mirror and return 0!
        k.set_thread(2).unwrap();
        assert_eq!(k.call(&mut p, try_enter, &[0x2000]).unwrap(), 0);

        // 4. tid=2 hits contended EnterCriticalSection via schedule_call -> must wait & set waiters=1!
        let ScheduleOutcome::Wait { token, .. } =
            k.schedule_call(&mut p, enter, &[0x2000], 0.0).unwrap()
        else {
            panic!("expected contended wait for tid=2");
        };
        assert_eq!(read_u32(&p, 0x2000), 1);
        assert_eq!(read_u32(&p, 0x2004), 1);
        assert_eq!(read_u32(&p, 0x2008), 1);

        // 5. Simulate tid=1 inline recursive enter (depth=2) then inline leave (depth=1).
        write_u32(&mut p, 0x2004, 2);
        write_u32(&mut p, 0x2004, 1);

        // 6. Snapshot capture syncs guest RAM -> Kernel::locks, and restore syncs back to RAM.
        k.sync_cs_from_guest(&p);
        assert_eq!(k.locks[&0x2000].owner, Some(1));
        assert_eq!(k.locks[&0x2000].depth, 1);
        let snap_bytes = serde_json::to_vec(&k.snapshot_ref()).unwrap();
        let snap: KernelSnapshot = serde_json::from_slice(&snap_bytes).unwrap();
        let mut k2 = Kernel::default();
        k2.restore_snapshot(snap).unwrap();
        k2.set_cs_mirror(true);
        write_u32(&mut p, 0x2000, 0);
        write_u32(&mut p, 0x2004, 0);
        write_u32(&mut p, 0x2008, 0);
        write_u32(&mut p, 0x200c, 0);
        k2.sync_cs_to_guest(&mut p);
        assert_eq!(read_u32(&p, 0x2000), 1);
        assert_eq!(read_u32(&p, 0x2004), 1);
        assert_eq!(read_u32(&p, 0x2008), 1);
        assert_eq!(read_u32(&p, 0x200c), CS_MIRROR_MAGIC);

        // 7. tid=1 final leave sees waiters=1 -> falls back to host LeaveCriticalSection,
        //    transfers ownership atomically to tid=2, clears waiters=0, completes token!
        k2.set_thread(1).unwrap();
        k2.call(&mut p, leave, &[0x2000]).unwrap();
        assert_eq!(read_u32(&p, 0x2000), 2);
        assert_eq!(read_u32(&p, 0x2004), 1);
        assert_eq!(read_u32(&p, 0x2008), 0);
        let ready = k2.take_ready_waits();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].token, token);

        // 8. Host fast-path leave by tid=2 updates guest RAM mirror to unlocked.
        assert!(k2.try_leave_critical_section_fast(&mut p, 2, 0x2000));
        assert_eq!(read_u32(&p, 0x2000), 0);
        assert_eq!(read_u32(&p, 0x2004), 0);

        // 9. DeleteCriticalSection zeroes magic so inline Wasm falls back cleanly.
        k2.call(&mut p, delete, &[0x2000]).unwrap();
        assert_eq!(read_u32(&p, 0x200c), 0);
        assert!(k2.schedule_call(&mut p, enter, &[0x2000], 0.0).is_err());
    }

    #[test]
    fn cs_mirror_multi_waiter_fifo_and_cancel_wait_self_heal() {
        let mut k = Kernel::default();
        let mut p = Process::new(SparseMemory::default(), 0x10000, 0x100_0000).unwrap();
        p.map(0x3000, &[0; 24], true).unwrap();
        k.set_cs_mirror(true);

        let init = resolve("kernel32", "InitializeCriticalSection").unwrap().id;
        let enter = resolve("kernel32", "EnterCriticalSection").unwrap().id;
        let leave = resolve("kernel32", "LeaveCriticalSection").unwrap().id;

        k.call(&mut p, init, &[0x3000]).unwrap();

        // tid=1 acquires via inline Wasm mirror.
        write_u32(&mut p, 0x3000, 1);
        write_u32(&mut p, 0x3004, 1);

        // tid=2 and tid=3 both contend -> FIFO queue has 2 waiters, RAM mirror shows waiters=2.
        k.set_thread(2).unwrap();
        let ScheduleOutcome::Wait { token: tok2, .. } =
            k.schedule_call(&mut p, enter, &[0x3000], 0.0).unwrap()
        else {
            panic!("expected tid=2 wait");
        };
        assert_eq!(read_u32(&p, 0x3008), 1);

        k.set_thread(3).unwrap();
        let ScheduleOutcome::Wait { token: tok3, .. } =
            k.schedule_call(&mut p, enter, &[0x3000], 0.0).unwrap()
        else {
            panic!("expected tid=3 wait");
        };
        assert_eq!(read_u32(&p, 0x3008), 2);

        // tid=1 leaves -> transfers to tid=2, waiters drops 2 -> 1.
        k.set_thread(1).unwrap();
        k.call(&mut p, leave, &[0x3000]).unwrap();
        assert_eq!(read_u32(&p, 0x3000), 2);
        assert_eq!(read_u32(&p, 0x3004), 1);
        assert_eq!(read_u32(&p, 0x3008), 1);
        let ready1 = k.take_ready_waits();
        assert_eq!(ready1.len(), 1);
        assert_eq!(ready1[0].token, tok2);

        // Now abort/cancel tid=3's wait (RAM mirror still has stale waiters=1 until next host leave).
        assert!(k.cancel_wait(tok3));
        assert_eq!(read_u32(&p, 0x3008), 1);

        // tid=2 leaves via fast path (which falls back from inline Wasm because waiters==1):
        // self-heals waiters -> 0 and unlocks cleanly!
        assert!(k.try_leave_critical_section_fast(&mut p, 2, 0x3000));
        assert_eq!(read_u32(&p, 0x3000), 0);
        assert_eq!(read_u32(&p, 0x3004), 0);
        assert_eq!(read_u32(&p, 0x3008), 0);
        assert_eq!(read_u32(&p, 0x300c), CS_MIRROR_MAGIC);
        assert!(k.take_ready_waits().is_empty());

        // Same self-heal via Kernel::call(LeaveCriticalSection) directly.
        k.set_thread(1).unwrap();
        assert!(k.try_enter_critical_section_fast(&mut p, 1, 0x3000));
        k.set_thread(4).unwrap();
        let ScheduleOutcome::Wait { token: tok4, .. } =
            k.schedule_call(&mut p, enter, &[0x3000], 0.0).unwrap()
        else {
            panic!("expected tid=4 wait");
        };
        assert!(k.cancel_wait(tok4));
        k.set_thread(1).unwrap();
        k.call(&mut p, leave, &[0x3000]).unwrap();
        assert_eq!(read_u32(&p, 0x3000), 0);
        assert_eq!(read_u32(&p, 0x3004), 0);
        assert_eq!(read_u32(&p, 0x3008), 0);
        assert_eq!(read_u32(&p, 0x300c), CS_MIRROR_MAGIC);
    }
}
