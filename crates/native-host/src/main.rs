//! Native Linux / R36H ARM64 host for The Sims 1 (Complete Collection).
//!
//! Architecture overview (see ../../KNOWLEDGE.md and ../../PLAN.md):
//! - Guest x86 code (`Sims.exe` + `gimex.dll` + `ijl10.dll`) is precompiled to WASM 1.0 MVP
//!   by `compile_guest` and AOT-compiled to native ARM64 ELF (`sims_guest.aarch64.cwasm`)
//!   via `wasmtime compile --target aarch64-unknown-linux-gnu`.
//! - This host loads `.cwasm` via `mmap` (or `.wasm` when compiled with `--features jit`),
//!   bridges a shared `mmap` linear memory into `sims_runtime::Process`, serves game assets
//!   lazily from read-only POSIX `std::fs` (filtering out loose 1080p widescreen overrides),
//!   and drives headless PNG capture or SDL2 KMSDRM/GLES2 + SDL2/ALSA audio + Gamepad.

mod audio;
mod cursor;
mod display;
mod files;
mod host_memory;
mod input;
mod linker;
mod profiler;
mod scheduler;
mod sdl2_ffi;
mod snapshot;
mod splash;
mod thai_font;

use crate::audio::{AudioRingBuffer, SdlAudioOutput};
use crate::cursor::CursorState;
use crate::display::{run_headless_loop, CursorOverlay, FrameMailbox, SdlGlesDisplay};
use crate::files::{mount_game_dir, SaveStorage};
use crate::host_memory::{current_rss_mib, HostMemory, SharedGuestMemory, SharedMemoryCreator};
use crate::input::{InputQueue, SdlInputState};
use crate::linker::{
    build_load_plan, map_guest_memory, prepare_imports, RuntimeMetadata, ADDRESS_LIMIT,
    ALLOCATION_START,
};
use crate::profiler::BootProfiler;
use crate::scheduler::{run_main_thread, run_resumed_main_thread, SharedHost, SnapshotConfig};
use crate::sdl2_ffi::{SdlLib, SDL_INIT_AUDIO, SDL_INIT_EVENTS, SDL_INIT_JOYSTICK, SDL_INIT_VIDEO};
use crate::snapshot::{try_load_warm_snapshot, ResumeMap};
use anyhow::{Context, Result};
use clap::Parser;
use sims_runtime::kernel::Kernel;
use sims_runtime::Process;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use wasmtime::{Config, Engine, Module};

#[derive(Parser, Debug)]
#[command(name = "sims-r36h", about = "Native Linux/R36H host for The Sims 1")]
struct Args {
    /// Path to read-only The Sims 1 Complete Collection game directory.
    #[arg(long)]
    game_dir: PathBuf,

    /// Path to writable isolated save/registry overlay directory.
    #[arg(long)]
    save_dir: PathBuf,

    /// Path to precompiled `.cwasm` (AOT) or `.wasm` (requires `--features jit`).
    #[arg(long)]
    guest: PathBuf,

    /// Path to compiler metadata JSON (`sims_guest.json` or compact `sims_guest.meta.json`).
    #[arg(long)]
    metadata: PathBuf,

    /// Optional path to write compact runtime metadata JSON (~235 KiB) and continue.
    #[arg(long)]
    write_compact_meta: Option<PathBuf>,

    /// Precompile `.wasm` into a `.cwasm` AOT file and exit (requires `--features jit`).
    #[arg(long)]
    compile_aot: Option<PathBuf>,

    /// Optional target triple for `--compile-aot` (e.g. `aarch64-unknown-linux-gnu`).
    #[arg(long)]
    aot_target: Option<String>,

    /// Cranelift opt level for `--compile-aot`: `speed` (O2) or `size` (Os, best for Cortex-A35 32KB L1I).
    #[arg(long, default_value = "size")]
    aot_opt: String,

    /// Game language (`USEnglish` in Phase 1; `Thai` in Phase 2).
    #[arg(long, default_value = "USEnglish")]
    lang: String,

    /// Run headless (no SDL2 window) and dump captured frames to this directory.
    #[arg(long)]
    headless_out: Option<PathBuf>,

    /// Maximum runtime in seconds when running with `--headless-out`.
    #[arg(long, default_value_t = 45)]
    headless_seconds: u64,

    /// Stop headless capture after this many presented frames (0 = run until timeout).
    #[arg(long, default_value_t = 0)]
    headless_frames: u64,

    /// Texture scaling filter for GLES2 (`linear` or `nearest`).
    #[arg(long, default_value = "linear")]
    filter: String,

    /// Cursor overlay screen-pixel scale (`1.0` = exact 1:1 32x32 physical px on 640x480).
    #[arg(long, default_value_t = 1.0)]
    cursor_scale: f32,

    /// Output audio sample rate in Hz (44100 or 48000).
    #[arg(long, default_value_t = 44100)]
    audio_rate: u32,

    /// Disable SDL2 audio output.
    #[arg(long, default_value_t = false)]
    no_audio: bool,

    /// Collect and print detailed boot/runtime profiling statistics on exit.
    #[arg(long, default_value_t = false)]
    profile_boot: bool,

    /// Pass `-no_thread_init` to Sims.exe so initialization runs on the main thread without splash turn-lock contention.
    #[arg(long, default_value_t = false)]
    no_thread_init: bool,

    /// Path to warm-start snapshot file (restores instantly if valid; auto-captures at Neighborhood 1 on cold boot).
    #[arg(long)]
    snapshot: Option<PathBuf>,

    /// Path to compact basic-block resume table (`sims_guest.blocks.bin`; defaults next to `--metadata`).
    #[arg(long)]
    blocks: Option<PathBuf>,

    /// Nostalgic Makin' Magic splash duration in seconds when warm-starting from snapshot (0 = instant, press Start to skip).
    #[arg(long, default_value_t = 0)]
    splash_seconds: u64,

    /// Optional directory containing `NotoLoopedThai-Regular.ttf` for Thai GDI DrawTextA rendering.
    #[arg(long)]
    font_dir: Option<PathBuf>,

    /// Optional pixel size boost (e.g. `1` or `2`) for Thai GDI fonts on 3.5" 640x480 displays.
    #[arg(long, default_value_t = 0, allow_hyphen_values = true)]
    font_size_boost: i32,
}

fn load_guest_module(engine: &Engine, path: &Path) -> Result<Module> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    if ext == "cwasm" {
        let t0 = Instant::now();
        // Safety: The `.cwasm` artifact is produced by our own Wasmtime 51 AOT pipeline
        // from the validated `sims_guest.wasm` binary.
        let module = unsafe { Module::deserialize_file(engine, path) }
            .map_err(|e| anyhow::anyhow!("Module::deserialize_file({}): {e:?}", path.display()))?;
        println!(
            "[boot] loaded AOT module {} via mmap in {:.2?}",
            path.display(),
            t0.elapsed()
        );
        return Ok(module);
    }

    #[cfg(feature = "jit")]
    {
        let t0 = Instant::now();
        let module = Module::from_file(engine, path)
            .map_err(|e| anyhow::anyhow!("Module::from_file({}): {e:?}", path.display()))?;
        println!(
            "[boot] JIT-compiled WASM module {} in {:.2?}",
            path.display(),
            t0.elapsed()
        );
        Ok(module)
    }

    #[cfg(not(feature = "jit"))]
    {
        anyhow::bail!(
            "Runtime-only build requires a precompiled `.cwasm` artifact (got `{}`). Recompile with `--features jit` for raw `.wasm`.",
            path.display()
        )
    }
}

fn main() -> Result<()> {
    let args = Args::parse();
    let boot_t0 = Instant::now();

    if let Some(aot_out) = &args.compile_aot {
        #[cfg(feature = "jit")]
        {
            println!(
                "[aot] precompiling {} -> {} (target={:?}, opt={}, address_map=false) ...",
                args.guest.display(),
                aot_out.display(),
                args.aot_target,
                args.aot_opt
            );
            let wasm_bytes = std::fs::read(&args.guest)
                .with_context(|| format!("read {}", args.guest.display()))?;
            let mut config = Config::new();
            config.generate_address_map(false);
            let opt = if args.aot_opt.eq_ignore_ascii_case("speed") {
                wasmtime::OptLevel::Speed
            } else {
                wasmtime::OptLevel::SpeedAndSize
            };
            config.cranelift_opt_level(opt);
            if let Some(triple) = &args.aot_target {
                config
                    .target(triple)
                    .map_err(|e| anyhow::anyhow!("Config::target({triple}): {e:?}"))?;
            }
            let engine = Engine::new(&config).map_err(|e| anyhow::anyhow!("Engine::new: {e:?}"))?;
            let cwasm = engine
                .precompile_module(&wasm_bytes)
                .map_err(|e| anyhow::anyhow!("precompile_module: {e:?}"))?;
            std::fs::write(aot_out, &cwasm)
                .with_context(|| format!("write {}", aot_out.display()))?;
            println!(
                "[aot] wrote {} ({:.2} MiB) in {:.2?}",
                aot_out.display(),
                cwasm.len() as f64 / 1_048_576.0,
                boot_t0.elapsed()
            );
            return Ok(());
        }
        #[cfg(not(feature = "jit"))]
        {
            let _ = aot_out;
            anyhow::bail!("--compile-aot requires building with --features jit");
        }
    }

    println!("=== sims-r36h native host ===");
    println!("  game_dir : {}", args.game_dir.display());
    println!("  save_dir : {}", args.save_dir.display());
    println!("  guest    : {}", args.guest.display());
    println!("  metadata : {}", args.metadata.display());
    println!("  lang     : {}", args.lang);

    // 1. Parse compact runtime metadata (works with both 108 MiB sims_guest.json & 235 KiB meta).
    let t_meta = Instant::now();
    let metadata = RuntimeMetadata::load(&args.metadata)?;
    println!(
        "[boot] metadata loaded in {:.2?} (funcs={}, entry={:#010x}, trampBase={:#x})",
        t_meta.elapsed(),
        metadata.func_count,
        metadata.entry,
        metadata.tramp_base
    );
    if let Some(compact_path) = &args.write_compact_meta {
        metadata.save_compact(compact_path)?;
        println!("[boot] wrote compact metadata -> {}", compact_path.display());
    }

    // 2. Build PE LoadPlan directly from read-only game_dir binaries (<25 ms).
    let t_plan = Instant::now();
    let (plan, image_paths) = build_load_plan(&args.game_dir)?;
    println!(
        "[boot] PE LoadPlan built in {:.2?} ({} images, {} spans, {:.2} MiB)",
        t_plan.elapsed(),
        plan.images.len(),
        plan.spans.len(),
        plan.bytes.len() as f64 / 1_048_576.0
    );

    // 3. Allocate shared guest linear memory (`mmap`) and configure Wasmtime `Engine`.
    let shared_mem = SharedGuestMemory::new((4usize << 30) + (64usize << 20))?;
    let mut config = Config::new();
    config.with_host_memory(Arc::new(SharedMemoryCreator::new(Arc::clone(&shared_mem))));
    let engine = Engine::new(&config).map_err(|e| anyhow::anyhow!("Engine::new: {e:?}"))?;
    let module = load_guest_module(&engine, &args.guest)?;

    // 4. Initialize `sims_runtime::Process` + `Kernel`, mount read-only VFS + isolated save overlay.
    let mut process = Process::new(HostMemory::new(Arc::clone(&shared_mem)), ALLOCATION_START, ADDRESS_LIMIT)
        .map_err(|e| anyhow::anyhow!("Process::new: {e}"))?;
    let mut kernel = Kernel::default();

    let profiler = BootProfiler::new(args.profile_boot);
    let t_fs = Instant::now();
    let idx_stats = mount_game_dir(&mut kernel, &args.game_dir, &args.save_dir, Arc::clone(&profiler))?;
    println!(
        "[boot] VFS indexed {} files ({:.2} GiB) in {:.2?}{}; cropped {} splash(es), skipped {} widescreen overrides",
        idx_stats.files_registered,
        idx_stats.total_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
        t_fs.elapsed(),
        if idx_stats.from_cache { " [CACHED]" } else { "" },
        idx_stats.splash_cropped.len(),
        idx_stats.widescreen_skipped.len()
    );
    for s in &idx_stats.splash_cropped {
        println!("[boot] auto-cropped widescreen splash -> 800x600: {s}");
    }

    let mut storage = SaveStorage::open(&args.save_dir)?;
    storage.restore(&mut kernel, &args.lang)?;
    if args.lang.eq_ignore_ascii_case("Thai") {
        kernel.set_locale(0x41e, 874);
        if let Some(renderer) =
            crate::thai_font::ThaiTextRenderer::load(args.font_dir.as_deref(), args.font_size_boost)
        {
            kernel.set_text_renderer(Some(renderer));
        } else {
            eprintln!(
                "[thai-font] WARNING: NotoLoopedThai-Regular.ttf not found; Thai GDI text will not rasterize"
            );
        }
    }

    // 5. Map PE images, command line, TEB, func table, and resolve IAT imports.
    let command_line = if args.no_thread_init {
        "C:\\Sims\\Sims.exe -skip_intro -skip_verify -r800x600 -no_thread_init"
    } else {
        "C:\\Sims\\Sims.exe -skip_intro -skip_verify -r800x600"
    };
    map_guest_memory(
        &mut process,
        &mut kernel,
        &shared_mem,
        &metadata,
        &plan,
        command_line,
    )?;
    let prepared_imports = prepare_imports(&mut kernel, &plan, &image_paths, &metadata, &shared_mem)?;
    let images = plan.images;

    let mailbox = FrameMailbox::new();
    let input_queue = InputQueue::new();
    let cursor_state = CursorState::load_from_game_dir(&args.game_dir);

    // 5b. Attempt warm-start snapshot restore if `--snapshot` is enabled and valid.
    let snapshot_cfg = args.snapshot.as_ref().map(|p| SnapshotConfig {
        path: p.clone(),
        save_dir: args.save_dir.clone(),
        lang: args.lang.clone(),
    });
    let mut restored_run: Option<(Arc<ResumeMap>, Vec<crate::snapshot::ThreadSnapshot>)> = None;
    let mut mono_offset_ms = 0.0f64;
    if let Some(snap_path) = &args.snapshot {
        let blocks_path = args.blocks.clone().unwrap_or_else(|| {
            args.metadata
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join("sims_guest.blocks.bin")
        });
        if blocks_path.is_file() {
            match try_load_warm_snapshot(
                snap_path,
                &args.save_dir,
                &args.lang,
                metadata.entry,
                metadata.func_count,
                &shared_mem,
                &mut process,
                &mut kernel,
            ) {
                Ok(Some(loaded)) => {
                    let rmap = Arc::new(ResumeMap::load(&blocks_path)?);
                    cursor_state.restore_snapshot(&loaded.cursor);
                    mono_offset_ms = loaded.mono_ms;
                    restored_run = Some((rmap, loaded.threads));
                }
                Ok(None) => {}
                Err(e) => {
                    eprintln!("[snapshot] restore failed ({e:?}); falling back to cold boot");
                }
            }
        } else {
            println!(
                "[snapshot] blocks map {} not found; snapshot restore disabled (cold boot only)",
                blocks_path.display()
            );
        }
    }
    let already_restored = restored_run.is_some();

    // 6. Initialize display/audio mode (headless vs SDL2 KMSDRM/GLES2 + Audio).
    let headless_mode = args.headless_out.is_some();
    let (sdl_opt, mut display_opt, _audio_dev_opt, audio_ring_opt) = if headless_mode {
        let ring = (!args.no_audio).then(|| AudioRingBuffer::new(args.audio_rate));
        (None, None, None, ring)
    } else {
        let sdl = Arc::new(SdlLib::load()?);
        sdl.set_hint_str("SDL_VIDEO_KMSDRM_REQUIRE_DRM_MASTER", "0");
        let init_flags = SDL_INIT_VIDEO
            | SDL_INIT_EVENTS
            | SDL_INIT_JOYSTICK
            | if args.no_audio { 0 } else { SDL_INIT_AUDIO };
        let rc = unsafe { (sdl.init)(init_flags) };
        if rc != 0 {
            anyhow::bail!("SDL_Init failed: {}", sdl.last_error());
        }
        let linear = !args.filter.eq_ignore_ascii_case("nearest");
        let disp = SdlGlesDisplay::create(Arc::clone(&sdl), linear)?;
        let (audio_dev, audio_ring) = if args.no_audio {
            (None, None)
        } else {
            let ring = AudioRingBuffer::new(args.audio_rate);
            match SdlAudioOutput::open(Arc::clone(&sdl), Arc::clone(&ring)) {
                Ok(dev) => (Some(dev), Some(ring)),
                Err(e) => {
                    eprintln!("[audio] warning: failed to open SDL2 audio ({e}); continuing muted");
                    (None, None)
                }
            }
        };
        (Some(sdl), Some(disp), audio_dev, audio_ring)
    };

    let mut sdl_input_state = sdl_opt.as_ref().map(|sdl| {
        let linear = !args.filter.eq_ignore_ascii_case("nearest");
        SdlInputState::new(Arc::clone(sdl), linear)
    });

    // Optional nostalgic Makin' Magic splash + loadloop.wav when warm-starting from snapshot.
    if already_restored && args.splash_seconds > 0 {
        if let (Some(disp), Some(inp)) = (display_opt.as_mut(), sdl_input_state.as_mut()) {
            let user_quit = splash::run_nostalgic_splash(
                disp,
                inp,
                &input_queue,
                audio_ring_opt.as_deref(),
                &args.game_dir,
                &args.save_dir,
                &args.lang,
                args.splash_seconds,
            );
            if user_quit {
                drop(display_opt);
                drop(_audio_dev_opt);
                if let Some(sdl) = sdl_opt {
                    unsafe {
                        (sdl.quit)();
                    }
                }
                return Ok(());
            }
        }
    }

    let headless_audio = audio_ring_opt.clone();
    let host = SharedHost::new(
        engine,
        module,
        metadata,
        prepared_imports,
        shared_mem,
        process,
        kernel,
        storage,
        Arc::clone(&mailbox),
        Arc::clone(&input_queue),
        Arc::clone(&cursor_state),
        audio_ring_opt,
        Arc::clone(&profiler),
        snapshot_cfg,
        mono_offset_ms,
        already_restored,
    );

    if let Some(rss) = current_rss_mib() {
        println!(
            "[boot] pre-entry ready in {:.2?}, RSS = {rss:.1} MiB",
            boot_t0.elapsed()
        );
    }

    // 7. Spawn main guest execution (`WinMain`) on a dedicated 8 MiB stack OS thread
    //    so the main OS thread owns SDL2 KMSDRM/GLES2 rendering & events cleanly.
    let host_for_guest = Arc::clone(&host);
    let mailbox_for_guest = Arc::clone(&mailbox);
    let guest_thread = thread::Builder::new()
        .name("sims-guest-main".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            let res = if let Some((rmap, threads)) = restored_run {
                run_resumed_main_thread(&host_for_guest, &rmap, threads)
            } else {
                run_main_thread(&host_for_guest, &images)
            };
            mailbox_for_guest.mark_finished();
            res
        })
        .context("spawn sims-guest-main thread")?;

    // 8. Drive either headless PNG capture loop or SDL2 60 Hz presentation + input loop.
    if let Some(out_dir) = &args.headless_out {
        let host_abort = Arc::clone(&host);
        let frames = run_headless_loop(
            &mailbox,
            headless_audio.as_deref(),
            out_dir,
            args.headless_seconds,
            args.headless_frames,
            &move || host_abort.request_abort("headless capture finished"),
        )?;
        println!(
            "[headless] completed: {frames} frames captured in {:.2?}",
            boot_t0.elapsed()
        );
        println!("[cursor] headless state: {}", cursor_state.debug_summary());
    } else if let (Some(disp), Some(mut input_state)) = (display_opt.as_mut(), sdl_input_state) {
        let mut last_tick = Instant::now();
        let mut fps_timer = Instant::now();
        let mut fps_frames = 0u32;
        let mut last_frame = None;

        loop {
            let now = Instant::now();
            let dt = now.duration_since(last_tick).as_secs_f32().min(0.1);
            last_tick = now;

            let (win_w, win_h) = disp.window_size();
            if input_state.poll(&input_queue, win_w, win_h, dt) {
                println!("[host] quit requested by user");
                host.request_abort("user quit");
                break;
            }
            disp.set_linear_filter(input_state.linear_filter);

            let (frame_opt, finished) = if last_frame.is_some() {
                mailbox.try_take_frame()
            } else {
                mailbox.wait_frame(Duration::from_millis(16))
            };
            if let Some(frame) = frame_opt {
                last_frame = Some(frame);
                fps_frames += 1;
            }
            if let Some(frame) = last_frame.as_ref() {
                let present_t0 = Instant::now();
                let cursor_snap = cursor_state.active_sprite();
                let (cx, cy) = input_state.cursor_pos();
                let cursor_overlay = cursor_snap.as_ref().map(|(version, sprite)| CursorOverlay {
                    version: *version,
                    sprite: sprite.as_ref(),
                    game_x: cx,
                    game_y: cy,
                    scale: args.cursor_scale,
                });
                disp.present(frame, input_state.uv_rect(), cursor_overlay);
                // Guard against non-vsync drivers spinning above 60 Hz.
                let elapsed = present_t0.elapsed();
                if elapsed < Duration::from_millis(4) {
                    thread::sleep(Duration::from_millis(16).saturating_sub(elapsed));
                }
            }

            if fps_timer.elapsed() >= Duration::from_secs(5) {
                let secs = fps_timer.elapsed().as_secs_f64();
                let fps = f64::from(fps_frames) / secs;
                let rss = current_rss_mib()
                    .map(|v| format!("{v:.1} MiB"))
                    .unwrap_or_else(|| "?".into());
                println!("[perf] FPS={fps:.1} RSS={rss}");
                fps_timer = Instant::now();
                fps_frames = 0;
            }

            if finished {
                break;
            }
        }
    }

    host.shutdown_and_flush();
    profiler.print_report();
    let guest_res = guest_thread
        .join()
        .map_err(|_| anyhow::anyhow!("guest main thread panicked"))?;

    drop(display_opt);
    drop(_audio_dev_opt);
    if let Some(sdl) = sdl_opt {
        unsafe {
            (sdl.quit)();
        }
    }

    guest_res
}
