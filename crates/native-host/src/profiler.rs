//! Lightweight, opt-in boot & runtime profiler (`--profile-boot`).
//!
//! Tracks:
//! - Win32 API call counts, execution time, and scheduled wait/sleep time
//! - Guest `blockTrace` VA sampling (every 256 basic blocks)
//! - File I/O (`FdPool::read_exact_at`) call counts, byte totals, open misses,
//!   read-size histogram, and top files
//! - Host housekeeping (`mix_audio`, `advance_time`, `flush_files`, `ddraw` frame copy)

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Default, Clone)]
struct ApiStat {
    calls: u64,
    exec_ns: u64,
    wait_ns: u64,
}

#[derive(Default, Clone)]
struct FileStat {
    reads: u64,
    bytes: u64,
    ns: u64,
}

#[derive(Default)]
struct ProfileState {
    apis: HashMap<String, ApiStat>,
    tid1_apis: HashMap<String, ApiStat>,
    tid1_api_exec_ns: u64,
    tid1_api_wait_ns: u64,
    guest_vas: HashMap<u32, u64>,
    thread_checkpoints: HashMap<u32, u64>,
    thread_dispatches: HashMap<u32, u64>,
    files: HashMap<String, FileStat>,
    io_reads: u64,
    io_bytes: u64,
    io_open_misses: u64,
    io_total_ns: u64,
    io_buckets: [u64; 4], // <=64, <=4096, <=65536, >65536
    audio_mix_calls: u64,
    audio_mix_ns: u64,
    service_host_calls: u64,
    service_host_ns: u64,
    ddraw_frame_copies: u64,
    ddraw_frame_ns: u64,
    sleep_requested_ms: u64,
    sleep_calls: u64,
}

pub struct BootProfiler {
    enabled: AtomicBool,
    start: Instant,
    state: Mutex<ProfileState>,
}

impl BootProfiler {
    pub fn new(enabled: bool) -> Arc<Self> {
        Arc::new(Self {
            enabled: AtomicBool::new(enabled),
            start: Instant::now(),
            state: Mutex::new(ProfileState::default()),
        })
    }

    #[inline]
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn record_checkpoint(&self, tid: u32, guest_va: u32) {
        if !self.is_enabled() {
            return;
        }
        let mut st = self.state.lock().unwrap();
        *st.guest_vas.entry(guest_va).or_insert(0) += 1;
        *st.thread_checkpoints.entry(tid).or_insert(0) += 1;
    }

    #[inline]
    pub fn record_api(&self, tid: u32, label: &str, exec_ns: u64, wait_ns: u64) {
        if !self.is_enabled() {
            return;
        }
        let mut st = self.state.lock().unwrap();
        *st.thread_dispatches.entry(tid).or_insert(0) += 1;
        let e = st.apis.entry(label.to_string()).or_default();
        e.calls += 1;
        e.exec_ns += exec_ns;
        e.wait_ns += wait_ns;
        if tid == 1 {
            st.tid1_api_exec_ns += exec_ns;
            st.tid1_api_wait_ns += wait_ns;
            let e1 = st.tid1_apis.entry(label.to_string()).or_default();
            e1.calls += 1;
            e1.exec_ns += exec_ns;
            e1.wait_ns += wait_ns;
        }
    }

    #[inline]
    pub fn record_sleep(&self, ms: u32) {
        if !self.is_enabled() {
            return;
        }
        let mut st = self.state.lock().unwrap();
        st.sleep_calls += 1;
        st.sleep_requested_ms += u64::from(ms);
    }

    #[inline]
    pub fn record_io(&self, path: &str, len: usize, open_miss: bool, ns: u64) {
        if !self.is_enabled() {
            return;
        }
        let mut st = self.state.lock().unwrap();
        st.io_reads += 1;
        st.io_bytes += len as u64;
        st.io_total_ns += ns;
        if open_miss {
            st.io_open_misses += 1;
        }
        let bucket = if len <= 64 {
            0
        } else if len <= 4096 {
            1
        } else if len <= 65536 {
            2
        } else {
            3
        };
        st.io_buckets[bucket] += 1;
        let f = st.files.entry(path.to_string()).or_default();
        f.reads += 1;
        f.bytes += len as u64;
        f.ns += ns;
    }

    #[inline]
    pub fn record_audio_mix(&self, ns: u64) {
        if !self.is_enabled() {
            return;
        }
        let mut st = self.state.lock().unwrap();
        st.audio_mix_calls += 1;
        st.audio_mix_ns += ns;
    }

    #[inline]
    pub fn record_service_host(&self, ns: u64) {
        if !self.is_enabled() {
            return;
        }
        let mut st = self.state.lock().unwrap();
        st.service_host_calls += 1;
        st.service_host_ns += ns;
    }

    #[inline]
    pub fn record_ddraw_frame(&self, ns: u64) {
        if !self.is_enabled() {
            return;
        }
        let mut st = self.state.lock().unwrap();
        st.ddraw_frame_copies += 1;
        st.ddraw_frame_ns += ns;
    }

    pub fn print_report(&self) {
        if !self.is_enabled() {
            return;
        }
        let elapsed_ms = self.start.elapsed().as_secs_f64() * 1000.0;
        let st = self.state.lock().unwrap();

        let total_api_exec_ms: f64 = st.apis.values().map(|a| a.exec_ns as f64).sum::<f64>() / 1e6;
        let total_api_wait_ms: f64 = st.apis.values().map(|a| a.wait_ns as f64).sum::<f64>() / 1e6;
        let total_api_calls: u64 = st.apis.values().map(|a| a.calls).sum();
        let total_checkpoints: u64 = st.thread_checkpoints.values().sum();

        println!("\n================ BOOT PROFILE REPORT ================");
        println!("Total wall time       : {:.1} ms ({:.2} s)", elapsed_ms, elapsed_ms / 1000.0);
        println!("Total Win32 API calls : {} (exec={:.1} ms, wait={:.1} ms)", total_api_calls, total_api_exec_ms, total_api_wait_ms);
        println!("Total blockTrace hits : {} (x256 blocks ~= {}M blocks)", total_checkpoints, (total_checkpoints * 256) / 1_000_000);
        println!("Sleep() requested     : {} calls, total {} ms", st.sleep_calls, st.sleep_requested_ms);
        println!(
            "Audio mix_audio       : {} calls, {:.1} ms ({:.1}% of wall)",
            st.audio_mix_calls,
            st.audio_mix_ns as f64 / 1e6,
            (st.audio_mix_ns as f64 / 1e6) * 100.0 / elapsed_ms.max(1.0)
        );
        println!(
            "service_host_locked   : {} calls, {:.1} ms",
            st.service_host_calls,
            st.service_host_ns as f64 / 1e6
        );
        println!(
            "DDraw frame copies    : {} frames, {:.1} ms",
            st.ddraw_frame_copies,
            st.ddraw_frame_ns as f64 / 1e6
        );
        let frames = st.ddraw_frame_copies.max(1) as f64;
        let tid1_exec_ms = st.tid1_api_exec_ns as f64 / 1e6;
        let tid1_wait_ms = st.tid1_api_wait_ns as f64 / 1e6;
        let tid1_guest_ms = (elapsed_ms - tid1_exec_ms - tid1_wait_ms).max(0.0);
        println!("\n--- Wall-Time Breakdown (tid=1, {} presented frames, {:.2} FPS avg, {:.1} ms/frame) ---",
            st.ddraw_frame_copies,
            st.ddraw_frame_copies as f64 / (elapsed_ms / 1000.0).max(0.001),
            elapsed_ms / frames,
        );
        println!(
            "  Guest Wasm + dispatch : {:8.1} ms ({:5.1}% | {:6.1} ms/frame)",
            tid1_guest_ms,
            tid1_guest_ms * 100.0 / elapsed_ms.max(1.0),
            tid1_guest_ms / frames
        );
        println!(
            "  tid=1 Host API exec   : {:8.1} ms ({:5.1}% | {:6.1} ms/frame)",
            tid1_exec_ms,
            tid1_exec_ms * 100.0 / elapsed_ms.max(1.0),
            tid1_exec_ms / frames
        );
        println!(
            "  tid=1 Host API wait   : {:8.1} ms ({:5.1}% | {:6.1} ms/frame)",
            tid1_wait_ms,
            tid1_wait_ms * 100.0 / elapsed_ms.max(1.0),
            tid1_wait_ms / frames
        );
        let mut tid1_sorted: Vec<_> = st.tid1_apis.iter().collect();
        tid1_sorted.sort_by(|a, b| b.1.exec_ns.cmp(&a.1.exec_ns));
        println!("  Top 15 tid=1 APIs by Exec Time:");
        for (label, a) in tid1_sorted.into_iter().take(15) {
            let ms = a.exec_ns as f64 / 1e6;
            println!(
                "    {:8} calls | {:8.1} ms ({:5.1}% | {:5.2} ms/frame) | {}",
                a.calls,
                ms,
                ms * 100.0 / elapsed_ms.max(1.0),
                ms / frames,
                label
            );
        }

        println!("\n--- Per-Thread Activity ---");
        let mut tids: Vec<u32> = st
            .thread_checkpoints
            .keys()
            .chain(st.thread_dispatches.keys())
            .copied()
            .collect();
        tids.sort_unstable();
        tids.dedup();
        for tid in tids {
            let ck = st.thread_checkpoints.get(&tid).copied().unwrap_or(0);
            let dp = st.thread_dispatches.get(&tid).copied().unwrap_or(0);
            println!("  tid={tid}: checkpoints={ck} ({:.1}%), api_calls={dp}", ck as f64 * 100.0 / total_checkpoints.max(1) as f64);
        }

        println!("\n--- File I/O (FdPool::read_exact_at) ---");
        println!(
            "  reads={} bytes={:.2} MiB open_misses={} total_io_ms={:.1} ms",
            st.io_reads,
            st.io_bytes as f64 / 1_048_576.0,
            st.io_open_misses,
            st.io_total_ns as f64 / 1e6
        );
        println!(
            "  size buckets: <=64B: {}, 65..4KB: {}, 4KB..64KB: {}, >64KB: {}",
            st.io_buckets[0], st.io_buckets[1], st.io_buckets[2], st.io_buckets[3]
        );
        let mut top_files: Vec<_> = st.files.iter().collect();
        top_files.sort_by(|a, b| b.1.reads.cmp(&a.1.reads));
        println!("  Top 15 files by read count:");
        for (path, f) in top_files.into_iter().take(15) {
            println!(
                "    {:7} reads | {:7.2} MiB | {:7.1} ms | {}",
                f.reads,
                f.bytes as f64 / 1_048_576.0,
                f.ns as f64 / 1e6,
                path
            );
        }

        println!("\n--- Top 25 Win32 APIs by Exec Time ---");
        let mut apis_exec: Vec<_> = st.apis.iter().collect();
        apis_exec.sort_by(|a, b| b.1.exec_ns.cmp(&a.1.exec_ns));
        for (label, a) in apis_exec.into_iter().take(25) {
            println!(
                "  {:8} calls | exec {:8.1} ms | wait {:8.1} ms | {}",
                a.calls,
                a.exec_ns as f64 / 1e6,
                a.wait_ns as f64 / 1e6,
                label
            );
        }

        println!("\n--- Top 10 Win32 APIs by Wait Time ---");
        let mut apis_wait: Vec<_> = st.apis.iter().filter(|(_, a)| a.wait_ns > 0).collect();
        apis_wait.sort_by(|a, b| b.1.wait_ns.cmp(&a.1.wait_ns));
        for (label, a) in apis_wait.into_iter().take(10) {
            println!(
                "  {:8} calls | wait {:8.1} ms | exec {:8.1} ms | {}",
                a.calls,
                a.wait_ns as f64 / 1e6,
                a.exec_ns as f64 / 1e6,
                label
            );
        }

        println!("\n--- Top 25 Hot Guest VAs (blockTrace samples) ---");
        let mut vas: Vec<_> = st.guest_vas.iter().collect();
        vas.sort_by(|a, b| b.1.cmp(a.1));
        for (va, count) in vas.into_iter().take(25) {
            println!(
                "  {:#010x} : {:8} samples ({:5.2}%)",
                va,
                count,
                *count as f64 * 100.0 / total_checkpoints.max(1) as f64
            );
        }
        crate::kernels::dump_kernel_stats(elapsed_ms, st.ddraw_frame_copies);
        println!("=====================================================\n");
    }
}
