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
mod dialog_nav;
mod display;
mod files;
mod gfx_options;
mod host_memory;
mod input;
mod kernels;
mod linker;
mod osk;
mod profiler;
mod scheduler;
mod sdl2_ffi;
mod smooth_pan;
mod snapshot;
mod splash;
mod thai_font;
mod wasm2c_backend;

use crate::audio::{AudioRingBuffer, SdlAudioOutput};
use crate::cursor::CursorState;
use crate::dialog_nav::DialogNavShared;
use crate::display::{run_headless_loop, CursorOverlay, FrameMailbox, SdlGlesDisplay};
use crate::files::{mount_game_dir, SaveStorage};
use crate::gfx_options::{
    persist_gfx_options_in_cfg, read_from_guest_memory, DetailLevel, GfxOptions,
};
use crate::host_memory::{current_rss_mib, HostMemory, SharedGuestMemory, SharedMemoryCreator};
use crate::input::{InputQueue, SdlInputState};
use crate::linker::{
    build_load_plan, map_guest_memory, prepare_imports, RuntimeMetadata, ADDRESS_LIMIT,
    ALLOCATION_START, HOST_FLAGS_ADDR, HOST_FLAG_ISO_CULL_DISABLED_OFFSET,
    HOST_FLAG_LOD_SHADOW_SKIP_COUNT_OFFSET, HOST_FLAG_PAN_LOD_OFFSET,
};
use crate::profiler::BootProfiler;
use crate::scheduler::{
    run_main_thread, run_resumed_main_thread, ColdBootMode, ExitSnapConfig, GuestBackend,
    SharedHost, SnapshotConfig, SNAP_OSD_ERR, SNAP_OSD_OK, SNAP_OSD_SAVING,
};
use crate::wasm2c_backend::Wasm2cGuestLib;
use crate::sdl2_ffi::{SdlLib, SDL_INIT_AUDIO, SDL_INIT_EVENTS, SDL_INIT_JOYSTICK, SDL_INIT_VIDEO};
use crate::smooth_pan::{PanLodMode, PanMode, SmoothPanState};
use crate::snapshot::{file_crc32, try_load_warm_snapshot, ResumeMap};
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

    /// Path to precompiled `.cwasm` (Wasmtime AOT), `.so` (sharded `wasm2c`), or `.wasm` (`--features jit`).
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

    /// Maximum virtual mouse cursor speed in guest pixels/sec for Left Analog Stick.
    #[arg(long, default_value_t = 480.0)]
    cursor_speed: f32,

    /// Normal tier virtual mouse cursor speed (px/sec) for `L3` toggle.
    #[arg(long, default_value_t = 480.0)]
    cursor_speed_normal: f32,

    /// Fast tier virtual mouse cursor speed (px/sec) for `L3` toggle.
    #[arg(long, default_value_t = 640.0)]
    cursor_speed_fast: f32,

    /// Constant Slow Mouse precision speed (px/sec) while holding `Y`.
    #[arg(long, default_value_t = 224.0)]
    slow_mouse_speed: f32,

    /// A/B mouse click mapping: `auto` (follow playOS/ArkOS OK button), `a` (A=Left), or `b` (B=Left).
    #[arg(long, default_value = "auto")]
    swap_ab: String,

    /// Optional custom button remap config file (`controls.cfg`, generated by Sims_Config.sh).
    #[arg(long)]
    controls_cfg: Option<PathBuf>,

    /// Optional `sims.cfg` path for persisting permanent L3 cursor speed changes.
    #[arg(long)]
    sims_cfg: Option<PathBuf>,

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

    /// Show a lightweight GPU-composited Guest FPS counter badge in the top-right corner.
    #[arg(long, default_value_t = false)]
    show_fps: bool,

    /// Right Stick camera pan mode: `smooth` (Analog Direct-Delta + 60 FPS GPU Smooth Pan) or `classic` (arrow keys).
    #[arg(long, default_value = "smooth")]
    pan_mode: String,

    /// Max Analog Smooth Pan speed in guest pixels/sec (`120..800`, default `320`).
    #[arg(long, default_value_t = 320.0)]
    pan_speed: f32,

    /// Disable 60 FPS Dual-Layer GPU Smooth Pan (keeps Direct-Delta CPU panning in `smooth` mode).
    #[arg(long, default_value_t = false)]
    no_gpu_smooth_pan: bool,

    /// Disable redundant Pass 0 draw-loop skip (`op = 30`, for A/B diagnostics).
    #[arg(long, default_value_t = false)]
    no_pass0_skip: bool,

    /// Disable E2.1 isometric top-cull (`0x4ad6cc`) and empty-tile fast-skip (`0x4adabb`) for A/B parity checks.
    #[arg(long, default_value_t = false)]
    no_iso_cull: bool,

    /// Auto-snap mouse cursor to dialog/family/CAS buttons and navigate with D-Pad (`1`/`true` or `0`/`false`).
    #[arg(long, default_value = "1")]
    auto_dialog_mouse: String,

    /// Restore previous mouse cursor position when closing a dialog/screen (`1`/`true` or `0`/`false`).
    #[arg(long, default_value = "0")]
    dialog_mouse_restore: String,

    /// Dynamic Pan LOD mode: `auto` (defer GC / skip transient ground shadows only during >50 ms Lot pan spikes) or `off`.
    #[arg(long, default_value = "auto")]
    pan_lod: String,

    /// Invert Right Stick X/Y camera pan axes (`1`/`true` = drag-style invert X/Y, `0`/`false` = standard).
    #[arg(long, default_value = "1")]
    pan_invert: String,

    /// Target FPS cap (`10`, `15`, `20`, `30`, or `60`; default `30`).
    #[arg(long, default_value_t = 30)]
    fps_cap: u32,

    /// FPS cap scope: `guest` (cap guest FPS, keep 60 Hz cursor/OSK) or `both` (cap guest + GPU display).
    #[arg(long, default_value = "guest")]
    fps_cap_mode: String,

    /// Cold-boot loading screen scheduling preset (`smooth` or `fast`; default `smooth`).
    #[arg(long, default_value = "smooth")]
    cold_boot_mode: String,

    /// Disable host-side C overrides (`overrides/src/*.c`) when running a `wasm2c` `.so` guest.
    #[arg(long, default_value_t = false)]
    no_c_overrides: bool,

    /// Comma-separated screens that always force a warm-start snapshot before exiting (`pick_family,create_family,create_sim`).
    #[arg(long, default_value = "pick_family,create_family,create_sim")]
    exit_snap_force: String,

    /// Auto-save warm-start snapshot before exiting on all other post-boot screens (`1`/`true`/`on` or `0`/`false`/`off`).
    #[arg(long, default_value = "0")]
    exit_snap_other: String,

    /// In-game Shadows (`1`/`on` or `0`/`off`, default `0`).
    #[arg(long, default_value = "0")]
    gfx_shadows: String,

    /// In-game Lighting (`1`/`on` or `0`/`off`, default `0`).
    #[arg(long, default_value = "0")]
    gfx_lighting: String,

    /// In-game UI Transparency (`1`/`on` or `0`/`off`, default `0`).
    #[arg(long, default_value = "0")]
    gfx_trans_ui: String,

    /// In-game Terrain Detail (`low`, `med`, or `high`, default `med`).
    #[arg(long, default_value = "med")]
    gfx_terrain: String,

    /// In-game Character Detail (`low`, `med`, or `high`, default `low`).
    #[arg(long, default_value = "low")]
    gfx_char: String,

    /// In-game Live Picture-in-Picture (`1`/`on` or `0`/`off`, default `0`).
    #[arg(long, default_value = "0")]
    gfx_pip: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FpsCapMode {
    Guest,
    Both,
}

impl FpsCapMode {
    fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "both" | "full" | "all" => Self::Both,
            _ => Self::Guest,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Guest => "guest",
            Self::Both => "both",
        }
    }
}

fn normalize_fps_cap(raw: u32) -> u32 {
    match raw {
        10 | 15 | 20 | 30 | 60 => raw,
        v if v < 13 => 10,
        v if v < 18 => 15,
        v if v < 25 => 20,
        v if v < 45 => 30,
        _ => 60,
    }
}

fn parse_bool_flag(raw: &str, default: bool) -> bool {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => true,
        "0" | "false" | "no" | "off" => false,
        _ => default,
    }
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

    // 3. Allocate shared guest linear memory (`mmap`) and load the selected guest backend (`.so` vs `.cwasm`/`.wasm`).
    let shared_mem = SharedGuestMemory::new((4usize << 30) + (64usize << 20))?;
    let guest_ext = args
        .guest
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_wasm2c_backend = guest_ext == "so";
    let backend = if is_wasm2c_backend {
        let t_so = Instant::now();
        let lib = Wasm2cGuestLib::load(&args.guest, &shared_mem, !args.no_c_overrides)?;
        println!(
            "[boot] loaded wasm2c guest {} in {:.2?} (c_overrides={}, registered={}/{})",
            args.guest.display(),
            t_so.elapsed(),
            if lib.c_overrides_enabled { "on" } else { "off" },
            lib.registered_overrides,
            lib.so_override_slots
        );
        GuestBackend::Wasm2c(lib)
    } else {
        let mut config = Config::new();
        config.with_host_memory(Arc::new(SharedMemoryCreator::new(Arc::clone(&shared_mem))));
        let engine = Engine::new(&config).map_err(|e| anyhow::anyhow!("Engine::new: {e:?}"))?;
        let module = load_guest_module(&engine, &args.guest)?;
        GuestBackend::Wasmtime { engine, module }
    };

    // 4. Initialize `sims_runtime::Process` + `Kernel`, mount read-only VFS + isolated save overlay.
    let mut process = Process::new(HostMemory::new(Arc::clone(&shared_mem)), ALLOCATION_START, ADDRESS_LIMIT)
        .map_err(|e| anyhow::anyhow!("Process::new: {e}"))?;
    let mut kernel = Kernel::default();

    let profiler = BootProfiler::new(args.profile_boot);
    kernels::set_kernel_profiling(args.profile_boot);
    kernels::set_pass0_skip_enabled(!args.no_pass0_skip);
    let pan_mode = PanMode::parse(&args.pan_mode);
    let pan_lod_mode = PanLodMode::parse(&args.pan_lod);
    let pan_invert = parse_bool_flag(&args.pan_invert, true);
    let smooth_pan = SmoothPanState::new_with_lod(
        pan_mode,
        args.pan_speed,
        !args.no_gpu_smooth_pan,
        pan_lod_mode,
    );
    println!(
        "[pan] mode={} speed={:.0} px/s invert={} gpu_smooth_pan={} pass0_skip={} iso_cull={} pan_lod={}",
        pan_mode.as_str(),
        args.pan_speed.clamp(120.0, 800.0),
        if pan_invert { "on" } else { "off" },
        if !args.no_gpu_smooth_pan && pan_mode == PanMode::Smooth {
            "on"
        } else {
            "off"
        },
        if !args.no_pass0_skip { "on" } else { "off" },
        if !args.no_iso_cull { "on" } else { "off" },
        pan_lod_mode.as_str()
    );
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
    let mut thai_renderer: Option<Arc<crate::thai_font::ThaiTextRenderer>> = None;
    if args.lang.eq_ignore_ascii_case("Thai") {
        kernel.set_locale(0x41e, 874);
        if let Some(renderer) =
            crate::thai_font::ThaiTextRenderer::load(args.font_dir.as_deref(), args.font_size_boost)
        {
            thai_renderer = Some(Arc::clone(&renderer));
            kernel.set_text_renderer(Some(renderer));
        } else {
            eprintln!(
                "[thai-font] WARNING: NotoLoopedThai-Regular.ttf not found; Thai GDI text will not rasterize"
            );
        }
    }

    // 5. Map PE images, command line, TEB, func table, and resolve IAT imports.
    let gfx_opts = GfxOptions {
        shadows: GfxOptions::parse_bool_flag(&args.gfx_shadows),
        lighting: GfxOptions::parse_bool_flag(&args.gfx_lighting),
        trans_ui: GfxOptions::parse_bool_flag(&args.gfx_trans_ui),
        terrain: DetailLevel::parse(&args.gfx_terrain),
        character: DetailLevel::parse_char_default_low(&args.gfx_char),
        live_pip: GfxOptions::parse_bool_flag(&args.gfx_pip),
    };
    let gfx_sig = gfx_opts.signature();
    let command_line = if args.no_thread_init {
        format!(
            "C:\\Sims\\Sims.exe -skip_intro -skip_verify -r800x600 -no_thread_init {}",
            gfx_opts.to_cli_flags()
        )
    } else {
        format!(
            "C:\\Sims\\Sims.exe -skip_intro -skip_verify -r800x600 {}",
            gfx_opts.to_cli_flags()
        )
    };
    map_guest_memory(
        &mut process,
        &mut kernel,
        &shared_mem,
        &metadata,
        &plan,
        &command_line,
    )?;
    smooth_pan.attach_guest_memory(Arc::clone(&shared_mem));
    let sync_host_flags = || -> Result<()> {
        shared_mem
            .write_u32(HOST_FLAGS_ADDR + HOST_FLAG_PAN_LOD_OFFSET, 0)
            .map_err(|e| anyhow::anyhow!("write HOST_FLAGS pan_lod: {e}"))?;
        shared_mem
            .write_u32(
                HOST_FLAGS_ADDR + HOST_FLAG_ISO_CULL_DISABLED_OFFSET,
                u32::from(args.no_iso_cull),
            )
            .map_err(|e| anyhow::anyhow!("write HOST_FLAGS iso_cull_disabled: {e}"))?;
        shared_mem
            .write_u32(HOST_FLAGS_ADDR + HOST_FLAG_LOD_SHADOW_SKIP_COUNT_OFFSET, 0)
            .map_err(|e| anyhow::anyhow!("write HOST_FLAGS lod_shadow_skip_count: {e}"))?;
        Ok(())
    };
    sync_host_flags()?;
    let prepared_imports = prepare_imports(&mut kernel, &plan, &image_paths, &metadata, &shared_mem)?;
    let images = plan.images;

    let mailbox = FrameMailbox::new();
    let input_queue = InputQueue::new();
    let cursor_state = CursorState::load_from_game_dir(&args.game_dir);

    // 5b. Attempt warm-start snapshot restore if `--snapshot` is enabled and valid.
    let blocks_path = args.blocks.clone().unwrap_or_else(|| {
        args.metadata
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("sims_guest.blocks.bin")
    });
    let blocks_crc32 = if blocks_path.is_file() {
        file_crc32(&blocks_path)
    } else {
        0
    };
    let snapshot_cfg = args.snapshot.as_ref().map(|p| SnapshotConfig {
        path: p.clone(),
        save_dir: args.save_dir.clone(),
        lang: args.lang.clone(),
        gfx_signature: gfx_sig.clone(),
        blocks_crc32,
    });
    let mut restored_run: Option<(Arc<ResumeMap>, Vec<crate::snapshot::ThreadSnapshot>)> = None;
    let mut mono_offset_ms = 0.0f64;
    if let Some(snap_path) = &args.snapshot {
        if blocks_path.is_file() {
            match try_load_warm_snapshot(
                snap_path,
                &args.save_dir,
                &args.lang,
                &gfx_sig,
                metadata.entry,
                metadata.func_count,
                blocks_crc32,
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
    kernel.set_lazy_unlock(true);
    kernel.set_cs_mirror(true);
    if already_restored {
        kernel.sync_cs_to_guest(&mut process);
        sync_host_flags()?;
        smooth_pan.request_world_invalidate();
    }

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

    let auto_dialog_mouse = parse_bool_flag(
        &args.auto_dialog_mouse,
        true,
    );
    let dialog_mouse_restore = parse_bool_flag(
        &args.dialog_mouse_restore,
        false,
    );
    let dialog_nav = DialogNavShared::new(
        auto_dialog_mouse,
        dialog_mouse_restore,
    );

    let mut sdl_input_state = sdl_opt.as_ref().map(|sdl| {
        let linear = !args.filter.eq_ignore_ascii_case("nearest");
        SdlInputState::new(
            Arc::clone(sdl),
            linear,
            args.cursor_speed,
            [args.cursor_speed_normal, args.cursor_speed_fast],
            args.slow_mouse_speed,
            args.sims_cfg.as_deref(),
            args.show_fps,
            args.lang.eq_ignore_ascii_case("Thai"),
            thai_renderer.clone(),
            &args.swap_ab,
            args.controls_cfg.as_deref(),
            Arc::clone(&smooth_pan),
            pan_invert,
            Arc::clone(&dialog_nav),
        )
    });

    // Optional nostalgic Makin' Magic splash + loadloop.wav when warm-starting from snapshot.
    if already_restored && args.splash_seconds > 0 {
        let backend_tag = if is_wasm2c_backend {
            "so"
        } else if guest_ext == "wasm" {
            "wasm"
        } else {
            "cwasm"
        };
        if let (Some(disp), Some(inp)) = (display_opt.as_mut(), sdl_input_state.as_mut()) {
            let user_quit = splash::run_nostalgic_splash(
                disp,
                inp,
                &input_queue,
                audio_ring_opt.as_deref(),
                &args.game_dir,
                &args.save_dir,
                args.font_dir.as_deref(),
                &args.lang,
                backend_tag,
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

    let fps_cap = normalize_fps_cap(args.fps_cap);
    let fps_cap_mode = FpsCapMode::parse(&args.fps_cap_mode);
    let guest_fps_cap = if args.headless_out.is_some() {
        None
    } else {
        Some(fps_cap)
    };
    let cold_boot_mode = ColdBootMode::parse(&args.cold_boot_mode);
    println!(
        "[boot] fps_cap={} mode={} cold_boot_mode={}",
        fps_cap,
        fps_cap_mode.as_str(),
        cold_boot_mode.as_str()
    );

    let headless_audio = audio_ring_opt.clone();
    let host = SharedHost::new(
        backend,
        metadata,
        prepared_imports,
        Arc::clone(&shared_mem),
        process,
        kernel,
        storage,
        Arc::clone(&mailbox),
        Arc::clone(&input_queue),
        Arc::clone(&cursor_state),
        Arc::clone(&dialog_nav),
        Arc::clone(&smooth_pan),
        audio_ring_opt,
        Arc::clone(&profiler),
        snapshot_cfg,
        guest_fps_cap,
        cold_boot_mode,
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
        let mut osd_timer = Instant::now();
        let mut osd_frames = 0u32;
        let mut last_frame = None;
        let display_cap_interval = (fps_cap_mode == FpsCapMode::Both && fps_cap < 60)
            .then(|| Duration::from_secs_f64(1.0 / f64::from(fps_cap)));
        let mut next_present_at: Option<Instant> = None;
        let mut status_clear_at: Option<Instant> = None;
        let mut snap_osd_presents: u8 = 0;
        let mut pending_exit_after_snap = false;
        let exit_snap_cfg = ExitSnapConfig::from_args(
            &args.exit_snap_force,
            parse_bool_flag(&args.exit_snap_other, false),
        );
        let mut show_fps = args.show_fps;
        if show_fps {
            disp.set_fps_overlay(Some(&format!("FPS 0.0/{fps_cap}")));
        }

        loop {
            let now = Instant::now();
            let dt = now.duration_since(last_tick).as_secs_f32().min(0.1);
            last_tick = now;

            let (win_w, win_h) = disp.window_size();
            let mut snap_saving = host.snap_osd_state() == SNAP_OSD_SAVING;
            if pending_exit_after_snap && !snap_saving {
                println!(
                    "[host] exit snapshot finished (osd={}) — exiting",
                    host.snap_osd_state()
                );
                host.request_abort("user quit");
                break;
            }
            let user_quit = if snap_saving {
                let q = input_state.poll_while_saving();
                // Wait 100% until exit snapshot completes; ignore repeat quit presses.
                !pending_exit_after_snap && q
            } else {
                input_state.poll(&input_queue, win_w, win_h, dt)
            };
            if user_quit {
                if host.should_save_on_exit(&exit_snap_cfg) {
                    if !snap_saving {
                        let _ = host.request_manual_snapshot();
                    }
                    snap_saving = true;
                    pending_exit_after_snap = true;
                    println!("[host] exit snapshot requested — waiting for save completion before exit");
                } else {
                    println!("[host] quit requested by user");
                    host.request_abort("user quit");
                    break;
                }
            }
            if !snap_saving && input_state.take_manual_snap_request() {
                if host.request_manual_snapshot() {
                    snap_saving = true;
                }
            }
            if input_state.show_fps != show_fps {
                show_fps = input_state.show_fps;
                if show_fps {
                    osd_timer = Instant::now();
                    osd_frames = 0;
                    disp.set_fps_overlay(Some(&format!("FPS 0.0/{fps_cap}")));
                } else {
                    disp.set_fps_overlay(None);
                }
            }
            if snap_saving {
                disp.set_status_overlay(Some("SAVING..."));
                status_clear_at = None;
            } else {
                snap_osd_presents = 0;
                match host.snap_osd_state() {
                    SNAP_OSD_OK => {
                        host.clear_snap_osd_done();
                        disp.set_status_overlay(None);
                        status_clear_at = None;
                    }
                    SNAP_OSD_ERR => {
                        host.clear_snap_osd_done();
                        disp.set_status_overlay(Some("SNAP ERR"));
                        status_clear_at = Some(Instant::now() + Duration::from_secs(2));
                    }
                    _ => {}
                }
                if let Some(msg) = input_state.take_status_osd() {
                    if msg.is_empty() {
                        disp.set_status_overlay(None);
                        status_clear_at = None;
                    } else if msg == "CURSOR SLOW" {
                        disp.set_status_overlay(Some(&msg));
                        status_clear_at = None;
                    } else {
                        disp.set_status_overlay(Some(&msg));
                        status_clear_at = Some(Instant::now() + Duration::from_millis(1500));
                    }
                }
                if status_clear_at.is_some_and(|t| Instant::now() >= t) {
                    disp.set_status_overlay(None);
                    status_clear_at = None;
                }
            }
            disp.set_linear_filter(input_state.linear_filter);

            let (frame_opt, finished) = if last_frame.is_some() {
                mailbox.try_take_frame()
            } else {
                mailbox.wait_frame(Duration::from_millis(16))
            };
            if let Some(frame) = frame_opt {
                input_state.set_guest_size(frame.width, frame.height);
                smooth_pan.on_display_frame_received(frame.cam);
                if let Some(old) = last_frame.replace(frame) {
                    mailbox.recycle(old);
                }
                fps_frames += 1;
                osd_frames += 1;
            }
            if show_fps && osd_timer.elapsed() >= Duration::from_millis(500) {
                let secs = osd_timer.elapsed().as_secs_f64();
                let osd_fps = f64::from(osd_frames) / secs;
                disp.set_fps_overlay(Some(&format!("FPS {osd_fps:.1}/{fps_cap}")));
                osd_timer = Instant::now();
                osd_frames = 0;
            }
            if let Some(frame) = last_frame.as_ref() {
                let mut should_present = true;
                if snap_saving {
                    if snap_osd_presents >= 2 {
                        // Keep GPU/DRAM quiet once double-buffered KMSDRM shows SAVING...
                        thread::sleep(Duration::from_millis(33));
                        should_present = false;
                    }
                } else if let Some(target) = next_present_at {
                    let cur = Instant::now();
                    if cur < target {
                        let rem = target.saturating_duration_since(cur);
                        thread::sleep(rem.min(Duration::from_millis(8)));
                        should_present = false;
                    }
                }
                if should_present {
                    let present_t0 = Instant::now();
                    let cursor_snap = (!input_state.is_osk_visible())
                        .then(|| cursor_state.active_sprite())
                        .flatten();
                    let (cx, cy) = input_state.cursor_pos();
                    let cursor_overlay = cursor_snap.as_ref().map(|(version, sprite)| CursorOverlay {
                        version: *version,
                        sprite: sprite.as_ref(),
                        game_x: cx,
                        game_y: cy,
                        scale: args.cursor_scale,
                    });
                    let gpu_pan = smooth_pan.gpu_pan_params(frame.cam);
                    let uv_rect = input_state.uv_rect();
                    let osk_overlay = input_state.osk_overlay();
                    disp.present(frame, uv_rect, gpu_pan, cursor_overlay, osk_overlay);
                    if snap_saving {
                        snap_osd_presents = snap_osd_presents.saturating_add(1);
                    }
                    let elapsed = present_t0.elapsed();
                    if let Some(cap_iv) = display_cap_interval {
                        if elapsed < Duration::from_millis(4) {
                            // Non-vsync driver: pace full display interval from present start.
                            next_present_at = Some(present_t0 + cap_iv);
                        } else {
                            // 60 Hz hardware VSync: wake ~4 ms before the 2nd (30 Hz) or 3rd (20 Hz)
                            // VSync edge so SwapWindow latches cleanly without beating.
                            next_present_at =
                                Some(Instant::now() + cap_iv.saturating_sub(Duration::from_millis(4)));
                        }
                    } else if elapsed < Duration::from_millis(4) {
                        // Guard against non-vsync drivers spinning above 60 Hz.
                        thread::sleep(Duration::from_millis(16).saturating_sub(elapsed));
                    }
                }
            } else if snap_saving {
                thread::sleep(Duration::from_millis(33));
            }

            if fps_timer.elapsed() >= Duration::from_secs(5) {
                let secs = fps_timer.elapsed().as_secs_f64();
                let fps = f64::from(fps_frames) / secs;
                let rss = current_rss_mib()
                    .map(|v| format!("{v:.1} MiB"))
                    .unwrap_or_else(|| "?".into());
                println!("[perf] FPS={fps:.1}/{fps_cap} RSS={rss}");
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
    if args.profile_boot {
        let lod = smooth_pan.lod_stats();
        println!(
            "  DynamicPanLOD (mode={}): activations={}, deactivations={}, shadow_skips={}, gc_defers={}, invalidates={}",
            pan_lod_mode.as_str(),
            lod.activations,
            lod.deactivations,
            lod.shadow_skips,
            lod.gc_defers,
            lod.invalidates
        );
        if is_wasm2c_backend {
            let stats = crate::wasm2c_backend::overrides_stats();
            let total_fast: u64 = stats.iter().map(|s| s.2).sum();
            let total_fb: u64 = stats.iter().map(|s| s.3).sum();
            println!(
                "  C Overrides ({} slots, total fast_hits={}, orig_fallbacks={}):",
                stats.len(),
                total_fast,
                total_fb
            );
            for (va, name, fast, fb) in stats {
                println!("    0x{va:08x} {name}: fast_hits={fast}, orig_fallbacks={fb}");
            }
        }
    }
    let guest_res = guest_thread
        .join()
        .map_err(|_| anyhow::anyhow!("guest main thread panicked"))?;

    if let Some(cfg_path) = args.sims_cfg.as_deref() {
        let committed = shared_mem.committed_bytes();
        if committed >= 0x0070_0000 {
            let mem_slice = unsafe { std::slice::from_raw_parts(shared_mem.as_ptr(), committed) };
            if let Some(current_gfx) = read_from_guest_memory(mem_slice, gfx_opts) {
                if current_gfx != gfx_opts {
                    match persist_gfx_options_in_cfg(cfg_path, current_gfx) {
                        Ok(()) => println!(
                            "[gfx] synced in-game options to {}: {}",
                            cfg_path.display(),
                            current_gfx.signature()
                        ),
                        Err(e) => eprintln!(
                            "[gfx] warning: failed to sync options to {}: {e}",
                            cfg_path.display()
                        ),
                    }
                }
            }
        }
    }

    drop(display_opt);
    drop(_audio_dev_opt);
    if let Some(sdl) = sdl_opt {
        unsafe {
            (sdl.quit)();
        }
    }

    guest_res
}

#[cfg(all(test, feature = "jit"))]
mod promote_native_exec_tests {
    use wasmtime::{Caller, Engine, Global, GlobalType, Linker, Memory, MemoryType, Module, Mutability, Store, Val, ValType};

    fn push_uleb(out: &mut Vec<u8>, mut v: u32) {
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                out.push(b);
                break;
            }
            out.push(b | 0x80);
        }
    }

    fn push_sleb(out: &mut Vec<u8>, mut v: i32) {
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            let done = (v == 0 && (b & 0x40) == 0) || (v == -1 && (b & 0x40) != 0);
            if done {
                out.push(b);
                break;
            }
            out.push(b | 0x80);
        }
    }

    fn push_section(wasm: &mut Vec<u8>, id: u8, payload: &[u8]) {
        wasm.push(id);
        push_uleb(wasm, payload.len() as u32);
        wasm.extend_from_slice(payload);
    }

    fn push_str(out: &mut Vec<u8>, s: &str) {
        push_uleb(out, s.len() as u32);
        out.extend_from_slice(s.as_bytes());
    }

    /// Encode a minimal valid Wasm module exporting `plain` and `opt` with:
    /// - fn 0: `env.blockTrace (i32) -> ()`
    /// - fn 1: `env.observe () -> ()`
    /// - `env.memory` (1 page)
    /// - globals 0..16: `env.g0 .. env.g15` (mutable i32)
    /// - exact 48 locals matching `sims_compiler::translate::layout::LOCAL_RUNS`
    fn build_test_module(plain: &[u8], opt: &[u8]) -> Vec<u8> {
        let mut wasm = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];

        // Type section: type 0 = () -> (), type 1 = (i32) -> ()
        let mut sec = Vec::new();
        push_uleb(&mut sec, 2);
        sec.extend_from_slice(&[0x60, 0, 0]);
        sec.extend_from_slice(&[0x60, 1, 0x7f, 0]);
        push_section(&mut wasm, 1, &sec);

        // Import section: 2 funcs + 1 mem + 16 globals = 19 imports
        sec.clear();
        push_uleb(&mut sec, 19);
        push_str(&mut sec, "env");
        push_str(&mut sec, "blockTrace");
        sec.extend_from_slice(&[0x00, 1]); // func type 1
        push_str(&mut sec, "env");
        push_str(&mut sec, "observe");
        sec.extend_from_slice(&[0x00, 0]); // func type 0
        push_str(&mut sec, "env");
        push_str(&mut sec, "memory");
        sec.extend_from_slice(&[0x02, 0x00, 1]); // mem min=1
        for i in 0..16 {
            push_str(&mut sec, "env");
            push_str(&mut sec, &format!("g{i}"));
            sec.extend_from_slice(&[0x03, 0x7f, 0x01]); // mutable i32 global
        }
        push_section(&mut wasm, 2, &sec);

        // Function section: fn 2 (plain), fn 3 (opt) -> both type 0
        sec.clear();
        push_uleb(&mut sec, 2);
        sec.push(0);
        sec.push(0);
        push_section(&mut wasm, 3, &sec);

        // Export section
        sec.clear();
        push_uleb(&mut sec, 2);
        push_str(&mut sec, "plain");
        sec.extend_from_slice(&[0x00, 2]);
        push_str(&mut sec, "opt");
        sec.extend_from_slice(&[0x00, 3]);
        push_section(&mut wasm, 7, &sec);

        // Code section
        sec.clear();
        push_uleb(&mut sec, 2);
        for body_ops in [plain, opt] {
            let mut body = Vec::new();
            // LOCAL_RUNS: (13, i32), (1, i64), (14, i32), (1, f64), (11, i32), (8, f64)
            push_uleb(&mut body, 6);
            for (cnt, ty) in [(13u32, 0x7fu8), (1, 0x7e), (14, 0x7f), (1, 0x7c), (11, 0x7f), (8, 0x7c)] {
                push_uleb(&mut body, cnt);
                body.push(ty);
            }
            body.extend_from_slice(body_ops);
            body.push(0x0b); // implicit function end
            push_uleb(&mut sec, body.len() as u32);
            sec.extend_from_slice(&body);
        }
        push_section(&mut wasm, 10, &sec);
        wasm
    }

    #[derive(Debug, PartialEq, Eq)]
    struct ExecOutcome {
        trapped: bool,
        regs: [i32; 16],
        mem_prefix: Vec<u8>,
        observations: Vec<[i32; 16]>,
        trace_hits: Vec<i32>,
    }

    struct TestState {
        globals: Vec<Global>,
        observations: Vec<[i32; 16]>,
        trace_hits: Vec<i32>,
    }

    fn run_both_and_assert_equal(
        plain: &[u8],
        block_trace_import: Option<u32>,
        allow_func_wide: bool,
        has_loops: bool,
        init_regs: [i32; 16],
        init_mem: &[u8],
    ) -> ExecOutcome {
        let (opt, offsets) = sims_compiler::promote_native_wasm_for_test(
            plain,
            block_trace_import,
            allow_func_wide,
            has_loops,
        );
        assert_eq!(offsets.first().copied(), Some((0, 0)));
        assert_eq!(offsets.last().copied(), Some((plain.len() as u32, opt.len() as u32)));
        assert!(offsets.windows(2).all(|w| w[0].0 < w[1].0 && w[0].1 <= w[1].1));

        let wasm = build_test_module(plain, &opt);
        let engine = Engine::default();
        let module = Module::new(&engine, &wasm).expect("valid wasm module");

        let mut outcomes = Vec::new();
        for export_name in ["plain", "opt"] {
            let mut store = Store::new(
                &engine,
                TestState {
                    globals: Vec::new(),
                    observations: Vec::new(),
                    trace_hits: Vec::new(),
                },
            );
            let mem = Memory::new(&mut store, MemoryType::new(1, None).unwrap()).unwrap();
            mem.data_mut(&mut store)[..init_mem.len()].copy_from_slice(init_mem);
            let mut globals = Vec::with_capacity(16);
            for &v in &init_regs {
                globals.push(
                    Global::new(&mut store, GlobalType::new(ValType::I32, Mutability::Var), Val::I32(v))
                        .unwrap(),
                );
            }
            store.data_mut().globals = globals.clone();

            let mut linker = Linker::new(&engine);
            linker
                .func_wrap("env", "blockTrace", |mut caller: Caller<'_, TestState>, va: i32| {
                    caller.data_mut().trace_hits.push(va);
                })
                .unwrap();
            linker
                .func_wrap("env", "observe", |mut caller: Caller<'_, TestState>| {
                    let gs = caller.data().globals.clone();
                    let mut snap = [0i32; 16];
                    for (i, g) in gs.iter().enumerate() {
                        snap[i] = g.get(&mut caller).unwrap_i32();
                    }
                    caller.data_mut().observations.push(snap);
                    // Mutate ALL CPU registers (including read-only promoted ones!)
                    // so stale local caches are immediately caught.
                    for (i, g) in gs.iter().take(11).enumerate() {
                        let cur = g.get(&mut caller).unwrap_i32();
                        g.set(&mut caller, Val::I32(cur.wrapping_add((i as i32 + 1) * 13)))
                            .unwrap();
                    }
                })
                .unwrap();
            linker.define(&store, "env", "memory", mem).unwrap();
            for (i, g) in globals.iter().enumerate() {
                linker.define(&store, "env", &format!("g{i}"), *g).unwrap();
            }

            let inst = linker.instantiate(&mut store, &module).unwrap();
            let f = inst.get_typed_func::<(), ()>(&mut store, export_name).unwrap();
            let trapped = f.call(&mut store, ()).is_err();

            let mut regs = [0i32; 16];
            for (i, g) in globals.iter().enumerate() {
                regs[i] = g.get(&mut store).unwrap_i32();
            }
            let mem_prefix = mem.data(&store)[..64].to_vec();
            let observations = store.data().observations.clone();
            let trace_hits = store.data().trace_hits.clone();
            outcomes.push(ExecOutcome {
                trapped,
                regs,
                mem_prefix,
                observations,
                trace_hits,
            });
        }
        assert_eq!(outcomes[1], outcomes[0], "opt diverged from plain");
        outcomes.pop().unwrap()
    }

    fn i32c(v: i32) -> Vec<u8> {
        let mut out = vec![0x41];
        push_sleb(&mut out, v);
        out
    }

    #[test]
    fn promote_native_wasmtime_equivalence_loops_calls_traps_and_branches() {
        let mut init_mem = vec![0u8; 64];
        for i in 0..8u32 {
            init_mem[(i * 4) as usize..(i * 4 + 4) as usize]
                .copy_from_slice(&(10 + i * 7).to_le_bytes());
        }

        // Case 1: Tight 1-segment loop + blockTrace + memory loads/stores + if/else.
        let mut c1 = Vec::new();
        c1.extend([0x02, 0x40, 0x03, 0x40]); // block $exit { loop $top {
        c1.extend(i32c(0x401000));
        c1.extend([0x10, 0]); // call blockTrace (fn 0)
        // eax += mem[ecx * 4]; mem[32 + ecx * 4] = eax; ecx -= 1; br_if $top (ecx > 0)
        c1.extend([0x23, 0, 0x23, 1, 0x41, 2, 0x74, 0x28, 2, 0, 0x6a, 0x24, 0]);
        c1.extend([0x23, 1, 0x41, 2, 0x74, 0x41, 32, 0x6a, 0x23, 0, 0x36, 2, 0]);
        c1.extend([0x23, 1, 0x41, 1, 0x6b, 0x24, 1]);
        c1.extend([0x23, 1, 0x41, 0, 0x4a, 0x0d, 0]); // br_if 0 (ecx > 0)
        c1.extend([0x0b, 0x0b]);
        let mut regs1 = [0i32; 16];
        regs1[0] = 5;
        regs1[1] = 6;
        let out1 = run_both_and_assert_equal(&c1, Some(0), true, true, regs1, &init_mem);
        assert!(!out1.trapped);
        assert_eq!(out1.trace_hits.len(), 6);

        // Case 2: Multi-segment function with real call (mutates read-only ebp=5 & rw eax=0),
        // early return, write-only conditional edx=2, and trapping i32.div_s.
        let mut c2 = Vec::new();
        c2.extend([0x02, 0x40]); // block $exit
        // seg 0: eax = eax + ebp; if (ebx != 0) edx = 777
        c2.extend([0x23, 0, 0x23, 5, 0x6a, 0x24, 0]);
        c2.extend([0x23, 3, 0x04, 0x40]); // if (ebx != 0)
        c2.extend(i32c(777));
        c2.extend([0x24, 2]); // write-only edx in one branch!
        c2.push(0x0b);
        // early return if esi != 0
        c2.extend([0x23, 6, 0x04, 0x40, 0x0f, 0x0b]);
        // real call observe (fn 1) mutating ALL globals
        c2.extend([0x10, 1]);
        // seg 1: eax = (eax + ebp) / edi (traps when edi == 0!)
        c2.extend([0x23, 0, 0x23, 5, 0x6a, 0x24, 0]);
        c2.extend([0x23, 0, 0x23, 7, 0x6d, 0x24, 0]); // i32.div_s
        // seg 2..3: more uses of eax & ebp across control flow so both promote function-wide
        for _ in 0..3 {
            c2.extend([0x23, 3, 0x04, 0x40]);
            c2.extend([0x23, 0, 0x23, 5, 0x6a, 0x24, 0]);
            c2.push(0x0b);
        }
        c2.push(0x0b); // end $exit

        for (ebx, esi, edi, expect_trap) in [
            (0, 0, 3, false),   // write-only branch NOT taken -> edx must stay original!
            (1, 0, 3, false),   // write-only branch taken
            (1, 1, 0, false),   // early return before call/trap
            (1, 0, -104, true), // observe adds (7+1)*13=104 to edi -> edi becomes 0 -> div_s traps!
        ] {
            let mut regs = [100, 200, 555, ebx, 400, 11, esi, edi, 0, 0, 0, 0, 0, 0, 0, 0];
            let out = run_both_and_assert_equal(&c2, Some(0), true, false, regs, &init_mem);
            assert_eq!(out.trapped, expect_trap, "trap mismatch for ({ebx},{esi},{edi})");
            if ebx == 0 && esi == 0 {
                // edx = 555 + observe((2+1)*13 = 39) = 594 (NOT clobbered to 0!)
                assert_eq!(out.regs[2], 555 + 39);
            }
            regs[0] = -42;
            let _ = run_both_and_assert_equal(&c2, Some(0), true, false, regs, &init_mem);
        }

        // Case 3: Implicit-exit br 0 at depth 0 must bail out and preserve writes.
        let mut c3 = Vec::new();
        for _ in 0..4 {
            c3.extend([0x23, 0, 0x41, 3, 0x6a, 0x24, 0]);
            c3.extend([0x23, 0, 0x04, 0x40, 0x0b]);
        }
        c3.extend([0x0c, 0]); // br 0 -> exits implicit function body!
        let mut regs3 = [0i32; 16];
        regs3[0] = 10;
        let out3 = run_both_and_assert_equal(&c3, Some(0), true, true, regs3, &init_mem);
        assert!(!out3.trapped);
        assert_eq!(out3.regs[0], 22);
    }

    #[test]
    fn idx_of_cached_wasmtime_exact_and_collision_safe() {
        use crate::linker::{API_BASE, IDX_CACHE_ADDR, REGISTER_NAMES, TRAMPOLINE_CAPACITY};
        use wasmtime::{
            Engine, Func, Global, GlobalType, Linker, Memory, MemoryType, Module, Mutability, Ref,
            RefType, Store, Table, TableType, Val, ValType,
        };

        // Choose addresses spanning Sims.exe (including 1-byte-aligned entries and two
        // deliberate hash collisions under `(va ^ (va >> 11)) & 2047`) plus a DLL @ 0x10000000.
        // Note: `0x401000` and `0x401801` both hash to `(0x401000 ^ 0x802) & 2047 = 2`
        //       and `(0x401801 ^ 0x803) & 2047 = 2`!
        let f_entry = 0x0040_1000u32;
        let f_unaligned = 0x0040_1003u32;
        let f_collide = 0x0040_1801u32;
        let f_dll = 0x1000_1005u32;
        let ret_insn: &[u8] = &[0xc3];

        let (wasm, func_addrs, table_addr, tramp_base) = sims_compiler::compile_native_test_module(
            &[
                (f_entry, ret_insn),
                (f_unaligned, ret_insn),
                (f_collide, ret_insn),
            ],
            f_entry,
            &[f_unaligned, f_collide, f_dll],
            &[],
            Some((0x1000_0000, &[], &[(f_dll, ret_insn)])),
        )
        .expect("compile_native_test_module");

        assert_eq!(func_addrs, vec![f_entry, f_unaligned, f_collide, f_dll]);

        let engine = Engine::default();
        let module = Module::new(&engine, &wasm).expect("Module::new");
        let mut store = Store::new(&engine, ());
        let memory = Memory::new(&mut store, MemoryType::new(256, Some(65536)).unwrap()).unwrap();
        let table = Table::new(
            &mut store,
            TableType::new(RefType::FUNCREF, tramp_base + TRAMPOLINE_CAPACITY, None).unwrap(),
            Ref::Func(None),
        )
        .unwrap();

        // Populate guest function table at `table_addr` (`0xa00000`).
        for (i, &va) in func_addrs.iter().enumerate() {
            memory
                .write(&mut store, (table_addr + (i as u32) * 4) as usize, &va.to_le_bytes())
                .unwrap();
        }

        let mut linker = Linker::new(&engine);
        linker.define(&store, "env", "memory", memory).unwrap();
        linker.define(&store, "env", "table", table).unwrap();
        for name in REGISTER_NAMES {
            let g = Global::new(
                &mut store,
                GlobalType::new(ValType::I32, Mutability::Var),
                Val::I32(0),
            )
            .unwrap();
            linker.define(&store, "env", name, g).unwrap();
        }
        let dispatch_fn = Func::wrap(&mut store, |_slot: i32| {});
        let trace_fn = Func::wrap(&mut store, |_va: i32| {});
        let nk_fn = Func::wrap(&mut store, |_op: i32, _a0: i32, _a1: i32, _a2: i32| -> i32 { 0 });
        linker.define(&store, "env", "dispatch", dispatch_fn).unwrap();
        linker.define(&store, "env", "blockTrace", trace_fn).unwrap();
        linker.define(&store, "env", "nativeKernel", nk_fn).unwrap();

        let inst = linker.instantiate(&mut store, &module).unwrap();
        let idx_of = inst.get_typed_func::<i32, i32>(&mut store, "idxOf").unwrap();

        // 1. Address 0 returns trap slot 0 before any population.
        assert_eq!(idx_of.call(&mut store, 0).unwrap(), 0);
        // 2. Unknown addresses below, between, and above functions return 0 without polluting cache.
        assert_eq!(idx_of.call(&mut store, 0x1000).unwrap(), 0);
        assert_eq!(idx_of.call(&mut store, 0x0040_1001).unwrap(), 0);
        assert_eq!(idx_of.call(&mut store, 0x7fff_0000).unwrap(), 0);

        // 3. API identity range bypasses cache and computes exact slot.
        let api_slot = idx_of.call(&mut store, (API_BASE + 12) as i32).unwrap();
        assert_eq!(api_slot, func_addrs.len() as i32 + 1 + 3);

        // 4. First lookup misses binary search and populates L1D cache; second lookup hits cache.
        for (i, &va) in func_addrs.iter().enumerate() {
            let expected = i as i32 + 1;
            assert_eq!(idx_of.call(&mut store, va as i32).unwrap(), expected);
            let slot = ((va ^ (va >> 11)) & 2047) * 8;
            let mut raw = [0u8; 8];
            memory.read(&store, (IDX_CACHE_ADDR + slot) as usize, &mut raw).unwrap();
            let tag = u32::from_le_bytes(raw[0..4].try_into().unwrap());
            let cached_idx = u32::from_le_bytes(raw[4..8].try_into().unwrap());
            assert_eq!(tag, va);
            assert_eq!(cached_idx, expected as u32);
            // Second call hits cache directly.
            assert_eq!(idx_of.call(&mut store, va as i32).unwrap(), expected);
        }

        // 5. Deliberate hash collision alternates cleanly between `f_entry` (1) and `f_collide` (3).
        assert_eq!(
            ((f_entry ^ (f_entry >> 11)) & 2047),
            ((f_collide ^ (f_collide >> 11)) & 2047)
        );
        for _ in 0..4 {
            assert_eq!(idx_of.call(&mut store, f_entry as i32).unwrap(), 1);
            assert_eq!(idx_of.call(&mut store, f_collide as i32).unwrap(), 3);
        }
        // 6. `0` still returns 0 even after cache slots are populated.
        assert_eq!(idx_of.call(&mut store, 0).unwrap(), 0);
    }

    #[test]
    fn inline_wasm_iat_shims_wasmtime_exact_semantics() {
        use crate::linker::{REGISTER_NAMES, TRAMPOLINE_CAPACITY};
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::sync::Arc;
        use wasmtime::{
            Caller, Engine, Func, Global, GlobalType, Linker, Memory, MemoryType, Module,
            Mutability, Ref, RefType, Store, Table, TableType, Val, ValType,
        };

        const CS_MAGIC: u32 = 0x4353_4d31;
        const TEB_ADDR: u32 = 0x0002_0000;
        const STACK_INIT: u32 = 0x0003_0000;

        let apis: &[(&str, &str)] = &[
            ("user32.dll", "OffsetRect"),
            ("user32.dll", "InflateRect"),
            ("user32.dll", "SetRect"),
            ("user32.dll", "SetRectEmpty"),
            ("user32.dll", "CopyRect"),
            ("user32.dll", "IntersectRect"),
            ("user32.dll", "UnionRect"),
            ("user32.dll", "IsRectEmpty"),
            ("user32.dll", "PtInRect"),
            ("kernel32.dll", "InterlockedIncrement"),
            ("kernel32.dll", "InterlockedDecrement"),
            ("kernel32.dll", "InterlockedExchange"),
            ("kernel32.dll", "InterlockedExchangeAdd"),
            ("kernel32.dll", "InterlockedCompareExchange"),
            ("kernel32.dll", "EnterCriticalSection"),
            ("kernel32.dll", "LeaveCriticalSection"),
        ];

        // Build `PUSH EAX; CALL [iat_va]; RET` (`50 FF 15 <iat_va> C3`) for 1-arg CALL testing
        // AND tail-jump `JMP [iat_va]` (`FF 25 <iat_va>`) for every API.
        let iat_base = 0x0040_2000u32;
        let imports: Vec<(&str, &str, u32)> = apis
            .iter()
            .enumerate()
            .map(|(i, &(dll, name))| (dll, name, iat_base + (i as u32) * 4))
            .collect();

        let mut code_storage: Vec<(u32, Vec<u8>)> = Vec::new();
        let mut roots: Vec<u32> = Vec::new();
        for (i, &(_, _, iat_va)) in imports.iter().enumerate() {
            let call_fn = 0x0040_1000 + (i as u32) * 16;
            let mut bytes = vec![0x50, 0xff, 0x15];
            bytes.extend(iat_va.to_le_bytes());
            bytes.push(0xc3);
            code_storage.push((call_fn, bytes));
            roots.push(call_fn);

            let jmp_fn = 0x0040_1200 + (i as u32) * 16;
            let mut jbytes = vec![0xff, 0x25];
            jbytes.extend(iat_va.to_le_bytes());
            code_storage.push((jmp_fn, jbytes));
            roots.push(jmp_fn);
        }
        let code_writes: Vec<(u32, &[u8])> =
            code_storage.iter().map(|(va, b)| (*va, b.as_slice())).collect();

        // Also include a relocated DLL @ 0x1000_0000 importing `EnterCriticalSection` to prove
        // DLL inline shims AND their fallback table slots (`global_import_idx + func_count + 1`) work.
        let dll_base = 0x1000_0000u32;
        let dll_iat = dll_base + 0x2000;
        let dll_fn = dll_base + 0x1000;
        let mut dll_jbytes = vec![0xff, 0x25];
        dll_jbytes.extend(dll_iat.to_le_bytes());
        roots.push(dll_fn);
        let dll_imports: &[(&str, &str, u32)] = &[("kernel32.dll", "EnterCriticalSection", dll_iat)];
        let dll_writes: &[(u32, &[u8])] = &[(dll_fn, dll_jbytes.as_slice())];

        let (wasm, func_addrs, table_addr, tramp_base) = sims_compiler::compile_native_test_module(
            &code_writes,
            roots[0],
            &roots[1..],
            &imports,
            Some((dll_base, dll_imports, dll_writes)),
        )
        .expect("compile inline shim module");

        struct SpyState {
            fallback_hits: Arc<AtomicU32>,
            last_fallback_slot: Arc<AtomicU32>,
            regs: Option<[Global; 16]>,
            memory: Option<Memory>,
        }

        let fb_hits = Arc::new(AtomicU32::new(0));
        let fb_slot = Arc::new(AtomicU32::new(u32::MAX));
        let engine = Engine::default();
        let module = Module::new(&engine, &wasm).unwrap();
        let mut store = Store::new(
            &engine,
            SpyState {
                fallback_hits: Arc::clone(&fb_hits),
                last_fallback_slot: Arc::clone(&fb_slot),
                regs: None,
                memory: None,
            },
        );
        let memory = Memory::new(&mut store, MemoryType::new(256, Some(65536)).unwrap()).unwrap();
        let table = Table::new(
            &mut store,
            TableType::new(RefType::FUNCREF, tramp_base + TRAMPOLINE_CAPACITY, None).unwrap(),
            Ref::Func(None),
        )
        .unwrap();

        for (i, &va) in func_addrs.iter().enumerate() {
            memory
                .write(&mut store, (table_addr + (i as u32) * 4) as usize, &va.to_le_bytes())
                .unwrap();
        }
        // Write TEB tid = 1 at [TEB_ADDR + 0x24].
        memory
            .write(&mut store, (TEB_ADDR + 0x24) as usize, &1u32.to_le_bytes())
            .unwrap();

        let mut regs_vec = Vec::new();
        for name in REGISTER_NAMES {
            let init = if name == "teb_base" { TEB_ADDR as i32 } else { 0 };
            regs_vec.push(
                Global::new(
                    &mut store,
                    GlobalType::new(ValType::I32, Mutability::Var),
                    Val::I32(init),
                )
                .unwrap(),
            );
        }
        let regs: [Global; 16] = regs_vec.try_into().unwrap();
        store.data_mut().regs = Some(regs);
        store.data_mut().memory = Some(memory);

        let mut linker = Linker::<SpyState>::new(&engine);
        linker.define(&store, "env", "memory", memory).unwrap();
        linker.define(&store, "env", "table", table).unwrap();
        for (i, &name) in REGISTER_NAMES.iter().enumerate() {
            linker.define(&store, "env", name, regs[i]).unwrap();
        }
        // Fallback trampoline spy: records hit, simulates stdcall return (`EAX = 0x55AA`, pops 1 arg).
        let dispatch_fn = Func::wrap(&mut store, |mut caller: Caller<'_, SpyState>, slot: i32| {
            caller.data().fallback_hits.fetch_add(1, Ordering::Relaxed);
            caller.data().last_fallback_slot.store(slot as u32, Ordering::Relaxed);
            let regs = caller.data().regs.unwrap();
            let mem = caller.data().memory.unwrap();
            let esp = match regs[4].get(&mut caller) {
                Val::I32(v) => v as u32,
                _ => 0,
            };
            let mut rb = [0u8; 4];
            mem.read(&caller, esp as usize, &mut rb).unwrap();
            let ret_addr = u32::from_le_bytes(rb);
            regs[0].set(&mut caller, Val::I32(0x55aa)).unwrap();
            regs[14].set(&mut caller, Val::I32(ret_addr as i32)).unwrap();
            regs[4].set(&mut caller, Val::I32((esp + 8) as i32)).unwrap();
        });
        let trace_fn = Func::wrap(&mut store, |_va: i32| {});
        let nk_fn = Func::wrap(&mut store, |_op: i32, _a0: i32, _a1: i32, _a2: i32| -> i32 { 0 });
        linker.define(&store, "env", "dispatch", dispatch_fn).unwrap();
        linker.define(&store, "env", "blockTrace", trace_fn).unwrap();
        linker.define(&store, "env", "nativeKernel", nk_fn).unwrap();

        let inst = linker.instantiate(&mut store, &module).unwrap();
        let mut init_vals = [0i32; 16];
        init_vals[15] = TEB_ADDR as i32;
        let regs = crate::linker::resolve_register_globals(
            wasmtime::AsContextMut::as_context_mut(&mut store),
            &inst,
            regs,
            init_vals,
        )
        .unwrap();
        store.data_mut().regs = Some(regs);
        // Wire static import table slots `func_count + 1 + i` -> `tramp_base + 16 + i`
        // (covers both main EXE imports and the relocated DLL import).
        let total_imports = apis.len() as u32 + dll_imports.len() as u32;
        for i in 0..total_imports {
            let f = table.get(&mut store, u64::from(tramp_base + 16 + i)).unwrap();
            table
                .set(&mut store, u64::from(func_addrs.len() as u32 + 1 + i), f)
                .unwrap();
        }
        let run_at = inst.get_typed_func::<i32, ()>(&mut store, "runAt").unwrap();

        // Helper: invoke either the `CALL [iat]; RET` wrapper or the tail-`JMP [iat]` thunk.
        let invoke = |store: &mut Store<SpyState>, fn_va: u32, args: &[u32]| -> (u32, u32) {
            let sp = STACK_INIT - ((args.len() as u32 + 1) * 4);
            memory.write(&mut *store, sp as usize, &0x1234_5678u32.to_le_bytes()).unwrap();
            for (i, &a) in args.iter().enumerate() {
                memory
                    .write(&mut *store, (sp + 4 + (i as u32) * 4) as usize, &a.to_le_bytes())
                    .unwrap();
            }
            regs[0].set(&mut *store, Val::I32(-1)).unwrap();
            regs[4].set(&mut *store, Val::I32(sp as i32)).unwrap();
            regs[13].set(&mut *store, Val::I32(0)).unwrap();
            regs[14].set(&mut *store, Val::I32(0)).unwrap();
            run_at.call(&mut *store, fn_va as i32).unwrap();
            let eax = match regs[0].get(&mut *store) {
                Val::I32(v) => v as u32,
                _ => 0,
            };
            let new_esp = match regs[4].get(&mut *store) {
                Val::I32(v) => v as u32,
                _ => 0,
            };
            let act_ret = match regs[14].get(&mut *store) {
                Val::I32(v) => v as u32,
                _ => 0,
            };
            assert_eq!(act_ret, 0x1234_5678, "ACTUAL_RETURN mismatch for {fn_va:#x}");
            (eax, new_esp - sp)
        };

        let read_rect = |store: &Store<SpyState>, addr: u32| -> [i32; 4] {
            let mut b = [0u8; 16];
            memory.read(store, addr as usize, &mut b).unwrap();
            [
                i32::from_le_bytes(b[0..4].try_into().unwrap()),
                i32::from_le_bytes(b[4..8].try_into().unwrap()),
                i32::from_le_bytes(b[8..12].try_into().unwrap()),
                i32::from_le_bytes(b[12..16].try_into().unwrap()),
            ]
        };

        let r1 = 0x0004_0000u32;
        let r2 = 0x0004_0020u32;
        let r3 = 0x0004_0040u32;
        // 0:OffsetRect, 1:InflateRect, 2:SetRect, 3:SetRectEmpty, 4:CopyRect,
        // 5:IntersectRect, 6:UnionRect, 7:IsRectEmpty, 8:PtInRect,
        // 9:Inc, 10:Dec, 11:Xchg, 12:Xadd, 13:CmpXchg, 14:EnterCS, 15:LeaveCS
        let call_va = |i: u32| 0x0040_1000 + i * 16;
        let jmp_va = |i: u32| 0x0040_1200 + i * 16;

        // SetRect (tail-JMP and CALL both pop 24 bytes for CALL-wrapper: wrapper pops 4 extra via RET!)
        // Note: `CALL [iat]; RET`: stdcall callee pops `4 + arity*4` (including its fake ret),
        // then wrapper `RET` pops `4`, so total delta = `4 + arity*4` for JMP, `4 + arity*4`?
        // Wait: in `CALL [iat]; RET`, wrapper doesn't clean caller args; stdcall `JMP [iat]` cleans
        // caller return + args (`4 + arity*4`). Test `jmp_va` directly for exact stdcall stack pop!
        assert_eq!(invoke(&mut store, jmp_va(2), &[r1, (-10i32) as u32, 20, 30, 50]), (1, 24));
        assert_eq!(read_rect(&store, r1), [-10, 20, 30, 50]);
        assert_eq!(invoke(&mut store, jmp_va(2), &[0, 1, 2, 3, 4]), (0, 24));

        // OffsetRect
        assert_eq!(invoke(&mut store, jmp_va(0), &[r1, 5, (-10i32) as u32]), (1, 16));
        assert_eq!(read_rect(&store, r1), [-5, 10, 35, 40]);
        assert_eq!(invoke(&mut store, jmp_va(0), &[0, 5, 5]), (0, 16));

        // InflateRect
        assert_eq!(invoke(&mut store, jmp_va(1), &[r1, 5, 10]), (1, 16));
        assert_eq!(read_rect(&store, r1), [-10, 0, 40, 50]);

        // CopyRect (including NULL)
        assert_eq!(invoke(&mut store, jmp_va(4), &[r2, r1]), (1, 12));
        assert_eq!(read_rect(&store, r2), [-10, 0, 40, 50]);
        assert_eq!(invoke(&mut store, jmp_va(4), &[r2, 0]), (0, 12));

        // PtInRect (boundary inclusive left/top, exclusive right/bottom)
        assert_eq!(invoke(&mut store, jmp_va(8), &[r1, (-10i32) as u32, 0]), (1, 16));
        assert_eq!(invoke(&mut store, jmp_va(8), &[r1, 40, 0]), (0, 16));
        assert_eq!(invoke(&mut store, jmp_va(8), &[r1, 10, 50]), (0, 16));
        assert_eq!(invoke(&mut store, jmp_va(8), &[0, 0, 0]), (0, 16));

        // IsRectEmpty (NULL -> 1, non-empty -> 0, inverted -> 1)
        assert_eq!(invoke(&mut store, jmp_va(7), &[0]), (1, 8));
        assert_eq!(invoke(&mut store, jmp_va(7), &[r1]), (0, 8));

        // IntersectRect (overlapping, aliasing dst == s1, and disjoint -> zeroes dst & returns 0)
        assert_eq!(invoke(&mut store, jmp_va(2), &[r2, 0, 10, 60, 30]), (1, 24));
        assert_eq!(invoke(&mut store, jmp_va(5), &[r3, r1, r2]), (1, 16));
        assert_eq!(read_rect(&store, r3), [0, 10, 40, 30]);
        assert_eq!(invoke(&mut store, jmp_va(5), &[r2, r1, r2]), (1, 16));
        assert_eq!(read_rect(&store, r2), [0, 10, 40, 30]);
        assert_eq!(invoke(&mut store, jmp_va(2), &[r2, 100, 100, 200, 200]), (1, 24));
        assert_eq!(invoke(&mut store, jmp_va(5), &[r3, r1, r2]), (0, 16));
        assert_eq!(read_rect(&store, r3), [0, 0, 0, 0]);
        assert_eq!(invoke(&mut store, jmp_va(7), &[r3]), (1, 8));

        // UnionRect (both non-empty, one empty, both empty)
        assert_eq!(invoke(&mut store, jmp_va(6), &[r3, r1, r2]), (1, 16));
        assert_eq!(read_rect(&store, r3), [-10, 0, 200, 200]);
        assert_eq!(invoke(&mut store, jmp_va(3), &[r2]), (1, 8)); // SetRectEmpty(r2)
        assert_eq!(read_rect(&store, r2), [0, 0, 0, 0]);
        assert_eq!(invoke(&mut store, jmp_va(6), &[r3, r2, r1]), (1, 16));
        assert_eq!(read_rect(&store, r3), [-10, 0, 40, 50]);
        assert_eq!(invoke(&mut store, jmp_va(6), &[r3, r2, r2]), (0, 16));
        assert_eq!(read_rect(&store, r3), [0, 0, 0, 0]);

        // Interlocked* (0 FFI on aligned addresses)
        let atom = 0x0004_0100u32;
        memory.write(&mut store, atom as usize, &10u32.to_le_bytes()).unwrap();
        assert_eq!(invoke(&mut store, jmp_va(9), &[atom]), (11, 8));
        assert_eq!(invoke(&mut store, jmp_va(10), &[atom]), (10, 8));
        assert_eq!(invoke(&mut store, jmp_va(11), &[atom, 42]), (10, 12));
        assert_eq!(invoke(&mut store, jmp_va(12), &[atom, 8]), (42, 12));
        // CmpXchg: mismatch leaves 50 unchanged; match replaces with 99.
        assert_eq!(invoke(&mut store, jmp_va(13), &[atom, 99, 49]), (50, 16));
        assert_eq!(invoke(&mut store, jmp_va(13), &[atom, 99, 50]), (50, 16));
        let mut ab = [0u8; 4];
        memory.read(&store, atom as usize, &mut ab).unwrap();
        assert_eq!(u32::from_le_bytes(ab), 99);

        // CriticalSection 0-FFI fast path (uncontended acquire, recursive enter/leave, final release).
        let cs = 0x0004_0200u32;
        memory.write(&mut store, cs as usize, &[0u8; 24]).unwrap();
        memory.write(&mut store, (cs + 12) as usize, &CS_MAGIC.to_le_bytes()).unwrap();
        assert_eq!(invoke(&mut store, jmp_va(14), &[cs]), (0, 8));
        assert_eq!(read_rect(&store, cs), [1, 1, 0, CS_MAGIC as i32]);
        assert_eq!(invoke(&mut store, jmp_va(14), &[cs]), (0, 8));
        assert_eq!(read_rect(&store, cs), [1, 2, 0, CS_MAGIC as i32]);
        assert_eq!(invoke(&mut store, jmp_va(15), &[cs]), (0, 8));
        assert_eq!(read_rect(&store, cs), [1, 1, 0, CS_MAGIC as i32]);
        assert_eq!(invoke(&mut store, jmp_va(15), &[cs]), (0, 8));
        assert_eq!(read_rect(&store, cs), [0, 0, 0, CS_MAGIC as i32]);

        // Also test `CALL [iat_va]` path (not just tail `JMP [iat_va]`) via `PUSH EAX; CALL [iat]; RET`:
        // tests that `ACTUAL_RETURN == fake_ret` check and caller stack balance pass cleanly!
        let invoke_call1 = |store: &mut Store<SpyState>, fn_va: u32, arg0: u32| -> (u32, u32) {
            let sp = STACK_INIT - 4;
            memory.write(&mut *store, sp as usize, &0x1234_5678u32.to_le_bytes()).unwrap();
            regs[0].set(&mut *store, Val::I32(arg0 as i32)).unwrap(); // EAX = arg0 pushed by `PUSH EAX`
            regs[4].set(&mut *store, Val::I32(sp as i32)).unwrap();
            regs[13].set(&mut *store, Val::I32(0)).unwrap();
            regs[14].set(&mut *store, Val::I32(0)).unwrap();
            run_at.call(&mut *store, fn_va as i32).unwrap();
            let eax = match regs[0].get(&mut *store) {
                Val::I32(v) => v as u32,
                _ => 0,
            };
            let new_esp = match regs[4].get(&mut *store) {
                Val::I32(v) => v as u32,
                _ => 0,
            };
            (eax, new_esp - sp)
        };
        assert_eq!(invoke_call1(&mut store, call_va(9), atom), (100, 4)); // InterlockedIncrement
        assert_eq!(invoke_call1(&mut store, call_va(14), cs), (0, 4)); // EnterCriticalSection
        assert_eq!(read_rect(&store, cs), [1, 1, 0, CS_MAGIC as i32]);
        assert_eq!(invoke_call1(&mut store, call_va(15), cs), (0, 4)); // LeaveCriticalSection
        assert_eq!(read_rect(&store, cs), [0, 0, 0, CS_MAGIC as i32]);

        // Verify ZERO host FFI calls happened across ALL fast-path tests above!
        assert_eq!(fb_hits.load(Ordering::Relaxed), 0, "expected 0 FFI hits on fast paths!");

        // Now verify ALL fallback paths hit host trampoline cleanly!
        // 1. Unaligned InterlockedIncrement -> fallback
        assert_eq!(invoke(&mut store, jmp_va(9), &[atom + 1]), (0x55aa, 8));
        assert_eq!(fb_hits.load(Ordering::Relaxed), 1);

        // 2. Contended EnterCriticalSection (owned by tid=2 while current tid=1) -> fallback
        memory.write(&mut store, cs as usize, &2u32.to_le_bytes()).unwrap();
        memory.write(&mut store, (cs + 4) as usize, &1u32.to_le_bytes()).unwrap();
        assert_eq!(invoke(&mut store, jmp_va(14), &[cs]), (0x55aa, 8));
        assert_eq!(fb_hits.load(Ordering::Relaxed), 2);

        // 3. LeaveCriticalSection by non-owner (owner=2, tid=1) -> fallback
        assert_eq!(invoke(&mut store, jmp_va(15), &[cs]), (0x55aa, 8));
        assert_eq!(fb_hits.load(Ordering::Relaxed), 3);

        // 4. LeaveCriticalSection with waiters > 0 at depth == 1 -> fallback (recursive depth=2 stays 0-FFI!)
        memory.write(&mut store, cs as usize, &1u32.to_le_bytes()).unwrap();
        memory.write(&mut store, (cs + 4) as usize, &2u32.to_le_bytes()).unwrap();
        memory.write(&mut store, (cs + 8) as usize, &1u32.to_le_bytes()).unwrap();
        assert_eq!(invoke(&mut store, jmp_va(15), &[cs]), (0, 8)); // depth 2->1 stays 0-FFI!
        assert_eq!(fb_hits.load(Ordering::Relaxed), 3);
        assert_eq!(read_rect(&store, cs), [1, 1, 1, CS_MAGIC as i32]);
        assert_eq!(invoke(&mut store, jmp_va(15), &[cs]), (0x55aa, 8)); // depth 1 with waiters=1 -> fallback!
        assert_eq!(fb_hits.load(Ordering::Relaxed), 4);

        // 5. Uninitialized / deleted CS (`magic == 0`) -> fallback
        memory.write(&mut store, (cs + 12) as usize, &0u32.to_le_bytes()).unwrap();
        assert_eq!(invoke(&mut store, jmp_va(14), &[cs]), (0x55aa, 8));
        assert_eq!(fb_hits.load(Ordering::Relaxed), 5);

        // 6. Anomalous CS states (`owner==0 && depth!=0`, `owner==0 && waiters!=0`, `owner==tid && depth==0`)
        //    must all reject the 0-FFI fast path and fall back to host!
        memory.write(&mut store, (cs + 12) as usize, &CS_MAGIC.to_le_bytes()).unwrap();
        memory.write(&mut store, cs as usize, &0u32.to_le_bytes()).unwrap();
        memory.write(&mut store, (cs + 4) as usize, &1u32.to_le_bytes()).unwrap();
        memory.write(&mut store, (cs + 8) as usize, &0u32.to_le_bytes()).unwrap();
        assert_eq!(invoke(&mut store, jmp_va(14), &[cs]), (0x55aa, 8));
        assert_eq!(fb_hits.load(Ordering::Relaxed), 6);

        memory.write(&mut store, (cs + 4) as usize, &0u32.to_le_bytes()).unwrap();
        memory.write(&mut store, (cs + 8) as usize, &1u32.to_le_bytes()).unwrap();
        assert_eq!(invoke(&mut store, jmp_va(14), &[cs]), (0x55aa, 8));
        assert_eq!(fb_hits.load(Ordering::Relaxed), 7);

        memory.write(&mut store, cs as usize, &1u32.to_le_bytes()).unwrap();
        memory.write(&mut store, (cs + 4) as usize, &0u32.to_le_bytes()).unwrap();
        memory.write(&mut store, (cs + 8) as usize, &0u32.to_le_bytes()).unwrap();
        assert_eq!(invoke(&mut store, jmp_va(14), &[cs]), (0x55aa, 8));
        assert_eq!(fb_hits.load(Ordering::Relaxed), 8);

        // 7. Null-page low pointer (`0x10 < 0x10000`) must fall back instead of mutating page 0!
        assert_eq!(invoke(&mut store, jmp_va(9), &[0x10]), (0x55aa, 8));
        assert_eq!(fb_hits.load(Ordering::Relaxed), 9);

        // 8. Relocated DLL (`0x1000_0000`) EnterCriticalSection runs at 0-FFI when uncontended,
        //    and routes to its exact host trampoline slot (`16 + apis.len()`) when contended!
        memory.write(&mut store, cs as usize, &0u32.to_le_bytes()).unwrap();
        memory.write(&mut store, (cs + 4) as usize, &0u32.to_le_bytes()).unwrap();
        memory.write(&mut store, (cs + 8) as usize, &0u32.to_le_bytes()).unwrap();
        assert_eq!(invoke(&mut store, dll_fn, &[cs]), (0, 8));
        assert_eq!(fb_hits.load(Ordering::Relaxed), 9);
        assert_eq!(read_rect(&store, cs), [1, 1, 0, CS_MAGIC as i32]);

        memory.write(&mut store, cs as usize, &2u32.to_le_bytes()).unwrap();
        assert_eq!(invoke(&mut store, dll_fn, &[cs]), (0x55aa, 8));
        assert_eq!(fb_hits.load(Ordering::Relaxed), 10);
        assert_eq!(fb_slot.load(Ordering::Relaxed), 16 + apis.len() as u32);
    }

    #[derive(Debug, PartialEq, Eq)]
    struct DiffResult {
        trapped: bool,
        gprs: [u32; 8],
        flags: u32,
        trap_va: u32,
        actual_return: u32,
        scratch_mem: Vec<u8>,
    }

    struct DiffHarness {
        engine: Engine,
        plain_mod: Module,
        opt_mod: Module,
        plain_wasm: Vec<u8>,
        opt_wasm: Vec<u8>,
        plain_meta: (Vec<u32>, u32, u32, Vec<(u32, Vec<u32>)>),
        opt_meta: (Vec<u32>, u32, u32, Vec<(u32, Vec<u32>)>),
    }

    impl DiffHarness {
        fn new(
            code_writes: &[(u32, &[u8])],
            entry_va: u32,
            extra_roots: &[u32],
            imports: &[(&str, &str, u32)],
        ) -> Self {
            let (plain_wasm, pf, pt, ptr, pblks) = sims_compiler::compile_test_module_with_mode(
                code_writes,
                entry_va,
                extra_roots,
                imports,
                None,
                false,
            )
            .expect("compile plain module");
            let (opt_wasm, of, ot, otr, oblks) = sims_compiler::compile_test_module_with_mode(
                code_writes,
                entry_va,
                extra_roots,
                imports,
                None,
                true,
            )
            .expect("compile native_mode module");
            assert_eq!(pf, of, "func_addrs must match between plain and native_mode");
            assert_eq!(pblks, oblks, "blocks_by_func must match for ResumeMap compatibility");
            let engine = Engine::default();
            let plain_mod = Module::new(&engine, &plain_wasm).expect("plain Module::new");
            let opt_mod = Module::new(&engine, &opt_wasm).expect("opt Module::new");
            Self {
                engine,
                plain_mod,
                opt_mod,
                plain_wasm,
                opt_wasm,
                plain_meta: (pf, pt, ptr, pblks),
                opt_meta: (of, ot, otr, oblks),
            }
        }

        fn run_one(
            &self,
            native: bool,
            fn_va: u32,
            resume_next: i32,
            init_gprs: [u32; 8],
            init_flags: u32,
            init_scratch: &[u8],
            extra_stack: &[u32],
        ) -> DiffResult {
            use crate::linker::{resolve_register_globals, REGISTER_NAMES, TRAMPOLINE_CAPACITY};
            use wasmtime::{
                AsContextMut, Func, Global, GlobalType, Linker, Memory, MemoryType, Mutability,
                Ref, RefType, Store, Table, TableType, Val, ValType,
            };

            const STACK_INIT: u32 = 0x0003_0000;
            const SCRATCH_ADDR: u32 = 0x0004_0000;
            const FAKE_RET: u32 = 0x1122_3344;

            let (module, (func_addrs, table_addr, tramp_base, _)) = if native {
                (&self.opt_mod, &self.opt_meta)
            } else {
                (&self.plain_mod, &self.plain_meta)
            };

            let mut store = Store::new(&self.engine, ());
            let memory =
                Memory::new(&mut store, MemoryType::new(256, Some(65536)).unwrap()).unwrap();
            let table = Table::new(
                &mut store,
                TableType::new(RefType::FUNCREF, tramp_base + TRAMPOLINE_CAPACITY, None).unwrap(),
                Ref::Func(None),
            )
            .unwrap();
            for (i, &va) in func_addrs.iter().enumerate() {
                memory
                    .write(&mut store, (table_addr + (i as u32) * 4) as usize, &va.to_le_bytes())
                    .unwrap();
            }
            if !init_scratch.is_empty() {
                memory
                    .write(&mut store, SCRATCH_ADDR as usize, init_scratch)
                    .unwrap();
            }
            let sp = STACK_INIT - ((extra_stack.len() as u32 + 1) * 4);
            memory
                .write(&mut store, sp as usize, &FAKE_RET.to_le_bytes())
                .unwrap();
            for (i, &w) in extra_stack.iter().enumerate() {
                memory
                    .write(
                        &mut store,
                        (sp + 4 + (i as u32) * 4) as usize,
                        &w.to_le_bytes(),
                    )
                    .unwrap();
            }

            let mut init_vals = [0i32; 16];
            for i in 0..8 {
                init_vals[i] = init_gprs[i] as i32;
            }
            init_vals[4] = sp as i32; // ESP
            init_vals[8] = init_flags as i32;
            init_vals[9] = 7; // fp_top
            init_vals[13] = resume_next;
            init_vals[14] = -1; // ACTUAL_RETURN
            init_vals[15] = 0x0002_0000; // TEB

            let mut imported_vec = Vec::with_capacity(16);
            for &v in &init_vals {
                imported_vec.push(
                    Global::new(
                        &mut store,
                        GlobalType::new(ValType::I32, Mutability::Var),
                        Val::I32(v),
                    )
                    .unwrap(),
                );
            }
            let imported_regs: [Global; 16] = imported_vec.try_into().unwrap();

            let mut linker = Linker::new(&self.engine);
            linker.define(&store, "env", "memory", memory).unwrap();
            linker.define(&store, "env", "table", table).unwrap();
            for (i, &name) in REGISTER_NAMES.iter().enumerate() {
                linker.define(&store, "env", name, imported_regs[i]).unwrap();
            }
            let dispatch_fn = Func::wrap(&mut store, |_slot: i32| {});
            let trace_fn = Func::wrap(&mut store, |_va: i32| {});
            let nk_fn =
                Func::wrap(&mut store, |_op: i32, _a0: i32, _a1: i32, _a2: i32| -> i32 { 0 });
            linker.define(&store, "env", "dispatch", dispatch_fn).unwrap();
            linker.define(&store, "env", "blockTrace", trace_fn).unwrap();
            linker.define(&store, "env", "nativeKernel", nk_fn).unwrap();

            let inst = linker.instantiate(&mut store, module).unwrap();
            if let Some(trap_fn) = table.get(&mut store, u64::from(*tramp_base)) {
                table.set(&mut store, 0, trap_fn).unwrap();
            }
            let regs = resolve_register_globals(
                store.as_context_mut(),
                &inst,
                imported_regs,
                init_vals,
            )
            .unwrap();
            let run_at = inst.get_typed_func::<i32, ()>(&mut store, "runAt").unwrap();
            let trapped = run_at.call(&mut store, fn_va as i32).is_err();

            let mut gprs = [0u32; 8];
            for (i, slot) in gprs.iter_mut().enumerate() {
                *slot = regs[i].get(&mut store).unwrap_i32() as u32;
            }
            let flags = regs[8].get(&mut store).unwrap_i32() as u32;
            let trap_va = regs[11].get(&mut store).unwrap_i32() as u32;
            let actual_return = regs[14].get(&mut store).unwrap_i32() as u32;
            let mut scratch_mem = vec![0u8; 64];
            memory
                .read(&store, SCRATCH_ADDR as usize, &mut scratch_mem)
                .unwrap();

            DiffResult {
                trapped,
                gprs,
                flags,
                trap_va,
                actual_return,
                scratch_mem,
            }
        }

        fn assert_equiv(
            &self,
            fn_va: u32,
            resume_next: i32,
            init_gprs: [u32; 8],
            init_flags: u32,
            init_scratch: &[u8],
            extra_stack: &[u32],
            check_pf: bool,
            label: &str,
        ) -> DiffResult {
            let p = self.run_one(
                false,
                fn_va,
                resume_next,
                init_gprs,
                init_flags,
                init_scratch,
                extra_stack,
            );
            let o = self.run_one(
                true,
                fn_va,
                resume_next,
                init_gprs,
                init_flags,
                init_scratch,
                extra_stack,
            );
            assert_eq!(o.trapped, p.trapped, "{label}: trapped mismatch");
            assert_eq!(o.gprs, p.gprs, "{label}: GPRs mismatch (plain={p:?}, opt={o:?})");
            assert_eq!(o.scratch_mem, p.scratch_mem, "{label}: scratch memory mismatch");
            if !p.trapped {
                assert_eq!(o.actual_return, p.actual_return, "{label}: ACTUAL_RETURN mismatch");
            }
            if check_pf {
                assert_eq!(o.flags, p.flags, "{label}: FLAGS (with PF) mismatch");
            }
            o
        }
    }

    #[test]
    fn phase_c1_flags_pf_elision_liveness_and_fusion_differential() {
        // 0x401000: Entry + C1.1 PF elision + C1.2 shift dead-flag fix (imm & CL)
        //   shl eax, 2          (C1 E0 02)
        //   shr ebx, cl         (D3 EB)
        //   sar edx, 1          (D1 FA)
        //   add eax, ebx        (01 D8)
        //   xor eax, edx        (31 D0)
        //   ret                 (C3)
        let f_no_pf = 0x0040_1000u32;
        let code_no_pf: &[u8] = &[
            0xc1, 0xe0, 0x02, 0xd3, 0xeb, 0xd1, 0xfa, 0x01, 0xd8, 0x31, 0xd0, 0xc3,
        ];

        // 0x401040: C1.1 PF fallback via JP/JNP
        //   test eax, 0xff      (A9 FF 00 00 00)
        //   jp +7               (7A 07)
        //   mov edx, 1          (BA 01 00 00 00)
        //   ret                 (C3)
        //   nop                 (90) -> wait: BA 01 00 00 00 C3 is 6 bytes, so jp +6!
        let f_jp = 0x0040_1040u32;
        let code_jp: &[u8] = &[
            0xa9, 0xff, 0x00, 0x00, 0x00, // test eax, 0xff
            0x7a, 0x06, // jp +6 -> +13
            0xba, 0x01, 0x00, 0x00, 0x00, // mov edx, 1
            0xc3, // ret
            0xba, 0x02, 0x00, 0x00, 0x00, // mov edx, 2
            0xc3, // ret
        ];

        // 0x401080: C1.1 PF fallback via LAHF / PUSHF
        //   add eax, ebx        (01 D8)
        //   lahf                (9F)
        //   pushfd              (9C)
        //   pop edx             (5A)
        //   ret                 (C3)
        let f_lahf = 0x0040_1080u32;
        let code_lahf: &[u8] = &[0x01, 0xd8, 0x9f, 0x9c, 0x5a, 0xc3];

        // 0x401100: C1.2 Interprocedural liveness:
        //   f_flag_reader (0x401120): jl +6; mov eax, 10; ret; mov eax, 20; ret
        //   f_call_reader (0x401100): cmp eax, ebx; call f_flag_reader; ret
        let f_call_reader = 0x0040_1100u32;
        let f_flag_reader = 0x0040_1120u32;
        // call rel32 from 0x401102 (next=0x401107) to 0x401120 => rel = 0x19
        let code_call_reader: &[u8] = &[
            0x39, 0xd8, // cmp eax, ebx
            0xe8, 0x19, 0x00, 0x00, 0x00, // call 0x401120
            0xc3, // ret
        ];
        let code_flag_reader: &[u8] = &[
            0x7c, 0x06, // jl +6
            0xb8, 0x0a, 0x00, 0x00, 0x00, // mov eax, 10
            0xc3, // ret
            0xb8, 0x14, 0x00, 0x00, 0x00, // mov eax, 20
            0xc3, // ret
        ];

        // 0x401140: C1.2 Caller reads flags AFTER call!
        //   f_flag_setter (0x401160): sub ecx, edx; ret
        //   f_caller_reads (0x401140): call 0x401160; je +6; mov eax, 100; ret; mov eax, 200; ret
        let f_caller_reads = 0x0040_1140u32;
        let f_flag_setter = 0x0040_1160u32;
        // call from 0x401140 (next=0x401145) to 0x401160 => rel = 0x1b
        let code_caller_reads: &[u8] = &[
            0xe8, 0x1b, 0x00, 0x00, 0x00, // call 0x401160
            0x74, 0x06, // je +6
            0xb8, 0x64, 0x00, 0x00, 0x00, // mov eax, 100
            0xc3, // ret
            0xb8, 0xc8, 0x00, 0x00, 0x00, // mov eax, 200
            0xc3, // ret
        ];
        let code_flag_setter: &[u8] = &[0x29, 0xd1, 0xc3]; // sub ecx, edx; ret

        // 0x401180: C1.2 Flags survive across flag-preserving callee!
        //   f_nop_callee (0x4011a0): mov esi, 42; ret
        //   f_preserve   (0x401180): cmp eax, ebx; call 0x4011a0; je +6; mov eax, 1; ret; mov eax, 2; ret
        let f_preserve = 0x0040_1180u32;
        let f_nop_callee = 0x0040_11a0u32;
        // call from 0x401182 (next=0x401187) to 0x4011a0 => rel = 0x19
        let code_preserve: &[u8] = &[
            0x39, 0xd8, // cmp eax, ebx
            0xe8, 0x19, 0x00, 0x00, 0x00, // call 0x4011a0
            0x74, 0x06, // je +6
            0xb8, 0x01, 0x00, 0x00, 0x00, // mov eax, 1
            0xc3, // ret
            0xb8, 0x02, 0x00, 0x00, 0x00, // mov eax, 2
            0xc3, // ret
        ];
        let code_nop_callee: &[u8] = &[0xbe, 0x2a, 0x00, 0x00, 0x00, 0xc3];

        // 0x401200: C1.3 Fusion (cmp32, cmp8 imm -1, test32, sub32+jl, dec+jnz, cmp+setl)
        //   + multi-branch live-flags guard (`cmp eax, ebx; je; jl; ...`)
        let f_multi_jcc = 0x0040_1200u32;
        let code_multi_jcc: &[u8] = &[
            0x39, 0xd8, // cmp eax, ebx
            0x74, 0x08, // je equal (+8 -> off 12)
            0x7c, 0x0c, // jl less (+12 -> off 18)
            0xb8, 0x03, 0x00, 0x00, 0x00, // mov eax, 3
            0xc3, // ret (off 11)
            // equal (off 12):
            0xb8, 0x01, 0x00, 0x00, 0x00, // mov eax, 1
            0xc3, // ret (off 17)
            // less (off 18):
            0xb8, 0x02, 0x00, 0x00, 0x00, // mov eax, 2
            0xc3, // ret
        ];

        // 0x401240: C1.3 Narrow cmp8 imm -1 (`3C FF`) + signed `jl` + `test al, 0x80; jns` + `sub eax, ebx; jl` + `cmp ecx, edx; setl al`
        let f_fusion_mix = 0x0040_1240u32;
        let code_fusion_mix: &[u8] = &[
            0x3c, 0xff, // cmp al, -1 (0xff)
            0x74, 0x05, // je +5 -> off 9
            0x83, 0xc6, 0x01, // add esi, 1
            0xeb, 0x03, // jmp +3 -> off 12
            // off 9:
            0x83, 0xc6, 0x10, // add esi, 16
            // off 12: cmp al, -1 signed jl
            0x3c, 0xff, // cmp al, -1
            0x7c, 0x05, // jl +5 -> off 21
            0x83, 0xc6, 0x02, // add esi, 2
            0xeb, 0x03, // jmp +3 -> off 24
            // off 21:
            0x83, 0xc6, 0x20, // add esi, 32
            // off 24: sub eax, ebx; jl +3; add esi, 4; (fallthrough)
            0x29, 0xd8, // sub eax, ebx
            0x7c, 0x03, // jl +3 -> off 31
            0x83, 0xc6, 0x04, // add esi, 4
            // off 31: cmp ecx, edx; setl bl; add eax, ebx
            0x39, 0xd1, // cmp ecx, edx
            0x0f, 0x9c, 0xc3, // setl bl
            0x01, 0xde, // add esi, ebx
            // test eax, eax; jle +3; add esi, 8
            0x85, 0xc0, // test eax, eax
            0x7e, 0x03, // jle +3
            0x83, 0xc6, 0x08, // add esi, 8
            0xc3, // ret
        ];

        let h = DiffHarness::new(
            &[
                (f_no_pf, code_no_pf),
                (f_jp, code_jp),
                (f_lahf, code_lahf),
                (f_call_reader, code_call_reader),
                (f_flag_reader, code_flag_reader),
                (f_caller_reads, code_caller_reads),
                (f_flag_setter, code_flag_setter),
                (f_preserve, code_preserve),
                (f_nop_callee, code_nop_callee),
                (f_multi_jcc, code_multi_jcc),
                (f_fusion_mix, code_fusion_mix),
            ],
            f_no_pf,
            &[
                f_jp,
                f_lahf,
                f_call_reader,
                f_caller_reads,
                f_preserve,
                f_multi_jcc,
                f_fusion_mix,
            ],
            &[],
        );

        // Structural check: `f_no_pf` must have 0 `i32.popcnt` in `native_mode`, while `f_jp` keeps it!
        let (_, opt_stats) = sims_compiler::inspect_wasm_for_test(&h.opt_wasm);
        let idx_no_pf = h.opt_meta.0.iter().position(|&va| va == f_no_pf).unwrap();
        let idx_jp = h.opt_meta.0.iter().position(|&va| va == f_jp).unwrap();
        let idx_lahf = h.opt_meta.0.iter().position(|&va| va == f_lahf).unwrap();
        assert_eq!(opt_stats[idx_no_pf].0, 0, "PF must be elided in f_no_pf");
        assert!(opt_stats[idx_jp].0 > 0, "PF must be kept in f_jp");
        assert!(opt_stats[idx_lahf].0 > 0, "PF must be kept in f_lahf");

        // Run shift + no-PF cases (including cl = 0, 3, 32).
        for (eax, ebx, ecx, edx) in [
            (0x1234_5678u32, 0x8000_0001, 0, 0x8000_0000),
            (0xffff_ffff, 0xf0f0_f0f0, 3, 0x7fff_ffff),
            (0, 1, 32, 0xffff_fffe),
        ] {
            h.assert_equiv(
                f_no_pf,
                0,
                [eax, ecx, edx, ebx, 0, 0, 0, 0],
                0,
                &[],
                &[],
                false,
                "f_no_pf",
            );
        }

        // JP/JNP & LAHF/PUSHF must match INCLUDING PF!
        for v in [0x00u32, 0x01, 0x03, 0x07, 0x0f, 0x55, 0xfe, 0xff] {
            h.assert_equiv(f_jp, 0, [v, 0, 0, 0, 0, 0, 0, 0], 0, &[], &[], true, "f_jp");
            h.assert_equiv(
                f_lahf,
                0,
                [v, 0, 0, 0x11, 0, 0, 0, 0],
                0,
                &[],
                &[],
                true,
                "f_lahf",
            );
        }

        // Interprocedural flag liveness checks!
        for (a, b) in [
            (5u32, 10),
            (10, 10),
            (15, 10),
            (0x8000_0000, 1),
            (0x7fff_ffff, 0xffff_ffff),
        ] {
            let r1 = h.assert_equiv(
                f_call_reader,
                0,
                [a, 0, 0, b, 0, 0, 0, 0],
                0,
                &[],
                &[],
                false,
                "call_reader",
            );
            assert_eq!(r1.gprs[0], if (a as i32) < (b as i32) { 20 } else { 10 });

            let r2 = h.assert_equiv(
                f_caller_reads,
                0,
                [0, a, b, 0, 0, 0, 0, 0],
                0,
                &[],
                &[],
                false,
                "caller_reads",
            );
            assert_eq!(r2.gprs[0], if a == b { 200 } else { 100 });

            let r3 = h.assert_equiv(
                f_preserve,
                0,
                [a, 0, 0, b, 0, 0, 0, 0],
                0,
                &[],
                &[],
                false,
                "preserve_across_call",
            );
            assert_eq!(r3.gprs[0], if a == b { 2 } else { 1 });

            let r4 = h.assert_equiv(
                f_multi_jcc,
                0,
                [a, 0, 0, b, 0, 0, 0, 0],
                0,
                &[],
                &[],
                false,
                "multi_jcc",
            );
            let exp4 = if a == b {
                1
            } else if (a as i32) < (b as i32) {
                2
            } else {
                3
            };
            assert_eq!(r4.gprs[0], exp4);

            h.assert_equiv(
                f_fusion_mix,
                0,
                [a, a.wrapping_add(1), b, b, 0, 0, 0, 0],
                0,
                &[],
                &[],
                false,
                "fusion_mix",
            );
        }
    }

    #[test]
    fn phase_c2_exported_register_globals_and_actual_return_cold_path() {
        // Verify:
        // 1. native_mode = true exports all 16 register globals and imports 0 globals.
        // 2. native_mode = false imports 16 globals and exports 0 register globals.
        // 3. Normal call, non-local unwind (`ESP > ENTRY_SP` / different return), and
        //    falling off without RET (`ACTUAL_RETURN == -1` -> trap with `TRAP_VA == call.va`).
        let f_caller = 0x0040_1000u32;
        let f_good = 0x0040_1040u32;
        let f_nonlocal = 0x0040_1060u32;
        let f_falloff = 0x0040_1080u32;
        let f_call_falloff = 0x0040_10a0u32;

        // f_caller (0x401000): call f_good (0x401040); add eax, 1; ret
        // call at 0x401000 (next 0x401005) -> 0x401040: rel = 0x3b
        let code_caller: &[u8] = &[0xe8, 0x3b, 0x00, 0x00, 0x00, 0x83, 0xc0, 0x01, 0xc3];
        // f_good (0x401040): mov eax, 41; ret
        let code_good: &[u8] = &[0xb8, 0x29, 0x00, 0x00, 0x00, 0xc3];

        // f_nonlocal_outer (0x401050): call f_nonlocal (0x401060); mov eax, 999; ret
        // f_nonlocal (0x401060): add esp, 4 (pop outer's fake_ret!); mov eax, 777; ret (pops grandparent!)
        let f_nonlocal_outer = 0x0040_1050u32;
        // call at 0x401050 (next 0x401055) -> 0x401060: rel = 0x0b
        let code_nonlocal_outer: &[u8] = &[
            0xe8, 0x0b, 0x00, 0x00, 0x00, 0xb8, 0xe7, 0x03, 0x00, 0x00, 0xc3,
        ];
        let code_nonlocal: &[u8] = &[0x83, 0xc4, 0x04, 0xb8, 0x09, 0x03, 0x00, 0x00, 0xc3];

        // f_call_falloff (0x4010a0): call f_falloff (0x401080); ret
        // f_falloff (0x401080): jz +0x10 (unresolved target or invalid falloff -> exits without RET!)
        // Actually `f_falloff`: `jmp [0x0004_0000]`? Better: `int3` traps inside callee, whereas
        // exiting without RET happens when `f_falloff` has a `jz` to an unknown out-of-range block?
        // Even cleaner: `f_falloff` ends with `nop` at an unreachable boundary (`ud2` traps directly;
        // a 1-instruction `mov eax, 5` followed by `0x00 0x00` decodes `add [eax], al` — instead
        // use an invalid `RESUME_NEXT` inside `f_falloff`? No, call `f_falloff` where `f_falloff`
        // is `jcxz`? Easiest: `f_falloff` has `0x66 0x90`? No, in `discovery.rs`, `0xcc` stops decode
        // and emits `Int3`, whereas an unrecognized opcode `0x0f 0x0b` is `Ud2`. To trigger
        // `ACTUAL_RETURN == -1` cleanly in both plain & opt: have `f_falloff` do `ret` vs check
        // by setting `ACTUAL_RETURN = -1`? Wait: if `f_falloff` is `mov eax, 1; jmp 0x0040_9999`
        // (untranslated), `idxOf` returns 0 (trap trampoline) -> returns without setting ACTUAL_RETURN!
        // YES!! Calling trap trampoline 0 (our no-op `dispatch` spy!) leaves `ACTUAL_RETURN == -1`!!
        let code_call_falloff: &[u8] = &[
            0xe8, 0xdb, 0xff, 0xff, 0xff, // call 0x401080 (from 0x4010a5 -> -0x25 = 0xffffffdb)
            0xc3,
        ];
        // f_falloff (0x401080): call eax (with eax = 0x0040_9999 -> idxOf returns 0 -> dispatch spy does nothing -> ACTUAL_RETURN stays -1!)
        let code_falloff: &[u8] = &[0xff, 0xd0, 0xc3];

        let h = DiffHarness::new(
            &[
                (f_caller, code_caller),
                (f_good, code_good),
                (f_nonlocal_outer, code_nonlocal_outer),
                (f_nonlocal, code_nonlocal),
                (f_falloff, code_falloff),
                (f_call_falloff, code_call_falloff),
            ],
            f_caller,
            &[f_nonlocal_outer, f_call_falloff],
            &[],
        );

        // Verify global import/export structure!
        let (plain_imp_globals, _) = sims_compiler::inspect_wasm_for_test(&h.plain_wasm);
        let (opt_imp_globals, _) = sims_compiler::inspect_wasm_for_test(&h.opt_wasm);
        assert_eq!(plain_imp_globals, 16);
        assert_eq!(opt_imp_globals, 0);
        for name in crate::linker::REGISTER_NAMES {
            assert!(
                h.opt_mod.get_export(name).is_some(),
                "native_mode must export register global `{name}`"
            );
            assert!(
                h.plain_mod.get_export(name).is_none(),
                "upstream mode must not export register global `{name}`"
            );
        }

        // 1. Normal call
        let r1 = h.assert_equiv(f_caller, 0, [0; 8], 0, &[], &[], false, "normal_call");
        assert!(!r1.trapped);
        assert_eq!(r1.gprs[0], 42);

        // 2. Non-local return unwind (`ACTUAL_RETURN != fake_ret` & `ESP > ENTRY_SP`)
        let r2 = h.assert_equiv(
            f_nonlocal_outer,
            0,
            [0; 8],
            0,
            &[],
            &[],
            false,
            "nonlocal_unwind",
        );
        assert!(!r2.trapped);
        assert_eq!(r2.gprs[0], 777);

        // 3. `ACTUAL_RETURN == -1` trap inside cold branch sets exact `TRAP_VA == call.va`!
        let p_trap = h.run_one(
            false,
            f_call_falloff,
            0,
            [0x0040_9999, 0, 0, 0, 0, 0, 0, 0],
            0,
            &[],
            &[],
        );
        let o_trap = h.run_one(
            true,
            f_call_falloff,
            0,
            [0x0040_9999, 0, 0, 0, 0, 0, 0, 0],
            0,
            &[],
            &[],
        );
        assert!(p_trap.trapped && o_trap.trapped, "expected ACTUAL_RETURN == -1 trap");
        assert_eq!(o_trap.trap_va, f_falloff, "cold branch must record exact TRAP_VA");
        assert_eq!(o_trap.trap_va, p_trap.trap_va);
    }

    #[test]
    fn phase_c3_structured_loops_resume_mid_loop_irreducible_and_wrappers() {
        // 1. Single-segment self-loop:
        //    0x401000: add eax, ecx; dec ecx; jnz -5 (0x401000); ret
        let f_self_loop = 0x0040_1000u32;
        let code_self_loop: &[u8] = &[0x01, 0xc8, 0x49, 0x75, 0xfb, 0xc3];

        // 2. 2-level nested multi-segment loop with a CALL inside inner loop (forces multiple segments!)
        //    Helper `f_inc` @ 0x401040: add eax, 1; ret
        //    `f_nested` @ 0x401100:
        //      seg 0 (0x401100): mov esi, 0 (BE 00 00 00 00)             [5B -> 0x401105]
        //      seg 1 (0x401105, outer header):
        //                        cmp ebx, 0 (83 FB 00)                   [3B -> 0x401108]
        //                        jle exit (7E 1B -> 0x401125)            [2B -> 0x40110a]
        //                        mov edi, ecx (89 CF)                    [2B -> 0x40110c]
        //      seg 2 (0x40110c, inner header):
        //                        test edi, edi (85 FF)                   [2B -> 0x40110e]
        //                        jle outer_tail (7E 0D -> 0x40111d)      [2B -> 0x401110]
        //                        call f_inc (E8 2B FF FF FF)             [5B -> 0x401115]
        //      seg 3 (0x401115, mid-inner after call):
        //                        add esi, eax (01 C6)                    [2B -> 0x401117]
        //                        dec edi (4F)                            [1B -> 0x401118]
        //                        jnz inner_header (75 F2 -> 0x40110c)    [2B -> 0x40111a]
        //                        nop; nop; nop? No, falls straight to 0x40111d! Let's pad or adjust rels!
        //      Let's compute exact byte offsets cleanly:
        //        0x401100 (0):  BE 00 00 00 00         mov esi, 0
        //        0x401105 (5):  83 FB 00               cmp ebx, 0          <- outer header (seg 1)
        //        0x401108 (8):  7E 18                  jle +0x18 (0x401122)
        //        0x40110A (10): 89 CF                  mov edi, ecx        <- seg 2
        //        0x40110C (12): 85 FF                  test edi, edi       <- inner header (seg 3)
        //        0x40110E (14): 7E 0C                  jle +0x0c (0x40111c)
        //        0x401110 (16): E8 2B FF FF FF         call 0x401040 (next=0x401115, 0x401040-0x401115=-0xd5=0xffffff2b)
        //        0x401115 (21): 01 C6                  add esi, eax        <- seg 4 (post-call!)
        //        0x401117 (23): 4F                     dec edi
        //        0x401118 (24): 75 F2                  jnz -14 (0x40110c)
        //        0x40111A (26): EB 00                  jmp +0 (0x40111c)
        //        0x40111C (28): 01 D8                  add eax, ebx        <- seg 5 (outer tail)
        //        0x40111E (30): 4B                     dec ebx
        //        0x40111F (31): 75 E4                  jnz -28 (0x401105)
        //        0x401121 (33): 90                     nop
        //        0x401122 (34): 89 F0                  mov eax, esi        <- seg 6 (exit)
        //        0x401124 (36): C3                     ret
        let f_inc = 0x0040_1040u32;
        let code_inc: &[u8] = &[0x83, 0xc0, 0x01, 0xc3];
        let f_nested = 0x0040_1100u32;
        let code_nested: &[u8] = &[
            0xbe, 0x00, 0x00, 0x00, 0x00, // 0: mov esi, 0
            0x83, 0xfb, 0x00, // 5: cmp ebx, 0
            0x7e, 0x18, // 8: jle 0x401122
            0x89, 0xcf, // 10: mov edi, ecx
            0x85, 0xff, // 12: test edi, edi
            0x7e, 0x0c, // 14: jle 0x40111c
            0xe8, 0x2b, 0xff, 0xff, 0xff, // 16: call 0x401040
            0x01, 0xc6, // 21: add esi, eax
            0x4f, // 23: dec edi
            0x75, 0xf2, // 24: jnz 0x40110c
            0xeb, 0x00, // 26: jmp 0x40111c
            0x01, 0xd8, // 28: add eax, ebx
            0x4b, // 30: dec ebx
            0x75, 0xe4, // 31: jnz 0x401105
            0x90, // 33: nop
            0x89, 0xf0, // 34: mov eax, esi
            0xc3, // 36: ret
        ];

        // 3. Irreducible 2-entry loop @ 0x401200:
        //    0x401200 (0):  85 D2        test edx, edx
        //    0x401202 (2):  75 05        jnz 0x401209 (jumps directly into middle of loop!)
        //    0x401204 (4):  01 C8        add eax, ecx        <- header A
        //    0x401206 (6):  49           dec ecx
        //    0x401207 (7):  74 07        jz 0x401210 (exit)
        //    0x401209 (9):  83 C0 03     add eax, 3          <- mid-entry B!
        //    0x40120C (12): 49           dec ecx
        //    0x40120D (13): 75 F5        jnz 0x401204 (back to A!)
        //    0x40120F (15): 90           nop
        //    0x401210 (16): C3           ret
        let f_irred = 0x0040_1200u32;
        let code_irred: &[u8] = &[
            0x85, 0xd2, 0x75, 0x05, 0x01, 0xc8, 0x49, 0x74, 0x07, 0x83, 0xc0, 0x03, 0x49, 0x75,
            0xf5, 0x90, 0xc3,
        ];

        // 4. `entry_id != 0` function (entry at 0x401310 jumps backward to shared lower body 0x401300):
        //    0x401300: add eax, 10; ret
        //    0x401310: add eax, 1; jmp 0x401300 (EB EC -> next=0x401315, 0x401300-0x401315=-0x15=0xeb)
        let f_high_entry = 0x0040_1310u32;
        let code_low_body: &[u8] = &[0x83, 0xc0, 0x0a, 0xc3];
        let code_high_entry: &[u8] = &[0x83, 0xc0, 0x01, 0xeb, 0xeb];

        // 5. Small acyclic wrapper (Rank 1) calling Rank 0 leaf `f_inc`:
        //    0x401400: call f_inc (0x401040); add eax, 5; ret
        //    next=0x401405, 0x401040 - 0x401405 = -0x3c5 = 0xffff_fc3b
        let f_wrapper = 0x0040_1400u32;
        let code_wrapper: &[u8] = &[0xe8, 0x3b, 0xfc, 0xff, 0xff, 0x83, 0xc0, 0x05, 0xc3];

        let h = DiffHarness::new(
            &[
                (f_self_loop, code_self_loop),
                (f_inc, code_inc),
                (f_nested, code_nested),
                (f_irred, code_irred),
                (0x0040_1300, code_low_body),
                (f_high_entry, code_high_entry),
                (f_wrapper, code_wrapper),
            ],
            f_self_loop,
            &[f_nested, f_irred, f_high_entry, f_wrapper],
            &[],
        );

        // Structural checks on `native_mode = true` Wasm bodies:
        // - `f_inc` (1-seg acyclic leaf): 0 `BrTable`, 0 `Call 1` (no blockTrace!)
        // - `f_wrapper` (Rank-1 wrapper calling Rank-0 leaf): 0 `blockTrace` calls!
        // - `f_nested`: has >= 3 `Loop` ops (outer `$top` + outer loop + inner loop)!
        let (_, opt_stats) = sims_compiler::inspect_wasm_for_test(&h.opt_wasm);
        let fidx = |va: u32| h.opt_meta.0.iter().position(|&a| a == va).unwrap();
        let (_, inc_br_tables, inc_trace, _) = opt_stats[fidx(f_inc)];
        assert_eq!(inc_br_tables, 0, "1-segment leaf f_inc must omit br_table");
        assert_eq!(inc_trace, 0, "acyclic leaf f_inc must elide blockTrace checkpoint");
        let (_, _, wrap_trace, _) = opt_stats[fidx(f_wrapper)];
        assert_eq!(wrap_trace, 0, "Rank-1 acyclic wrapper f_wrapper must elide entry checkpoint");
        let (_, _, _, nested_loops) = opt_stats[fidx(f_nested)];
        assert!(
            nested_loops >= 3,
            "f_nested must emit structured inner Wasm loops (found {nested_loops})"
        );

        // 1. Single-segment self-loop
        for ecx in [1u32, 5, 42] {
            let r = h.assert_equiv(
                f_self_loop,
                0,
                [10, ecx, 0, 0, 0, 0, 0, 0],
                0,
                &[],
                &[],
                false,
                "self_loop",
            );
            assert_eq!(r.gprs[0], 10 + ecx * (ecx + 1) / 2);
        }

        // 2. Nested multi-segment loop: test normal entry AND EVERY `RESUME_NEXT` segment ID!
        let nested_blocks = &h
            .opt_meta
            .3
            .iter()
            .find(|(va, _)| *va == f_nested)
            .unwrap()
            .1;
        assert!(nested_blocks.len() >= 6);
        for resume in (-1..=(nested_blocks.len() as i32 + 1)).chain(std::iter::once(999)) {
            h.assert_equiv(
                f_nested,
                resume,
                [1, 3, 0, 4, 0, 0, 7, 2],
                0,
                &[],
                &[],
                false,
                &format!("nested_resume_{resume}"),
            );
        }

        // 3. Irreducible loop on BOTH entry paths + every `RESUME_NEXT`!
        let irred_blocks = &h.opt_meta.3.iter().find(|(va, _)| *va == f_irred).unwrap().1;
        for edx in [0u32, 1] {
            for resume in 0..=(irred_blocks.len() as i32) {
                h.assert_equiv(
                    f_irred,
                    resume,
                    [10, 5, edx, 0, 0, 0, 0, 0],
                    0,
                    &[],
                    &[],
                    false,
                    &format!("irred_edx{edx}_r{resume}"),
                );
            }
        }

        // 4. `entry_id != 0` function (both normal `RESUME_NEXT == 0` and resume into lower body 0)
        for resume in [0i32, 1, 2, -1] {
            h.assert_equiv(
                f_high_entry,
                resume,
                [100, 0, 0, 0, 0, 0, 0, 0],
                0,
                &[],
                &[],
                false,
                &format!("high_entry_r{resume}"),
            );
        }

        // 5. Rank-1 acyclic wrapper
        let rw = h.assert_equiv(
            f_wrapper,
            0,
            [10, 0, 0, 0, 0, 0, 0, 0],
            0,
            &[],
            &[],
            false,
            "acyclic_wrapper",
        );
        assert_eq!(rw.gprs[0], 16);
    }

    #[test]
    fn phase_c_adversarial_pf_call_chain_narrow_af_and_large_dispatch() {
        // 1a. Caller without local PF ops sets flags -> calls callee reading PF on entry (`jp`).
        // 0x401000: test eax, 0xff (A9 FF 00 00 00); call 0x401020 (E8 16 00 00 00); ret (C3)
        let f_call_pf_reader = 0x0040_1000u32;
        let f_pf_reader = 0x0040_1020u32;
        let code_call_pf_reader: &[u8] = &[
            0xa9, 0xff, 0x00, 0x00, 0x00, // test eax, 0xff
            0xe8, 0x16, 0x00, 0x00, 0x00, // call 0x401020 (next=0x40100a, rel=0x16)
            0xc3,
        ];
        let code_pf_reader: &[u8] = &[
            0x7a, 0x06, // jp +6
            0xba, 0x01, 0x00, 0x00, 0x00, // mov edx, 1
            0xc3,
            0xba, 0x02, 0x00, 0x00, 0x00, // mov edx, 2
            0xc3,
        ];

        // 1b. Tail-jump caller without local PF ops -> `jmp f_pf_reader`.
        // 0x401040: test eax, 0xff (5B); jmp 0x401020 (next=0x40104a, rel=-0x2a = 0xffffffd6)
        let f_tail_pf_reader = 0x0040_1040u32;
        let code_tail_pf_reader: &[u8] = &[
            0xa9, 0xff, 0x00, 0x00, 0x00,
            0xe9, 0xd6, 0xff, 0xff, 0xff,
        ];

        // 1c. Transitive: A calls B (sets flags, no local PF ops), then calls C (`f_pf_reader`).
        // A @ 0x401060: call B (0x401080); call f_pf_reader (0x401020); ret
        //   call 0x401080 from 0x401065 => rel = 0x1b
        //   call 0x401020 from 0x40106a => rel = -0x4a = 0xffffffb6
        let f_trans_a = 0x0040_1060u32;
        let f_trans_b = 0x0040_1080u32;
        let code_trans_a: &[u8] = &[
            0xe8, 0x1b, 0x00, 0x00, 0x00,
            0xe8, 0xb6, 0xff, 0xff, 0xff,
            0xc3,
        ];
        let code_trans_b: &[u8] = &[0xa9, 0xff, 0x00, 0x00, 0x00, 0xc3];

        // 2. Deep 10-hop flag-forwarding call chain (> 8 iterations cap!)
        //    f_chain[0] (0x402000): cmp eax, ebx (39 D8); call f_chain[1] (0x402010); ret
        //    f_chain[1..9]: mov esi, esi (89 F6); call f_chain[i+1]; ret
        //    f_chain[10] (0x4020a0): jl +6; mov eax, 11; ret; mov eax, 22; ret
        let chain_base = 0x0040_2000u32;
        let mut chain_codes: Vec<(u32, Vec<u8>)> = Vec::new();
        // f_chain[0]: 39 D8 (2B) + E8 09 00 00 00 (next=+7 -> +0x10 => rel=9) + C3
        chain_codes.push((chain_base, vec![0x39, 0xd8, 0xe8, 0x09, 0x00, 0x00, 0x00, 0xc3]));
        for hop in 1..10u32 {
            let va = chain_base + hop * 0x10;
            chain_codes.push((va, vec![0x89, 0xf6, 0xe8, 0x09, 0x00, 0x00, 0x00, 0xc3]));
        }
        chain_codes.push((
            chain_base + 10 * 0x10,
            vec![
                0x7c, 0x06,
                0xb8, 0x0b, 0x00, 0x00, 0x00, 0xc3,
                0xb8, 0x16, 0x00, 0x00, 0x00, 0xc3,
            ],
        ));

        // 3a & 3b. Narrow ALU AF preserved across narrow `shl al, 1` and narrow `test al, al` into `lahf`!
        // 0x4010a0: add al, bl (00 D8); shl al, 1 (D0 E0); lahf (9F); ret (C3)
        let f_narrow_shl_af = 0x0040_10a0u32;
        let code_narrow_shl_af: &[u8] = &[0x00, 0xd8, 0xd0, 0xe0, 0x9f, 0xc3];
        // 0x4010c0: add al, bl (00 D8); test al, al (84 C0); lahf (9F); ret (C3)
        let f_narrow_test_af = 0x0040_10c0u32;
        let code_narrow_test_af: &[u8] = &[0x00, 0xd8, 0x84, 0xc0, 0x9f, 0xc3];

        // 1d. Indirect caller without local PF ops -> `mov ebx, f_pf_reader; test eax, 0xff; call ebx; ret`
        // 0x4010e0: BB 20 10 40 00 (mov ebx, 0x401020); A9 FF 00 00 00 (test eax, 0xff); FF D3 (call ebx); C3 (ret)
        let f_indirect_pf = 0x0040_10e0u32;
        let code_indirect_pf: &[u8] = &[
            0xbb, 0x20, 0x10, 0x40, 0x00, 0xa9, 0xff, 0x00, 0x00, 0x00, 0xff, 0xd3, 0xc3,
        ];

        // 4. Memory-dest `sub [eax], ebx; setl byte ptr [eax]` + `stc; dec ecx; jb` + `add`/`and`/`or`/`xor` fusion!
        // 0x401200:
        //   29 18          sub [eax], ebx
        //   0F 9C 00       setl byte ptr [eax]
        //   F9             stc
        //   49             dec ecx
        //   72 03          jb +3 (skips add esi, 100)
        //   83 C6 64       add esi, 100
        //   01 D3          add ebx, edx
        //   72 03          jb +3 (carry from add!)
        //   83 C6 01       add esi, 1
        //   21 D3          and ebx, edx
        //   7F 03          jg +3
        //   83 C6 02       add esi, 2
        //   C3             ret
        let f_mem_setcc_and_cf = 0x0040_1200u32;
        let code_mem_setcc_and_cf: &[u8] = &[
            0x29, 0x18, 0x0f, 0x9c, 0x00, 0xf9, 0x49, 0x72, 0x03, 0x83, 0xc6, 0x64, 0x01, 0xd3,
            0x72, 0x03, 0x83, 0xc6, 0x01, 0x21, 0xd3, 0x7f, 0x03, 0x83, 0xc6, 0x02, 0xc3,
        ];

        // 5. Large region dispatcher with > 6 children AND > 4 multi-segment loops
        //    (exercises `flow.rs` `$keep_next` double-`br_table` path!) + 1 leaf at start and end:
        //    Each multi-segment loop has a `call f_noop` inside so `build_segments` splits it into 2 segs!
        //    f_noop @ 0x401300: add esi, 1; ret
        let f_noop = 0x0040_1300u32;
        let code_noop: &[u8] = &[0x83, 0xc6, 0x01, 0xc3];
        //    f_many_loops @ 0x401400:
        //      prefix leaf: mov edi, 0 (BF 00 00 00 00) [5B]
        //      followed by 6 sequential 2-segment loops (each: `call f_noop; add edi, 1; dec ecx; jnz -8`, wait:
        //      let's make each loop use its own counter or decrement ecx by 1 while ecx > k:
        //        loop_k header: call f_noop (5B)
        //        loop_k body  : add edi, (k+1) (3B); dec ecx (1B); jg loop_k_header (2B: 7F F5, -11 bytes!)
        //        after loop_k : mov ecx, 2 (5B) -> forces a separate segment or next loop starts right at loop_{k+1}!
        //      Wait: if `jg -11` jumps back to `call f_noop`, then `loop_k` has 2 segments (`call` + `add/dec/jg`),
        //      and right after `jg` is `mov ecx, 2` (which falls into `loop_{k+1}`'s `call f_noop`, making a leaf
        //      between loops!). With 5 such loops + 2 leaves => 7+ items and 5 multi-segment loops (> 4)!
        let f_many_loops = 0x0040_1400u32;
        let mut code_many_loops: Vec<u8> = Vec::new();
        // Seg 0 (leaf): mov edi, 0; call f_noop (splits seg 0 and seg 1!) -> actually just `test edx, edx; jz +1; nop`
        // so seg 0 is a standalone leaf before loop 0!
        code_many_loops.extend_from_slice(&[0xbf, 0x00, 0x00, 0x00, 0x00]); // mov edi, 0 (5B)
        code_many_loops.extend_from_slice(&[0x85, 0xd2, 0x74, 0x01, 0x90]); // test edx, edx; jz +1; nop (5B)
        for k in 0..5u8 {
            // Loop header: `call f_noop` (5B), `add edi, k+1` (3B), `dec ecx` (1B), `jg -11` (2B -> back to call!)
            let call_next_va = f_many_loops + code_many_loops.len() as u32 + 5;
            let rel = (f_noop as i32).wrapping_sub(call_next_va as i32);
            code_many_loops.push(0xe8);
            code_many_loops.extend_from_slice(&rel.to_le_bytes());
            code_many_loops.extend_from_slice(&[0x83, 0xc7, k + 1]); // add edi, k+1 (3B)
            code_many_loops.push(0x49); // dec ecx (1B)
            code_many_loops.extend_from_slice(&[0x7f, 0xf5]); // jg -11 (2B -> back to call!)
            // Separator leaf (`mov ecx, 2; test edx, edx; jz +1; nop`) so next loop header starts a new block!
            code_many_loops.extend_from_slice(&[0xb9, 0x02, 0x00, 0x00, 0x00]);
            code_many_loops.extend_from_slice(&[0x85, 0xd2, 0x74, 0x01, 0x90]);
        }
        code_many_loops.extend_from_slice(&[0x89, 0xf8, 0xc3]); // mov eax, edi; ret

        let mut writes: Vec<(u32, &[u8])> = vec![
            (f_call_pf_reader, code_call_pf_reader),
            (f_pf_reader, code_pf_reader),
            (f_tail_pf_reader, code_tail_pf_reader),
            (f_trans_a, code_trans_a),
            (f_trans_b, code_trans_b),
            (f_indirect_pf, code_indirect_pf),
            (f_narrow_shl_af, code_narrow_shl_af),
            (f_narrow_test_af, code_narrow_test_af),
            (f_mem_setcc_and_cf, code_mem_setcc_and_cf),
            (f_noop, code_noop),
            (f_many_loops, code_many_loops.as_slice()),
        ];
        for (va, code) in &chain_codes {
            writes.push((*va, code.as_slice()));
        }

        let h = DiffHarness::new(
            &writes,
            f_call_pf_reader,
            &[
                f_pf_reader,
                f_tail_pf_reader,
                f_trans_a,
                f_indirect_pf,
                chain_base,
                f_narrow_shl_af,
                f_narrow_test_af,
                f_mem_setcc_and_cf,
                f_many_loops,
            ],
            &[],
        );

        for v in [0x01u32, 0x03, 0x07, 0x0f] {
            h.assert_equiv(
                f_call_pf_reader,
                0,
                [v, 0, 0, 0, 0, 0, 0, 0],
                0,
                &[],
                &[],
                false,
                &format!("call_pf_reader_{v:#x}"),
            );
            h.assert_equiv(
                f_tail_pf_reader,
                0,
                [v, 0, 0, 0, 0, 0, 0, 0],
                0,
                &[],
                &[],
                false,
                &format!("tail_pf_reader_{v:#x}"),
            );
            h.assert_equiv(
                f_trans_a,
                0,
                [v, 0, 0, 0, 0, 0, 0, 0],
                0,
                &[],
                &[],
                false,
                &format!("trans_pf_{v:#x}"),
            );
            h.assert_equiv(
                f_indirect_pf,
                0,
                [v, 0, 0, f_pf_reader, 0, 0, 0, 0],
                0,
                &[],
                &[],
                false,
                &format!("indirect_pf_{v:#x}"),
            );
        }

        for (a, b) in [(5u32, 10), (10, 5), (0x8000_0000, 1)] {
            h.assert_equiv(
                chain_base,
                0,
                [a, 0, 0, b, 0, 0, 0, 0],
                0,
                &[],
                &[],
                false,
                &format!("deep_chain_{a}_{b}"),
            );
        }

        h.assert_equiv(
            f_narrow_shl_af,
            0,
            [0x0f, 0, 0, 0x01, 0, 0, 0, 0],
            0,
            &[],
            &[],
            true,
            "narrow_shl_af",
        );
        h.assert_equiv(
            f_narrow_test_af,
            0,
            [0x0f, 0, 0, 0x01, 0, 0, 0, 0],
            0,
            &[],
            &[],
            true,
            "narrow_test_af",
        );

        // Memory-dest sub+setl + stc/dec/jb CF preservation + add/and fusion
        for (mem_val, ebx, edx) in [
            (10u32, 20u32, 0xffff_fff0u32),
            (0x8000_0000, 1, 0x7fff_ffff),
            (50, 10, 0x10),
        ] {
            h.assert_equiv(
                f_mem_setcc_and_cf,
                0,
                [0x0004_0000, 1, edx, ebx, 0, 0, 0, 0],
                0,
                &mem_val.to_le_bytes(),
                &[],
                false,
                &format!("mem_setcc_cf_{mem_val:#x}"),
            );
        }

        // Large region dispatcher (> 6 items, 5 multi-segment loops): verify `br_table` count == 2
        // (`$keep_next` path) AND exact equivalence across EVERY `RESUME_NEXT` segment ID!
        let (_, opt_stats) = sims_compiler::inspect_wasm_for_test(&h.opt_wasm);
        let idx_many = h.opt_meta.0.iter().position(|&va| va == f_many_loops).unwrap();
        assert!(
            opt_stats[idx_many].1 >= 2,
            "f_many_loops must exercise the >4 multi-loop $keep_next br_table dispatcher (br_tables={})",
            opt_stats[idx_many].1
        );
        assert!(
            opt_stats[idx_many].3 >= 6,
            "f_many_loops must emit >= 6 Wasm loops ($top + 5 multi-seg loops, found {})",
            opt_stats[idx_many].3
        );
        let many_blocks = &h
            .opt_meta
            .3
            .iter()
            .find(|(va, _)| *va == f_many_loops)
            .unwrap()
            .1;
        for resume in (-1..=(many_blocks.len() as i32 + 1)).chain(std::iter::once(999)) {
            h.assert_equiv(
                f_many_loops,
                resume,
                [0, 2, 0, 0, 0, 0, 0, 0],
                0,
                &[],
                &[],
                false,
                &format!("many_loops_resume_{resume}"),
            );
        }
    }

    #[test]
    fn phase_d1_all_9_macro_kernels_bit_exact_differential() {
        use crate::kernels::{d1_ok_count, dispatch_phase_d_kernel_for_test, KernelStore};
        use crate::linker::{resolve_register_globals, REGISTER_NAMES, TRAMPOLINE_CAPACITY};
        use wasmtime::{
            AsContextMut, Caller, Func, Global, GlobalType, Linker, Memory, MemoryType, Mutability,
            Ref, RefType, Store, Table, TableType, Val, ValType,
        };

        let sims_path = ["/gamedata/Sims.exe", "/mnt/d/Game/The Sims/Sims.exe"]
            .iter()
            .map(std::path::Path::new)
            .find(|p| p.exists());
        let Some(sims_path) = sims_path else {
            eprintln!("[skip] Sims.exe not mounted; skipping real-binary Phase D1 differential test");
            return;
        };
        let exe = std::fs::read(sims_path).expect("read Sims.exe");
        assert!(exe.len() >= 0x2e0000, "unexpected Sims.exe size");

        // Extract exact `.text` (0x401000..0x665000) and `PACODE` (0x665000..0x665c8c) slices.
        let text_slice = &exe[0x1000..0x265000];
        let pacode_slice = &exe[0x265000..0x265c8c];
        let rdata_slice = &exe[0x266000..0x2c0000];
        let data_slice = &exe[0x2c0000..0x2df000];

        let roots: &[u32] = &[
            0x4ba5c5, // op = 32: Spr2DecodeRow
            0x4aef32, // op = 33: IsoWallFlagsRot
            0x4c9e4d, // op = 34: IsoProjectScreenYZ
            0x4a9e60, // op = 35: IsoTileToScreen
            0x4a9fd7, // op = 36: IsoSubtileToScreen
            0x59a1ce, // op = 37: Aabb8CornerProject
            0x4b99c2, // op = 38: IsoProjectToDrawCtx
            0x4b97eb, // op = 39: IsoPosSetupAndProject
            0x46755a, // op = 40: IsoFloorLightLookup
            0x665290, // Indirect PACODE target called by 0x5a8130 inside 0x59a1ce
        ];
        let imports: &[(&str, &str, u32)] = &[("user32.dll", "OffsetRect", 0x6662fc)];

        let (plain_wasm, pf, pt, ptr, _) = sims_compiler::compile_test_module_with_mode(
            &[(0x401000, text_slice), (0x665000, pacode_slice)],
            0x4ba5c5,
            roots,
            imports,
            None,
            false,
        )
        .expect("compile Phase D1 plain module");
        let (opt_wasm, of, ot, otr, _) = sims_compiler::compile_test_module_with_mode(
            &[(0x401000, text_slice), (0x665000, pacode_slice)],
            0x4ba5c5,
            roots,
            imports,
            None,
            true,
        )
        .expect("compile Phase D1 native_mode module");
        assert_eq!(pf, of);

        let engine = Engine::default();
        let plain_mod = Module::new(&engine, &plain_wasm).expect("plain Module::new");
        let opt_mod = Module::new(&engine, &opt_wasm).expect("opt Module::new");

        struct D1Store {
            memory: Option<Memory>,
            regs: Option<[Global; 16]>,
        }
        impl KernelStore for D1Store {
            fn k_regs(&self) -> [Global; 16] {
                self.regs.unwrap()
            }
            fn k_memory(&self) -> Memory {
                self.memory.unwrap()
            }
        }

        const TEB_ADDR: u32 = 0x0002_0000;
        const STACK_TOP: u32 = 0x0004_0000;
        const WORK_BASE: u32 = 0x0008_0000;
        const WORK_LEN: usize = 0x0001_0000;
        const FAKE_RET: u32 = 0x1122_3344;

        let run_case = |native: bool,
                        fn_va: u32,
                        ecx_init: u32,
                        stack_args: &[u32],
                        setup_mem: &dyn Fn(&mut [u8])|
         -> (u32, u32, u32, u32, f64, Vec<u8>) {
            let (module, func_addrs, table_addr, tramp_base) = if native {
                (&opt_mod, &of, ot, otr)
            } else {
                (&plain_mod, &pf, pt, ptr)
            };

            let mut store = Store::new(
                &engine,
                D1Store {
                    memory: None,
                    regs: None,
                },
            );
            // 256 pages = 16 MiB (matches module min=256 and covers 0x0000_0000..0x0100_0000).
            let memory =
                Memory::new(&mut store, MemoryType::new(256, Some(65536)).unwrap()).unwrap();
            let table = Table::new(
                &mut store,
                TableType::new(RefType::FUNCREF, tramp_base + TRAMPOLINE_CAPACITY, None).unwrap(),
                Ref::Func(None),
            )
            .unwrap();

            // Load real `.rdata`, `.data`, function table, and caller-provided fixture state.
            memory.write(&mut store, 0x666000, rdata_slice).unwrap();
            memory.write(&mut store, 0x6c0000, data_slice).unwrap();
            for (i, &va) in func_addrs.iter().enumerate() {
                memory
                    .write(
                        &mut store,
                        (table_addr + (i as u32) * 4) as usize,
                        &va.to_le_bytes(),
                    )
                    .unwrap();
            }
            // Write OffsetRect API slot address (`API_BASE + 1 * 4`) at IAT `0x6662fc`.
            let offset_rect_stub = 0x0080_0004u32;
            memory
                .write(&mut store, 0x6662fc, &offset_rect_stub.to_le_bytes())
                .unwrap();

            // Populate runtime-initialized `0x6de81c` 64x64 rotation LUT (rot=1,2,3) and lazy float constants.
            {
                let data = memory.data_mut(&mut store);
                for rot in 1u32..=3 {
                    for x in 0i32..64 {
                        for y in 0i32..64 {
                            let (rx, ry) = match rot {
                                1 => (63 - y, x),
                                2 => (63 - x, 63 - y),
                                3 => (y, 63 - x),
                                _ => (x, y),
                            };
                            let idx = ((((rot << 6) + (x as u32) - 0x40) << 6) + (y as u32)) << 1;
                            let off = (0x6de81c + idx) as usize;
                            data[off] = rx as u8;
                            data[off + 1] = ry as u8;
                        }
                    }
                }
                // Pre-initialize `0x434e9b` (`2*sqrt(2)`) and `0x454f69` (`1/(2*sqrt(2))` or real value)
                data[0x703e98] = 1;
                data[0x703e9c..0x703ea0].copy_from_slice(&(2.828427f32).to_le_bytes());
                data[0x703e88] = 1;
                data[0x703e8c..0x703e90].copy_from_slice(&(0.35355338f32).to_le_bytes());
                // Ensure PACODE dispatch table slot 6 points to `0x665290` & SSE/3DNow flags are 0.
                data[0x6d2030..0x6d2034].copy_from_slice(&0x665290u32.to_le_bytes());
                data[0x6d21bc] = 0;
                data[0x6d21d4] = 0;

                setup_mem(data);
            }

            let sp = STACK_TOP - ((stack_args.len() as u32 + 1) * 4);
            memory
                .write(&mut store, sp as usize, &FAKE_RET.to_le_bytes())
                .unwrap();
            for (i, &arg) in stack_args.iter().enumerate() {
                memory
                    .write(
                        &mut store,
                        (sp + 4 + (i as u32) * 4) as usize,
                        &arg.to_le_bytes(),
                    )
                    .unwrap();
            }

            let mut init_vals = [0i32; 16];
            init_vals[1] = ecx_init as i32; // ECX (`this`)
            init_vals[4] = sp as i32; // ESP
            init_vals[9] = 7; // fp_top
            init_vals[14] = -1; // ACTUAL_RETURN
            init_vals[15] = TEB_ADDR as i32; // TEB

            let mut imported_vec = Vec::with_capacity(16);
            for &v in &init_vals {
                imported_vec.push(
                    Global::new(
                        &mut store,
                        GlobalType::new(ValType::I32, Mutability::Var),
                        Val::I32(v),
                    )
                    .unwrap(),
                );
            }
            let imported_regs: [Global; 16] = imported_vec.try_into().unwrap();
            store.data_mut().memory = Some(memory);

            let mut linker = Linker::new(&engine);
            linker.define(&store, "env", "memory", memory).unwrap();
            linker.define(&store, "env", "table", table).unwrap();
            for (i, &name) in REGISTER_NAMES.iter().enumerate() {
                linker
                    .define(&store, "env", name, imported_regs[i])
                    .unwrap();
            }
            // Minimal `dispatch` implementing `OffsetRect` (slot 1) for plain_mod `0x4c9e4d`.
            let dispatch_fn = Func::wrap(&mut store, |mut caller: Caller<'_, D1Store>, slot: i32| {
                if slot == 1 {
                    let regs = caller.data().k_regs();
                    let mem = caller.data().k_memory();
                    let esp = regs[4].get(caller.as_context_mut()).unwrap_i32() as u32;
                    let data = mem.data_mut(caller.as_context_mut());
                    let ret = u32::from_le_bytes(data[esp as usize..esp as usize + 4].try_into().unwrap());
                    let rptr = u32::from_le_bytes(data[esp as usize + 4..esp as usize + 8].try_into().unwrap()) as usize;
                    let dx = i32::from_le_bytes(data[esp as usize + 8..esp as usize + 12].try_into().unwrap());
                    let dy = i32::from_le_bytes(data[esp as usize + 12..esp as usize + 16].try_into().unwrap());
                    let l = i32::from_le_bytes(data[rptr..rptr + 4].try_into().unwrap()).wrapping_add(dx);
                    let t = i32::from_le_bytes(data[rptr + 4..rptr + 8].try_into().unwrap()).wrapping_add(dy);
                    let r = i32::from_le_bytes(data[rptr + 8..rptr + 12].try_into().unwrap()).wrapping_add(dx);
                    let b = i32::from_le_bytes(data[rptr + 12..rptr + 16].try_into().unwrap()).wrapping_add(dy);
                    data[rptr..rptr + 4].copy_from_slice(&l.to_le_bytes());
                    data[rptr + 4..rptr + 8].copy_from_slice(&t.to_le_bytes());
                    data[rptr + 8..rptr + 12].copy_from_slice(&r.to_le_bytes());
                    data[rptr + 12..rptr + 16].copy_from_slice(&b.to_le_bytes());
                    let _ = regs[0].set(caller.as_context_mut(), Val::I32(1));
                    let _ = regs[4].set(caller.as_context_mut(), Val::I32((esp + 16) as i32));
                    let _ = regs[14].set(caller.as_context_mut(), Val::I32(ret as i32));
                }
            });
            let trace_fn = Func::wrap(&mut store, |_va: i32| {});
            let nk_fn = Func::wrap(
                &mut store,
                |mut caller: Caller<'_, D1Store>, op: i32, _a0: i32, _a1: i32, _a2: i32| -> i32 {
                    dispatch_phase_d_kernel_for_test(&mut caller, op)
                },
            );
            linker.define(&store, "env", "dispatch", dispatch_fn).unwrap();
            linker.define(&store, "env", "blockTrace", trace_fn).unwrap();
            linker.define(&store, "env", "nativeKernel", nk_fn).unwrap();

            let inst = linker.instantiate(&mut store, module).unwrap();
            // Wire `OffsetRect` API trampoline at `table[tramp_base + 1]` (`API_BASE + 4 = 0x800004`)
            // so `plain_mod` (`native_mode = false`) can invoke IAT `[0x6662fc]`.
            let offset_rect_tramp = Func::wrap(&mut store, |mut caller: Caller<'_, D1Store>| {
                let regs = caller.data().k_regs();
                let mem = caller.data().k_memory();
                let esp = regs[4].get(caller.as_context_mut()).unwrap_i32() as u32;
                let data = mem.data_mut(caller.as_context_mut());
                let ret = u32::from_le_bytes(data[esp as usize..esp as usize + 4].try_into().unwrap());
                let rptr = u32::from_le_bytes(data[esp as usize + 4..esp as usize + 8].try_into().unwrap()) as usize;
                let dx = i32::from_le_bytes(data[esp as usize + 8..esp as usize + 12].try_into().unwrap());
                let dy = i32::from_le_bytes(data[esp as usize + 12..esp as usize + 16].try_into().unwrap());
                let l = i32::from_le_bytes(data[rptr..rptr + 4].try_into().unwrap()).wrapping_add(dx);
                let t = i32::from_le_bytes(data[rptr + 4..rptr + 8].try_into().unwrap()).wrapping_add(dy);
                let r = i32::from_le_bytes(data[rptr + 8..rptr + 12].try_into().unwrap()).wrapping_add(dx);
                let b = i32::from_le_bytes(data[rptr + 12..rptr + 16].try_into().unwrap()).wrapping_add(dy);
                data[rptr..rptr + 4].copy_from_slice(&l.to_le_bytes());
                data[rptr + 4..rptr + 8].copy_from_slice(&t.to_le_bytes());
                data[rptr + 8..rptr + 12].copy_from_slice(&r.to_le_bytes());
                data[rptr + 12..rptr + 16].copy_from_slice(&b.to_le_bytes());
                let _ = regs[0].set(caller.as_context_mut(), Val::I32(1));
                let _ = regs[4].set(caller.as_context_mut(), Val::I32((esp + 16) as i32));
                let _ = regs[14].set(caller.as_context_mut(), Val::I32(ret as i32));
            });
            // First import slot (`OffsetRect` @ `0x6662fc`) maps to `table[func_addrs.len() + 1]`.
            table
                .set(
                    &mut store,
                    (func_addrs.len() as u64) + 1,
                    Ref::Func(Some(offset_rect_tramp)),
                )
                .unwrap();
            let regs = resolve_register_globals(
                store.as_context_mut(),
                &inst,
                imported_regs,
                init_vals,
            )
            .unwrap();
            store.data_mut().regs = Some(regs);

            let run_at = inst.get_typed_func::<i32, ()>(&mut store, "runAt").unwrap();
            run_at
                .call(&mut store, fn_va as i32)
                .unwrap_or_else(|e| panic!("runAt({fn_va:#x}, native={native}) trapped: {e:?}"));

            let eax = regs[0].get(&mut store).unwrap_i32() as u32;
            let esp_out = regs[4].get(&mut store).unwrap_i32() as u32;
            let fp_top = regs[9].get(&mut store).unwrap_i32() as u32;
            let actual_ret = regs[14].get(&mut store).unwrap_i32() as u32;
            let st0_addr = (TEB_ADDR + 0x400 + (fp_top & 7) * 8) as usize;
            let mut st0_bytes = [0u8; 8];
            memory.read(&store, st0_addr, &mut st0_bytes).unwrap();
            let st0 = f64::from_le_bytes(st0_bytes);
            let mut work_out = vec![0u8; WORK_LEN];
            memory.read(&store, WORK_BASE as usize, &mut work_out).unwrap();
            (eax, esp_out, actual_ret, fp_top, st0, work_out)
        };

        let put32 = |mem: &mut [u8], addr: u32, v: u32| {
            mem[addr as usize..addr as usize + 4].copy_from_slice(&v.to_le_bytes());
        };
        let put16 = |mem: &mut [u8], addr: u32, v: u16| {
            mem[addr as usize..addr as usize + 2].copy_from_slice(&v.to_le_bytes());
        };
        let putf = |mem: &mut [u8], addr: u32, v: f32| {
            mem[addr as usize..addr as usize + 4].copy_from_slice(&v.to_le_bytes());
        };

        // ---------------------------------------------------------------------
        // 1. op = 32: Spr2DecodeRow (`0x4ba5c5`) — cmd 1, 2 (incl. count=0), 3, 4 (incl. 05 ff), 5, 9 (init & cont), EOF
        // ---------------------------------------------------------------------
        let ok_before = d1_ok_count(32);
        let spr2_cases: &[(&[u8], u32, u8)] = &[
            // cmd 4 + cmd 1 (skip 3) + cmd 2 (fill 7 of 0xaa) + cmd 3 (copy 5 bytes + pad) + cmd 4 (end row)
            (&[4, 2, 0x05, 0xff, 0, 0, 1, 3, 2, 7, 0xaa, 0, 3, 5, 11, 22, 33, 44, 55, 0, 4, 0], 0, 0),
            // cmd 1 only + cmd 5 (end of sprite -> al == 0, eof = 1)
            (&[1, 4, 5, 0], 0, 0),
            // cmd 4 + cmd 9 (empty row repeat count=3 -> backs up & sets [this+0xc]=3)
            (&[4, 0, 9, 3], 0, 0),
            // cmd 9 directly without prior cmd 4 (decrements count 3 -> 2 and backs up)
            (&[9, 3], 0, 0),
            // cmd 9 continuation with rem_init=2 -> decrements to 1 and backs up
            (&[9, 3], 2, 0),
            // cmd 2 with count=0 (sets al=1 without writing dst) + cmd 4
            (&[4, 0, 2, 0, 0xbb, 0, 4, 0], 0, 0),
            // eof == 1 fast exit -> writes *out_start_ptr = dst_init and returns al=0
            (&[4, 0, 5, 0], 0, 1),
        ];
        for (idx, &(stream, rem_init, eof_init)) in spr2_cases.iter().enumerate() {
            let this_va = WORK_BASE;
            let out_ptr = WORK_BASE + 0x40;
            let dst_va = WORK_BASE + 0x100;
            let src_va = WORK_BASE + 0x400;
            let setup = |mem: &mut [u8]| {
                put32(mem, this_va + 0x08, src_va);
                put32(mem, this_va + 0x0c, rem_init);
                mem[(this_va + 0x14) as usize] = eof_init;
                mem[src_va as usize..src_va as usize + stream.len()].copy_from_slice(stream);
                mem[dst_va as usize..dst_va as usize + 64].fill(0x55);
            };
            let p = run_case(false, 0x4ba5c5, this_va, &[dst_va, out_ptr], &setup);
            let o = run_case(true, 0x4ba5c5, this_va, &[dst_va, out_ptr], &setup);
            assert_eq!(o.0 & 0xff, p.0 & 0xff, "op=32 case {idx}: AL mismatch");
            assert_eq!(o.1, p.1, "op=32 case {idx}: ESP mismatch");
            assert_eq!(o.2, p.2, "op=32 case {idx}: ACTUAL_RETURN mismatch");
            assert_eq!(o.5, p.5, "op=32 case {idx}: guest RAM mismatch");
        }
        assert_eq!(
            d1_ok_count(32),
            ok_before + spr2_cases.len() as u64,
            "op=32 did not hit native kernel for all cases"
        );

        // ---------------------------------------------------------------------
        // 2. op = 33: IsoWallFlagsRot (`0x4aef32`) — distinct per-tile grid, rotations 0..3 & count 0, 1 (both slots), 2
        // ---------------------------------------------------------------------
        let ok_before = d1_ok_count(33);
        let wall_quads: [[u8; 4]; 4] = [
            [0x7f, 0x7f, 0x7f, 0x7f], // count = 0
            [3, 0xfc, 0x7f, 0x7f],    // count = 1 (b0 active)
            [0x7f, 0x09, 0xf7, 0x04], // count = 1 (b2 active, b0 sentinel)
            [5, 0xfb, 0xf9, 2],       // count = 2
        ];
        for rot in 0u32..4 {
            let neg_rot = 0u32.wrapping_sub(rot) & 3;
            let (tx, ty) = (10u32, 15u32);
            let (rx, ry) = match neg_rot {
                1 => (63 - ty, tx),
                2 => (63 - tx, 63 - ty),
                3 => (ty, 63 - tx),
                _ => (tx, ty),
            };
            let target_flat = (ry << 6) + rx;
            for quad in wall_quads {
                let this_va = WORK_BASE;
                let out_ptr = WORK_BASE + 0x100;
                let slot_ptr = WORK_BASE + 0x200;
                let arr_va = WORK_BASE + 0x1000;
                let packed_xyz = tx | (ty << 8) | (1u32 << 16); // x=10, y=15, z=1
                let setup = |mem: &mut [u8]| {
                    put32(mem, this_va + 0x84, rot);
                    put32(mem, this_va + 0x68, slot_ptr);
                    put32(mem, slot_ptr, arr_va);
                    // Populate every tile with a unique coordinate-dependent quad so any
                    // (x, y) transpose or rotation direction mismatch fails immediately.
                    for tile in 0..4096u32 {
                        let off = (arr_va + tile * 4) as usize;
                        mem[off] = ((tile * 3 + 1) & 0x7e) as u8;
                        mem[off + 1] = ((tile * 5 + 7) & 0xff) as u8;
                        mem[off + 2] = ((tile * 7 + 11) & 0x7e) as u8;
                        mem[off + 3] = ((tile * 11 + 13) & 0xff) as u8;
                    }
                    let toff = (arr_va + target_flat * 4) as usize;
                    mem[toff..toff + 4].copy_from_slice(&quad);
                };
                let p = run_case(false, 0x4aef32, this_va, &[out_ptr, packed_xyz], &setup);
                let o = run_case(true, 0x4aef32, this_va, &[out_ptr, packed_xyz], &setup);
                assert_eq!(o.0, p.0, "op=33 rot={rot}: EAX mismatch");
                assert_eq!(o.1, p.1, "op=33 rot={rot}: ESP mismatch");
                assert_eq!(o.2, p.2, "op=33 rot={rot}: ACTUAL_RETURN mismatch");
                assert_eq!(o.5, p.5, "op=33 rot={rot}: guest RAM mismatch");
            }
        }
        assert_eq!(
            d1_ok_count(33),
            ok_before,
            "E2.1: 0x4aef32 (IsoWallFlagsRot) must execute inline Wasm with 0 FFI calls"
        );

        // ---------------------------------------------------------------------
        // 3. op = 34: IsoProjectScreenYZ (`0x4c9e4d`) — alt=0, alt>1e-6, out-of-range
        // ---------------------------------------------------------------------
        let ok_before = d1_ok_count(34);
        for (zoom, base_y, alt_val, floor) in [
            (2u32, 120i32, 0.0f32, 1i32),
            (2, 120, 4.75, 2),
            (1, 80, 2.25, 1),
            (2, -500, 1.5, 1), // triggers min_y clip branch (`0x4c9f8c`)
        ] {
            let z_obj = WORK_BASE;
            let draw_ctx = WORK_BASE + 0x100;
            let rect_owner = WORK_BASE + 0x200;
            let alt_ptr = WORK_BASE + 0x300;
            let z_tbl = WORK_BASE + 0x1000;
            let alt_tbl = WORK_BASE + 0x2000;
            let setup = |mem: &mut [u8]| {
                put32(mem, 0x6f0084, 50); // cam_y
                put32(mem, draw_ctx + 0x20, zoom);
                put32(mem, draw_ctx + 0x2c, rect_owner);
                put32(mem, rect_owner + 0x68, 10);
                put32(mem, rect_owner + 0x6c, 20);
                put32(mem, rect_owner + 0x70, 810);
                put32(mem, rect_owner + 0x74, 620);
                put32(mem, z_obj + 0x28, 600); // max_y
                for i in 0..4u32 {
                    put32(mem, z_obj + i * 4 + 0x1c, 32); // min_y = -32
                    put32(mem, z_obj + i * 4 + 0x48, alt_tbl);
                    put32(mem, z_obj + i * 4 + 0x6c, 48); // floor_y_step
                    put32(mem, z_obj + i * 4 + 0x84, 1000); // floor_z_step
                }
                for i in 0..8u32 {
                    put32(mem, z_obj + i * 4, z_tbl);
                }
                for r in 0..600u32 {
                    put32(mem, z_tbl + r * 4, 20000 + r * 17);
                }
                for a in 0..64u32 {
                    put16(mem, alt_tbl + a * 2, (a as i16 * 13 - 20) as u16);
                }
                putf(mem, alt_ptr, alt_val);
            };
            let p = run_case(
                false,
                0x4c9e4d,
                z_obj,
                &[draw_ctx, base_y as u32, alt_ptr, floor as u32],
                &setup,
            );
            let o = run_case(
                true,
                0x4c9e4d,
                z_obj,
                &[draw_ctx, base_y as u32, alt_ptr, floor as u32],
                &setup,
            );
            assert_eq!(o.1, p.1, "op=34 zoom={zoom} alt={alt_val}: ESP mismatch");
            assert_eq!(o.2, p.2, "op=34 zoom={zoom} alt={alt_val}: ACTUAL_RETURN mismatch");
            assert_eq!(o.5, p.5, "op=34 zoom={zoom} alt={alt_val}: guest RAM mismatch");
        }
        assert!(d1_ok_count(34) >= ok_before + 4, "op=34 did not hit native kernel");

        // Shared fixture builder for world altitude grid + HouseViewer (`0x4a9e60`, `0x4a9fd7`, `0x4b99c2`, `0x4b97eb`).
        let setup_world_and_viewer = |mem: &mut [u8], rot: u32, cur_zoom: u32| {
            let world = WORK_BASE + 0x400;
            let grid = WORK_BASE + 0x500;
            let row_ptrs = WORK_BASE + 0x600;
            let row_data = WORK_BASE + 0x2000;
            let viewer = WORK_BASE + 0x800;
            let vtbl = WORK_BASE + 0x980;
            put32(mem, 0x6e54d8, world);
            put32(mem, 0x6e54dc, world);
            put32(mem, 0x6f0080, 320); // cam_x
            put32(mem, 0x6f0084, 140); // cam_y
            put32(mem, 0x6f0088, cur_zoom);
            put32(mem, world + 0x14, grid);
            put32(mem, world + 0x70, 0);
            put32(mem, world + 0x74, 63);
            put32(mem, world + 0x78, 0);
            put32(mem, world + 0x7c, 63);
            put32(mem, world + 0x84, rot);
            put32(mem, grid + 0x0c, row_ptrs);
            for rx in 0..64u32 {
                let r_va = row_data + rx * 256;
                put32(mem, row_ptrs + rx * 4, r_va);
                for ry in 0..64u32 {
                    let q_va = (r_va + ry * 4) as usize;
                    mem[q_va] = ((rx * 3 + ry) & 0x1f) as u8;
                    mem[q_va + 1] = ((rx + ry * 2 + 4) & 0x1f) as u8;
                    mem[q_va + 2] = ((rx * 2 + ry * 3 + 7) & 0x1f) as u8;
                    mem[q_va + 3] = ((rx + ry + 11) & 0x1f) as u8;
                }
            }
            // Viewer object: vtable[0] = 0x4a9fd7, half_tile_w at +0x5c, floor heights at +(0x4c - zoom)*4
            put32(mem, viewer, vtbl);
            put32(mem, vtbl, 0x4a9fd7);
            put32(mem, viewer + 0x5c, 64);
            for z in 0..4u32 {
                put32(mem, viewer + (0x4c - z) * 4, 24 << z);
            }
            (world, viewer)
        };

        // ---------------------------------------------------------------------
        // 4. op = 35: IsoTileToScreen (`0x4a9e60`) — matching/higher/lower zoom, opt_alt NULL/non-NULL
        // ---------------------------------------------------------------------
        let ok_before = d1_ok_count(35);
        for (rot, cur_zoom, zoom_arg, use_opt_alt) in [
            (0u32, 2u32, 2u32, false),
            (1, 2, 1, false),
            (2, 1, 2, false),
            (3, 2, 2, true),
        ] {
            let out_ptr = WORK_BASE + 0x10;
            let alt_byte_ptr = WORK_BASE + 0x20;
            let viewer_va = WORK_BASE + 0x800;
            let setup = |mem: &mut [u8]| {
                setup_world_and_viewer(mem, rot, cur_zoom);
                mem[alt_byte_ptr as usize] = 9;
            };
            let opt_alt = if use_opt_alt { alt_byte_ptr } else { 0 };
            let args = [out_ptr, 12, 18, 2, zoom_arg, opt_alt];
            let p = run_case(false, 0x4a9e60, viewer_va, &args, &setup);
            let o = run_case(true, 0x4a9e60, viewer_va, &args, &setup);
            assert_eq!(o.0, p.0, "op=35 rot={rot}: EAX mismatch");
            assert_eq!(o.1, p.1, "op=35 rot={rot}: ESP mismatch");
            assert_eq!(o.2, p.2, "op=35 rot={rot}: ACTUAL_RETURN mismatch");
            assert_eq!(o.5, p.5, "op=35 rot={rot}: guest RAM mismatch");
        }
        assert_eq!(
            d1_ok_count(35),
            ok_before,
            "E2.1: 0x4a9e60 (IsoTileToScreen) must execute inline Wasm with 0 FFI calls"
        );

        // ---------------------------------------------------------------------
        // 5. op = 36: IsoSubtileToScreen (`0x4a9fd7`) — fx==fy, fx>fy, fx<fy across rotations
        // ---------------------------------------------------------------------
        let ok_before = d1_ok_count(36);
        for (rot, sub_x, sub_y, use_opt_alt) in [
            (0u32, 12 * 16 + 7, 15 * 16 + 7, false),  // fx == fy
            (1, 12 * 16 + 13, 15 * 16 + 4, false),     // fx > fy
            (2, 12 * 16 + 3, 15 * 16 + 11, false),     // fx < fy (idiv -16!)
            (3, 12 * 16 + 2, 15 * 16 + 14, true),      // opt_alt non-NULL
        ] {
            let out_ptr = WORK_BASE + 0x10;
            let alt_byte_ptr = WORK_BASE + 0x20;
            let viewer_va = WORK_BASE + 0x800;
            let setup = |mem: &mut [u8]| {
                setup_world_and_viewer(mem, rot, 2);
                mem[alt_byte_ptr as usize] = 6;
            };
            let opt_alt = if use_opt_alt { alt_byte_ptr } else { 0 };
            let args = [out_ptr, sub_y as u32, sub_x as u32, 1, 2, opt_alt];
            let p = run_case(false, 0x4a9fd7, viewer_va, &args, &setup);
            let o = run_case(true, 0x4a9fd7, viewer_va, &args, &setup);
            assert_eq!(o.0, p.0, "op=36 rot={rot}: EAX mismatch");
            assert_eq!(o.1, p.1, "op=36 rot={rot}: ESP mismatch");
            assert_eq!(o.2, p.2, "op=36 rot={rot}: ACTUAL_RETURN mismatch");
            assert_eq!(o.5, p.5, "op=36 rot={rot}: guest RAM mismatch");
        }
        assert!(d1_ok_count(36) >= ok_before + 4, "op=36 did not hit native kernel");

        // ---------------------------------------------------------------------
        // 6. op = 37: Aabb8CornerProject (`0x59a1ce`: `0x59a2f5 -> 0x59a3a4`)
        // ---------------------------------------------------------------------
        let ok_before = d1_ok_count(37);
        {
            let this_va = WORK_BASE;
            let arg_obj = WORK_BASE + 0x100;
            let entries_va = WORK_BASE + 0x200; // 2 entries of 0x18 bytes
            let boxes_va = WORK_BASE + 0x300;   // 2 boxes of 0x18 bytes (6 f32s)
            let ptr_arr = WORK_BASE + 0x400;    // 2 bone pointers
            let bone0 = WORK_BASE + 0x500;
            let bone1 = WORK_BASE + 0x700;
            let setup = |mem: &mut [u8]| {
                put32(mem, this_va + 0x40, entries_va);
                put32(mem, this_va + 0x44, entries_va + 48); // 2 entries (48 / 24 = 2)
                put32(mem, this_va + 0x70, boxes_va);
                put32(mem, arg_obj + 0x10, ptr_arr);
                put32(mem, ptr_arr, bone0);
                put32(mem, ptr_arr + 4, bone1);
                // Force update: [entry + 0x14] != [bone + 0x130]
                put32(mem, entries_va + 0x14, 1);
                put32(mem, entries_va + 24 + 0x14, 1);
                put32(mem, bone0 + 0x130, 2);
                put32(mem, bone1 + 0x130, 3);
                // Box 0: [-1, -2, -0.5]..[1.5, 2.5, 3.0], Box 1: [0, 1, 2]..[4, 5, 6]
                for (i, v) in [-1.0f32, -2.0, -0.5, 1.5, 2.5, 3.0].iter().enumerate() {
                    putf(mem, boxes_va + (i as u32) * 4, *v);
                }
                for (i, v) in [0.0f32, 1.0, 2.0, 4.0, 5.0, 6.0].iter().enumerate() {
                    putf(mem, boxes_va + 24 + (i as u32) * 4, *v);
                }
                // Bone0 translation @ +0x4c (3 f32), 3x3 matrix @ +0xc4 (9 f32)
                for (i, v) in [10.0f32, -5.0, 2.25].iter().enumerate() {
                    putf(mem, bone0 + 0x4c + (i as u32) * 4, *v);
                }
                for (i, v) in [0.8f32, 0.6, 0.0, -0.6, 0.8, 0.0, 0.0, 0.0, 1.0]
                    .iter()
                    .enumerate()
                {
                    putf(mem, bone0 + 0xc4 + (i as u32) * 4, *v);
                }
                for (i, v) in [-3.0f32, 7.5, -1.0].iter().enumerate() {
                    putf(mem, bone1 + 0x4c + (i as u32) * 4, *v);
                }
                for (i, v) in [1.0f32, 0.0, 0.0, 0.0, 0.5, 0.866, 0.0, -0.866, 0.5]
                    .iter()
                    .enumerate()
                {
                    putf(mem, bone1 + 0xc4 + (i as u32) * 4, *v);
                }
            };
            let p = run_case(false, 0x59a1ce, this_va, &[arg_obj, 0], &setup);
            let o = run_case(true, 0x59a1ce, this_va, &[arg_obj, 0], &setup);
            assert_eq!(o.0 & 0xff, p.0 & 0xff, "op=37: AL mismatch");
            assert_eq!(o.1, p.1, "op=37: ESP mismatch");
            assert_eq!(o.2, p.2, "op=37: ACTUAL_RETURN mismatch");
            assert_eq!(o.5, p.5, "op=37: guest RAM (output AABB @ this+0x94) mismatch");
        }
        assert!(d1_ok_count(37) >= ok_before + 2, "op=37 did not hit native kernel");

        // ---------------------------------------------------------------------
        // 7 & 8. op = 38 (`0x4b99c2`) & op = 39 (`0x4b97eb`) — flag(3,1)=0 & 1, opt_alt=-1 & >=0,
        //        all 3 `0x478f70` subtile branches (`fx < fy`, `fx == fy`, `fx > fy`), and `floor == 0`
        // ---------------------------------------------------------------------
        let ok38_before = d1_ok_count(38);
        let ok39_before = d1_ok_count(39);
        let proj_cases = [
            // (flag31, rot, opt_alt, sub_x, sub_y, floor, min_y_neg, max_y)
            (0u32, 0u32, -1i32, 12 * 16 + 5, 15 * 16 + 9, 1u32, 64i32, 1200i32),   // fx < fy
            (0, 1, -1, 12 * 16 + 7, 15 * 16 + 7, 0, 64, 1200),                     // fx == fy & floor 0 -> 1
            (0, 2, -1, 12 * 16 + 13, 15 * 16 + 4, 2, 64, 1200),                    // fx > fy
            (0, 3, 12, 12 * 16 + 5, 15 * 16 + 9, 1, 64, 1200),                     // explicit opt_alt != -1 (alt > eps)
            (0, 0, 0, 12 * 16 + 5, 15 * 16 + 9, 1, 64, 1200),                      // explicit opt_alt = 0 (abs(scaled_z) <= eps)
            (0, 2, 25, 12 * 16 + 11, 15 * 16 + 3, 2, 64, 1200),                    // explicit opt_alt = 25 on floor 2
            (0, 0, -1, 12 * 16 + 5, 15 * 16 + 9, 1, -2000, 3000),                  // esi < min_y out-of-range -> (min_y, 0)
            (0, 1, 10, 12 * 16 + 5, 15 * 16 + 9, 1, 64, 10),                       // esi >= max_y out-of-range -> (min_y, 0)
            (1, 1, -1, 12 * 16 + 5, 15 * 16 + 9, 1, 64, 1200),                     // flag(3,1) set -> relative delta branch
        ];
        for (flag31, rot, opt_alt, sx, sy, floor, min_y_neg, max_y) in proj_cases {
            let pos_obj = WORK_BASE;
            let coord_ptr = WORK_BASE + 0x40;
            let draw_ctx = WORK_BASE + 0x100;
            let z_obj = WORK_BASE + 0x200;
            let rect_owner = WORK_BASE + 0x300;
            let z_tbl = WORK_BASE + 0xa00;
            let alt_tbl = WORK_BASE + 0x1800;
            let setup = |mem: &mut [u8]| {
                let (_, viewer) = setup_world_and_viewer(mem, rot, 2);
                put32(mem, coord_ptr, sy as u32); // y
                put32(mem, coord_ptr + 4, sx as u32); // x
                putf(mem, pos_obj, sx as f32);
                putf(mem, pos_obj + 4, sy as f32);
                putf(mem, pos_obj + 8, 3.5);
                put32(mem, pos_obj + 0x0c, floor);
                put32(mem, pos_obj + 0x10, 200);
                put32(mem, pos_obj + 0x14, 150);

                put32(mem, draw_ctx + 0x18, viewer);
                put32(mem, draw_ctx + 0x20, 2); // zoom
                put32(mem, draw_ctx + 0x2c, rect_owner);
                put32(mem, draw_ctx + 0x44, z_obj);
                put32(mem, draw_ctx + 0x50, 10 * 16);
                put32(mem, draw_ctx + 0x54, 8 * 16);
                put32(mem, draw_ctx + 0x64, flag31);
                put32(mem, rect_owner + 0x68, 0);
                put32(mem, rect_owner + 0x6c, 0);
                put32(mem, rect_owner + 0x70, 800);
                put32(mem, rect_owner + 0x74, 600);
                put32(mem, z_obj + 0x28, max_y as u32);
                for i in 0..4u32 {
                    put32(mem, z_obj + i * 4 + 0x1c, min_y_neg as u32);
                    put32(mem, z_obj + i * 4 + 0x48, alt_tbl);
                    put32(mem, z_obj + i * 4 + 0x6c, 48);
                    put32(mem, z_obj + i * 4 + 0x84, 1000);
                }
                for i in 0..8u32 {
                    put32(mem, z_obj + i * 4, z_tbl);
                }
                for r in 0..800u32 {
                    put32(mem, z_tbl + r * 4, 10000 + r * 7);
                }
                for a in 0..64u32 {
                    put16(mem, alt_tbl + a * 2, (a as i16 * 11) as u16);
                }
            };
            // Test op=38 (`0x4b99c2`) directly
            let p38 = run_case(false, 0x4b99c2, pos_obj, &[draw_ctx], &setup);
            let o38 = run_case(true, 0x4b99c2, pos_obj, &[draw_ctx], &setup);
            assert_eq!(o38.1, p38.1, "op=38 flag31={flag31}: ESP mismatch");
            assert_eq!(o38.2, p38.2, "op=38 flag31={flag31}: ACTUAL_RETURN mismatch");
            assert_eq!(o38.5, p38.5, "op=38 flag31={flag31}: guest RAM mismatch");

            // Test op=39 (`0x4b97eb`) directly
            let p39 = run_case(
                false,
                0x4b97eb,
                pos_obj,
                &[coord_ptr, floor, draw_ctx, opt_alt as u32],
                &setup,
            );
            let o39 = run_case(
                true,
                0x4b97eb,
                pos_obj,
                &[coord_ptr, floor, draw_ctx, opt_alt as u32],
                &setup,
            );
            assert_eq!(o39.1, p39.1, "op=39 flag31={flag31} alt={opt_alt}: ESP mismatch");
            assert_eq!(o39.2, p39.2, "op=39 flag31={flag31} alt={opt_alt}: ACTUAL_RETURN mismatch");
            assert_eq!(o39.5, p39.5, "op=39 flag31={flag31} alt={opt_alt}: guest RAM mismatch");
        }
        assert_eq!(
            d1_ok_count(38),
            ok38_before + proj_cases.len() as u64,
            "op=38 did not hit native kernel for all cases"
        );
        assert_eq!(
            d1_ok_count(39),
            ok39_before,
            "E2.1: 0x4b97eb (IsoPosSetupAndProject) must execute inline Wasm with 0 FFI calls"
        );

        // ---------------------------------------------------------------------
        // 9. op = 40: IsoFloorLightLookup (`0x46755a`) — unique per-tile grid across all 4 rotations
        //    + rare `0xfffb` fallback path verification
        // ---------------------------------------------------------------------
        let ok_before = d1_ok_count(40);
        for (rot, tile_type) in [
            (0u32, 0x0001u16),
            (1, 0x0001),
            (2, 0x0001),
            (3, 0x0001),
            (0, 0xfffb), // rare sloped/stair tile -> must fall back cleanly to x86 translation
        ] {
            let this_va = WORK_BASE;
            let coord_ptr = WORK_BASE + 0x100;
            let world = WORK_BASE + 0x200;
            let lot_root = WORK_BASE + 0x300;
            let t_grid = WORK_BASE + 0x400;
            let l_grid = WORK_BASE + 0x440;
            let t_rows = WORK_BASE + 0x500;
            let l_rows = WORK_BASE + 0x700;
            let t_data = WORK_BASE + 0x2000;
            let l_data = WORK_BASE + 0x6000;
            let setup = |mem: &mut [u8]| {
                put32(mem, 0x6e54d8, world);
                put32(mem, 0x6e54dc, lot_root);
                put32(mem, world + 0x84, rot);
                put32(mem, coord_ptr, 11 * 16 + 3); // y (tile 11)
                put32(mem, coord_ptr + 4, 9 * 16 + 7); // x (tile 9, intentionally != y!)
                put32(mem, lot_root + 0x28 + 4, t_grid); // floor z = 1
                put32(mem, this_va + 0x40 + 4, l_grid); // floor z = 1
                put32(mem, t_grid + 0x0c, t_rows);
                put32(mem, l_grid + 0x0c, l_rows);
                for rx in 0..64u32 {
                    let tr = t_data + rx * 128;
                    let lr = l_data + rx * 64;
                    put32(mem, t_rows + rx * 4, tr);
                    put32(mem, l_rows + rx * 4, lr);
                    for ry in 0..64u32 {
                        put16(mem, tr + ry * 2, tile_type);
                        // Unique per-(rx, ry) light value so any indexing/rotation bug fails immediately.
                        mem[(lr + ry) as usize] = ((rx * 7 + ry * 13 + rot * 31) & 0xff) as u8;
                    }
                }
            };
            let p = run_case(false, 0x46755a, this_va, &[coord_ptr, 1], &setup);
            let o = run_case(true, 0x46755a, this_va, &[coord_ptr, 1], &setup);
            assert_eq!(o.1, p.1, "op=40 rot={rot} tt={tile_type:#x}: ESP mismatch");
            assert_eq!(o.2, p.2, "op=40 rot={rot} tt={tile_type:#x}: ACTUAL_RETURN mismatch");
            assert_eq!(o.3, p.3, "op=40 rot={rot} tt={tile_type:#x}: FP_TOP mismatch");
            assert_eq!(
                o.4.to_bits(),
                p.4.to_bits(),
                "op=40 rot={rot} tt={tile_type:#x}: x87 st(0) bits mismatch (plain={}, opt={})",
                p.4,
                o.4
            );
        }
        assert_eq!(
            d1_ok_count(40),
            ok_before,
            "E2.1: 0x46755a (IsoFloorLightLookup) must execute inline Wasm with 0 FFI calls"
        );
    }

    /// E2.1 differential test against real `Sims.exe` verifying:
    /// 1. `0x4ad6cc` Loop 1 `rect.top` cull (`0x4ad76a -> 0x4ad798`) with `HOST_FLAGS_ADDR+4` toggle
    /// 2. `0x4adabb` empty-tile fast-skip (`0x4adba1 -> 0x4aedfc`) across Floor 1 empty/occupied/pool/overlay
    ///    and Floor 2 empty/floor_id/build-grid cases
    /// 3. `0x4b12d3` (`0x4b14c7`) 0-FFI inline `pan_lod_active` skip (`HOST_FLAGS_ADDR+0` & `+8`)
    #[test]
    fn e2_1_iso_cull_empty_tile_skip_and_shadow_lod_inline_wasm() {
        use crate::linker::{
            resolve_register_globals, HOST_FLAGS_ADDR, HOST_FLAG_ISO_CULL_DISABLED_OFFSET,
            HOST_FLAG_LOD_SHADOW_SKIP_COUNT_OFFSET, HOST_FLAG_PAN_LOD_OFFSET, REGISTER_NAMES,
            TRAMPOLINE_CAPACITY,
        };
        use std::path::Path;
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::sync::Arc;
        use wasmtime::{
            AsContextMut, Caller, Engine, Func, Global, GlobalType, Linker, Memory, MemoryType,
            Module, Mutability, Ref, RefType, Store, Table, TableType, Val, ValType,
        };

        let exe_path = ["/gamedata/Sims.exe", "/mnt/d/Game/The Sims/Sims.exe"]
            .into_iter()
            .map(Path::new)
            .find(|p| p.is_file());
        let Some(exe_path) = exe_path else {
            eprintln!("[skip] Sims.exe not mounted; skipping real-binary E2.1 differential test");
            return;
        };
        let exe = std::fs::read(exe_path).expect("read Sims.exe");
        assert!(exe.len() >= 0x2e0000, "unexpected Sims.exe size");
        let text_slice = &exe[0x1000..0x265000];
        let rdata_slice = &exe[0x266000..0x2c0000];
        let data_slice = &exe[0x2c0000..0x2df000];

        // Compile `0x4ad6cc` (Loop 1 top-cull), `0x4adabb` (empty-tile fast-skip), `0x4b12d3` (shadow LOD),
        // and virtual target `0x4a9fd7` (`HouseViewer::SubtileToScreen` called via vtable from `0x4b99c2`).
        let roots: &[u32] = &[0x4ad6cc, 0x4adabb, 0x4b12d3, 0x4a9fd7];
        let imports: &[(&str, &str, u32)] = &[("user32.dll", "OffsetRect", 0x6662fc)];

        let (plain_wasm, pf, pt, ptr, _) = sims_compiler::compile_test_module_with_mode(
            &[(0x401000, text_slice)],
            0x4adabb,
            roots,
            imports,
            None,
            false,
        )
        .expect("compile E2.1 plain module");
        let (opt_wasm, of, ot, otr, _) = sims_compiler::compile_test_module_with_mode(
            &[(0x401000, text_slice)],
            0x4adabb,
            roots,
            imports,
            None,
            true,
        )
        .expect("compile E2.1 native_mode module");
        assert_eq!(pf, of);

        let engine = Engine::default();
        let plain_mod = Module::new(&engine, &plain_wasm).expect("plain Module::new");
        let opt_mod = Module::new(&engine, &opt_wasm).expect("opt Module::new");

        const TEB_ADDR: u32 = 0x0002_0000;
        const STACK_TOP: u32 = 0x0004_0000;
        const WORK_BASE: u32 = 0x0008_0000;
        const FAKE_RET: u32 = 0x1122_3344;

        let put32 = |mem: &mut [u8], addr: u32, v: u32| {
            mem[addr as usize..addr as usize + 4].copy_from_slice(&v.to_le_bytes());
        };
        let put16 = |mem: &mut [u8], addr: u32, v: u16| {
            mem[addr as usize..addr as usize + 2].copy_from_slice(&v.to_le_bytes());
        };

        // Helper: run a function and return `(eax, esp, actual_ret, nk_op21_calls, skip_cnt_flag, draw_ctx_24)`.
        let run_e2 = |native: bool,
                      fn_va: u32,
                      ecx_init: u32,
                      stack_args: &[u32],
                      draw_ctx_probe_addr: u32,
                      setup_mem: &dyn Fn(&mut [u8])|
         -> (u32, u32, u32, u64, u32, u32) {
            let (module, func_addrs, table_addr, tramp_base) = if native {
                (&opt_mod, &of, ot, otr)
            } else {
                (&plain_mod, &pf, pt, ptr)
            };
            let op21_calls = Arc::new(AtomicU64::new(0));
            let op21_calls_cb = Arc::clone(&op21_calls);

            struct E2Store {
                memory: Option<Memory>,
                regs: Option<[Global; 16]>,
            }
            let mut store = Store::new(
                &engine,
                E2Store {
                    memory: None,
                    regs: None,
                },
            );
            // 256 pages = 16 MiB (covers HOST_FLAGS_ADDR = 0x00a2_4000).
            let memory =
                Memory::new(&mut store, MemoryType::new(256, Some(65536)).unwrap()).unwrap();
            let table = Table::new(
                &mut store,
                TableType::new(RefType::FUNCREF, tramp_base + TRAMPOLINE_CAPACITY, None).unwrap(),
                Ref::Func(None),
            )
            .unwrap();

            memory.write(&mut store, 0x666000, rdata_slice).unwrap();
            memory.write(&mut store, 0x6c0000, data_slice).unwrap();
            for (i, &va) in func_addrs.iter().enumerate() {
                memory
                    .write(
                        &mut store,
                        (table_addr + (i as u32) * 4) as usize,
                        &va.to_le_bytes(),
                    )
                    .unwrap();
            }
            // Wire OffsetRect IAT slot (`0x6662fc`).
            memory
                .write(&mut store, 0x6662fc, &0x0080_0004u32.to_le_bytes())
                .unwrap();

            {
                let data = memory.data_mut(&mut store);
                // Init 0x6de81c rotation LUT + lazy float constants.
                for rot in 1u32..=3 {
                    for x in 0i32..64 {
                        for y in 0i32..64 {
                            let (rx, ry) = match rot {
                                1 => (63 - y, x),
                                2 => (63 - x, 63 - y),
                                3 => (y, 63 - x),
                                _ => (x, y),
                            };
                            let idx = ((((rot << 6) + (x as u32) - 0x40) << 6) + (y as u32)) << 1;
                            let off = (0x6de81c + idx) as usize;
                            data[off] = rx as u8;
                            data[off + 1] = ry as u8;
                        }
                    }
                }
                data[0x703e98] = 1;
                data[0x703e9c..0x703ea0].copy_from_slice(&(2.828427f32).to_le_bytes());
                data[0x703e88] = 1;
                data[0x703e8c..0x703e90].copy_from_slice(&(0.35355338f32).to_le_bytes());
                data[TEB_ADDR as usize..TEB_ADDR as usize + 4]
                    .copy_from_slice(&0xffff_ffffu32.to_le_bytes());
                setup_mem(data);
            }

            let esp_init = STACK_TOP - ((stack_args.len() as u32 + 1) * 4);
            memory
                .write(&mut store, esp_init as usize, &FAKE_RET.to_le_bytes())
                .unwrap();
            for (i, &arg) in stack_args.iter().enumerate() {
                memory
                    .write(
                        &mut store,
                        (esp_init + ((i as u32 + 1) * 4)) as usize,
                        &arg.to_le_bytes(),
                    )
                    .unwrap();
            }

            let mut init_vals = [0i32; 16];
            init_vals[1] = ecx_init as i32;
            init_vals[4] = esp_init as i32;
            init_vals[13] = 0; // RESUME_NEXT = 0 (start at function entry block 0)
            init_vals[14] = -1; // ACTUAL_RETURN
            init_vals[15] = TEB_ADDR as i32;

            let mut imported_vec = Vec::with_capacity(16);
            for &v in &init_vals {
                imported_vec.push(
                    Global::new(
                        &mut store,
                        GlobalType::new(ValType::I32, Mutability::Var),
                        Val::I32(v),
                    )
                    .unwrap(),
                );
            }
            let imported_regs: [Global; 16] = imported_vec.try_into().unwrap();
            store.data_mut().memory = Some(memory);

            let mut linker = Linker::new(&engine);
            linker.define(&store, "env", "memory", memory).unwrap();
            linker.define(&store, "env", "table", table).unwrap();
            for (i, &name) in REGISTER_NAMES.iter().enumerate() {
                linker
                    .define(&store, "env", name, imported_regs[i])
                    .unwrap();
            }
            let dispatch_fn = Func::wrap(&mut store, |_caller: Caller<'_, E2Store>, _slot: i32| {});
            let trace_fn = Func::wrap(&mut store, |_va: i32| {});
            let nk_fn = Func::wrap(
                &mut store,
                move |mut caller: Caller<'_, E2Store>, op: i32, _a0: i32, _a1: i32, _a2: i32| -> i32 {
                    if op == 21 {
                        op21_calls_cb.fetch_add(1, Ordering::Relaxed);
                        // Minimal `op=21` stub: mirror EAX=[ebp-0x1c] and succeed.
                        let regs = caller.data().regs.unwrap();
                        let ebp = regs[5].get(caller.as_context_mut()).unwrap_i32() as u32;
                        let mem = caller.data().memory.unwrap();
                        let mut b = [0u8; 4];
                        mem.read(&caller, (ebp - 0x1c) as usize, &mut b).unwrap();
                        let _ = regs[0].set(caller.as_context_mut(), Val::I32(i32::from_le_bytes(b)));
                        return 1;
                    }
                    0
                },
            );
            linker.define(&store, "env", "dispatch", dispatch_fn).unwrap();
            linker.define(&store, "env", "blockTrace", trace_fn).unwrap();
            linker.define(&store, "env", "nativeKernel", nk_fn).unwrap();

            let inst = linker.instantiate(&mut store, module).unwrap();
            let offset_rect_tramp = Func::wrap(&mut store, |mut caller: Caller<'_, E2Store>| {
                let regs = caller.data().regs.unwrap();
                let mem = caller.data().memory.unwrap();
                let esp = regs[4].get(caller.as_context_mut()).unwrap_i32() as u32;
                let data = mem.data_mut(caller.as_context_mut());
                let ret = u32::from_le_bytes(data[esp as usize..esp as usize + 4].try_into().unwrap());
                let rptr = u32::from_le_bytes(data[esp as usize + 4..esp as usize + 8].try_into().unwrap()) as usize;
                let dx = i32::from_le_bytes(data[esp as usize + 8..esp as usize + 12].try_into().unwrap());
                let dy = i32::from_le_bytes(data[esp as usize + 12..esp as usize + 16].try_into().unwrap());
                let l = i32::from_le_bytes(data[rptr..rptr + 4].try_into().unwrap()).wrapping_add(dx);
                let t = i32::from_le_bytes(data[rptr + 4..rptr + 8].try_into().unwrap()).wrapping_add(dy);
                let r = i32::from_le_bytes(data[rptr + 8..rptr + 12].try_into().unwrap()).wrapping_add(dx);
                let b = i32::from_le_bytes(data[rptr + 12..rptr + 16].try_into().unwrap()).wrapping_add(dy);
                data[rptr..rptr + 4].copy_from_slice(&l.to_le_bytes());
                data[rptr + 4..rptr + 8].copy_from_slice(&t.to_le_bytes());
                data[rptr + 8..rptr + 12].copy_from_slice(&r.to_le_bytes());
                data[rptr + 12..rptr + 16].copy_from_slice(&b.to_le_bytes());
                let _ = regs[0].set(caller.as_context_mut(), Val::I32(1));
                let _ = regs[4].set(caller.as_context_mut(), Val::I32((esp + 16) as i32));
                let _ = regs[14].set(caller.as_context_mut(), Val::I32(ret as i32));
            });
            table
                .set(
                    &mut store,
                    (func_addrs.len() as u64) + 1,
                    Ref::Func(Some(offset_rect_tramp)),
                )
                .unwrap();
            let regs = resolve_register_globals(
                store.as_context_mut(),
                &inst,
                imported_regs,
                init_vals,
            )
            .unwrap();
            store.data_mut().regs = Some(regs);

            let run_at = inst.get_typed_func::<i32, ()>(&mut store, "runAt").unwrap();
            run_at
                .call(&mut store, fn_va as i32)
                .unwrap_or_else(|e| panic!("E2.1 runAt({fn_va:#x}, native={native}) trapped: {e:?}"));

            let eax = regs[0].get(&mut store).unwrap_i32() as u32;
            let esp_out = regs[4].get(&mut store).unwrap_i32() as u32;
            let actual_ret = regs[14].get(&mut store).unwrap_i32() as u32;
            let mut b = [0u8; 4];
            memory
                .read(
                    &store,
                    (HOST_FLAGS_ADDR + HOST_FLAG_LOD_SHADOW_SKIP_COUNT_OFFSET) as usize,
                    &mut b,
                )
                .unwrap();
            let skip_cnt = u32::from_le_bytes(b);
            let mut p = [0u8; 4];
            if draw_ctx_probe_addr != 0 {
                memory.read(&store, draw_ctx_probe_addr as usize, &mut p).unwrap();
            }
            (
                eax,
                esp_out,
                actual_ret,
                op21_calls.load(Ordering::Relaxed),
                skip_cnt,
                u32::from_le_bytes(p),
            )
        };

        // Shared fixture builder for a minimal 8x8 Lot used by `0x4adabb` & `0x4ad6cc`.
        const SENTINEL: u32 = 0xdead_beef;
        let setup_lot_fixture = |mem: &mut [u8],
                                 iso_cull_disabled: u32,
                                 floor_arg: u32,
                                 obj_id: u16,
                                 pool_byte: u8,
                                 overlay_flag: u32,
                                 floor_id: u16,
                                 draw_floors_flag: u8,
                                 build_grid_flag: u16,
                                 ui_mode: u32,
                                 cur_viewer_floor: u32,
                                 grid_byte: u8| {
            let viewer = WORK_BASE;
            let vtbl = WORK_BASE + 0x200;
            let world = WORK_BASE + 0x300;
            let ui_root = WORK_BASE + 0x400;
            let mode_obj = WORK_BASE + 0x500;
            let light_root = WORK_BASE + 0x600;
            let light_sub = WORK_BASE + 0x700;
            let draw_ctx = WORK_BASE + 0x800;
            let z_obj = WORK_BASE + 0x900;
            let rect_owner = WORK_BASE + 0xa00;
            let z_tbl = WORK_BASE + 0x1000;
            let alt_tbl = WORK_BASE + 0x2000;
            let max_alt_tbl = WORK_BASE + 0x2200;

            // 2D grids (8x8)
            let alt_grid = WORK_BASE + 0x2400;
            let alt_rows = WORK_BASE + 0x2440;
            let alt_data = WORK_BASE + 0x2500;

            let obj_grid = WORK_BASE + 0x3000;
            let obj_rows = WORK_BASE + 0x3040;
            let obj_data = WORK_BASE + 0x3100;

            let floor_grid = WORK_BASE + 0x3400;
            let floor_rows = WORK_BASE + 0x3440;
            let floor_data = WORK_BASE + 0x3500;

            let tile_grid = WORK_BASE + 0x3800;
            let tile_rows = WORK_BASE + 0x3840;
            let tile_data = WORK_BASE + 0x3900;

            let bgrid_grid = WORK_BASE + 0x3c00;
            let bgrid_rows = WORK_BASE + 0x3c40;
            let bgrid_data = WORK_BASE + 0x3d00;

            let wall_flag_grid = WORK_BASE + 0x4000;
            let wall_flag_rows = WORK_BASE + 0x4040;
            let wall_flag_data = WORK_BASE + 0x4100;

            let pool_obj = WORK_BASE + 0x4800;
            let pool_rows = WORK_BASE + 0x4840;
            let pool_data = WORK_BASE + 0x4900;

            let light_grid = WORK_BASE + 0x4c00;
            let light_rows = WORK_BASE + 0x4c40;
            let light_data = WORK_BASE + 0x4d00;

            let wall_vec_slot = WORK_BASE + 0x5000;
            let wall_vec_arr = WORK_BASE + 0x6000;

            let obj_mgr = WORK_BASE + 0x5200;
            let floor_mgr = WORK_BASE + 0x5400;
            let floor_tree_nil = WORK_BASE + 0x5500;
            let vec_buf = WORK_BASE + 0x5600;

            // Host flags
            put32(mem, HOST_FLAGS_ADDR + HOST_FLAG_PAN_LOD_OFFSET, 0);
            put32(mem, HOST_FLAGS_ADDR + HOST_FLAG_ISO_CULL_DISABLED_OFFSET, iso_cull_disabled);
            put32(mem, HOST_FLAGS_ADDR + HOST_FLAG_LOD_SHADOW_SKIP_COUNT_OFFSET, 0);

            // Empty red-black tree for `0x6efc64` (`0x4a156c` -> returns 0 cleanly) and scratch
            // vector at `0x6fe868` (`0x4b406a` pushes 16-byte item cleanly without realloc).
            put32(mem, 0x6efc64, floor_mgr);
            put32(mem, floor_mgr, floor_tree_nil);
            put32(mem, floor_tree_nil, floor_tree_nil); // left
            put32(mem, floor_tree_nil + 4, floor_tree_nil); // parent (root = nil)
            put32(mem, floor_tree_nil + 8, floor_tree_nil); // right
            mem[(floor_tree_nil + 0x0c) as usize] = 1; // black/nil sentinel
            put32(mem, 0x6fe868, vec_buf);
            put32(mem, 0x6fe868 + 4, vec_buf);
            put32(mem, 0x6fe868 + 8, vec_buf + 0x100);

            // Globals
            put32(mem, 0x6f2a08, ui_root);
            put32(mem, ui_root + 0xb0, mode_obj);
            put32(mem, mode_obj + 0x08, ui_mode); // 0 = Build Mode ([ebp-0xdc]=1), 2 = Live Mode ([ebp-0xdc]=0)
            put32(mem, 0x6e54d8, world);
            put32(mem, 0x6e54dc, world);
            put32(mem, 0x6f0080, 200); // cam_x
            put32(mem, 0x6f0084, 0); // cam_y
            put32(mem, 0x6f0088, 2); // zoom = 2
            put32(mem, 0x6f0668, overlay_flag);
            put16(mem, 0x6c7238, build_grid_flag);
            mem[0x6c723b] = draw_floors_flag;
            mem[0x6c723e] = 0; // disable object draw loop so non-zero obj_id only tests fallthrough
            mem[0x6c7240] = 1; // enable 0x4adabb pass inside 0x4ad6cc
            mem[0x6f0138] = 0; // disable shadow lookup in 0x4adabb

            // Viewer (`this`)
            put32(mem, viewer, vtbl);
            put32(mem, vtbl, 0x4a9fd7);
            put32(mem, viewer + 0x18, cur_viewer_floor);
            put32(mem, viewer + 0x1c, light_root);
            mem[(viewer + 0x50) as usize] = 0; // skip 0x4adb76 visibility bit check
            put32(mem, viewer + 0x58, 64); // step_x
            put32(mem, viewer + 0x5c, 32); // half_w
            put32(mem, viewer + 0x60, 32); // max_tile_h (used in 0x4ad6cc top cull)
            for z in 0..4u32 {
                put32(mem, viewer + (0x4c - z) * 4, 24 << z);
            }
            put32(mem, viewer + 0x1ec, max_alt_tbl);
            put32(mem, light_root + 0x14, obj_mgr);
            put32(mem, light_root + 0x24, light_sub);
            put32(mem, light_sub + 0x40 + floor_arg * 4, light_grid);

            // World / Lot (`0x6e54d8` == `0x6e54dc`)
            put32(mem, world + 0x10, 4); // lot width = 4 (small for fast 0x4ad6cc loop)
            put32(mem, world + 0x14, alt_grid);
            put32(mem, world + 0x20 + floor_arg * 4, floor_grid);
            put32(mem, world + 0x28 + floor_arg * 4, tile_grid);
            put32(mem, world + 0x30 + floor_arg * 4, bgrid_grid);
            put32(mem, world + 0x38 + floor_arg * 4, obj_grid);
            put32(mem, world + 0x40 + floor_arg * 4, wall_flag_grid);
            put32(mem, world + 0x60, pool_obj);
            put32(mem, world + 0x68 + (floor_arg - 1) * 4, wall_vec_slot);
            put32(mem, world + 0x70, 0);
            put32(mem, world + 0x74, 3);
            put32(mem, world + 0x78, 0);
            put32(mem, world + 0x7c, 3);
            put32(mem, world + 0x84, 0); // rot = 0
            put32(mem, wall_vec_slot, wall_vec_arr);
            for t in 0..(4096 * 4) {
                mem[(wall_vec_arr + t) as usize] = 0x7f;
            }

            // Populate 8x8 grids
            put32(mem, alt_grid + 0x0c, alt_rows);
            put32(mem, obj_grid + 0x0c, obj_rows);
            put32(mem, floor_grid + 0x0c, floor_rows);
            put32(mem, tile_grid + 0x0c, tile_rows);
            put32(mem, bgrid_grid + 0x0c, bgrid_rows);
            put32(mem, wall_flag_grid + 0x0c, wall_flag_rows);
            put32(mem, pool_obj + 0x10, pool_rows);
            put32(mem, light_grid + 0x0c, light_rows);
            for rx in 0..8u32 {
                put32(mem, alt_rows + rx * 4, alt_data + rx * 32);
                put32(mem, obj_rows + rx * 4, obj_data + rx * 16);
                put32(mem, floor_rows + rx * 4, floor_data + rx * 16);
                put32(mem, tile_rows + rx * 4, tile_data + rx * 16);
                put32(mem, bgrid_rows + rx * 4, bgrid_data + rx * 8);
                put32(mem, wall_flag_rows + rx * 4, wall_flag_data + rx * 8 * 14);
                put32(mem, pool_rows + rx * 4, pool_data + rx * 8);
                put32(mem, light_rows + rx * 4, light_data + rx * 8);
                for ry in 0..8u32 {
                    put16(mem, obj_data + rx * 16 + ry * 2, obj_id);
                    put16(mem, floor_data + rx * 16 + ry * 2, floor_id);
                    put16(mem, tile_data + rx * 16 + ry * 2, 1);
                    mem[(bgrid_data + rx * 8 + ry) as usize] = grid_byte;
                    mem[(pool_data + rx * 8 + ry) as usize] = pool_byte;
                    mem[(light_data + rx * 8 + ry) as usize] = 128;
                }
            }

            // DrawContext (`draw_ctx`) with sentinel at `+0x24` (`screen_y`)
            put32(mem, draw_ctx + 0x18, viewer);
            put32(mem, draw_ctx + 0x20, 2);
            put32(mem, draw_ctx + 0x24, SENTINEL);
            put32(mem, draw_ctx + 0x28, SENTINEL);
            put32(mem, draw_ctx + 0x2c, rect_owner);
            put32(mem, draw_ctx + 0x44, z_obj);
            put32(mem, draw_ctx + 0x64, 0);
            put32(mem, rect_owner + 0x70, 800);
            put32(mem, rect_owner + 0x74, 600);
            put32(mem, z_obj + 0x28, 1200);
            for i in 0..4u32 {
                put32(mem, z_obj + i * 4 + 0x1c, 64);
                put32(mem, z_obj + i * 4 + 0x48, alt_tbl);
                put32(mem, z_obj + i * 4 + 0x6c, 48);
                put32(mem, z_obj + i * 4 + 0x84, 1000);
            }
            for i in 0..8u32 {
                put32(mem, z_obj + i * 4, z_tbl);
            }
            for r in 0..800u32 {
                put32(mem, z_tbl + r * 4, 10000 + r * 7);
            }

            (viewer, draw_ctx)
        };

        // ---------------------------------------------------------------------
        // Test 1: `0x4adabb` empty-tile skip (`0x4adba1 -> 0x4aedfc`)
        // ---------------------------------------------------------------------
        let coord_arg = WORK_BASE + 0x100;
        let dir_arg = WORK_BASE + 0x108;
        let rect_arg = WORK_BASE + 0x110;
        let viewer_va = WORK_BASE;
        let draw_ctx_va = WORK_BASE + 0x800;

        // 1a. Floor 1 empty tile (`obj=0, pool=0xff, overlay=0`): MUST SKIP (sentinel preserved).
        let setup_f1_empty = |mem: &mut [u8], cull_disabled: u32| {
            setup_lot_fixture(mem, cull_disabled, 1, 0, 0xff, 0, 0, 1, 0, 2, 1, 0);
            mem[coord_arg as usize] = 2;
            mem[coord_arg as usize + 1] = 2;
            mem[coord_arg as usize + 2] = 1;
            mem[dir_arg as usize] = 1;
            mem[dir_arg as usize + 1] = 0xff;
            put16(mem, rect_arg, 0);
            put16(mem, rect_arg + 2, 0);
            put16(mem, rect_arg + 4, 600);
            put16(mem, rect_arg + 6, 800);
        };
        let args_f1 = [coord_arg, 1, dir_arg, 200, 100, draw_ctx_va, rect_arg, 1, 1];
        let p_f1 = run_e2(false, 0x4adabb, viewer_va, &args_f1, draw_ctx_va + 0x24, &|m| {
            setup_f1_empty(m, 0)
        });
        let o_f1_skip = run_e2(true, 0x4adabb, viewer_va, &args_f1, draw_ctx_va + 0x24, &|m| {
            setup_f1_empty(m, 0)
        });
        let o_f1_noskip = run_e2(true, 0x4adabb, viewer_va, &args_f1, draw_ctx_va + 0x24, &|m| {
            setup_f1_empty(m, 1)
        });
        assert_eq!(o_f1_skip.1, p_f1.1, "0x4adabb F1 empty: ESP mismatch");
        assert_eq!(o_f1_skip.2, p_f1.2, "0x4adabb F1 empty: ACTUAL_RETURN mismatch");
        assert_eq!(
            o_f1_skip.5, SENTINEL,
            "0x4adabb F1 empty with iso_cull=on must skip before 0x4b97eb"
        );
        assert_ne!(
            o_f1_noskip.5, SENTINEL,
            "0x4adabb F1 empty with --no-iso-cull must fall through"
        );
        assert_eq!(
            o_f1_noskip.5, p_f1.5,
            "0x4adabb --no-iso-cull must match plain x86 bit-exact"
        );

        // 1b. Floor 1 occupied tile (`obj_id=5`, `0x6c723e=0`): MUST NOT SKIP (falls through to 0x4b97eb).
        let o_f1_occ = run_e2(true, 0x4adabb, viewer_va, &args_f1, draw_ctx_va + 0x24, &|m| {
            setup_lot_fixture(m, 0, 1, 5, 0xff, 0, 0, 1, 0, 2, 1, 0);
            m[coord_arg as usize] = 2;
            m[coord_arg as usize + 1] = 2;
            m[coord_arg as usize + 2] = 1;
            m[dir_arg as usize] = 1;
            m[dir_arg as usize + 1] = 0xff;
            put16(m, rect_arg, 0);
            put16(m, rect_arg + 2, 0);
            put16(m, rect_arg + 4, 600);
            put16(m, rect_arg + 6, 800);
        });
        assert_ne!(
            o_f1_occ.5, SENTINEL,
            "0x4adabb F1 occupied tile (obj_id != 0) must NOT skip"
        );

        // 1c. Floor 2 empty tile (`floor_id=0, build_grid=0`): MUST SKIP.
        let args_f2 = [coord_arg, 1, dir_arg, 200, 100, draw_ctx_va, rect_arg, 2, 2];
        let o_f2_skip = run_e2(true, 0x4adabb, viewer_va, &args_f2, draw_ctx_va + 0x24, &|m| {
            setup_lot_fixture(m, 0, 2, 0, 0xff, 0, 0, 1, 0, 2, 2, 0);
            m[coord_arg as usize] = 2;
            m[coord_arg as usize + 1] = 2;
            m[coord_arg as usize + 2] = 2;
            m[dir_arg as usize] = 1;
            m[dir_arg as usize + 1] = 0xff;
            put16(m, rect_arg, 0);
            put16(m, rect_arg + 2, 0);
            put16(m, rect_arg + 4, 600);
            put16(m, rect_arg + 6, 800);
        });
        assert_eq!(
            o_f2_skip.5, SENTINEL,
            "0x4adabb F2 empty tile must skip before 0x4b97eb"
        );

        // 1d. Floor 2 build-mode grid visible (`[0x6c7238]=1`, ui_mode=0 -> `[ebp-0xdc]=1`, `grid_byte=1`,
        //     `floor == [this+0x18]`, but `floor_id=0` & `0x6efc64=0` -> we check non-skip via `[0x6c7238]=0` vs `1`
        //     on Floor 2 with `floor_id=0, [0x6c723b]=0` and `grid_byte=0` skipping vs `grid_byte=1` not skipping).
        //     Note: `grid_byte=1` enters `0x4ae800` (sprite draw), so we test `grid_byte=0` skips cleanly,
        //     and test `floor_id=1, [0x6c723b]=0` skips cleanly while `[0x6c723b]=1, floor_id=0` skips cleanly.
        let o_f2_grid0 = run_e2(true, 0x4adabb, viewer_va, &args_f2, draw_ctx_va + 0x24, &|m| {
            setup_lot_fixture(m, 0, 2, 0, 0xff, 0, 0, 1, 1, 0, 2, 0);
            m[coord_arg as usize] = 2;
            m[coord_arg as usize + 1] = 2;
            m[coord_arg as usize + 2] = 2;
            m[dir_arg as usize] = 1;
            m[dir_arg as usize + 1] = 0xff;
            put16(m, rect_arg, 0);
            put16(m, rect_arg + 2, 0);
            put16(m, rect_arg + 4, 600);
            put16(m, rect_arg + 6, 800);
        });
        assert_eq!(
            o_f2_grid0.5, SENTINEL,
            "0x4adabb F2 build-mode with grid_byte=0 must skip"
        );

        // 1e. Floor 2 with `floor_id=1` and `[0x6c723b]=0` (floor drawing off): MUST SKIP.
        let o_f2_fl_off = run_e2(true, 0x4adabb, viewer_va, &args_f2, draw_ctx_va + 0x24, &|m| {
            setup_lot_fixture(m, 0, 2, 0, 0xff, 0, 1, 0, 0, 2, 2, 0);
            m[coord_arg as usize] = 2;
            m[coord_arg as usize + 1] = 2;
            m[coord_arg as usize + 2] = 2;
            m[dir_arg as usize] = 1;
            m[dir_arg as usize + 1] = 0xff;
            put16(m, rect_arg, 0);
            put16(m, rect_arg + 2, 0);
            put16(m, rect_arg + 4, 600);
            put16(m, rect_arg + 6, 800);
        });
        assert_eq!(
            o_f2_fl_off.5, SENTINEL,
            "0x4adabb F2 floor_id=1 with [0x6c723b]=0 must skip"
        );

        // 1f. Floor 2 with `floor_id=1` and `[0x6c723b]=1`: MUST NOT SKIP (falls through cleanly).
        let o_f2_fl_on = run_e2(true, 0x4adabb, viewer_va, &args_f2, draw_ctx_va + 0x24, &|m| {
            setup_lot_fixture(m, 0, 2, 0, 0xff, 0, 1, 1, 0, 2, 2, 0);
            m[coord_arg as usize] = 2;
            m[coord_arg as usize + 1] = 2;
            m[coord_arg as usize + 2] = 2;
            m[dir_arg as usize] = 1;
            m[dir_arg as usize + 1] = 0xff;
            put16(m, rect_arg, 0);
            put16(m, rect_arg + 2, 0);
            put16(m, rect_arg + 4, 600);
            put16(m, rect_arg + 6, 800);
        });
        assert_ne!(
            o_f2_fl_on.5, SENTINEL,
            "0x4adabb F2 floor_id=1 with [0x6c723b]=1 must NOT skip"
        );

        // 1g. Floor 1 pool_byte boundary (`0x11` > `0x10` -> MUST SKIP) and multi-tile row
        //     (`count=3`: empty, occupied at asymmetric `(x=2, y=5)`, empty) verifying that
        //     loop iteration & `(rx, ry)` indexing match plain x86 bit-exact.
        let o_f1_pool11 = run_e2(true, 0x4adabb, viewer_va, &args_f1, draw_ctx_va + 0x24, &|m| {
            setup_lot_fixture(m, 0, 1, 0, 0x11, 0, 0, 1, 0, 2, 1, 0);
            m[coord_arg as usize] = 2;
            m[coord_arg as usize + 1] = 2;
            m[coord_arg as usize + 2] = 1;
            m[dir_arg as usize] = 1;
            m[dir_arg as usize + 1] = 0xff;
            put16(m, rect_arg, 0);
            put16(m, rect_arg + 2, 0);
            put16(m, rect_arg + 4, 600);
            put16(m, rect_arg + 6, 800);
        });
        assert_eq!(
            o_f1_pool11.5, SENTINEL,
            "0x4adabb F1 pool_byte=0x11 (> 0x10) must skip"
        );

        let args_f1_multi = [coord_arg, 3, dir_arg, 200, 100, draw_ctx_va, rect_arg, 1, 1];
        let setup_f1_multi = |mem: &mut [u8], set_occupied: bool| {
            setup_lot_fixture(mem, 0, 1, 0, 0xff, 0, 0, 1, 0, 2, 1, 0);
            // Diagonal row of 3 tiles: (1, 6), (2, 5), (3, 4).
            // Place `obj_id = 5` ONLY at `(rx=2, ry=5)` (NOT `(5, 2)`) to catch rx/ry swaps.
            let obj_data = WORK_BASE + 0x3100;
            if set_occupied {
                put16(mem, obj_data + 2 * 16 + 5 * 2, 5);
            } else {
                // Place at transposed `(5, 2)` only: tile `(2, 5)` is still empty and must skip.
                put16(mem, obj_data + 5 * 16 + 2 * 2, 5);
            }
            mem[coord_arg as usize] = 1;
            mem[coord_arg as usize + 1] = 6;
            mem[coord_arg as usize + 2] = 1;
            mem[dir_arg as usize] = 1;
            mem[dir_arg as usize + 1] = 0xff;
            put16(mem, rect_arg, 0);
            put16(mem, rect_arg + 2, 0);
            put16(mem, rect_arg + 4, 600);
            put16(mem, rect_arg + 6, 800);
        };
        let o_f1_multi_occ =
            run_e2(true, 0x4adabb, viewer_va, &args_f1_multi, draw_ctx_va + 0x24, &|m| {
                setup_f1_multi(m, true)
            });
        let o_f1_multi_transposed =
            run_e2(true, 0x4adabb, viewer_va, &args_f1_multi, draw_ctx_va + 0x24, &|m| {
                setup_f1_multi(m, false)
            });
        assert_ne!(
            o_f1_multi_occ.5, SENTINEL,
            "0x4adabb multi-tile row with occupied middle tile (2,5) must not skip that tile"
        );
        assert_eq!(
            o_f1_multi_transposed.5, SENTINEL,
            "0x4adabb multi-tile row with obj only at transposed (5,2) must skip all 3 tiles"
        );

        // ---------------------------------------------------------------------
        // Test 2: `0x4ad6cc` Loop 1 `rect.top` cull (`0x4ad76a -> 0x4ad798`)
        // ---------------------------------------------------------------------
        // Use NON-EMPTY tiles (`obj_id = 5`) so `0x4adabb`'s empty-tile skip CANNOT mask
        // `0x4ad6cc`'s Loop 1 top-cull!
        // Bottom 48 px strip (`top=552, bottom=600`): all 4 rows of our 4x4 lot (`y_screen=0..48`,
        // `y_screen + 32 <= 80 < 552`) must be culled in Loop 1 when `iso_cull_disabled == 0`,
        // leaving `draw_ctx+0x24 == SENTINEL`. With `iso_cull_disabled == 1` OR `top=0` (visible),
        // Loop 1 must invoke `0x4adabb` on the occupied tiles and match plain x86 bit-exact.
        let args_4ad6cc = [rect_arg, 1, 0, 0, draw_ctx_va];
        let setup_4ad6cc = |mem: &mut [u8], top: i16, cull_disabled: u32| {
            setup_lot_fixture(mem, cull_disabled, 1, 5, 0xff, 0, 0, 1, 0, 2, 1, 0);
            put16(mem, rect_arg, top as u16);
            put16(mem, rect_arg + 2, 0);
            put16(mem, rect_arg + 4, 600);
            put16(mem, rect_arg + 6, 800);
        };
        let p_strip = run_e2(false, 0x4ad6cc, viewer_va, &args_4ad6cc, draw_ctx_va + 0x24, &|m| {
            setup_4ad6cc(m, 552, 0)
        });
        let o_strip_cull = run_e2(true, 0x4ad6cc, viewer_va, &args_4ad6cc, draw_ctx_va + 0x24, &|m| {
            setup_4ad6cc(m, 552, 0)
        });
        let o_strip_nocull = run_e2(true, 0x4ad6cc, viewer_va, &args_4ad6cc, draw_ctx_va + 0x24, &|m| {
            setup_4ad6cc(m, 552, 1)
        });
        assert_eq!(o_strip_cull.1, p_strip.1, "0x4ad6cc strip: ESP mismatch");
        assert_eq!(o_strip_cull.2, p_strip.2, "0x4ad6cc strip: ACTUAL_RETURN mismatch");
        assert_eq!(
            o_strip_cull.5, SENTINEL,
            "0x4ad6cc bottom strip (top=552) with iso_cull=on must cull Loop 1 rows even for occupied tiles"
        );
        assert_ne!(
            o_strip_nocull.5, SENTINEL,
            "0x4ad6cc bottom strip with --no-iso-cull must visit Loop 1 rows"
        );
        assert_eq!(
            o_strip_nocull.5, p_strip.5,
            "0x4ad6cc --no-iso-cull must match plain x86 bit-exact"
        );
        // Full rect (`top=0, bottom=600`): visible rows with occupied tiles are NOT culled.
        let p_full = run_e2(false, 0x4ad6cc, viewer_va, &args_4ad6cc, draw_ctx_va + 0x24, &|m| {
            setup_4ad6cc(m, 0, 0)
        });
        let o_full_cull = run_e2(true, 0x4ad6cc, viewer_va, &args_4ad6cc, draw_ctx_va + 0x24, &|m| {
            setup_4ad6cc(m, 0, 0)
        });
        let o_full_nocull = run_e2(true, 0x4ad6cc, viewer_va, &args_4ad6cc, draw_ctx_va + 0x24, &|m| {
            setup_4ad6cc(m, 0, 1)
        });
        assert_eq!(o_full_cull.1, p_full.1, "0x4ad6cc full (cull=on): ESP mismatch");
        assert_ne!(
            o_full_cull.5, SENTINEL,
            "0x4ad6cc full rect (top=0) with iso_cull=on must NOT cull visible rows"
        );
        assert_eq!(
            o_full_cull.5, p_full.5,
            "0x4ad6cc full rect (cull=on) must match plain x86 bit-exact"
        );
        assert_eq!(o_full_nocull.1, p_full.1, "0x4ad6cc full (cull=off): ESP mismatch");
        assert_eq!(o_full_nocull.5, p_full.5, "0x4ad6cc full (cull=off): bit-exact mismatch");

        // ---------------------------------------------------------------------
        // Test 3: `0x4b12d3` (`0x4b14c7`) 0-FFI inline `pan_lod_active` skip
        // ---------------------------------------------------------------------
        // Signature of `0x4b12d3` (cdecl):
        //   (start_x, start_y, shadow_desc_ptr, shade_bias, width, height, z_tbl_ptr, z_off)
        let sh_desc = WORK_BASE + 0x100;
        let sh_buf = WORK_BASE + 0x200;
        let c_buf = WORK_BASE + 0x300;
        let z_buf = WORK_BASE + 0x400;
        let z_row_tbl = WORK_BASE + 0x500;
        let g_cfg = WORK_BASE + 0x600;
        let args_sh = [10u32, 0, sh_desc, 0, 8, 3, z_row_tbl, 0]; // 3 rows of 8 px
        let setup_sh = |mem: &mut [u8], pan_lod: u32| {
            put32(mem, HOST_FLAGS_ADDR + HOST_FLAG_PAN_LOD_OFFSET, pan_lod);
            put32(mem, HOST_FLAGS_ADDR + HOST_FLAG_LOD_SHADOW_SKIP_COUNT_OFFSET, 0);
            // Clip rect `[0x6f0bc0..0x6f0bc8]`: top=0, left=0, bottom=100, right=100
            put16(mem, 0x6f0bc0, 0);
            put16(mem, 0x6f0bc2, 0);
            put16(mem, 0x6f0bc4, 100);
            put16(mem, 0x6f0bc6, 100);
            // Global framebuffer & Z pointers/strides used by `0x4b12d3` prologue
            put32(mem, 0x6f0bbc, 32); // color pitch (bytes)
            put32(mem, 0x6f0bcc, c_buf); // color base
            put32(mem, 0x6f0bd0, z_buf); // z base
            put32(mem, 0x6f0bd4, 32); // z pitch (bytes)
            put32(mem, 0x6e486c, g_cfg);
            put32(mem, g_cfg + 0x34, 0); // != 1 -> jumps to 0x4b147c -> 0x4b14c7
            // shadow_desc: `[+0] = data_ptr`, `[+4] = row_stride`
            put32(mem, sh_desc, sh_buf);
            put32(mem, sh_desc + 4, 8);
            put32(mem, z_row_tbl, 100);
        };
        let sh_lod_on = run_e2(true, 0x4b12d3, 0, &args_sh, 0, &|m| setup_sh(m, 1));
        assert_eq!(sh_lod_on.2, FAKE_RET, "0x4b12d3 pan_lod=1: ACTUAL_RETURN mismatch");
        assert_eq!(
            sh_lod_on.3, 0,
            "0x4b12d3 pan_lod=1 must skip inline with 0 FFI calls to op=21"
        );
        assert_eq!(
            sh_lod_on.4, 3,
            "0x4b12d3 pan_lod=1 must increment HOST_FLAGS_ADDR+8 once per skipped row (3 rows)"
        );

        let sh_lod_off = run_e2(true, 0x4b12d3, 0, &args_sh, 0, &|m| setup_sh(m, 0));
        assert_eq!(sh_lod_off.2, FAKE_RET, "0x4b12d3 pan_lod=0: ACTUAL_RETURN mismatch");
        assert_eq!(
            sh_lod_off.3, 3,
            "0x4b12d3 pan_lod=0 must invoke op=21 for all 3 rows"
        );
        assert_eq!(
            sh_lod_off.4, 0,
            "0x4b12d3 pan_lod=0 must leave HOST_FLAGS_ADDR+8 at 0"
        );
    }

    /// M3.15 E2.2 (`0x4c4aee` op=41, `0x49ee29` op=42) + E2.3 (`0x49d3f7` op=43, `0x49dc44` op=44)
    /// + Cold-boot LUT init (`0x49a42a` op=45) bit-exact differential test against real `Sims.exe`.
    ///
    /// Verifies:
    /// 1. Exact memory + register parity vs `native_mode = false` across all branches & edge cases.
    /// 2. Zero inner FFI calls (`op=12, 14, 15, 20, 25, 32`) when whole-function kernels hit.
    /// 3. Zero-mutation guest fallback when vtable/bounds guards reject.
    #[test]
    fn e2_2_e2_3_and_lut_init_bit_exact_differential() {
        use crate::kernels::{
            d1_ok_count, dispatch_phase_d_kernel_for_test, e2_fb_count, KernelStore,
        };
        use crate::linker::{resolve_register_globals, REGISTER_NAMES, TRAMPOLINE_CAPACITY};
        use std::path::Path;
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::sync::Arc;
        use wasmtime::{
            AsContextMut, Caller, Engine, Func, Global, GlobalType, Linker, Memory, MemoryType,
            Module, Mutability, Ref, RefType, Store, Table, TableType, Val, ValType,
        };

        let exe_path = ["/gamedata/Sims.exe", "/mnt/d/Game/The Sims/Sims.exe"]
            .into_iter()
            .map(Path::new)
            .find(|p| p.is_file());
        let Some(exe_path) = exe_path else {
            eprintln!("[skip] Sims.exe not mounted; skipping real-binary E2.2/E2.3/LUT differential test");
            return;
        };
        let exe = std::fs::read(exe_path).expect("read Sims.exe");
        let text_slice = &exe[0x1000..0x265000];
        let rdata_slice = &exe[0x266000..0x2c0000];
        let data_slice = &exe[0x2c0000..0x2df000];

        let roots: &[u32] = &[
            0x4c4aee, // E2.2a op=41 IsoZMaskDrawWhole
            0x49ee29, // E2.2b op=42 IsoMaskedDrawWhole
            0x49d3f7, // E2.3a op=43 IsoFloorTileUnclipped
            0x49dc44, // E2.3b op=44 IsoFloorTileClipped
            0x49a42a, // Audit op=45 AlphaBlendLutInit (0x49a47f -> 0x49a58b)
            // Vtable 0x668958 targets (needed for plain_mod & fallback paths):
            0x4ba7cf, // Spr2DecodePalRow
            0x4ba5c5, // Spr2DecodeRow
            0x4ba71b, // Spr2RowSkip
            // Indirect function pointer target inside 0x49d3f7 / 0x49dc44:
            0x49db98, // IsoFloorSpan
        ];

        let (plain_wasm, pf, pt, ptr, _) = sims_compiler::compile_test_module_with_mode(
            &[(0x401000, text_slice)],
            0x4c4aee,
            roots,
            &[],
            None,
            false,
        )
        .expect("compile E2.2/E2.3 plain module");
        let (opt_wasm, of, ot, otr, _) = sims_compiler::compile_test_module_with_mode(
            &[(0x401000, text_slice)],
            0x4c4aee,
            roots,
            &[],
            None,
            true,
        )
        .expect("compile E2.2/E2.3 native_mode module");
        assert_eq!(pf, of);

        let engine = Engine::default();
        let plain_mod = Module::new(&engine, &plain_wasm).expect("plain Module::new");
        let opt_mod = Module::new(&engine, &opt_wasm).expect("opt Module::new");

        struct E2Store {
            memory: Option<Memory>,
            regs: Option<[Global; 16]>,
        }
        impl KernelStore for E2Store {
            fn k_regs(&self) -> [Global; 16] {
                self.regs.unwrap()
            }
            fn k_memory(&self) -> Memory {
                self.memory.unwrap()
            }
        }

        const TEB_ADDR: u32 = 0x0002_0000;
        const STACK_TOP: u32 = 0x0004_0000;
        const WORK_BASE: u32 = 0x0008_0000;
        const WORK_LEN: usize = 0x0004_0000; // 256 KiB working region
        const FAKE_RET: u32 = 0x1122_3344;

        let put32 = |mem: &mut [u8], addr: u32, v: u32| {
            mem[addr as usize..addr as usize + 4].copy_from_slice(&v.to_le_bytes());
        };
        let put16 = |mem: &mut [u8], addr: u32, v: u16| {
            mem[addr as usize..addr as usize + 2].copy_from_slice(&v.to_le_bytes());
        };

        struct RunOut {
            esp: u32,
            actual_ret: u32,
            callee_saved: [u32; 4], // ebx, ebp, esi, edi
            fp_top: u32,
            inner_ffi_calls: u64,
            work_mem: Vec<u8>,
            extra_mem: Vec<u8>,
        }

        let run_case = |native: bool,
                        fn_va: u32,
                        ecx_init: u32,
                        stack_args: &[u32],
                        extra_snap: Option<(u32, usize)>,
                        setup_mem: &dyn Fn(&mut [u8])|
         -> RunOut {
            let (module, func_addrs, table_addr, tramp_base) = if native {
                (&opt_mod, &of, ot, otr)
            } else {
                (&plain_mod, &pf, pt, ptr)
            };

            let mut store = Store::new(
                &engine,
                E2Store {
                    memory: None,
                    regs: None,
                },
            );
            let memory =
                Memory::new(&mut store, MemoryType::new(256, Some(65536)).unwrap()).unwrap();
            let table = Table::new(
                &mut store,
                TableType::new(RefType::FUNCREF, tramp_base + TRAMPOLINE_CAPACITY, None).unwrap(),
                Ref::Func(None),
            )
            .unwrap();

            memory.write(&mut store, 0x666000, rdata_slice).unwrap();
            memory.write(&mut store, 0x6c0000, data_slice).unwrap();
            for (i, &va) in func_addrs.iter().enumerate() {
                memory
                    .write(
                        &mut store,
                        (table_addr + (i as u32) * 4) as usize,
                        &va.to_le_bytes(),
                    )
                    .unwrap();
            }
            {
                let data = memory.data_mut(&mut store);
                // Initialize global mask scratch buffers to 0xff as Sims.exe does.
                data[0x6c76a8..0x6c76a8 + 0x400].fill(0xff);
                data[0x6c6664..0x6c6664 + 0x400].fill(0xff);
                setup_mem(data);
            }

            let sp = STACK_TOP - ((stack_args.len() as u32 + 1) * 4);
            memory
                .write(&mut store, sp as usize, &FAKE_RET.to_le_bytes())
                .unwrap();
            for (i, &arg) in stack_args.iter().enumerate() {
                memory
                    .write(
                        &mut store,
                        (sp + 4 + (i as u32) * 4) as usize,
                        &arg.to_le_bytes(),
                    )
                    .unwrap();
            }

            let mut init_vals = [0i32; 16];
            init_vals[1] = ecx_init as i32; // ECX
            init_vals[3] = 0x1357_9bdfu32 as i32; // EBX sentinel
            init_vals[4] = sp as i32; // ESP
            init_vals[5] = 0x2468_ace0u32 as i32; // EBP sentinel
            init_vals[6] = 0x3579_bdf1u32 as i32; // ESI sentinel
            init_vals[7] = 0x468a_ce02u32 as i32; // EDI sentinel
            init_vals[9] = 7; // fp_top
            init_vals[14] = -1; // ACTUAL_RETURN
            init_vals[15] = TEB_ADDR as i32;

            let mut imported_vec = Vec::with_capacity(16);
            for &v in &init_vals {
                imported_vec.push(
                    Global::new(
                        &mut store,
                        GlobalType::new(ValType::I32, Mutability::Var),
                        Val::I32(v),
                    )
                    .unwrap(),
                );
            }
            let imported_regs: [Global; 16] = imported_vec.try_into().unwrap();
            store.data_mut().memory = Some(memory);

            let inner_ffi = Arc::new(AtomicU64::new(0));
            let inner_ffi_cb = inner_ffi.clone();

            let mut linker = Linker::new(&engine);
            linker.define(&store, "env", "memory", memory).unwrap();
            linker.define(&store, "env", "table", table).unwrap();
            for (i, &name) in REGISTER_NAMES.iter().enumerate() {
                linker
                    .define(&store, "env", name, imported_regs[i])
                    .unwrap();
            }
            let dispatch_fn = Func::wrap(&mut store, |_slot: i32| {});
            let trace_fn = Func::wrap(&mut store, |_va: i32| {});
            let nk_fn = Func::wrap(
                &mut store,
                move |mut caller: Caller<'_, E2Store>, op: i32, _a0: i32, _a1: i32, _a2: i32| -> i32 {
                    if matches!(op, 12 | 14 | 15 | 20 | 25 | 32) {
                        inner_ffi_cb.fetch_add(1, Ordering::Relaxed);
                        // In fallback paths (custom vtable), return 0 so guest Wasm executes natively.
                        return 0;
                    }
                    dispatch_phase_d_kernel_for_test(&mut caller, op)
                },
            );
            linker.define(&store, "env", "dispatch", dispatch_fn).unwrap();
            linker.define(&store, "env", "blockTrace", trace_fn).unwrap();
            linker.define(&store, "env", "nativeKernel", nk_fn).unwrap();

            let inst = linker.instantiate(&mut store, module).unwrap();
            let regs = resolve_register_globals(
                store.as_context_mut(),
                &inst,
                imported_regs,
                init_vals,
            )
            .expect("resolve register globals");
            store.data_mut().regs = Some(regs);

            let run_at = inst
                .get_typed_func::<i32, ()>(&mut store, "runAt")
                .expect("runAt export");
            run_at
                .call(&mut store, fn_va as i32)
                .unwrap_or_else(|e| panic!("runAt({fn_va:#x}, native={native}) trapped: {e:?}"));

            let esp = regs[4].get(&mut store).unwrap_i32() as u32;
            let actual_ret = regs[14].get(&mut store).unwrap_i32() as u32;
            let callee_saved = [
                regs[3].get(&mut store).unwrap_i32() as u32,
                regs[5].get(&mut store).unwrap_i32() as u32,
                regs[6].get(&mut store).unwrap_i32() as u32,
                regs[7].get(&mut store).unwrap_i32() as u32,
            ];
            let fp_top = regs[9].get(&mut store).unwrap_i32() as u32;
            let data = memory.data(&store);
            let work_mem = data[WORK_BASE as usize..WORK_BASE as usize + WORK_LEN].to_vec();
            let extra_mem = match extra_snap {
                Some((addr, len)) => data[addr as usize..addr as usize + len].to_vec(),
                None => Vec::new(),
            };
            RunOut {
                esp,
                actual_ret,
                callee_saved,
                fp_top,
                inner_ffi_calls: inner_ffi.load(Ordering::Relaxed),
                work_mem,
                extra_mem,
            }
        };

        // =====================================================================
        // 1. E2.2a: `0x4c4aee` (`op = 41` IsoZMaskDrawWhole)
        // =====================================================================
        // Build multi-row SPR2 streams covering cmd 1, 2, 3, 4, 4+05ff, 9 (repeat), 5 (EOF),
        // clip_top > 0, clip_left > 0, clip_right > 0, blank rows (al==0), >=48px NEON span.
        let build_spr2_mask_stream = || -> Vec<u8> {
            let mut s = Vec::new();
            // Row 0 (skipped by clip_top=2): cmd 4, len=6 (2 hdr + 4 body -> cmd 2 count 4 fill 0x00)
            s.extend_from_slice(&[4, 6, 2, 4, 0x00, 0x00]);
            // Row 1 (skipped by clip_top=2): cmd 9, count=1 (blank)
            s.extend_from_slice(&[9, 1]);
            // Row 2 (active row 0): cmd 4 with extended 0x05 0xff header;
            // skip 18 px (NEON 16-px skip block!), fill 6 px with 0x00, skip 20 px, literal 5 px (3 active + 2 0xff)
            let row2_body: &[u8] = &[
                1, 18,
                2, 6, 0x00, 0x00,
                1, 20,
                3, 5, 0x00, 0xff, 0x00, 0x00, 0xff, 0x00, // 5 bytes + 1 pad to even
            ];
            let row2_total = (6 + row2_body.len()) as u16;
            s.extend_from_slice(&[4, 2, 5, 0xff, (row2_total >> 8) as u8, (row2_total & 0xff) as u8]);
            s.extend_from_slice(row2_body);
            // Row 3 & Row 4: cmd 9 count=2 (2 blank rows -> al==0 -> color_spr->Skip(1) twice!)
            s.extend_from_slice(&[9, 2]);
            // Row 5 (active row 3): cmd 4, write pixels in left clip, middle span, AND right clip!
            let row5_body: &[u8] = &[
                2, 5, 0x00, 0x00, // writes mask[0..5] (clip_left=3 must reset 0..3 to 0xff!)
                1, 45,
                2, 6, 0x00, 0x00, // writes mask[50..56] (x_end=53, clip_right=3 must reset 53..56 to 0xff!)
            ];
            s.extend_from_slice(&[4, (2 + row5_body.len()) as u8]);
            s.extend_from_slice(row5_body);
            // Row 6: EOF (cmd 5 -> al==0)
            s.extend_from_slice(&[5, 0]);
            s
        };

        let build_spr2_color_stream = || -> Vec<u8> {
            let mut s = Vec::new();
            // Row 0 (skipped)
            s.extend_from_slice(&[4, 6, 2, 4, 7, 0]);
            // Row 1 (skipped)
            s.extend_from_slice(&[9, 1]);
            // Row 2 (active): matches mask row 2
            let r2: &[u8] = &[1, 18, 2, 6, 11, 0, 1, 20, 3, 5, 21, 22, 23, 24, 25, 0];
            s.extend_from_slice(&[4, (2 + r2.len()) as u8]);
            s.extend_from_slice(r2);
            // Row 3 & 4 (skipped via Skip(1) x2):
            s.extend_from_slice(&[4, 6, 2, 3, 9, 0]);
            s.extend_from_slice(&[9, 1]);
            // Row 5 (active):
            let r5: &[u8] = &[2, 5, 33, 0, 1, 45, 2, 6, 44, 0];
            s.extend_from_slice(&[4, (2 + r5.len()) as u8]);
            s.extend_from_slice(r5);
            // Row 6: EOF
            s.extend_from_slice(&[5, 0]);
            s
        };

        let ok41_before = d1_ok_count(41);
        let fb41_before = e2_fb_count(41);
        for &(clip_top, height, clip_left_v, clip_right_v, init_rem, y_init_v, neg_stride, custom_vt, label) in &[
            (2i32, 9i32, 3u32, 3u32, 0u32, 10i32, false, false, "normal_multi_row_clip"),
            (0i32, 6i32, 0u32, 0u32, 0u32, 10i32, false, false, "unclipped_full_width"),
            (3i32, 3i32, 3u32, 3u32, 0u32, 10i32, false, false, "early_exit_after_skip"),
            (0i32, 6i32, 30u32, 30u32, 0u32, 10i32, false, false, "horiz_empty_span_x_start_ge_x_end"),
            (1i32, 6i32, 3u32, 3u32, 2u32, 10i32, false, false, "nonzero_init_rem_on_entry"),
            (1i32, 7i32, 3u32, 3u32, 0u32, 90i32, false, false, "negative_z_idx_signed_table"),
            (1i32, 7i32, 3u32, 3u32, 0u32, 10i32, true, false, "negative_stride_bottom_up"),
            (-2i32, 5i32, 3u32, 3u32, 0u32, 10i32, false, false, "negative_clip_top"),
            (2i32, 9i32, 3u32, 3u32, 0u32, 10i32, false, true, "custom_vtable_fallback"),
        ] {
            let mask_spr = WORK_BASE + 0x100;
            let color_spr = WORK_BASE + 0x140;
            let pal = WORK_BASE + 0x200;
            let clip_rect = WORK_BASE + 0x500;
            let draw_ctx = WORK_BASE + 0x600;
            let z_table_obj = WORK_BASE + 0x700;
            // Center z_row_tbl at +0x900 (valid signed offsets -128..+127 in +0x800..+0xa00).
            let z_row_tbl_base = WORK_BASE + 0x800;
            let z_row_tbl = z_row_tbl_base + 0x100;
            let src_z_row = WORK_BASE + 0x1000;
            let mask_stream = WORK_BASE + 0x2000;
            let color_stream = WORK_BASE + 0x2400;
            let custom_vtbl = WORK_BASE + 0x2800;
            let dst_color_buf = WORK_BASE + 0x4000;
            let dst_z_buf = WORK_BASE + 0x8000;

            let stride_px = 80u32;
            let stride_arg = if neg_stride { (-(stride_px as i32)) as u32 } else { stride_px };
            let dst_color = if neg_stride { dst_color_buf + 11 * stride_px * 2 } else { dst_color_buf };
            let dst_z = if neg_stride { dst_z_buf + 11 * stride_px * 2 } else { dst_z_buf };
            let width = 56u32; // clip_left=3, clip_right=3 -> span = 50 px (>= 48 px NEON!)
            let args: [u32; 14] = [
                0, // unused arg0
                y_init_v as u32,
                width,
                height as u32,
                color_spr,
                mask_spr,
                dst_color,
                stride_arg,
                dst_z,
                stride_arg,
                clip_rect,
                src_z_row,
                draw_ctx,
                15, // z_offset
            ];
            let m_bytes = if init_rem > 0 {
                let mut v = vec![9u8, init_rem as u8];
                v.extend_from_slice(&build_spr2_mask_stream());
                v
            } else {
                build_spr2_mask_stream()
            };
            let c_bytes = build_spr2_color_stream();
            let setup = |mem: &mut [u8]| {
                let vt = if custom_vt { custom_vtbl } else { 0x668958u32 };
                put32(mem, custom_vtbl + 0x04, 0x4ba7cf);
                put32(mem, custom_vtbl + 0x08, 0x4ba5c5);
                put32(mem, custom_vtbl + 0x0c, 0x4ba71b);

                put32(mem, mask_spr, vt);
                put32(mem, mask_spr + 0x08, mask_stream);
                put32(mem, mask_spr + 0x0c, init_rem);
                mem[(mask_spr + 0x14) as usize] = 0;

                put32(mem, color_spr, vt);
                put32(mem, color_spr + 0x08, color_stream);
                put32(mem, color_spr + 0x0c, 0);
                put32(mem, color_spr + 0x10, pal);
                mem[(color_spr + 0x14) as usize] = 0;

                mem[mask_stream as usize..mask_stream as usize + m_bytes.len()]
                    .copy_from_slice(&m_bytes);
                mem[color_stream as usize..color_stream as usize + c_bytes.len()]
                    .copy_from_slice(&c_bytes);

                for i in 0..256u16 {
                    put16(mem, pal + u32::from(i) * 2, i.wrapping_mul(0x0123) ^ 0x55aa);
                }
                put32(mem, clip_rect, clip_left_v);
                put32(mem, clip_rect + 4, clip_top as u32);
                put32(mem, clip_rect + 8, clip_right_v);
                put32(mem, clip_rect + 12, 1); // clip_bottom

                put32(mem, draw_ctx + 0x20, 2); // zoom=2
                put32(mem, draw_ctx + 0x24, 40); // y_off
                put32(mem, draw_ctx + 0x28, 25); // z_add
                put32(mem, draw_ctx + 0x44, z_table_obj);
                // zoom=2 -> idx_tbl = 3 - 2 = 1 -> [z_table_obj + 8]
                put32(mem, z_table_obj + 8, z_row_tbl);
                for i in 0..256u32 {
                    put16(mem, z_row_tbl_base + i * 2, (100i16 + (i as i16) * 2) as u16);
                }
                for x in 0..width {
                    // Alternating low/high source Z so both z-pass and z-reject branches fire.
                    put16(mem, src_z_row + x * 2, if (x & 1) == 0 { 50 } else { 500 });
                }
                for y in 0..12u32 {
                    for x in 0..stride_px {
                        let off = (y * stride_px + x) * 2;
                        put16(mem, dst_color_buf + off, 0x0f0f);
                        put16(mem, dst_z_buf + off, 350);
                    }
                }
            };

            let p = run_case(false, 0x4c4aee, 0, &args, Some((0x6c76a8, 0x80)), &setup);
            let o = run_case(true, 0x4c4aee, 0, &args, Some((0x6c76a8, 0x80)), &setup);
            assert_eq!(o.esp, p.esp, "op=41 {label}: ESP mismatch");
            assert_eq!(o.actual_ret, FAKE_RET, "op=41 {label}: ACTUAL_RETURN mismatch");
            assert_eq!(o.callee_saved, p.callee_saved, "op=41 {label}: callee-saved mismatch");
            assert_eq!(o.work_mem, p.work_mem, "op=41 {label}: WORK_BASE memory mismatch");
            assert_eq!(o.extra_mem, p.extra_mem, "op=41 {label}: mask scratch 0x6c76a8 mismatch");
            if !custom_vt {
                assert_eq!(
                    o.inner_ffi_calls, 0,
                    "op=41 {label}: must make 0 inner FFI calls (Spr2DecodeRow/IsoZMaskSpan)"
                );
            }
        }
        assert_eq!(d1_ok_count(41), ok41_before + 8, "op=41 expected 8 native hits");
        assert_eq!(e2_fb_count(41), fb41_before + 1, "op=41 expected 1 custom-vtable fallback");

        // Adversarial: `clip_rect` overlaps `mask_spr` (`mask_spr+0x08` == `clip_rect+0x04` = `clip_top`)
        // on `clip_top > 0` early-exit (`clip_top >= y_end`) -> must fall back with zero mutation.
        {
            let mask_spr = WORK_BASE + 0x100;
            let color_spr = WORK_BASE + 0x140;
            let clip_rect = mask_spr + 0x04; // clip_rect+4 == mask_spr+8 (`src`!)
            let draw_ctx = WORK_BASE + 0x600;
            let z_table_obj = WORK_BASE + 0x700;
            let mask_stream = WORK_BASE + 0x2000;
            let color_stream = WORK_BASE + 0x2400;
            let args: [u32; 14] = [
                0, 10, 16, 1, color_spr, mask_spr, WORK_BASE + 0x4000, 32, WORK_BASE + 0x8000, 32,
                clip_rect, WORK_BASE + 0x1000, draw_ctx, 0,
            ];
            let setup = |mem: &mut [u8]| {
                put32(mem, mask_spr, 0x668958);
                put32(mem, mask_spr + 0x08, mask_stream);
                put32(mem, mask_spr + 0x0c, 0);
                mem[(mask_spr + 0x14) as usize] = 1; // eof=1 so skip is a no-op on stream
                put32(mem, color_spr, 0x668958);
                put32(mem, color_spr + 0x08, color_stream);
                put32(mem, color_spr + 0x0c, 0);
                mem[(color_spr + 0x14) as usize] = 1;
                put32(mem, draw_ctx + 0x44, z_table_obj);
            };
            let p = run_case(false, 0x4c4aee, 0, &args, None, &setup);
            let o = run_case(true, 0x4c4aee, 0, &args, None, &setup);
            assert_eq!(o.work_mem, p.work_mem, "op=41 clip_rect/mask_spr alias mismatch");
            assert_eq!(e2_fb_count(41), fb41_before + 2, "op=41 expected clip_rect alias fallback");
        }

        // =====================================================================
        // 2. E2.2b: `0x49ee29` (`op = 42` IsoMaskedDrawWhole)
        // =====================================================================
        let ok42_before = d1_ok_count(42);
        let fb42_before = e2_fb_count(42);
        // Find representative mask byte values in real `.rdata[0x668440..+256]` for buckets k=0..7.
        let mut bucket_byte = [0u8; 8];
        for (k, slot) in bucket_byte.iter_mut().enumerate() {
            let b = (0..255usize)
                .find(|&m| rdata_slice[(0x668440 - 0x666000) + m] == k as u8)
                .expect("mask bucket present in 0x668440");
            *slot = b as u8;
        }

        for &(zoom, clip_top, height, z_step_val, y_init_v, neg_stride, custom_vt, label) in &[
            (2i32, 1i32, 7i32, -37i32, 8i32, false, false, "zoom2_odd_neg_zstep"),
            (0i32, 0i32, 5i32, 29i32, 8i32, false, false, "zoom0_odd_pos_zstep"),
            (1i32, 2i32, 2i32, 16i32, 8i32, false, false, "early_exit_after_skip"),
            (2i32, 1i32, 7i32, -37i32, 80i32, false, false, "negative_z_idx_signed_table"),
            (2i32, 1i32, 7i32, -37i32, 8i32, true, false, "negative_stride_bottom_up"),
            (2i32, -2i32, 4i32, 29i32, 8i32, false, false, "negative_clip_top"),
            (2i32, 1i32, 7i32, -37i32, 8i32, false, true, "custom_vtable_fallback"),
        ] {
            let mask_spr = WORK_BASE + 0x100;
            let color_spr = WORK_BASE + 0x140;
            let pal = WORK_BASE + 0x200;
            let clip_rect = WORK_BASE + 0x500;
            let draw_ctx = WORK_BASE + 0x600;
            let z_table_obj = WORK_BASE + 0x700;
            let z_row_tbl_base = WORK_BASE + 0x800;
            let z_row_tbl = z_row_tbl_base + 0x100;
            // Place src_z_row with >= 256 bytes headroom before it for z_ptrs[0]/z_ptrs[1]!
            let src_z_buf = WORK_BASE + 0x1000;
            let src_z_row = src_z_buf + 0x200;
            let mask_stream = WORK_BASE + 0x2000;
            let color_stream = WORK_BASE + 0x2400;
            let custom_vtbl = WORK_BASE + 0x2800;
            let dst_color_buf = WORK_BASE + 0x4000;
            let dst_z_buf = WORK_BASE + 0x8000;

            let stride_px = 80u32;
            let stride_arg = if neg_stride { (-(stride_px as i32)) as u32 } else { stride_px };
            let dst_color = if neg_stride { dst_color_buf + 9 * stride_px * 2 } else { dst_color_buf };
            let dst_z = if neg_stride { dst_z_buf + 9 * stride_px * 2 } else { dst_z_buf };
            let width = 56u32; // clip_left=3, clip_right=3 -> span = 50 px (>= 48 px NEON!)
            let args: [u32; 14] = [
                0,
                y_init_v as u32,
                width,
                height as u32,
                color_spr,
                pal,
                mask_spr,
                dst_color,
                stride_arg,
                dst_z,
                stride_arg,
                clip_rect,
                src_z_row,
                draw_ctx,
            ];

            let mut m_bytes = Vec::new();
            // Row 0 (skipped when clip_top=1):
            m_bytes.extend_from_slice(&[4, 6, 2, 4, bucket_byte[0], 0]);
            // Row 1 (active): skip 18 px (NEON skip!), then emit all 8 buckets k=0..7 + 0xff + tail!
            let r1_body: &[u8] = &[
                1, 18,
                3, 10,
                bucket_byte[0], bucket_byte[1], bucket_byte[2], bucket_byte[3],
                bucket_byte[4], bucket_byte[5], bucket_byte[6], bucket_byte[7],
                0xff, bucket_byte[2],
                1, 20,
                2, 6, bucket_byte[5], 0, // spills into clip_right=3!
            ];
            m_bytes.extend_from_slice(&[4, (2 + r1_body.len()) as u8]);
            m_bytes.extend_from_slice(r1_body);
            // Row 2: blank (cmd 9 count=1 -> color_spr->Skip(1))
            m_bytes.extend_from_slice(&[9, 1]);
            // Row 3 (active): touches clip_left=3 and middle
            let r3_body: &[u8] = &[2, 6, bucket_byte[1], 0];
            m_bytes.extend_from_slice(&[4, (2 + r3_body.len()) as u8]);
            m_bytes.extend_from_slice(r3_body);
            // Row 4+: EOF
            m_bytes.extend_from_slice(&[5, 0]);

            let mut c_bytes = Vec::new();
            c_bytes.extend_from_slice(&[4, 6, 2, 4, 5, 0]);
            let cr1: &[u8] = &[1, 18, 3, 10, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 1, 20, 2, 6, 42, 0];
            c_bytes.extend_from_slice(&[4, (2 + cr1.len()) as u8]);
            c_bytes.extend_from_slice(cr1);
            c_bytes.extend_from_slice(&[4, 6, 2, 2, 8, 0]); // skipped by blank row 2
            let cr3: &[u8] = &[2, 6, 77, 0];
            c_bytes.extend_from_slice(&[4, (2 + cr3.len()) as u8]);
            c_bytes.extend_from_slice(cr3);
            c_bytes.extend_from_slice(&[5, 0]);

            let setup = |mem: &mut [u8]| {
                let vt = if custom_vt { custom_vtbl } else { 0x668958u32 };
                put32(mem, custom_vtbl + 0x04, 0x4ba7cf);
                put32(mem, custom_vtbl + 0x08, 0x4ba5c5);
                put32(mem, custom_vtbl + 0x0c, 0x4ba71b);

                put32(mem, mask_spr, vt);
                put32(mem, mask_spr + 0x08, mask_stream);
                put32(mem, mask_spr + 0x0c, 0);
                mem[(mask_spr + 0x14) as usize] = 0;

                put32(mem, color_spr, vt);
                put32(mem, color_spr + 0x08, color_stream);
                put32(mem, color_spr + 0x0c, 0);
                mem[(color_spr + 0x14) as usize] = 0;

                mem[mask_stream as usize..mask_stream as usize + m_bytes.len()]
                    .copy_from_slice(&m_bytes);
                mem[color_stream as usize..color_stream as usize + c_bytes.len()]
                    .copy_from_slice(&c_bytes);

                for i in 0..256u16 {
                    put16(mem, pal + u32::from(i) * 2, i.wrapping_mul(0x0311) ^ 0xa55a);
                }
                put32(mem, clip_rect, 3);
                put32(mem, clip_rect + 4, clip_top as u32);
                put32(mem, clip_rect + 8, 3);
                put32(mem, clip_rect + 12, 1);

                put32(mem, draw_ctx + 0x20, zoom as u32);
                put32(mem, draw_ctx + 0x24, 30);
                put32(mem, draw_ctx + 0x28, 40);
                put32(mem, draw_ctx + 0x44, z_table_obj);
                put32(mem, z_table_obj + ((3 - zoom) as u32) * 4 + 4, z_row_tbl);
                put32(mem, z_table_obj + ((0x12 - zoom) as u32) * 4, z_step_val as u32);
                for i in 0..256u32 {
                    put16(mem, z_row_tbl_base + i * 2, (120i16 + (i as i16) * 2) as u16);
                }
                for off in (0..0x400u32).step_by(2) {
                    put16(mem, src_z_buf + off, (((off / 2) * 17) & 0x1ff) as u16);
                }
                for y in 0..10u32 {
                    for x in 0..stride_px {
                        let off = (y * stride_px + x) * 2;
                        put16(mem, dst_color_buf + off, 0x1234);
                        put16(mem, dst_z_buf + off, 250);
                    }
                }
            };

            let p = run_case(false, 0x49ee29, 0, &args, Some((0x6c6664, 0x80)), &setup);
            let o = run_case(true, 0x49ee29, 0, &args, Some((0x6c6664, 0x80)), &setup);
            assert_eq!(o.esp, p.esp, "op=42 {label}: ESP mismatch");
            assert_eq!(o.actual_ret, FAKE_RET, "op=42 {label}: ACTUAL_RETURN mismatch");
            assert_eq!(o.callee_saved, p.callee_saved, "op=42 {label}: callee-saved mismatch");
            assert_eq!(o.work_mem, p.work_mem, "op=42 {label}: WORK_BASE memory mismatch");
            assert_eq!(o.extra_mem, p.extra_mem, "op=42 {label}: mask scratch 0x6c6664 mismatch");
            if !custom_vt {
                assert_eq!(
                    o.inner_ffi_calls, 0,
                    "op=42 {label}: must make 0 inner FFI calls (Spr2DecodeRow/IsoMaskedSpan)"
                );
            }
        }
        assert_eq!(d1_ok_count(42), ok42_before + 6, "op=42 expected 6 native hits");
        assert_eq!(e2_fb_count(42), fb42_before + 1, "op=42 expected 1 custom-vtable fallback");

        // =====================================================================
        // 3. E2.3a (`0x49d3f7` op=43) & E2.3b (`0x49dc44` op=44)
        // =====================================================================
        let setup_floor_tile = |mem: &mut [u8],
                                this_va: u32,
                                heights_va: u32,
                                heights: [u8; 4],
                                has_walls: bool,
                                use_alt: bool,
                                dec_wall_h: u8,
                                clip: (i16, i16, i16, i16)| {
            let tex_rows_0 = WORK_BASE + 0x1000;
            let tex_rows_1 = WORK_BASE + 0x1200;
            let tex_data_0 = WORK_BASE + 0x2000; // 32 rows * 32 * 16 B = 16 KiB
            let tex_data_1 = WORK_BASE + 0x6000;
            let wall_arena = WORK_BASE + 0xa000;
            let color_fb = WORK_BASE + 0x10000; // 160 px * 2 B = 320 B/row, 160 rows = 51.2 KiB
            let z_fb = WORK_BASE + 0x20000;

            let pitch = 320u32;
            put32(mem, 0x6f0bbc, pitch);
            put16(mem, 0x6f0bc0, clip.0 as u16); // clip_top
            put16(mem, 0x6f0bc2, clip.1 as u16); // clip_left
            put16(mem, 0x6f0bc4, clip.2 as u16); // clip_bottom
            put16(mem, 0x6f0bc6, clip.3 as u16); // clip_right
            put32(mem, 0x6f0bcc, color_fb);
            put32(mem, 0x6f0bd0, z_fb);
            put32(mem, 0x6f0bd4, pitch);

            // Heights & UV corners (non-uniform across all 4 corners to catch any swap!)
            mem[heights_va as usize..heights_va as usize + 4].copy_from_slice(&heights);
            mem[(this_va + 0x0c) as usize..(this_va + 0x10) as usize]
                .copy_from_slice(&[2, 14, 11, 5]);
            mem[(this_va + 0x360) as usize..(this_va + 0x364) as usize]
                .copy_from_slice(&[3, 7, 15, 10]);

            // Z pair at [this+0x18..+0x20]
            put32(mem, this_va + 0x18, 0x0456_0123);
            put32(mem, this_va + 0x1c, 0x0abc_0789);
            put32(mem, this_va + 0x4c, 16); // tex_u_max
            put32(mem, this_va + 0x70, tex_rows_0);
            put32(mem, this_va + 0x78, tex_rows_1);
            put32(mem, this_va + 0x7c, 16); // tex_v_max
            put32(mem, this_va + 0x370, if has_walls { 10 } else { 0 });
            put32(mem, this_va + 0x374, 5); // wall_range_start -> [5, 15)
            mem[(this_va + 0x378) as usize] = dec_wall_h;
            put32(mem, this_va + 0x37c, u32::from(use_alt));

            for r in 0..20u32 {
                let r0 = tex_data_0 + r * 512;
                let r1 = tex_data_1 + r * 512;
                put32(mem, tex_rows_0 + r * 4, r0);
                put32(mem, tex_rows_1 + r * 4, r1);
                for b in 0..512u32 {
                    mem[(r0 + b) as usize] = ((r * 19 + b * 7 + 3) & 0xff) as u8;
                    mem[(r1 + b) as usize] = ((r * 31 + b * 11 + 5) & 0xff) as u8;
                }
            }

            // Populate 32 wall column lists at [this+0xe0 + col*20], each with 3 sorted 40-byte entries
            // (keys 2, 7, 12 -> BinSearch40 picks [7, 12) for range [5, 15)).
            for col_idx in 0..32u32 {
                let lp = this_va + 0xe0 + col_idx * 20;
                let base_e = wall_arena + col_idx * 120;
                put32(mem, lp, base_e);
                put32(mem, lp + 4, base_e + 120);
                put32(mem, lp + 0x0c, base_e);
                put32(mem, lp + 0x10, base_e);
                for (ei, &(key, h_wall, dx, t_frac, u_add)) in [
                    (2i32, 3i32, 0i32, 0.25f32, 0i32),
                    (7i32, 1i32, 1i32, 0.50f32, 1i32), // tests dec_wall_h clamp 1->0->1!
                    (12i32, 4i32, 2i32, 0.75f32, -1i32),
                ]
                .iter()
                .enumerate()
                {
                    let ep = base_e + (ei as u32) * 40;
                    put32(mem, ep + 0x04, key as u32);
                    put32(mem, ep + 0x08, h_wall as u32);
                    put32(mem, ep + 0x0c, dx as u32);
                    put32(mem, ep + 0x10, t_frac.to_bits());
                    put32(mem, ep + 0x14, u_add as u32);
                }
            }
            // Pre-fill FB with sentinel pattern
            mem[color_fb as usize..color_fb as usize + 0x10000].fill(0x55);
            mem[z_fb as usize..z_fb as usize + 0x10000].fill(0xaa);
        };

        let ok43_before = d1_ok_count(43);
        let fb43_before = e2_fb_count(43);
        let this_va = WORK_BASE + 0x100;
        let heights_va = WORK_BASE + 0x500;
        for &(zoom, has_walls, use_alt, dec_h, heights, label) in &[
            (1i32, false, false, 0u8, [2u8, 4, 3, 1], "z1_nowalls_main"),
            (1i32, false, true, 0u8, [2u8, 4, 3, 1], "z1_nowalls_alt"),
            (1i32, true, false, 0u8, [3u8, 5, 4, 2], "z1_walls_main_dec0"),
            (2i32, true, false, 1u8, [1u8, 3, 2, 0], "z2_walls_main_dec1"),
            (0i32, true, true, 1u8, [2u8, 2, 2, 2], "z0_walls_alt"),
            (1i32, true, false, 0u8, [0u8, 6, 1, 5], "z1_steep_neg_zero_pos_span_h"),
        ] {
            let args = [40u32, 80, heights_va, zoom as u32];
            let setup = |mem: &mut [u8]| {
                setup_floor_tile(
                    mem,
                    this_va,
                    heights_va,
                    heights,
                    has_walls,
                    use_alt,
                    dec_h,
                    (0, 0, 160, 160),
                );
            };
            let p = run_case(false, 0x49d3f7, this_va, &args, None, &setup);
            let o = run_case(true, 0x49d3f7, this_va, &args, None, &setup);
            assert_eq!(o.esp, p.esp, "op=43 {label}: ESP mismatch");
            assert_eq!(o.actual_ret, FAKE_RET, "op=43 {label}: ACTUAL_RETURN mismatch");
            assert_eq!(o.callee_saved, p.callee_saved, "op=43 {label}: callee-saved mismatch");
            assert_eq!(o.work_mem, p.work_mem, "op=43 {label}: memory mismatch");
            assert_eq!(
                o.inner_ffi_calls, 0,
                "op=43 {label}: must make 0 inner FFI calls (IsoFloorSpan/IsoWallCols/IsoUvSpan)"
            );
        }
        assert_eq!(d1_ok_count(43), ok43_before + 6, "op=43 expected 6 native hits");
        assert_eq!(e2_fb_count(43), fb43_before, "op=43 expected 0 fallbacks");

        // Adversarial aliasing fallback tests for op=43:
        // (a) `dst_color` aliases `floor_tex_data` -> must fall back with zero mutation.
        // (b) `this` wall list `[this+0xe0..]` overlaps `floor_tex_data` -> must fall back cleanly.
        // (c) misaligned overlapping inter-column `wall_entries` (col 0 writes +0x18..+0x28 which
        //     overlaps col 1's +0x08 `entry_h` / +0x10 `t_frac`!) -> must fall back cleanly instead
        //     of reading mutated fields in Pass 2.
        {
            let args = [40u32, 80, heights_va, 1u32];
            // (a) dst_color aliases floor_tex_data (vi_min=3 -> row 3 starts at WORK_BASE + 0x2600)
            let setup_alias_tex = |mem: &mut [u8]| {
                setup_floor_tile(mem, this_va, heights_va, [2, 4, 3, 1], false, false, 0, (0, 0, 160, 160));
                put32(mem, 0x6f0bcc, WORK_BASE + 0x2600);
                put32(mem, 0x6f0bbc, 32);
            };
            let args_small = [0u32, 16, heights_va, 0u32];
            let p_a = run_case(false, 0x49d3f7, this_va, &args_small, None, &setup_alias_tex);
            let o_a = run_case(true, 0x49d3f7, this_va, &args_small, None, &setup_alias_tex);
            assert_eq!(o_a.work_mem, p_a.work_mem, "op=43 tex_data/dst_color alias fallback mismatch");
            assert_eq!(e2_fb_count(43), fb43_before + 1, "op=43 expected (a) tex_data alias fallback");

            // (b) `this + 0xe0` list writes overlap `floor_tex_data` (used by col 0..7)
            let setup_alias_this = |mem: &mut [u8]| {
                setup_floor_tile(mem, this_va, heights_va, [2, 4, 3, 1], true, false, 0, (0, 0, 160, 160));
                let tex_rows_0 = WORK_BASE + 0x1000;
                // Point every floor texture row right onto `this_va + 0x80` so list writes at
                // `this_va + 0xe0..` mutate floor texture data mid-tile.
                for r in 0..20u32 {
                    put32(mem, tex_rows_0 + r * 4, this_va + 0x80);
                }
            };
            let p_b = run_case(false, 0x49d3f7, this_va, &args, None, &setup_alias_this);
            let o_b = run_case(true, 0x49d3f7, this_va, &args, None, &setup_alias_this);
            assert_eq!(o_b.work_mem, p_b.work_mem, "op=43 this/tex_data alias fallback mismatch");
            assert_eq!(e2_fb_count(43), fb43_before + 2, "op=43 expected (b) this/tex_data alias fallback");

            // (c) misaligned overlapping inter-column `wall_entries`:
            // Col 0 writes entry[1] at `shared + 40` (+0x18..+0x28 = `shared + 0x40..0x50`).
            // Col 1 starts at `shared + 0x10` -> entry[1] at `shared + 0x38` has `+0x08` (`entry_h`)
            // at `shared + 0x40` == col 0's written `entry_y`!
            let setup_alias_walls = |mem: &mut [u8]| {
                setup_floor_tile(mem, this_va, heights_va, [2, 4, 3, 1], true, false, 0, (0, 0, 160, 160));
                let shared = WORK_BASE + 0xa000;
                let lp1 = this_va + 0xe0 + 20;
                let base1 = shared + 0x10;
                put32(mem, lp1, base1);
                put32(mem, lp1 + 4, base1 + 120);
                put32(mem, base1 + 0x04, 2);
                put32(mem, base1 + 40 + 0x04, 7);
                put32(mem, base1 + 40 + 0x08, 1); // overlaps shared + 0x40 (col 0 entry[1].y)!
                put32(mem, base1 + 40 + 0x0c, 0);
                put32(mem, base1 + 40 + 0x10, 0.5f32.to_bits());
                put32(mem, base1 + 40 + 0x14, 0);
                put32(mem, base1 + 80 + 0x04, 12);
            };
            let p_c = run_case(false, 0x49d3f7, this_va, &args, None, &setup_alias_walls);
            let o_c = run_case(true, 0x49d3f7, this_va, &args, None, &setup_alias_walls);
            assert_eq!(o_c.work_mem, p_c.work_mem, "op=43 inter-column wall_entries alias fallback mismatch");
            assert_eq!(e2_fb_count(43), fb43_before + 3, "op=43 expected (c) inter-column wall_entries alias fallback");

            // (d) Interleaved heap layout on real Sims.exe: split floor texture rows, wall texture
            //     pointer array vs pixel buffers, and column wall-entry vectors across opposite sides
            //     of `color_fb`/`z_fb`/`this` so old merged bounding boxes would falsely trigger `fb(14)`.
            let ok43_inter_before = d1_ok_count(43);
            let fb43_inter_before = e2_fb_count(43);
            let setup_interleaved_heap = |mem: &mut [u8]| {
                setup_floor_tile(mem, this_va, heights_va, [2, 4, 3, 1], true, false, 0, (0, 0, 160, 160));
                let tex_rows_0 = WORK_BASE + 0x1000;
                // Place rows 0..8 before FB (0x2000..) and rows 8..20 after FB (0x32000..).
                for r in 8..20u32 {
                    let new_row = WORK_BASE + 0x32000 + (r - 8) * 512;
                    put32(mem, tex_rows_0 + r * 4, new_row);
                    for b in 0..512u32 {
                        mem[(new_row + b) as usize] = ((r * 19 + b * 7 + 3) & 0xff) as u8;
                    }
                }
                // Place col 16..32 wall entries after FB (0x36000..), straddling color_fb/z_fb!
                for col_idx in 16..32u32 {
                    let lp = this_va + 0xe0 + col_idx * 20;
                    let base_e = WORK_BASE + 0x36000 + (col_idx - 16) * 120;
                    put32(mem, lp, base_e);
                    put32(mem, lp + 4, base_e + 120);
                    put32(mem, lp + 0x0c, base_e);
                    put32(mem, lp + 0x10, base_e);
                    for (ei, &(key, h_wall, dx, t_frac, u_add)) in [
                        (2i32, 3i32, 0i32, 0.25f32, 0i32),
                        (7i32, 1i32, 1i32, 0.50f32, 1i32),
                        (12i32, 4i32, 2i32, 0.75f32, -1i32),
                    ]
                    .iter()
                    .enumerate()
                    {
                        let ep = base_e + (ei as u32) * 40;
                        put32(mem, ep + 0x04, key as u32);
                        put32(mem, ep + 0x08, h_wall as u32);
                        put32(mem, ep + 0x0c, dx as u32);
                        put32(mem, ep + 0x10, t_frac.to_bits());
                        put32(mem, ep + 0x14, u_add as u32);
                    }
                }
            };
            let p_d = run_case(false, 0x49d3f7, this_va, &args, Some((WORK_BASE + 0x36000, 0x2000)), &setup_interleaved_heap);
            let o_d = run_case(true, 0x49d3f7, this_va, &args, Some((WORK_BASE + 0x36000, 0x2000)), &setup_interleaved_heap);
            assert_eq!(o_d.work_mem, p_d.work_mem, "op=43 interleaved-heap work_mem mismatch");
            assert_eq!(o_d.extra_mem, p_d.extra_mem, "op=43 interleaved-heap extra_mem mismatch");
            assert_eq!(o_d.inner_ffi_calls, 0, "op=43 interleaved-heap must make 0 inner FFI calls");
            assert_eq!(d1_ok_count(43), ok43_inter_before + 1, "op=43 interleaved-heap must hit native path");
            assert_eq!(e2_fb_count(43), fb43_inter_before, "op=43 interleaved-heap must NOT fallback");
        }

        let ok44_before = d1_ok_count(44);
        let fb44_before = e2_fb_count(44);
        for &(x_base, y_base, zoom, has_walls, use_alt, dec_h, clip, label) in &[
            (20i32, 60i32, 2i32, true, false, 1u8, (40i16, 28i16, 95i16, 72i16), "4edge_clip_walls"),
            (10i32, 50i32, 1i32, false, false, 0u8, (35i16, 18i16, 80i16, 36i16), "4edge_clip_nowalls"),
            (30i32, 70i32, 1i32, true, true, 0u8, (55i16, 20i16, 90i16, 52i16), "right_top_clip_alt"),
            (0i32, 60i32, 0i32, true, false, 0u8, (0i16, 40i16, 160i16, 120i16), "offscreen_left_0cols"),
        ] {
            let args = [x_base as u32, y_base as u32, heights_va, zoom as u32];
            let setup = |mem: &mut [u8]| {
                setup_floor_tile(
                    mem,
                    this_va,
                    heights_va,
                    [2, 5, 3, 1],
                    has_walls,
                    use_alt,
                    dec_h,
                    clip,
                );
            };
            let p = run_case(false, 0x49dc44, this_va, &args, None, &setup);
            let o = run_case(true, 0x49dc44, this_va, &args, None, &setup);
            assert_eq!(o.esp, p.esp, "op=44 {label}: ESP mismatch");
            assert_eq!(o.actual_ret, FAKE_RET, "op=44 {label}: ACTUAL_RETURN mismatch");
            assert_eq!(o.callee_saved, p.callee_saved, "op=44 {label}: callee-saved mismatch");
            assert_eq!(o.work_mem, p.work_mem, "op=44 {label}: memory mismatch");
            assert_eq!(
                o.inner_ffi_calls, 0,
                "op=44 {label}: must make 0 inner FFI calls (IsoFloorSpan/IsoWallCols/IsoUvSpan)"
            );
        }
        assert_eq!(d1_ok_count(44), ok44_before + 4, "op=44 expected 4 native hits");
        assert_eq!(e2_fb_count(44), fb44_before, "op=44 expected 0 fallbacks");

        // =====================================================================
        // 4. Audit (`0x0049a4ec` inside `0x49a42a`): `op = 45` AlphaBlendLutInit
        // =====================================================================
        let ok45_before = d1_ok_count(45);
        let setup_lut = |mem: &mut [u8]| {
            let g_cfg = WORK_BASE + 0x100;
            put32(mem, 0x6e486c, g_cfg);
            put32(mem, g_cfg + 0x34, 2); // 16bpp 565 mode
            mem[0x6ede64] = 0; // force cold-boot init loop
            mem[0x6e5e5c..0x6e5e5c + 32768].fill(0xcc);
        };
        let p_lut = run_case(false, 0x49a42a, 0, &[], Some((0x6e5e5c, 0x8009)), &setup_lut);
        let o_lut = run_case(true, 0x49a42a, 0, &[], Some((0x6e5e5c, 0x8009)), &setup_lut);
        assert_eq!(o_lut.esp, p_lut.esp, "op=45: ESP mismatch");
        assert_eq!(o_lut.actual_ret, FAKE_RET, "op=45: ACTUAL_RETURN mismatch");
        assert_eq!(o_lut.callee_saved, p_lut.callee_saved, "op=45: callee-saved mismatch");
        assert_eq!(o_lut.fp_top, p_lut.fp_top, "op=45: FP_TOP mismatch");
        assert_eq!(
            o_lut.extra_mem, p_lut.extra_mem,
            "op=45: 32,768-byte alpha-blend LUT + init flag mismatch"
        );
        assert_eq!(o_lut.extra_mem[0x8008], 1, "op=45: [0x6ede64] must be set to 1");
        assert_eq!(d1_ok_count(45), ok45_before + 1, "op=45 expected 1 native hit");

        // Warm call (`[0x6ede64] == 1`) must bypass `0x49a47f` without calling op=45 or touching LUT.
        let setup_lut_warm = |mem: &mut [u8]| {
            let g_cfg = WORK_BASE + 0x100;
            put32(mem, 0x6e486c, g_cfg);
            put32(mem, g_cfg + 0x34, 2);
            mem[0x6ede64] = 1;
            mem[0x6e5e5c..0x6e5e5c + 32768].fill(0x77);
        };
        let o_lut_warm = run_case(true, 0x49a42a, 0, &[], Some((0x6e5e5c, 0x8009)), &setup_lut_warm);
        assert_eq!(o_lut_warm.actual_ret, FAKE_RET, "op=45 warm: ACTUAL_RETURN mismatch");
        assert!(
            o_lut_warm.extra_mem[..32768].iter().all(|&b| b == 0x77),
            "op=45 warm: must not touch existing LUT"
        );
        assert_eq!(d1_ok_count(45), ok45_before + 1, "op=45 warm: must not invoke op=45");
    }
}

#[cfg(test)]
mod fps_cap_tests {
    use super::*;

    #[test]
    fn fps_cap_normalization_and_mode_parsing() {
        assert_eq!(normalize_fps_cap(10), 10);
        assert_eq!(normalize_fps_cap(15), 15);
        assert_eq!(normalize_fps_cap(20), 20);
        assert_eq!(normalize_fps_cap(30), 30);
        assert_eq!(normalize_fps_cap(60), 60);
        assert_eq!(normalize_fps_cap(0), 10);
        assert_eq!(normalize_fps_cap(12), 10);
        assert_eq!(normalize_fps_cap(13), 15);
        assert_eq!(normalize_fps_cap(17), 15);
        assert_eq!(normalize_fps_cap(18), 20);
        assert_eq!(normalize_fps_cap(24), 20);
        assert_eq!(normalize_fps_cap(25), 30);
        assert_eq!(normalize_fps_cap(44), 30);
        assert_eq!(normalize_fps_cap(45), 60);
        assert_eq!(normalize_fps_cap(120), 60);

        assert_eq!(FpsCapMode::parse("guest"), FpsCapMode::Guest);
        assert_eq!(FpsCapMode::parse("GUEST"), FpsCapMode::Guest);
        assert_eq!(FpsCapMode::parse("both"), FpsCapMode::Both);
        assert_eq!(FpsCapMode::parse("BOTH"), FpsCapMode::Both);
        assert_eq!(FpsCapMode::parse("unknown"), FpsCapMode::Guest);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod wasm2c_differential_tests {
    use super::*;
    use crate::host_memory::{SharedGuestMemory, SharedMemoryCreator, INITIAL_PAGES, MAX_PAGES};
    use crate::linker::{
        attach_imports, resolve_register_globals, PreparedImports, RuntimeMetadata,
        REGISTER_NAMES, TRAMPOLINE_CAPACITY,
    };
    use crate::wasm2c_backend::{
        sample_override_reset_stats, sample_override_set_force_orig, sample_override_stats,
        SimsGuestCtx, SimsHostCallbacks, Wasm2cGuestLib, Wasm2cKernelHost, SIMS_EXEC_OK,
    };
    use std::os::raw::c_void;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use wasmtime::{
        AsContextMut, Config, Engine, Func, Global, GlobalType, Linker, Memory, MemoryType, Module,
        Mutability, Ref, RefType, Store, Table, TableType, Val, ValType,
    };

    // Serialize tests touching global `sample_override` stats / override table on the shared `.so`.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn build_cache_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../build_cache")
    }

    unsafe extern "C" fn dummy_dispatch(_ud: *mut c_void, _slot: u32) -> i32 {
        -1
    }
    unsafe extern "C" fn dummy_block_trace(_ud: *mut c_void, _va: u32) -> i32 {
        0
    }
    unsafe extern "C" fn dummy_native_kernel(
        ud: *mut c_void,
        op: u32,
        a0: u32,
        a1: u32,
        a2: u32,
    ) -> u32 {
        let (ctx, committed) = *(ud as *const (*mut SimsGuestCtx, usize));
        let mut kh = Wasm2cKernelHost::new(ctx, committed, None);
        crate::kernels::handle_native_kernel(&mut kh, op as i32, a0 as i32, a1 as i32, a2 as i32)
            as u32
    }
    unsafe extern "C" fn dummy_grow_mem(_ud: *mut c_void, _new_bytes: u64) -> i32 {
        -1
    }

    fn populate_func_table(mem: &SharedGuestMemory, meta: &RuntimeMetadata) {
        let end = u64::from(meta.table_addr) + u64::from(meta.func_count + 4) * 4;
        mem.ensure_bytes(end).unwrap();
        for (idx, &va) in meta.func_addrs.iter().enumerate() {
            mem.write_u32(meta.table_addr + (idx as u32) * 4, va)
                .unwrap();
        }
    }

    #[test]
    fn wasmtime_vs_wasm2c_string_hash_override_and_call_orig_differential() {
        let _guard = TEST_LOCK.lock().unwrap();
        let cache = build_cache_dir();
        let so_path = cache.join("sims_guest.x86_64.so");
        let cwasm_path = cache.join("sims_guest.x86_64.cwasm");
        let meta_path = cache.join("sims_guest.meta.json");
        assert!(
            so_path.is_file() && cwasm_path.is_file() && meta_path.is_file(),
            "Required artifacts missing in {}: need sims_guest.x86_64.so, sims_guest.x86_64.cwasm, sims_guest.meta.json",
            cache.display()
        );

        let meta = RuntimeMetadata::load(&meta_path).expect("load sims_guest.meta.json");
        let empty_imports = PreparedImports {
            bindings: Vec::new(),
            aliases: Vec::new(),
            trap_slot: meta.tramp_base,
        };

        // 1. Setup Wasmtime reference instance on its own SharedGuestMemory.
        let wt_mem = SharedGuestMemory::new((4usize << 30) + (64usize << 20)).unwrap();
        populate_func_table(&wt_mem, &meta);
        let mut cfg = Config::new();
        cfg.with_host_memory(Arc::new(SharedMemoryCreator::new(Arc::clone(&wt_mem))));
        let engine = Engine::new(&cfg).unwrap();
        let module = unsafe { Module::deserialize_file(&engine, &cwasm_path) }
            .expect("deserialize sims_guest.x86_64.cwasm");

        let mut store = Store::new(&engine, ());
        let memory = Memory::new(&mut store, MemoryType::new(INITIAL_PAGES, Some(MAX_PAGES)).unwrap()).unwrap();
        wt_mem.sync_store_memory(store.as_context_mut(), &memory).unwrap();
        let table_len = meta.tramp_base + TRAMPOLINE_CAPACITY;
        let table = Table::new(&mut store, TableType::new(RefType::FUNCREF, table_len, None).unwrap(), Ref::Func(None)).unwrap();

        let mut init_vals = [0i32; 16];
        init_vals[4] = 0x00ef_f000u32 as i32;
        init_vals[9] = 7;
        let mut regs_vec = Vec::with_capacity(16);
        for (i, &_name) in REGISTER_NAMES.iter().enumerate() {
            let g = Global::new(&mut store, GlobalType::new(ValType::I32, Mutability::Var), Val::I32(init_vals[i])).unwrap();
            regs_vec.push(g);
        }
        let regs_imp: [Global; 16] = regs_vec.try_into().unwrap();
        let mut linker = Linker::new(&engine);
        linker.define(&store, "env", "memory", memory).unwrap();
        linker.define(&store, "env", "table", table).unwrap();
        for (i, &name) in REGISTER_NAMES.iter().enumerate() {
            linker.define(&store, "env", name, regs_imp[i]).unwrap();
        }
        let disp = Func::wrap(&mut store, |_slot: i32| -> wasmtime::Result<()> {
            Err(wasmtime::Error::msg("unexpected dispatch"))
        });
        let bt = Func::wrap(&mut store, |_va: i32| -> wasmtime::Result<()> { Ok(()) });
        let nk = Func::wrap(&mut store, |_op: i32, _a0: i32, _a1: i32, _a2: i32| -> i32 { 0 });
        linker.define(&store, "env", "dispatch", disp).unwrap();
        linker.define(&store, "env", "blockTrace", bt).unwrap();
        linker.define(&store, "env", "nativeKernel", nk).unwrap();
        let inst = linker.instantiate(&mut store, &module).unwrap();
        let wt_regs = resolve_register_globals(store.as_context_mut(), &inst, regs_imp, init_vals).unwrap();
        attach_imports(store.as_context_mut(), &table, &empty_imports).unwrap();
        let wt_run_at = inst.get_typed_func::<i32, ()>(&mut store, "runAt").unwrap();

        // 2. Setup wasm2c instance on its own SharedGuestMemory in the SAME process.
        let w2c_mem = SharedGuestMemory::new((4usize << 30) + (64usize << 20)).unwrap();
        populate_func_table(&w2c_mem, &meta);
        let lib = Wasm2cGuestLib::load(&so_path, &w2c_mem, true).expect("load sims_guest.x86_64.so");
        assert!(lib.override_slot_vas().contains(&0x005b_8dba), "0x005b8dba hook slot missing in .so");
        assert!(lib.registered_overrides >= 1, "host-side sample override must register");

        let mut ud: (*mut SimsGuestCtx, usize) = (std::ptr::null_mut(), w2c_mem.committed_bytes());
        let cbs = SimsHostCallbacks {
            dispatch: dummy_dispatch,
            block_trace: dummy_block_trace,
            native_kernel: dummy_native_kernel,
            grow_memory: dummy_grow_mem,
        };
        let (handle, ctx) = unsafe {
            lib.create_thread(
                &w2c_mem,
                &meta,
                &empty_imports,
                &init_vals,
                1,
                (&mut ud as *mut _) as *mut c_void,
                &cbs,
            )
            .expect("create wasm2c thread")
        };
        ud.0 = ctx;
        let _ = ud.0;

        let stack_va: u32 = 0x00ef_e000;
        let str_va: u32 = 0x00d8_0000;
        let fake_ret: u32 = 0x0040_1234;
        let target_va: u32 = 0x005b_8dba;
        let boundary_str_va: u32 = (w2c_mem.committed_bytes() as u32) - 16;

        let mut long_254 = vec![b'A'; 254];
        long_254.push(0);
        let mut long_255 = vec![b'B'; 255];
        long_255.push(0);
        let mut long_300: Vec<u8> = (0..300u32).map(|i| ((i % 250) + 1) as u8).collect();
        long_300.push(0);

        let cases: Vec<(&str, u32, Vec<u8>, bool)> = vec![
            ("empty", str_va, b"\0".to_vec(), true),
            ("ascii_sims", str_va, b"Neighborhood1\0".to_vec(), true),
            ("thai_cp874_signed_bytes", str_va, vec![0xe0, 0xa1, 0xc1, 0xca, 0xec, 0x80, 0xff, 0x00], true),
            ("len_254_fast_edge", str_va, long_254, true),
            ("len_255_call_orig", str_va, long_255, false),
            ("len_300_call_orig", str_va, long_300, false),
            ("near_mem_end_call_orig", boundary_str_va, b"EdgeCase!\0".to_vec(), false),
        ];

        let mut run_wt = |s_va: u32, bytes: &[u8]| -> (u32, u32, u32) {
            wt_mem.write_bytes(s_va, bytes).unwrap();
            wt_mem.write_u32(stack_va, fake_ret).unwrap();
            wt_mem.write_u32(stack_va + 4, s_va).unwrap();
            let mut sctx = store.as_context_mut();
            wt_regs[4].set(&mut sctx, Val::I32(stack_va as i32)).unwrap();
            wt_regs[13].set(&mut sctx, Val::I32(0)).unwrap();
            wt_regs[14].set(&mut sctx, Val::I32(0)).unwrap();
            wt_run_at.call(&mut store, target_va as i32).expect("wasmtime runAt(0x005b8dba)");
            let mut sctx = store.as_context_mut();
            (
                wt_regs[0].get(&mut sctx).unwrap_i32() as u32,
                wt_regs[4].get(&mut sctx).unwrap_i32() as u32,
                wt_regs[14].get(&mut sctx).unwrap_i32() as u32,
            )
        };

        let run_w2c = |s_va: u32, bytes: &[u8]| -> (u32, u32, u32) {
            w2c_mem.write_bytes(s_va, bytes).unwrap();
            w2c_mem.write_u32(stack_va, fake_ret).unwrap();
            w2c_mem.write_u32(stack_va + 4, s_va).unwrap();
            unsafe {
                *(*ctx).regs[4] = stack_va;
                *(*ctx).regs[13] = 0;
                *(*ctx).regs[14] = 0;
                let rc = lib.run_at(handle, target_va);
                assert_eq!(rc, SIMS_EXEC_OK, "wasm2c run_at failed: {}", lib.trap_str(rc));
                (*(*ctx).regs[0], *(*ctx).regs[4], *(*ctx).regs[14])
            }
        };

        // Mode A: C overrides ENABLED (fast path + automatic CALL_ORIG fallback).
        lib.set_overrides_enabled_live(true);
        sample_override_set_force_orig(false);
        sample_override_reset_stats();
        let mut expected_fast = 0u64;
        let mut expected_fb = 0u64;

        for (label, s_va, bytes, expect_fast) in &cases {
            let wt_out = run_wt(*s_va, bytes);
            let w2c_out = run_w2c(*s_va, bytes);
            assert_eq!(
                w2c_out, wt_out,
                "Mode A (C override enabled) mismatch on case `{label}`: wasm2c={w2c_out:#x?} vs wasmtime={wt_out:#x?}"
            );
            if *expect_fast {
                expected_fast += 1;
            } else {
                expected_fb += 1;
            }
        }
        let st_a = sample_override_stats();
        assert_eq!(st_a.fast_hits, expected_fast, "fast_hits mismatch");
        assert_eq!(st_a.orig_fallbacks, expected_fb, "orig_fallbacks mismatch");

        // Mode B: C overrides ENABLED with `force_orig = true` (every call takes CALL_ORIG()).
        sample_override_set_force_orig(true);
        sample_override_reset_stats();
        for (label, s_va, bytes, _) in &cases {
            let wt_out = run_wt(*s_va, bytes);
            let w2c_out = run_w2c(*s_va, bytes);
            assert_eq!(
                w2c_out, wt_out,
                "Mode B (CALL_ORIG forced) mismatch on case `{label}`"
            );
        }
        let st_b = sample_override_stats();
        assert_eq!(st_b.fast_hits, 0);
        assert_eq!(st_b.orig_fallbacks, cases.len() as u64);

        // Mode C: `--no-c-overrides` (override table cleared -> .so runs __orig directly, 0 override counters).
        sample_override_set_force_orig(false);
        lib.set_overrides_enabled_live(false);
        sample_override_reset_stats();
        for (label, s_va, bytes, _) in &cases {
            let wt_out = run_wt(*s_va, bytes);
            let w2c_out = run_w2c(*s_va, bytes);
            assert_eq!(
                w2c_out, wt_out,
                "Mode C (--no-c-overrides) mismatch on case `{label}`"
            );
        }
        let st_c = sample_override_stats();
        assert_eq!(st_c.fast_hits, 0);
        assert_eq!(st_c.orig_fallbacks, 0);

        // Restore overrides enabled & clean up thread.
        lib.set_overrides_enabled_live(true);
        unsafe { lib.destroy_thread(handle) };
    }

    #[test]
    fn wasm2c_multithread_shared_memory_and_guard_page_oob_recovery() {
        let _guard = TEST_LOCK.lock().unwrap();
        let cache = build_cache_dir();
        let so_path = cache.join("sims_guest.x86_64.so");
        let meta_path = cache.join("sims_guest.meta.json");
        assert!(so_path.is_file() && meta_path.is_file());

        let meta = RuntimeMetadata::load(&meta_path).unwrap();
        let empty_imports = PreparedImports {
            bindings: Vec::new(),
            aliases: Vec::new(),
            trap_slot: meta.tramp_base,
        };
        let shared = SharedGuestMemory::new((4usize << 30) + (64usize << 20)).unwrap();
        populate_func_table(&shared, &meta);

        let lib = Wasm2cGuestLib::load(&so_path, &shared, true).unwrap();
        let cbs = SimsHostCallbacks {
            dispatch: dummy_dispatch,
            block_trace: dummy_block_trace,
            native_kernel: dummy_native_kernel,
            grow_memory: dummy_grow_mem,
        };
        let mut ud1: (*mut SimsGuestCtx, usize) = (std::ptr::null_mut(), shared.committed_bytes());
        let mut ud2: (*mut SimsGuestCtx, usize) = (std::ptr::null_mut(), shared.committed_bytes());
        let mut r1 = [0i32; 16];
        r1[4] = 0x00ef_e000u32 as i32;
        r1[15] = 0x1f00_0000u32 as i32;
        let mut r2 = [0i32; 16];
        r2[4] = 0x00ee_e000u32 as i32;
        r2[15] = 0x1f01_0000u32 as i32;

        let (t1, c1) = unsafe {
            lib.create_thread(&shared, &meta, &empty_imports, &r1, 1, (&mut ud1 as *mut _) as *mut c_void, &cbs).unwrap()
        };
        let (t2, c2) = unsafe {
            lib.create_thread(&shared, &meta, &empty_imports, &r2, 2, (&mut ud2 as *mut _) as *mut c_void, &cbs).unwrap()
        };
        ud1.0 = c1;
        ud2.0 = c2;
        let _ = (ud1.0, ud2.0);

        // Verify per-thread register isolation + identical shared memory base.
        unsafe {
            assert_eq!((*c1).mem_base, (*c2).mem_base);
            assert_eq!(*(*c1).regs[15], 0x1f00_0000);
            assert_eq!(*(*c2).regs[15], 0x1f01_0000);
            *(*c1).regs[0] = 0x1111_2222;
            *(*c2).regs[0] = 0x3333_4444;
            assert_eq!(*(*c1).regs[0], 0x1111_2222);
            assert_eq!(*(*c2).regs[0], 0x3333_4444);
        }

        // Grow SharedGuestMemory past initial 16 MiB and write a string in the new page.
        let grown_va: u32 = shared.committed_bytes() as u32 + 0x1000;
        shared.ensure_bytes(u64::from(grown_va) + 0x10000).unwrap();
        shared.write_bytes(grown_va, b"SharedAcrossThreads\0").unwrap();
        unsafe {
            lib.sync_memory(t1, shared.committed_bytes());
            lib.sync_memory(t2, shared.committed_bytes());
        }

        // Run StringHash on both threads targeting the newly grown page -> must match.
        let run_hash = |h, c: *mut SimsGuestCtx, sp: u32| -> u32 {
            shared.write_u32(sp, 0x0040_9999).unwrap();
            shared.write_u32(sp + 4, grown_va).unwrap();
            unsafe {
                *(*c).regs[4] = sp;
                *(*c).regs[13] = 0;
                *(*c).regs[14] = 0;
                assert_eq!(lib.run_at(h, 0x005b_8dba), SIMS_EXEC_OK);
                *(*c).regs[0]
            }
        };
        let h1 = run_hash(t1, c1, 0x00ef_d000);
        let h2 = run_hash(t2, c2, 0x00ee_d000);
        assert_eq!(h1, h2);
        assert_ne!(h1, 0);

        // Verify hardware guard-page SIGSEGV OOB trap is caught cleanly without crashing!
        lib.set_overrides_enabled_live(false);
        let uncommitted_sp = (shared.committed_bytes() as u32) + 0x20000;
        unsafe {
            *(*c1).regs[4] = uncommitted_sp;
            *(*c1).regs[13] = 0;
            *(*c1).regs[14] = 0;
            let rc = lib.run_at(t1, 0x005b_8dba);
            assert_eq!(rc, 1, "expected WASM_RT_TRAP_OOB (1), got {rc} ({})", lib.trap_str(rc));
        }
        // Subsequent valid call on the same thread must still succeed cleanly after OOB trap recovery.
        lib.set_overrides_enabled_live(true);
        let h1_after = run_hash(t1, c1, 0x00ef_d000);
        assert_eq!(h1_after, h1);

        unsafe {
            lib.destroy_thread(t2);
            lib.destroy_thread(t1);
        }
    }

    #[test]
    fn wasm2c_kernel_host_executes_native_kernels_directly() {
        let mut regs_storage = [0u32; 16];
        let mut reg_ptrs = [std::ptr::null_mut(); 16];
        for i in 0..16 {
            reg_ptrs[i] = &mut regs_storage[i] as *mut u32;
        }
        let mut mem = vec![0u8; 0x80_0000];
        // Prepare `op = 4` (StringHash loop kernel) input in guest RAM at 0x10000:
        let s = b"HelloWasm2c\0";
        mem[0x10000..0x10000 + s.len()].copy_from_slice(s);
        let committed: usize = mem.len();
        let mut ctx = SimsGuestCtx {
            mem_base: mem.as_mut_ptr(),
            mem_committed: &committed as *const usize,
            regs: reg_ptrs,
            fpu_control: std::ptr::null_mut(),
            guest_instance: std::ptr::null_mut(),
            call_guest: None,
            thread_id: 1,
        };
        regs_storage[0] = 0; // EAX = hash
        regs_storage[1] = u32::from(s[0]); // ECX = first char
        regs_storage[2] = 0x10000; // EDX = ptr

        let ticks = unsafe {
            let mut kh = Wasm2cKernelHost::new(&mut ctx, committed, None);
            crate::kernels::handle_native_kernel(&mut kh, 4, 64, 0, 0)
        };
        assert_eq!(ticks, (s.len() - 1) as i32);
        // Verify exact Jenkins signed-byte hash loop result in EAX:
        let mut expected_hash = 0u32;
        for &b in &s[..s.len() - 1] {
            expected_hash = expected_hash.wrapping_add(b as i8 as i32 as u32).wrapping_mul(0x401);
            expected_hash ^= expected_hash >> 6;
        }
        assert_eq!(regs_storage[0], expected_hash);
        assert_eq!(regs_storage[2], 0x10000 + (s.len() - 1) as u32);
    }

    #[test]
    fn wasm2c_nested_host_error_does_not_poison_outer_trap() {
        let _guard = TEST_LOCK.lock().unwrap();
        let cache = build_cache_dir();
        let so_path = cache.join("sims_guest.x86_64.so");
        let meta_path = cache.join("sims_guest.meta.json");
        assert!(so_path.is_file() && meta_path.is_file());

        let meta = RuntimeMetadata::load(&meta_path).unwrap();
        let empty_imports = PreparedImports {
            bindings: Vec::new(),
            aliases: Vec::new(),
            trap_slot: meta.tramp_base,
        };
        let shared = SharedGuestMemory::new((4usize << 30) + (64usize << 20)).unwrap();
        populate_func_table(&shared, &meta);

        let lib = Wasm2cGuestLib::load(&so_path, &shared, false).unwrap();

        struct ReentrantState {
            lib: *const Wasm2cGuestLib,
            handle: *mut crate::wasm2c_backend::SimsGuestThread,
            ctx: *mut SimsGuestCtx,
            uncommitted_sp: u32,
            triggered: bool,
            inner_rc: i32,
        }

        unsafe extern "C" fn reentrant_block_trace(ud: *mut c_void, _va: u32) -> i32 {
            let st = &mut *(ud as *mut ReentrantState);
            if !st.triggered {
                st.triggered = true;
                // Trigger an inner host error (unknown VA -> trap slot 0 -> dummy_dispatch returns -1).
                let lib = &*st.lib;
                st.inner_rc = lib.run_at(st.handle, 0xdead_beef);
                // Now poison outer ESP so the very next load in outer `0x005b8dba` hits guard-page SIGSEGV OOB.
                *(*st.ctx).regs[4] = st.uncommitted_sp;
            }
            0
        }

        let uncommitted_sp = (shared.committed_bytes() as u32) + 0x20000;
        let mut st = ReentrantState {
            lib: &*lib as *const Wasm2cGuestLib,
            handle: std::ptr::null_mut(),
            ctx: std::ptr::null_mut(),
            uncommitted_sp,
            triggered: false,
            inner_rc: 0,
        };
        let cbs = SimsHostCallbacks {
            dispatch: dummy_dispatch,
            block_trace: reentrant_block_trace,
            native_kernel: dummy_native_kernel,
            grow_memory: dummy_grow_mem,
        };
        let mut init_regs = [0i32; 16];
        init_regs[4] = 0x00ef_e000u32 as i32;
        let (handle, ctx) = unsafe {
            lib.create_thread(
                &shared,
                &meta,
                &empty_imports,
                &init_regs,
                1,
                (&mut st as *mut ReentrantState) as *mut c_void,
                &cbs,
            )
            .unwrap()
        };
        st.handle = handle;
        st.ctx = ctx;

        // Place a 260-byte string so `0x005b8dba` enters the slow block with `blockTrace` checkpoint.
        let str_va: u32 = 0x00d8_0000;
        let mut long_s = vec![b'X'; 260];
        long_s.push(0);
        shared.write_bytes(str_va, &long_s).unwrap();
        let stack_va: u32 = 0x00ef_d000;

        let mut outer_trap = None;
        for _ in 0..40_000 {
            shared.write_u32(stack_va, 0x0040_1234).unwrap();
            shared.write_u32(stack_va + 4, str_va).unwrap();
            let rc = unsafe {
                *(*ctx).regs[4] = stack_va;
                *(*ctx).regs[13] = 0;
                *(*ctx).regs[14] = 0;
                lib.run_at(handle, 0x005b_8dba)
            };
            if st.triggered {
                outer_trap = Some(rc);
                break;
            }
            assert_eq!(rc, SIMS_EXEC_OK);
        }

        assert!(st.triggered, "expected blockTrace checkpoint to fire");
        assert_eq!(
            st.inner_rc,
            crate::wasm2c_backend::SIMS_EXEC_HOST_ERROR,
            "inner run_at must return SIMS_EXEC_HOST_ERROR (-1)"
        );
        assert_eq!(
            outer_trap,
            Some(1),
            "outer run_at must report genuine WASM_RT_TRAP_OOB (1), NOT poisoned SIMS_EXEC_HOST_ERROR (-1); got {outer_trap:?}"
        );

        lib.set_overrides_enabled_live(true);
        unsafe { lib.destroy_thread(handle) };
    }

    #[test]
    fn wasm2c_call_guest_trampoline_matches_direct_run_at() {
        let _guard = TEST_LOCK.lock().unwrap();
        let cache = build_cache_dir();
        let so_path = cache.join("sims_guest.x86_64.so");
        let meta_path = cache.join("sims_guest.meta.json");
        assert!(so_path.is_file() && meta_path.is_file());

        let meta = RuntimeMetadata::load(&meta_path).unwrap();
        let empty_imports = PreparedImports {
            bindings: Vec::new(),
            aliases: Vec::new(),
            trap_slot: meta.tramp_base,
        };
        let shared = SharedGuestMemory::new((4usize << 30) + (64usize << 20)).unwrap();
        populate_func_table(&shared, &meta);

        let lib = Wasm2cGuestLib::load(&so_path, &shared, true).unwrap();
        let mut ud: (*mut SimsGuestCtx, usize) = (std::ptr::null_mut(), shared.committed_bytes());
        let cbs = SimsHostCallbacks {
            dispatch: dummy_dispatch,
            block_trace: dummy_block_trace,
            native_kernel: dummy_native_kernel,
            grow_memory: dummy_grow_mem,
        };
        let mut init_regs = [0i32; 16];
        init_regs[4] = 0x00ef_e000u32 as i32;
        let (handle, ctx) = unsafe {
            lib.create_thread(
                &shared,
                &meta,
                &empty_imports,
                &init_regs,
                1,
                (&mut ud as *mut _) as *mut c_void,
                &cbs,
            )
            .unwrap()
        };
        ud.0 = ctx;
        let _ = ud.0;

        let str_va: u32 = 0x00d8_0400;
        let stack_va: u32 = 0x00ef_d400;
        let fake_ret: u32 = 0x0040_7777;
        shared.write_bytes(str_va, b"CallGuestVerify\0").unwrap();
        shared.write_u32(stack_va, fake_ret).unwrap();
        shared.write_u32(stack_va + 4, str_va).unwrap();

        // 1. Direct `run_at(0x005b8dba)` reference result.
        let direct = unsafe {
            *(*ctx).regs[4] = stack_va;
            *(*ctx).regs[13] = 0;
            *(*ctx).regs[14] = 0;
            assert_eq!(lib.run_at(handle, 0x005b_8dba), SIMS_EXEC_OK);
            (*(*ctx).regs[0], *(*ctx).regs[4], *(*ctx).regs[14])
        };

        // 2. Invoke via `ctx->call_guest(ctx->guest_instance, va)` (same pointer backing `CALL_GUEST(va)`).
        let call_guest_fn = unsafe { (*ctx).call_guest.expect("ctx.call_guest must be populated") };
        shared.write_u32(stack_va, fake_ret).unwrap();
        shared.write_u32(stack_va + 4, str_va).unwrap();
        let via_call_guest = unsafe {
            *(*ctx).regs[0] = 0;
            *(*ctx).regs[4] = stack_va;
            *(*ctx).regs[13] = 0;
            *(*ctx).regs[14] = 0;
            call_guest_fn((*ctx).guest_instance, 0x005b_8dba);
            (*(*ctx).regs[0], *(*ctx).regs[4], *(*ctx).regs[14])
        };

        assert_eq!(via_call_guest, direct);
        assert_ne!(via_call_guest.0, 0);
        assert_eq!(via_call_guest.1, stack_va + 4);
        assert_eq!(via_call_guest.2, fake_ret);

        unsafe { lib.destroy_thread(handle) };
    }

    #[test]
    fn wasmtime_vs_wasm2c_m2_sprite_and_zspan_overrides_differential() {
        use crate::wasm2c_backend::{
            overrides_reset_stats, overrides_set_force_orig, overrides_stats,
        };

        let _guard = TEST_LOCK.lock().unwrap();
        let cache = build_cache_dir();
        let so_path = cache.join("sims_guest.x86_64.so");
        let cwasm_path = cache.join("sims_guest.x86_64.cwasm");
        let meta_path = cache.join("sims_guest.meta.json");
        assert!(
            so_path.is_file() && cwasm_path.is_file() && meta_path.is_file(),
            "Required artifacts missing in {}",
            cache.display()
        );

        let meta = RuntimeMetadata::load(&meta_path).expect("load sims_guest.meta.json");
        let empty_imports = PreparedImports {
            bindings: Vec::new(),
            aliases: Vec::new(),
            trap_slot: meta.tramp_base,
        };

        // 1. Setup Wasmtime reference instance.
        let wt_mem = SharedGuestMemory::new((4usize << 30) + (64usize << 20)).unwrap();
        populate_func_table(&wt_mem, &meta);
        let mut cfg = Config::new();
        cfg.with_host_memory(Arc::new(SharedMemoryCreator::new(Arc::clone(&wt_mem))));
        let engine = Engine::new(&cfg).unwrap();
        let module = unsafe { Module::deserialize_file(&engine, &cwasm_path) }
            .expect("deserialize sims_guest.x86_64.cwasm");

        let mut store = Store::new(&engine, ());
        let memory =
            Memory::new(&mut store, MemoryType::new(INITIAL_PAGES, Some(MAX_PAGES)).unwrap())
                .unwrap();
        wt_mem.sync_store_memory(store.as_context_mut(), &memory).unwrap();
        let table_len = meta.tramp_base + TRAMPOLINE_CAPACITY;
        let table = Table::new(
            &mut store,
            TableType::new(RefType::FUNCREF, table_len, None).unwrap(),
            Ref::Func(None),
        )
        .unwrap();

        let mut init_vals = [0i32; 16];
        init_vals[4] = 0x00ef_f000u32 as i32;
        init_vals[9] = 7;
        let mut regs_vec = Vec::with_capacity(16);
        for (i, &_name) in REGISTER_NAMES.iter().enumerate() {
            let g = Global::new(
                &mut store,
                GlobalType::new(ValType::I32, Mutability::Var),
                Val::I32(init_vals[i]),
            )
            .unwrap();
            regs_vec.push(g);
        }
        let regs_imp: [Global; 16] = regs_vec.try_into().unwrap();
        let mut linker = Linker::new(&engine);
        linker.define(&store, "env", "memory", memory).unwrap();
        linker.define(&store, "env", "table", table).unwrap();
        for (i, &name) in REGISTER_NAMES.iter().enumerate() {
            linker.define(&store, "env", name, regs_imp[i]).unwrap();
        }
        let disp = Func::wrap(&mut store, |_slot: i32| -> wasmtime::Result<()> {
            Err(wasmtime::Error::msg("unexpected dispatch"))
        });
        let bt = Func::wrap(&mut store, |_va: i32| -> wasmtime::Result<()> { Ok(()) });
        let nk = Func::wrap(&mut store, |_op: i32, _a0: i32, _a1: i32, _a2: i32| -> i32 { 0 });
        linker.define(&store, "env", "dispatch", disp).unwrap();
        linker.define(&store, "env", "blockTrace", bt).unwrap();
        linker.define(&store, "env", "nativeKernel", nk).unwrap();
        let inst = linker.instantiate(&mut store, &module).unwrap();
        let wt_regs =
            resolve_register_globals(store.as_context_mut(), &inst, regs_imp, init_vals).unwrap();
        attach_imports(store.as_context_mut(), &table, &empty_imports).unwrap();
        let wt_run_at = inst.get_typed_func::<i32, ()>(&mut store, "runAt").unwrap();

        // 2. Setup wasm2c instance.
        let w2c_mem = SharedGuestMemory::new((4usize << 30) + (64usize << 20)).unwrap();
        populate_func_table(&w2c_mem, &meta);
        let lib = Wasm2cGuestLib::load(&so_path, &w2c_mem, true).expect("load sims_guest.x86_64.so");
        let slot_vas = lib.override_slot_vas();
        for &va in &[
            0x005b_8dba,
            0x004b_6f85,
            0x004b_738d,
            0x004b_7808,
            0x0049_f7a1,
            0x0049_fac2,
            0x004b_cef1,
            0x004b_d1e9,
            0x0049_911a,
            0x005c_ddcf,
            0x004b_d781,
        ] {
            assert!(
                slot_vas.contains(&va),
                "hook slot 0x{va:08x} missing in sims_guest.x86_64.so"
            );
        }
        assert_eq!(lib.registered_overrides, 11, "all 11 C overrides must register");

        let mut ud: (*mut SimsGuestCtx, usize) = (std::ptr::null_mut(), w2c_mem.committed_bytes());
        let cbs = SimsHostCallbacks {
            dispatch: dummy_dispatch,
            block_trace: dummy_block_trace,
            native_kernel: dummy_native_kernel,
            grow_memory: dummy_grow_mem,
        };
        let (handle, ctx) = unsafe {
            lib.create_thread(
                &w2c_mem,
                &meta,
                &empty_imports,
                &init_vals,
                1,
                (&mut ud as *mut _) as *mut c_void,
                &cbs,
            )
            .expect("create wasm2c thread")
        };
        ud.0 = ctx;
        let _ = ud.0;

        const WORK_BASE: u32 = 0x00d0_0000;
        const WORK_LEN: usize = 0x0008_0000; // 512 KiB arena
        const STACK_VA: u32 = 0x00ef_c000;
        const FAKE_RET: u32 = 0x0040_5555;

        let put_u8 = |mem: &SharedGuestMemory, a: u32, v: u8| mem.write_bytes(a, &[v]).unwrap();
        let put_u16 =
            |mem: &SharedGuestMemory, a: u32, v: u16| mem.write_bytes(a, &v.to_le_bytes()).unwrap();
        let put_u32 = |mem: &SharedGuestMemory, a: u32, v: u32| mem.write_u32(a, v).unwrap();
        let put_u64 =
            |mem: &SharedGuestMemory, a: u32, v: u64| mem.write_bytes(a, &v.to_le_bytes()).unwrap();

        let seed_shared_tables = |mem: &SharedGuestMemory| {
            // Zero work arena
            let zeros = vec![0u8; WORK_LEN];
            mem.write_bytes(WORK_BASE, &zeros).unwrap();
            // Clear scratch buffers used by 0x004b7808, 0x004bcef1, and 0x004bd1e9/0x004bd781
            let z400 = vec![0u8; 0x400];
            mem.write_bytes(0x006c_74cc, &z400[..0x300]).unwrap();
            mem.write_bytes(0x006f_0300, &z400[..0x300]).unwrap();
            mem.write_bytes(0x006f_0678, &z400).unwrap();

            // 32x32x32 RGB565 Alpha-Blend LUT (`0x006e5e5c`, 32768 B) for 0x004bd1e9, 0x004bd781, 0x0049911a
            let mut alut = vec![0u8; 0x8000];
            for a in 0..32usize {
                for fg in 0..32usize {
                    for bg in 0..32usize {
                        alut[(a << 10) | (fg << 5) | bg] = (((fg * a) + (bg * (31 - a))) / 31) as u8;
                    }
                }
            }
            mem.write_bytes(0x006e_5e5c, &alut).unwrap();
            // Enable flag for 0x005cddcf (`cGZDirtyRectList::AddRect`)
            put_u32(mem, 0x006d_6184, 1);

            // .rdata float/double constants for 0x004b7808
            put_u64(mem, 0x0066_83b0, 255.0f64.to_bits());
            put_u64(mem, 0x0066_7270, 0.5f64.to_bits());
            put_u32(mem, 0x0066_6748, 1.0f32.to_bits());

            // Vtables for 0x004b7808 (SPR2 0x668958 + Raw 0x668970)
            put_u32(mem, 0x0066_8958 + 0x08, 0x004b_a5c5);
            put_u32(mem, 0x0066_8958 + 0x0c, 0x004b_a71b);
            put_u32(mem, 0x0066_8970 + 0x08, 0x0049_badc);
            put_u32(mem, 0x0066_8970 + 0x0c, 0x0049_baf0);

            // Shade LUT (`0x6c66ec` + `0x6edef8..0x6ef198`)
            put_u8(mem, 0x006c_66ec, 2);
            let mut lut = vec![0u8; 0x12a0];
            for s in 0..32usize {
                for b in 0..32usize {
                    lut[(s << 5) + b] = ((b * (s + 1)) >> 5) as u8;
                }
                for g in 0..64usize {
                    lut[0x0400 + (s << 6) + g] = ((g * (s + 1)) >> 5) as u8;
                }
                for r in 0..32usize {
                    lut[0x0c00 + (s << 5) + r] = ((r * (s + 1)) >> 5) as u8;
                }
            }
            for b in 0..32usize {
                lut[0x1000 + b] = b as u8;
            }
            for g in 0..64usize {
                let gv = ((g as u16) << 5).to_le_bytes();
                lut[0x1020 + g * 2] = gv[0];
                lut[0x1020 + g * 2 + 1] = gv[1];
            }
            for r in 0..32usize {
                let rv = ((r as u16) << 11).to_le_bytes();
                lut[0x10a0 + r * 2] = rv[0];
                lut[0x10a0 + r * 2 + 1] = rv[1];
            }
            mem.write_bytes(0x006e_def8, &lut).unwrap();
        };

        let setup_shaded_sprite = |mem: &SharedGuestMemory, shade_bias: i32, g_shift: u8| -> (u32, Vec<u32>) {
            seed_shared_tables(mem);
            put_u8(mem, 0x006c_66ec, g_shift);
            let c_desc = WORK_BASE + 0x100;
            let z_desc = WORK_BASE + 0x110;
            let a_desc = WORK_BASE + 0x120;
            let clip_va = WORK_BASE + 0x130;
            let pal_va = WORK_BASE + 0x200;
            let row_z_va = WORK_BASE + 0x700;
            let spr_va = WORK_BASE + 0x1000;
            let c_buf = WORK_BASE + 0x4000;
            let z_buf = WORK_BASE + 0x8000;
            let a_buf = WORK_BASE + 0xc000;

            let pitch_px = 32u32;
            put_u32(mem, c_desc, c_buf);
            put_u32(mem, c_desc + 4, pitch_px);
            put_u32(mem, z_desc, z_buf);
            put_u32(mem, z_desc + 4, pitch_px);
            put_u32(mem, a_desc, a_buf);
            put_u32(mem, a_desc + 4, pitch_px);

            put_u32(mem, clip_va, 2); // left
            put_u32(mem, clip_va + 4, 1); // top
            put_u32(mem, clip_va + 8, 3); // right
            put_u32(mem, clip_va + 12, 1); // bottom

            for i in 0..256u32 {
                let rgb = ((i * 37) & 0xff)
                    | (((i * 73) & 0xff) << 8)
                    | (((i * 113) & 0xff) << 16);
                put_u32(mem, pal_va + i * 4, rgb);
            }
            for r in 0..8u32 {
                put_u32(mem, row_z_va + r * 4, 100 + r * 20);
            }
            let mut buf16 = vec![0u8; 32 * 8 * 2];
            for i in 0..(32 * 8) {
                let zv = (if i % 3 == 0 { 110u16 } else { 300u16 }).to_le_bytes();
                buf16[i * 2] = zv[0];
                buf16[i * 2 + 1] = zv[1];
            }
            mem.write_bytes(z_buf, &buf16).unwrap();
            let mut abuf = vec![0u8; 32 * 8];
            for (i, b) in abuf.iter_mut().enumerate() {
                *b = ((i * 29 + 17) & 0xff) as u8;
            }
            mem.write_bytes(a_buf, &abuf).unwrap();

            // Build RLE sprite (width=24, height=5)
            put_u16(mem, spr_va, 24);
            put_u16(mem, spr_va + 2, 5);
            let mut p = spr_va + 0x10;
            // Row 0 (clipped by top=1 in clipped mode): total len = 6 bytes (hdr + 4)
            put_u16(mem, p, 0x0000 | 6);
            p += 2;
            put_u16(mem, p, 0xc000 | 2);
            p += 2;
            put_u8(mem, p, 5);
            put_u8(mem, p + 1, 6);
            p += 2;
            // Row 1: skip 1 px, then 19-px run (exercises 16-px NEON clamp + 3-px tail + pad!)
            put_u16(mem, p, 0x0000 | 26);
            p += 2;
            put_u16(mem, p, 0x6000 | 1);
            p += 2;
            put_u16(mem, p, 0xc000 | 19);
            p += 2;
            for j in 0..19u8 {
                put_u8(mem, p + u32::from(j), j.wrapping_mul(11));
            }
            p += 20; // 19 + 1 pad
            // SkipRows(1) -> skips Row 2
            put_u16(mem, p, 0x8000 | 1);
            p += 2;
            // Row 3: 5-px run
            put_u16(mem, p, 0x0000 | 10);
            p += 2;
            put_u16(mem, p, 0xc000 | 5);
            p += 2;
            for j in 0..5u8 {
                put_u8(mem, p + u32::from(j), j + 40);
            }
            p += 6;
            // Row 4 (clipped by bottom=1 in clipped mode)
            put_u16(mem, p, 0x0000 | 6);
            p += 2;
            put_u16(mem, p, 0xc000 | 2);
            p += 2;
            put_u8(mem, p, 7);
            put_u8(mem, p + 1, 8);
            p += 2;
            put_u16(mem, p, 0xa000);

            (
                clip_va,
                vec![
                    c_desc,
                    z_desc,
                    spr_va,
                    a_desc,
                    shade_bias as u32,
                    pal_va,
                    15,
                    row_z_va,
                ],
            )
        };

        let setup_pal16_sprite = |mem: &SharedGuestMemory| -> (u32, Vec<u32>) {
            seed_shared_tables(mem);
            let c_desc = WORK_BASE + 0x100;
            let z_desc = WORK_BASE + 0x110;
            let clip_va = WORK_BASE + 0x130;
            let pal_va = WORK_BASE + 0x200;
            let row_z_va = WORK_BASE + 0x700;
            let spr_va = WORK_BASE + 0x1000;
            let c_buf = WORK_BASE + 0x4000;
            let z_buf = WORK_BASE + 0x8000;

            let pitch_px = 32u32;
            put_u32(mem, c_desc, c_buf);
            put_u32(mem, c_desc + 4, pitch_px);
            put_u32(mem, z_desc, z_buf);
            put_u32(mem, z_desc + 4, pitch_px);
            put_u32(mem, clip_va, 2);
            put_u32(mem, clip_va + 4, 1);
            put_u32(mem, clip_va + 8, 2);
            put_u32(mem, clip_va + 12, 1);

            for i in 0..256u32 {
                put_u16(mem, pal_va + i * 2, ((i * 0x0213) ^ 0x1234) as u16);
            }
            for r in 0..6u32 {
                put_u32(mem, row_z_va + r * 4, 200 + r * 15);
            }
            put_u16(mem, spr_va, 20);
            put_u16(mem, spr_va + 2, 4);
            let mut p = spr_va + 0x10;
            // Row 0 (top-clipped in clipped mode)
            put_u16(mem, p, 0x0000 | 6);
            p += 2;
            put_u16(mem, p, 0xc000 | 2);
            p += 2;
            put_u8(mem, p, 1);
            put_u8(mem, p + 1, 2);
            p += 2;
            // Row 1: skip 1, run 17 (NEON fill + 8x unroll + tail!)
            put_u16(mem, p, 0x0000 | 24);
            p += 2;
            put_u16(mem, p, 0x6000 | 1);
            p += 2;
            put_u16(mem, p, 0xc000 | 17);
            p += 2;
            for j in 0..17u8 {
                put_u8(mem, p + u32::from(j), j * 7 + 3);
            }
            p += 18;
            // SkipRows(1)
            put_u16(mem, p, 0x8000 | 1);
            p += 2;
            // Row 3 (bottom-clipped in clipped mode)
            put_u16(mem, p, 0x0000 | 6);
            p += 2;
            put_u16(mem, p, 0xc000 | 2);
            p += 2;
            put_u8(mem, p, 9);
            put_u8(mem, p + 1, 10);
            p += 2;
            put_u16(mem, p, 0xa000);

            (clip_va, vec![c_desc, z_desc, spr_va, pal_va, 25, row_z_va])
        };

        let setup_cutout = |mem: &SharedGuestMemory, alpha_raw: bool, force_bad_vt: bool| -> Vec<u32> {
            seed_shared_tables(mem);
            let rle_c = WORK_BASE + 0x100;
            let rle_z = WORK_BASE + 0x140;
            let rle_a = WORK_BASE + 0x180;
            let clip_va = WORK_BASE + 0x200;
            let shade_ctx = WORK_BASE + 0x240;
            let z_obj = WORK_BASE + 0x300;
            let row_tbl = WORK_BASE + 0x340;
            let pal_va = WORK_BASE + 0x500;
            let z_lut_va = WORK_BASE + 0xa00;
            let c_buf = WORK_BASE + 0x4000;
            let z_buf = WORK_BASE + 0x8000;
            let raw_a_buf = WORK_BASE + 0xc000;
            let z_stream = WORK_BASE + 0x10000;
            let c_stream = WORK_BASE + 0x11000;
            let a_stream = WORK_BASE + 0x12000;

            let width = 26i32;
            let height = 4i32;
            let pitch_px = 32i32;
            put_u32(mem, clip_va, 1); // left
            put_u32(mem, clip_va + 4, 1); // top
            put_u32(mem, clip_va + 8, 2); // right (x_end = 24)
            put_u32(mem, clip_va + 12, 0); // bottom (rows = 3)

            put_u32(mem, shade_ctx + 0x20, 1); // zoom = 1
            put_u32(mem, shade_ctx + 0x24, 20); // ctx_y_off
            put_u32(mem, shade_ctx + 0x28, 10); // ctx_z_add
            put_u8(mem, shade_ctx + 0x34, 0);
            put_u32(mem, shade_ctx + 0x44, z_obj);
            put_u32(mem, shade_ctx + 0x48, 0.25f32.to_bits());
            put_u32(mem, z_obj + (3 - 1) * 4 + 4, row_tbl);
            for idx in 0..64u32 {
                put_u16(mem, row_tbl + idx * 2, (idx * 5) as u16);
            }
            for i in 0..256u32 {
                let rgb = ((i * 19) & 0xff)
                    | (((i * 41) & 0xff) << 8)
                    | (((i * 83) & 0xff) << 16);
                put_u32(mem, pal_va + 0x20 + i * 4, rgb);
            }
            for i in 0..32u32 {
                put_u16(mem, z_lut_va + i * 2, (i * 3) as u16);
            }
            let mut zinit = vec![0u8; 32 * 4 * 2];
            for i in 0..(32 * 4) {
                let v = (if i % 4 == 0 { 50u16 } else { 500u16 }).to_le_bytes();
                zinit[i * 2] = v[0];
                zinit[i * 2 + 1] = v[1];
            }
            mem.write_bytes(z_buf, &zinit).unwrap();

            // Build SPR2 streams for 4 rows:
            // Row 0: skipped by clip_top=1
            // Row 1: empty row (cmd 4, no pixels -> al=0 -> skips c & a!)
            // Row 2: 18 px of 0xff (NEON all-0xff skip!) + 6 px of 0x00 (active!)
            // Row 3: 24 px of 0x00 (active!)
            let z_bytes: Vec<u8> = vec![
                // Row 0: row_hdr(6 B total), fill(2, 4, 0x00)
                4, 6, 2, 4, 0, 0,
                // Row 1: empty row
                4, 2,
                // Row 2: fill(2, 18, 0xff), fill(2, 6, 0x00)
                4, 2, 2, 18, 0xff, 0, 2, 6, 0x00, 0,
                // Row 3: fill(2, 24, 0x00), end(5)
                4, 2, 2, 24, 0x00, 0, 5, 0,
            ];
            let mut c_bytes: Vec<u8> = vec![4, 6, 2, 4, 1, 0, 4, 2, 4, 2, 3, 24];
            for x in 0..24u8 {
                c_bytes.push(x * 9 + 1);
            }
            c_bytes.extend_from_slice(&[4, 2, 3, 24]);
            for x in 0..24u8 {
                c_bytes.push(x * 5 + 7);
            }
            c_bytes.extend_from_slice(&[5, 0]);

            mem.write_bytes(z_stream, &z_bytes).unwrap();
            mem.write_bytes(c_stream, &c_bytes).unwrap();

            put_u32(mem, rle_z, if force_bad_vt { 0x0066_0000 } else { 0x0066_8958 });
            put_u32(mem, rle_z + 0x08, z_stream);
            put_u32(mem, rle_c, 0x0066_8958);
            put_u32(mem, rle_c + 0x08, c_stream);

            if alpha_raw {
                let mut a_raw = vec![0u8; 32 * 4];
                for (i, b) in a_raw.iter_mut().enumerate() {
                    *b = ((i * 31) & 0xff) as u8;
                }
                mem.write_bytes(raw_a_buf, &a_raw).unwrap();
                put_u32(mem, rle_a, 0x0066_8970);
                put_u32(mem, rle_a + 0x08, raw_a_buf);
                put_u32(mem, rle_a + 0x0c, 32);
            } else {
                let mut a_bytes: Vec<u8> = vec![4, 6, 2, 4, 10, 0, 4, 2, 4, 2, 3, 24];
                for x in 0..24u8 {
                    a_bytes.push(x * 10);
                }
                a_bytes.extend_from_slice(&[4, 2, 2, 24, 0x80, 0, 5, 0]);
                mem.write_bytes(a_stream, &a_bytes).unwrap();
                put_u32(mem, rle_a, 0x0066_8958);
                put_u32(mem, rle_a + 0x08, a_stream);
            }

            vec![
                0,
                5,
                width as u32,
                height as u32,
                rle_c,
                pal_va,
                rle_z,
                rle_a,
                c_buf,
                pitch_px as u32,
                z_buf,
                pitch_px as u32,
                clip_va,
                z_lut_va,
                shade_ctx,
            ]
        };

        let setup_iso_zspan = |mem: &SharedGuestMemory, count: i32, stride: i32| -> (u32, u32, Vec<u32>) {
            seed_shared_tables(mem);
            // Seed 0x006f0678..0x006f090c (0x294 bytes) with non-zero pattern so mask zeroing
            // and partial [0..count) vs preserved [count..160) scratch behavior are tested.
            let mut scratch_seed = vec![0u8; 0x294];
            for (idx, b) in scratch_seed.iter_mut().enumerate() {
                *b = ((idx.wrapping_mul(37) ^ 0xa5) & 0xff) as u8;
            }
            mem.write_bytes(0x006f_0678, &scratch_seed).unwrap();
            let pal_va = WORK_BASE + 0x200;
            let z_lut_va = WORK_BASE + 0x500;
            let src_va = WORK_BASE + 0x1000;
            let dst_c_start = WORK_BASE + 0x4000;
            let dst_z_start = WORK_BASE + 0x5000;

            for i in 0..256u32 {
                put_u16(mem, pal_va + i * 2, ((i * 0x0135) ^ 0x4321) as u16);
                let zv = ((i as i16).wrapping_sub(64)).wrapping_mul(3) as u16;
                put_u16(mem, z_lut_va + i * 2, zv);
            }
            for i in 0..200u32 {
                put_u16(mem, dst_c_start + i * 2, 0x1111);
                put_u16(mem, dst_z_start + i * 2, if i % 3 == 0 { 50 } else { 500 });
            }
            let start_src = if stride < 0 { src_va + 0x800 } else { src_va };
            for k in 0..count {
                let p = (start_src as i64 + (k as i64) * (stride as i64)) as u32;
                put_u8(mem, p, ((k * 7 + 10) & 0xff) as u8);
                put_u8(mem, p + 1, ((k * 13 + 5) & 0xff) as u8);
            }
            let dst_c_right = dst_c_start + ((count as u32) - 1) * 2;
            let dst_z_right = dst_z_start + ((count as u32) - 1) * 2;
            (
                dst_c_start,
                dst_z_start,
                vec![
                    count as u32,
                    start_src,
                    dst_c_right,
                    dst_z_right,
                    pal_va,
                    120,
                    z_lut_va,
                    stride as u32,
                ],
            )
        };

        let mut run_wt_fn_ext = |va: u32, args: &[u32], init_ecx: u32, init_edx: u32, init_flags: u32| -> (u32, u32, u8, [u32; 4], Vec<u8>, Vec<u8>) {
            wt_mem.write_u32(STACK_VA, FAKE_RET).unwrap();
            for (i, &a) in args.iter().enumerate() {
                wt_mem.write_u32(STACK_VA + 4 + (i as u32) * 4, a).unwrap();
            }
            let mut sctx = store.as_context_mut();
            wt_regs[0].set(&mut sctx, Val::I32(0x1122_3300u32 as i32)).unwrap();
            wt_regs[1].set(&mut sctx, Val::I32(init_ecx as i32)).unwrap();
            wt_regs[2].set(&mut sctx, Val::I32(init_edx as i32)).unwrap();
            wt_regs[3].set(&mut sctx, Val::I32(0x1357_9bdfu32 as i32)).unwrap();
            wt_regs[4].set(&mut sctx, Val::I32(STACK_VA as i32)).unwrap();
            wt_regs[5].set(&mut sctx, Val::I32(0x2468_ace0u32 as i32)).unwrap();
            wt_regs[6].set(&mut sctx, Val::I32(0x3579_bdf1u32 as i32)).unwrap();
            wt_regs[7].set(&mut sctx, Val::I32(0x468a_ce02u32 as i32)).unwrap();
            wt_regs[8].set(&mut sctx, Val::I32(init_flags as i32)).unwrap();
            wt_regs[13].set(&mut sctx, Val::I32(0)).unwrap();
            wt_regs[14].set(&mut sctx, Val::I32(0)).unwrap();
            wt_run_at.call(&mut store, va as i32).expect("wt runAt");
            let mut sctx = store.as_context_mut();
            let mut arena = vec![0u8; WORK_LEN];
            let wt_hm = crate::host_memory::HostMemory::new(Arc::clone(&wt_mem));
            sims_runtime::GuestMemory::read(&wt_hm, WORK_BASE, &mut arena).unwrap();
            let mut zspan_scratch = vec![0u8; 0x3d4];
            sims_runtime::GuestMemory::read(&wt_hm, 0x006f_0678, &mut zspan_scratch).unwrap();
            (
                wt_regs[4].get(&mut sctx).unwrap_i32() as u32,
                wt_regs[14].get(&mut sctx).unwrap_i32() as u32,
                (wt_regs[0].get(&mut sctx).unwrap_i32() as u32 & 0xff) as u8,
                [
                    wt_regs[3].get(&mut sctx).unwrap_i32() as u32,
                    wt_regs[5].get(&mut sctx).unwrap_i32() as u32,
                    wt_regs[6].get(&mut sctx).unwrap_i32() as u32,
                    wt_regs[7].get(&mut sctx).unwrap_i32() as u32,
                ],
                arena,
                zspan_scratch,
            )
        };
        let run_w2c_fn_ext = |va: u32, args: &[u32], init_ecx: u32, init_edx: u32, init_flags: u32| -> (u32, u32, u8, [u32; 4], Vec<u8>, Vec<u8>) {
            w2c_mem.write_u32(STACK_VA, FAKE_RET).unwrap();
            for (i, &a) in args.iter().enumerate() {
                w2c_mem.write_u32(STACK_VA + 4 + (i as u32) * 4, a).unwrap();
            }
            unsafe {
                *(*ctx).regs[0] = 0x1122_3300u32;
                *(*ctx).regs[1] = init_ecx;
                *(*ctx).regs[2] = init_edx;
                *(*ctx).regs[3] = 0x1357_9bdfu32;
                *(*ctx).regs[4] = STACK_VA;
                *(*ctx).regs[5] = 0x2468_ace0u32;
                *(*ctx).regs[6] = 0x3579_bdf1u32;
                *(*ctx).regs[7] = 0x468a_ce02u32;
                *(*ctx).regs[8] = init_flags;
                *(*ctx).regs[13] = 0;
                *(*ctx).regs[14] = 0;
                let rc = lib.run_at(handle, va);
                assert_eq!(rc, SIMS_EXEC_OK, "wasm2c run_at(0x{va:08x}) failed: {}", lib.trap_str(rc));
                let mut arena = vec![0u8; WORK_LEN];
                let w2c_hm = crate::host_memory::HostMemory::new(Arc::clone(&w2c_mem));
                sims_runtime::GuestMemory::read(&w2c_hm, WORK_BASE, &mut arena).unwrap();
                let mut zspan_scratch = vec![0u8; 0x3d4];
                sims_runtime::GuestMemory::read(&w2c_hm, 0x006f_0678, &mut zspan_scratch).unwrap();
                (
                    *(*ctx).regs[4],
                    *(*ctx).regs[14],
                    (*(*ctx).regs[0] & 0xff) as u8,
                    [
                        *(*ctx).regs[3],
                        *(*ctx).regs[5],
                        *(*ctx).regs[6],
                        *(*ctx).regs[7],
                    ],
                    arena,
                    zspan_scratch,
                )
            }
        };
        let run_w2c_fn_flags = |va: u32, args: &[u32], init_flags: u32| -> (u32, u32, [u32; 4], Vec<u8>, Vec<u8>) {
            let (esp, ret, _al, regs, arena, scratch) = run_w2c_fn_ext(va, args, 0, 0, init_flags);
            (esp, ret, regs, arena, scratch)
        };
        let run_w2c_fn = |va: u32, args: &[u32]| run_w2c_fn_flags(va, args, 0);

        let mut run_all_cases = |mode_label: &str, expect_hits: bool, expect_fbs: bool| {
            macro_rules! run_wt_fn {
                ($va:expr, $args:expr) => {{
                    let (esp, ret, _al, regs, arena, scratch) = run_wt_fn_ext($va, $args, 0, 0, 0);
                    (esp, ret, regs, arena, scratch)
                }};
                ($va:expr, $args:expr, $flags:expr) => {{
                    let (esp, ret, _al, regs, arena, scratch) = run_wt_fn_ext($va, $args, 0, 0, $flags);
                    (esp, ret, regs, arena, scratch)
                }};
            }
            overrides_reset_stats();

            // 1. 0x004b6f85 (unclipped shaded) fast + shade_bias=i32::MAX wrap + fallback (g_shift=1)
            let (_, args_4b6f85_ok) = setup_shaded_sprite(&wt_mem, -12, 2);
            let (_, args_4b6f85_ok_w) = setup_shaded_sprite(&w2c_mem, -12, 2);
            assert_eq!(run_w2c_fn(0x004b_6f85, &args_4b6f85_ok_w), run_wt_fn!(0x004b_6f85, &args_4b6f85_ok), "{mode_label}: 0x004b6f85 ok");
            let (_, args_4b6f85_max_wt) = setup_shaded_sprite(&wt_mem, i32::MAX, 2);
            let (_, args_4b6f85_max_w2c) = setup_shaded_sprite(&w2c_mem, i32::MAX, 2);
            assert_eq!(run_w2c_fn(0x004b_6f85, &args_4b6f85_max_w2c), run_wt_fn!(0x004b_6f85, &args_4b6f85_max_wt), "{mode_label}: 0x004b6f85 shade_bias=i32::MAX");
            let (_, args_4b6f85_fb) = setup_shaded_sprite(&wt_mem, 20, 1);
            let (_, args_4b6f85_fb_w) = setup_shaded_sprite(&w2c_mem, 20, 1);
            assert_eq!(run_w2c_fn(0x004b_6f85, &args_4b6f85_fb_w), run_wt_fn!(0x004b_6f85, &args_4b6f85_fb), "{mode_label}: 0x004b6f85 fb");

            // 2. 0x004b738d (clipped shaded) fast + fallback (g_shift=1)
            let (clip_wt, mut args_4b738d_ok) = setup_shaded_sprite(&wt_mem, 30, 2);
            args_4b738d_ok.push(clip_wt);
            let (clip_w2c, mut args_4b738d_ok_w) = setup_shaded_sprite(&w2c_mem, 30, 2);
            args_4b738d_ok_w.push(clip_w2c);
            assert_eq!(run_w2c_fn(0x004b_738d, &args_4b738d_ok_w), run_wt_fn!(0x004b_738d, &args_4b738d_ok), "{mode_label}: 0x004b738d ok");
            let (clip_fb_wt, mut args_4b738d_fb) = setup_shaded_sprite(&wt_mem, -40, 1);
            args_4b738d_fb.push(clip_fb_wt);
            let (clip_fb_w2c, mut args_4b738d_fb_w) = setup_shaded_sprite(&w2c_mem, -40, 1);
            args_4b738d_fb_w.push(clip_fb_w2c);
            assert_eq!(run_w2c_fn(0x004b_738d, &args_4b738d_fb_w), run_wt_fn!(0x004b_738d, &args_4b738d_fb), "{mode_label}: 0x004b738d fb");

            // 3. 0x004b7808 (SPR2 cutout shaded) fast (raw alpha + SPR2 alpha) + adversarial fallbacks
            let args_cut_raw_wt = setup_cutout(&wt_mem, true, false);
            let args_cut_raw_w2c = setup_cutout(&w2c_mem, true, false);
            assert_eq!(run_w2c_fn(0x004b_7808, &args_cut_raw_w2c), run_wt_fn!(0x004b_7808, &args_cut_raw_wt), "{mode_label}: 0x004b7808 raw alpha");
            let args_cut_spr2_wt = setup_cutout(&wt_mem, false, false);
            let args_cut_spr2_w2c = setup_cutout(&w2c_mem, false, false);
            assert_eq!(run_w2c_fn(0x004b_7808, &args_cut_spr2_w2c), run_wt_fn!(0x004b_7808, &args_cut_spr2_wt), "{mode_label}: 0x004b7808 spr2 alpha");
            let args_cut_fb_wt = setup_cutout(&wt_mem, true, true);
            let args_cut_fb_w2c = setup_cutout(&w2c_mem, true, true);
            // Note: bad vt would trap in both if called, so test valid fallback via negative clip_left instead:
            put_u32(&wt_mem, WORK_BASE + 0x200, (-1i32) as u32);
            put_u32(&w2c_mem, WORK_BASE + 0x200, (-1i32) as u32);
            put_u32(&wt_mem, WORK_BASE + 0x140, 0x0066_8958);
            put_u32(&w2c_mem, WORK_BASE + 0x140, 0x0066_8958);
            put_u32(&wt_mem, WORK_BASE + 0x200 + 4, 10); // clip_top >= y_end -> early exit
            put_u32(&w2c_mem, WORK_BASE + 0x200 + 4, 10);
            assert_eq!(run_w2c_fn(0x004b_7808, &args_cut_fb_w2c), run_wt_fn!(0x004b_7808, &args_cut_fb_wt), "{mode_label}: 0x004b7808 fb");

            // Adversarial 3a: z_idx == i32::MIN on r=1 must NOT segfault (must fallback cleanly to CALL_ORIG).
            // y_init=5, clip_top=1, r=1 -> y_cur=7. base_z_idx = ctx_y_off + 16.
            // Want base_z_idx - 7 == i32::MIN => ctx_y_off = (i32::MIN as u32).wrapping_sub(9).
            let args_cut_zmin_wt = setup_cutout(&wt_mem, false, false);
            let args_cut_zmin_w2c = setup_cutout(&w2c_mem, false, false);
            let zmin_y_off = (i32::MIN as u32).wrapping_sub(9);
            put_u32(&wt_mem, WORK_BASE + 0x240 + 0x24, zmin_y_off);
            put_u32(&w2c_mem, WORK_BASE + 0x240 + 0x24, zmin_y_off);
            assert_eq!(run_w2c_fn(0x004b_7808, &args_cut_zmin_w2c), run_wt_fn!(0x004b_7808, &args_cut_zmin_wt), "{mode_label}: 0x004b7808 z_idx=i32::MIN");

            // Adversarial 3b: u32 wrap in z_lut_va + clip_left * 2 (all-0xff z_mask so Sims.exe does not deref z_lut).
            let mut args_cut_wrap_wt = setup_cutout(&wt_mem, false, false);
            let mut args_cut_wrap_w2c = setup_cutout(&w2c_mem, false, false);
            let all_ff_z: Vec<u8> = vec![4, 2, 4, 2, 4, 2, 2, 24, 0xff, 0, 4, 2, 2, 24, 0xff, 0, 5, 0];
            wt_mem.write_bytes(WORK_BASE + 0x10000, &all_ff_z).unwrap();
            w2c_mem.write_bytes(WORK_BASE + 0x10000, &all_ff_z).unwrap();
            put_u32(&wt_mem, WORK_BASE + 0x200, 0x100); // clip_left = 0x100
            put_u32(&w2c_mem, WORK_BASE + 0x200, 0x100);
            put_u32(&wt_mem, WORK_BASE + 0x200 + 8, 0); // clip_right = 0 -> x_end = 26 (no span, or width=0x120)
            put_u32(&w2c_mem, WORK_BASE + 0x200 + 8, 0);
            args_cut_wrap_wt[2] = 0x120; // width
            args_cut_wrap_w2c[2] = 0x120;
            args_cut_wrap_wt[13] = 0xffff_fe00; // 0xffff_fe00 + 0x100*2 wraps u32 to 0!
            args_cut_wrap_w2c[13] = 0xffff_fe00;
            assert_eq!(run_w2c_fn(0x004b_7808, &args_cut_wrap_w2c), run_wt_fn!(0x004b_7808, &args_cut_wrap_wt), "{mode_label}: 0x004b7808 z_lut_va wrap");

            // Adversarial 3c: SPR2 empty color row (`ac == 0`) while `dst_c` overlaps SIMS_COLOR_SCRATCH (`0x6f03d4`).
            let mut args_cut_sc_wt = setup_cutout(&wt_mem, false, false);
            let mut args_cut_sc_w2c = setup_cutout(&w2c_mem, false, false);
            let empty_c: Vec<u8> = vec![4, 2, 4, 2, 4, 2, 4, 2, 5, 0];
            wt_mem.write_bytes(WORK_BASE + 0x11000, &empty_c).unwrap();
            w2c_mem.write_bytes(WORK_BASE + 0x11000, &empty_c).unwrap();
            let mut saved_scratch_wt = [0u8; 64];
            let mut saved_scratch_w2c = [0u8; 64];
            sims_runtime::GuestMemory::read(
                &crate::host_memory::HostMemory::new(Arc::clone(&wt_mem)),
                0x006f_03d4,
                &mut saved_scratch_wt,
            )
            .unwrap();
            sims_runtime::GuestMemory::read(
                &crate::host_memory::HostMemory::new(Arc::clone(&w2c_mem)),
                0x006f_03d4,
                &mut saved_scratch_w2c,
            )
            .unwrap();
            args_cut_sc_wt[8] = 0x006f_03d4 - 2 * 32 * 2; // active row r=1 lands at 0x6f03d4
            args_cut_sc_w2c[8] = 0x006f_03d4 - 2 * 32 * 2;
            assert_eq!(run_w2c_fn(0x004b_7808, &args_cut_sc_w2c), run_wt_fn!(0x004b_7808, &args_cut_sc_wt), "{mode_label}: 0x004b7808 empty c scratch alias");
            wt_mem.write_bytes(0x006f_03d4, &saved_scratch_wt).unwrap();
            w2c_mem.write_bytes(0x006f_03d4, &saved_scratch_w2c).unwrap();

            // 4. 0x0049f7a1 (pal16 unclipped) fast + fallback (c_buf overlaps pal_va)
            let (_, args_pal_u_wt) = setup_pal16_sprite(&wt_mem);
            let (_, args_pal_u_w2c) = setup_pal16_sprite(&w2c_mem);
            assert_eq!(run_w2c_fn(0x0049_f7a1, &args_pal_u_w2c), run_wt_fn!(0x0049_f7a1, &args_pal_u_wt), "{mode_label}: 0x0049f7a1 ok");
            let (_, mut args_pal_ufb_wt) = setup_pal16_sprite(&wt_mem);
            let (_, mut args_pal_ufb_w2c) = setup_pal16_sprite(&w2c_mem);
            args_pal_ufb_wt[3] = WORK_BASE + 0x4000; // pal_va == c_buf -> alias fallback
            args_pal_ufb_w2c[3] = WORK_BASE + 0x4000;
            assert_eq!(run_w2c_fn(0x0049_f7a1, &args_pal_ufb_w2c), run_wt_fn!(0x0049_f7a1, &args_pal_ufb_wt), "{mode_label}: 0x0049f7a1 fb");

            // 5. 0x0049fac2 (pal16 clipped) fast + fallback (negative clip_left)
            let (pclip_wt, mut args_pal_c_wt) = setup_pal16_sprite(&wt_mem);
            args_pal_c_wt.push(pclip_wt);
            let (pclip_w2c, mut args_pal_c_w2c) = setup_pal16_sprite(&w2c_mem);
            args_pal_c_w2c.push(pclip_w2c);
            assert_eq!(run_w2c_fn(0x0049_fac2, &args_pal_c_w2c), run_wt_fn!(0x0049_fac2, &args_pal_c_wt), "{mode_label}: 0x0049fac2 ok");
            let (pclip_fb_wt, mut args_pal_cfb_wt) = setup_pal16_sprite(&wt_mem);
            args_pal_cfb_wt.push(pclip_fb_wt);
            let (pclip_fb_w2c, mut args_pal_cfb_w2c) = setup_pal16_sprite(&w2c_mem);
            args_pal_cfb_w2c.push(pclip_fb_w2c);
            put_u32(&wt_mem, pclip_fb_wt, (-1i32) as u32);
            put_u32(&w2c_mem, pclip_fb_w2c, (-1i32) as u32);
            put_u32(&wt_mem, pclip_fb_wt + 4, 10);
            put_u32(&w2c_mem, pclip_fb_w2c + 4, 10);
            assert_eq!(run_w2c_fn(0x0049_fac2, &args_pal_cfb_w2c), run_wt_fn!(0x0049_fac2, &args_pal_cfb_wt), "{mode_label}: 0x0049fac2 fb");

            // 6. 0x004bcef1 (iso_zspan) fast (pos/neg stride + count=1 + count=32 + max 160 px + unaligned/u16-high Z)
            //    + fallbacks (count=0 + scratch overlap + DF=1)
            let (_, _, args_zs_pos_wt) = setup_iso_zspan(&wt_mem, 25, 2);
            let (_, _, args_zs_pos_w2c) = setup_iso_zspan(&w2c_mem, 25, 2);
            assert_eq!(run_w2c_fn(0x004b_cef1, &args_zs_pos_w2c), run_wt_fn!(0x004b_cef1, &args_zs_pos_wt), "{mode_label}: 0x004bcef1 pos stride");
            let (_, _, args_zs_1_wt) = setup_iso_zspan(&wt_mem, 1, 2);
            let (_, _, args_zs_1_w2c) = setup_iso_zspan(&w2c_mem, 1, 2);
            assert_eq!(run_w2c_fn(0x004b_cef1, &args_zs_1_w2c), run_wt_fn!(0x004b_cef1, &args_zs_1_wt), "{mode_label}: 0x004bcef1 count=1");
            let (_, _, args_zs_32_wt) = setup_iso_zspan(&wt_mem, 32, 2);
            let (_, _, args_zs_32_w2c) = setup_iso_zspan(&w2c_mem, 32, 2);
            assert_eq!(run_w2c_fn(0x004b_cef1, &args_zs_32_w2c), run_wt_fn!(0x004b_cef1, &args_zs_32_wt), "{mode_label}: 0x004bcef1 count=32");
            let (_, _, args_zs_neg_wt) = setup_iso_zspan(&wt_mem, 41, -4);
            let (_, _, args_zs_neg_w2c) = setup_iso_zspan(&w2c_mem, 41, -4);
            assert_eq!(run_w2c_fn(0x004b_cef1, &args_zs_neg_w2c), run_wt_fn!(0x004b_cef1, &args_zs_neg_wt), "{mode_label}: 0x004bcef1 neg stride");
            let (_, _, args_zs_max_wt) = setup_iso_zspan(&wt_mem, 160, 2);
            let (_, _, args_zs_max_w2c) = setup_iso_zspan(&w2c_mem, 160, 2);
            assert_eq!(run_w2c_fn(0x004b_cef1, &args_zs_max_w2c), run_wt_fn!(0x004b_cef1, &args_zs_max_wt), "{mode_label}: 0x004bcef1 max 160px");

            // Unaligned odd-byte dst_c/dst_z + signed z32 (>65535 and <0) vs unsigned dst_z (>=0x8000 and 100)
            let (zs_dc_wt, zs_dz_wt, mut args_zs_unal_wt) = setup_iso_zspan(&wt_mem, 19, 2);
            let (zs_dc_w2c, zs_dz_w2c, mut args_zs_unal_w2c) = setup_iso_zspan(&w2c_mem, 19, 2);
            for m in [&wt_mem, &w2c_mem] {
                for i in 0..19u32 {
                    let zv = if i % 2 == 0 { 60_000u16 } else { 100u16 };
                    put_u16(m, zs_dz_wt + 1 + i * 2, zv);
                    put_u16(m, zs_dc_wt + 1 + i * 2, 0x2222);
                    let _ = (zs_dc_w2c, zs_dz_w2c);
                }
                put_u16(m, WORK_BASE + 0x500 + 10 * 2, 5);
                put_u16(m, WORK_BASE + 0x500 + 17 * 2, (-10i16) as u16);
            }
            args_zs_unal_wt[2] += 1;
            args_zs_unal_wt[3] += 1;
            args_zs_unal_wt[5] = 0x10000;
            args_zs_unal_w2c[2] += 1;
            args_zs_unal_w2c[3] += 1;
            args_zs_unal_w2c[5] = 0x10000;
            assert_eq!(run_w2c_fn(0x004b_cef1, &args_zs_unal_w2c), run_wt_fn!(0x004b_cef1, &args_zs_unal_wt), "{mode_label}: 0x004bcef1 unaligned + z32>65535");

            // Negative z32 (-10) vs unsigned dst_z=60000 (>32767)
            let (zs_dc2, zs_dz2, mut args_zs_negz_wt) = setup_iso_zspan(&wt_mem, 16, 2);
            let (_, _, mut args_zs_negz_w2c) = setup_iso_zspan(&w2c_mem, 16, 2);
            for m in [&wt_mem, &w2c_mem] {
                for i in 0..16u32 {
                    put_u16(m, zs_dz2 + i * 2, if i % 2 == 0 { 60_000 } else { 10 });
                    put_u16(m, zs_dc2 + i * 2, 0x3333);
                }
            }
            args_zs_negz_wt[5] = (-50i32) as u32;
            args_zs_negz_w2c[5] = (-50i32) as u32;
            assert_eq!(run_w2c_fn(0x004b_cef1, &args_zs_negz_w2c), run_wt_fn!(0x004b_cef1, &args_zs_negz_wt), "{mode_label}: 0x004bcef1 neg z32 vs dst_z=60000");

            let (_, _, mut args_zs_fb_wt) = setup_iso_zspan(&wt_mem, 8, 2);
            let (_, _, mut args_zs_fb_w2c) = setup_iso_zspan(&w2c_mem, 8, 2);
            args_zs_fb_wt[0] = 0; // count=0 fallback
            args_zs_fb_w2c[0] = 0;
            assert_eq!(run_w2c_fn(0x004b_cef1, &args_zs_fb_w2c), run_wt_fn!(0x004b_cef1, &args_zs_fb_wt), "{mode_label}: 0x004bcef1 fb");

            // Adversarial 6a: dst_c overlaps 0x006f0678..0x006f090c (g_mask at 0x006f0678) -> must fallback to CALL_ORIG.
            let (_, _, mut args_zs_dst_alias_wt) = setup_iso_zspan(&wt_mem, 36, 2);
            let (_, _, mut args_zs_dst_alias_w2c) = setup_iso_zspan(&w2c_mem, 36, 2);
            let alias_dst_c_right = 0x006f_0678u32 + (36u32 - 1u32) * 2u32;
            args_zs_dst_alias_wt[2] = alias_dst_c_right;
            args_zs_dst_alias_w2c[2] = alias_dst_c_right;
            assert_eq!(
                run_w2c_fn(0x004b_cef1, &args_zs_dst_alias_w2c),
                run_wt_fn!(0x004b_cef1, &args_zs_dst_alias_wt),
                "{mode_label}: 0x004bcef1 dst_c scratch overlap fallback"
            );

            // Adversarial 6b: src overlaps 0x006f0678..0x006f090c (g_z_buf at 0x006f068c) -> must fallback to CALL_ORIG.
            let (_, _, mut args_zs_src_alias_wt) = setup_iso_zspan(&wt_mem, 16, 2);
            let (_, _, mut args_zs_src_alias_w2c) = setup_iso_zspan(&w2c_mem, 16, 2);
            args_zs_src_alias_wt[1] = 0x006f_068c;
            args_zs_src_alias_w2c[1] = 0x006f_068c;
            assert_eq!(
                run_w2c_fn(0x004b_cef1, &args_zs_src_alias_w2c),
                run_wt_fn!(0x004b_cef1, &args_zs_src_alias_wt),
                "{mode_label}: 0x004bcef1 src scratch overlap fallback"
            );

            // Adversarial 6c: dst_z overlaps 0x006f0678..0x006f090c (g_c_buf at 0x006f07cc) -> must fallback to CALL_ORIG.
            let (_, _, mut args_zs_dz_alias_wt) = setup_iso_zspan(&wt_mem, 16, 2);
            let (_, _, mut args_zs_dz_alias_w2c) = setup_iso_zspan(&w2c_mem, 16, 2);
            let alias_dst_z_right = 0x006f_07ccu32 + (16u32 - 1u32) * 2u32;
            args_zs_dz_alias_wt[3] = alias_dst_z_right;
            args_zs_dz_alias_w2c[3] = alias_dst_z_right;
            assert_eq!(
                run_w2c_fn(0x004b_cef1, &args_zs_dz_alias_w2c),
                run_wt_fn!(0x004b_cef1, &args_zs_dz_alias_wt),
                "{mode_label}: 0x004bcef1 dst_z scratch overlap fallback"
            );

            // Adversarial 6d: DF=1 (EFLAGS 0x400) -> must fallback to CALL_ORIG.
            let (_, _, args_zs_df_wt) = setup_iso_zspan(&wt_mem, 10, 2);
            let (_, _, args_zs_df_w2c) = setup_iso_zspan(&w2c_mem, 10, 2);
            assert_eq!(
                run_w2c_fn_flags(0x004b_cef1, &args_zs_df_w2c, 0x400),
                run_wt_fn!(0x004b_cef1, &args_zs_df_wt, 0x400),
                "{mode_label}: 0x004bcef1 DF=1 fallback"
            );

            // 7. 0x004bd1e9 (IsoZSpanAlphaRev): mixed 37px, all-opaque 16px, all-zfail 16px, count=0, + scratch alias fb
            let setup_zalpha = |mem: &SharedGuestMemory, count: i32, mode: u8| -> Vec<u32> {
                seed_shared_tables(mem);
                let src_va = WORK_BASE + 0x1000;
                let dst_c_lo = WORK_BASE + 0x4000;
                let dst_z_lo = WORK_BASE + 0x8000;
                let pal_va = WORK_BASE + 0x0200;
                let z_lut_va = WORK_BASE + 0x0600;
                for i in 0..256u32 {
                    put_u16(mem, pal_va + i * 2, ((i * 257 + 19) & 0xffff) as u16);
                    put_u16(mem, z_lut_va + i * 2, (i as i16 * 3 - 50) as u16);
                }
                let n = count.max(0) as u32;
                for k in 0..n {
                    let zi = ((k * 7 + 3) & 0xff) as u8;
                    let ci = ((k * 13 + 5) & 0xff) as u8;
                    let alpha = match mode {
                        1 => 0xffu8, // all opaque
                        _ => match k % 4 {
                            0 => 0x04, // transparent
                            1 => 0x47, // blend (a5 = 7)
                            2 => 0x95, // blend (a5 = 21)
                            _ => 0xfc, // opaque
                        },
                    };
                    put_u8(mem, src_va + k * 3, zi);
                    put_u8(mem, src_va + k * 3 + 1, ci);
                    put_u8(mem, src_va + k * 3 + 2, alpha);
                    let dz = match mode {
                        1 => 60_000u16, // all Z-pass
                        2 => 0u16,      // all Z-fail (with z_off = 5000)
                        _ => if k % 3 == 0 { 10u16 } else { 5000u16 },
                    };
                    put_u16(mem, dst_z_lo + k * 2, dz);
                    put_u16(mem, dst_c_lo + k * 2, (0x2468u16).wrapping_add(k as u16 * 17));
                }
                let adj = if n > 0 { (n - 1) * 2 } else { 0 };
                let z_off = if mode == 2 { 5000u32 } else { 100u32 };
                vec![
                    count as u32,
                    src_va,
                    dst_c_lo + adj,
                    dst_z_lo + adj,
                    pal_va,
                    z_off,
                    z_lut_va,
                ]
            };
            for &(cnt, mode, lbl) in &[
                (37i32, 0u8, "mixed 37px"),
                (16i32, 1u8, "all-opaque 16px"),
                (16i32, 2u8, "all-zfail 16px"),
                (0i32, 0u8, "count=0"),
            ] {
                let a_wt = setup_zalpha(&wt_mem, cnt, mode);
                let a_w2c = setup_zalpha(&w2c_mem, cnt, mode);
                assert_eq!(
                    run_w2c_fn(0x004b_d1e9, &a_w2c),
                    run_wt_fn!(0x004b_d1e9, &a_wt),
                    "{mode_label}: 0x004bd1e9 {lbl}"
                );
            }
            // Adversarial 7a: dst_c overlaps 0x006f090c scratch -> fallback CALL_ORIG
            let mut a_za_fb_wt = setup_zalpha(&wt_mem, 16, 0);
            let mut a_za_fb_w2c = setup_zalpha(&w2c_mem, 16, 0);
            a_za_fb_wt[2] = 0x006f_090c + 30;
            a_za_fb_w2c[2] = 0x006f_090c + 30;
            assert_eq!(
                run_w2c_fn(0x004b_d1e9, &a_za_fb_w2c),
                run_wt_fn!(0x004b_d1e9, &a_za_fb_wt),
                "{mode_label}: 0x004bd1e9 scratch alias fb"
            );

            // 8. 0x0049911a (RectAlphaBlend, __fastcall): alpha=0, alpha=255, alpha=128, in-place, height=0, + overlap fb
            let setup_rect_blend = |mem: &SharedGuestMemory, inplace: bool, overlap: bool| -> (u32, u32, Vec<u32>) {
                seed_shared_tables(mem);
                let bg_va = WORK_BASE + 0x2000;
                let fg_va = WORK_BASE + 0x6000;
                let dst_va = if inplace {
                    bg_va
                } else if overlap {
                    bg_va + 4
                } else {
                    WORK_BASE + 0xa000
                };
                let stride = 48u32; // 24 px/row
                for r in 0..5u32 {
                    for x in 0..19u32 {
                        put_u16(mem, bg_va + r * stride + x * 2, ((r * 31 + x * 17) & 0xffff) as u16);
                        put_u16(mem, fg_va + r * stride + x * 2, ((r * 53 + x * 29 + 0x4210) & 0xffff) as u16);
                    }
                }
                (dst_va, bg_va, vec![fg_va, stride, stride, stride, 19, 5, 128])
            };
            for &(alpha, inplace, overlap, h_val, lbl) in &[
                (0u32, false, false, 5u32, "alpha=0 copy bg"),
                (255u32, false, false, 5u32, "alpha=255 copy fg"),
                (128u32, false, false, 5u32, "alpha=128 blend"),
                (128u32, true, false, 5u32, "alpha=128 inplace"),
                (128u32, false, false, 0u32, "height=0"),
                (128u32, false, true, 5u32, "overlap fallback"),
            ] {
                let (d_wt, b_wt, mut a_wt) = setup_rect_blend(&wt_mem, inplace, overlap);
                let (d_w2c, b_w2c, mut a_w2c) = setup_rect_blend(&w2c_mem, inplace, overlap);
                a_wt[5] = h_val;
                a_w2c[5] = h_val;
                a_wt[6] = alpha;
                a_w2c[6] = alpha;
                let (w2c_esp, w2c_ret, _w2c_al, w2c_regs, w2c_arena, w2c_scratch) =
                    run_w2c_fn_ext(0x0049_911a, &a_w2c, d_w2c, b_w2c, 0);
                let (wt_esp, wt_ret, _wt_al, wt_regs, wt_arena, wt_scratch) =
                    run_wt_fn_ext(0x0049_911a, &a_wt, d_wt, b_wt, 0);
                assert_eq!(
                    (w2c_esp, w2c_ret, w2c_regs, w2c_arena, w2c_scratch),
                    (wt_esp, wt_ret, wt_regs, wt_arena, wt_scratch),
                    "{mode_label}: 0x0049911a {lbl}"
                );
            }

            // 9. 0x005cddcf (DirtyRectAdd, __thiscall): empty, append, contained, dominate+contained, dominate+append, + DF=1 fb
            let setup_dirty_rect = |mem: &SharedGuestMemory, existing: &[(i32, i32, i32, i32)], pending: i32, cap_slots: u32, new_r: (i32, i32, i32, i32)| -> (u32, Vec<u32>) {
                seed_shared_tables(mem);
                let this_va = WORK_BASE + 0x1000;
                let vec_va = WORK_BASE + 0x2000;
                let rect_va = WORK_BASE + 0x1100;
                for (i, &(l, t, r, b)) in existing.iter().enumerate() {
                    let p = vec_va + (i as u32) * 16;
                    put_u32(mem, p, l as u32);
                    put_u32(mem, p + 4, t as u32);
                    put_u32(mem, p + 8, r as u32);
                    put_u32(mem, p + 12, b as u32);
                }
                put_u32(mem, this_va, vec_va);
                put_u32(mem, this_va + 4, vec_va + (existing.len() as u32) * 16);
                put_u32(mem, this_va + 8, vec_va + cap_slots * 16);
                put_u8(mem, this_va + 12, 1);
                put_u32(mem, this_va + 16, pending as u32);
                put_u32(mem, rect_va, new_r.0 as u32);
                put_u32(mem, rect_va + 4, new_r.1 as u32);
                put_u32(mem, rect_va + 8, new_r.2 as u32);
                put_u32(mem, rect_va + 12, new_r.3 as u32);
                (this_va, vec![rect_va])
            };
            // 9a: empty rect
            let (t_wt, a_wt) = setup_dirty_rect(&wt_mem, &[(0, 0, 16, 16)], 1, 8, (10, 5, 10, 20));
            let (t_w2c, a_w2c) = setup_dirty_rect(&w2c_mem, &[(0, 0, 16, 16)], 1, 8, (10, 5, 10, 20));
            assert_eq!(run_w2c_fn_ext(0x005c_ddcf, &a_w2c, t_w2c, 0, 0), run_wt_fn_ext(0x005c_ddcf, &a_wt, t_wt, 0, 0), "{mode_label}: 0x005cddcf empty");
            // 9b: append with 4px alignment
            let (t_wt, a_wt) = setup_dirty_rect(&wt_mem, &[(0, 0, 16, 16)], 2, 8, (21, 10, 33, 40));
            let (t_w2c, a_w2c) = setup_dirty_rect(&w2c_mem, &[(0, 0, 16, 16)], 2, 8, (21, 10, 33, 40));
            assert_eq!(run_w2c_fn_ext(0x005c_ddcf, &a_w2c, t_w2c, 0, 0), run_wt_fn_ext(0x005c_ddcf, &a_wt, t_wt, 0, 0), "{mode_label}: 0x005cddcf append");
            // 9c: contained by existing
            let (t_wt, a_wt) = setup_dirty_rect(&wt_mem, &[(0, 0, 100, 100)], 2, 8, (10, 10, 50, 50));
            let (t_w2c, a_w2c) = setup_dirty_rect(&w2c_mem, &[(0, 0, 100, 100)], 2, 8, (10, 10, 50, 50));
            assert_eq!(run_w2c_fn_ext(0x005c_ddcf, &a_w2c, t_w2c, 0, 0), run_wt_fn_ext(0x005c_ddcf, &a_wt, t_wt, 0, 0), "{mode_label}: 0x005cddcf contained");
            // 9d: dominates 2 earlier rects (interleaved with a kept rect) AND contained by later rect
            // Verifies exact `0x5db3b0` sequential-erase parity even on vacated tail slots.
            let (t_wt, a_wt) = setup_dirty_rect(&wt_mem, &[(20, 20, 40, 40), (200, 200, 220, 220), (30, 30, 50, 50), (0, 0, 100, 100)], 2, 8, (12, 12, 60, 60));
            let (t_w2c, a_w2c) = setup_dirty_rect(&w2c_mem, &[(20, 20, 40, 40), (200, 200, 220, 220), (30, 30, 50, 50), (0, 0, 100, 100)], 2, 8, (12, 12, 60, 60));
            assert_eq!(run_w2c_fn_ext(0x005c_ddcf, &a_w2c, t_w2c, 0, 0), run_wt_fn_ext(0x005c_ddcf, &a_wt, t_wt, 0, 0), "{mode_label}: 0x005cddcf multi-dom+contained");
            // 9e: dominates 3 existing rects + appends
            let (t_wt, a_wt) = setup_dirty_rect(&wt_mem, &[(16, 16, 32, 32), (20, 20, 28, 28), (12, 12, 24, 24), (80, 80, 96, 96)], 2, 8, (8, 8, 40, 40));
            let (t_w2c, a_w2c) = setup_dirty_rect(&w2c_mem, &[(16, 16, 32, 32), (20, 20, 28, 28), (12, 12, 24, 24), (80, 80, 96, 96)], 2, 8, (8, 8, 40, 40));
            assert_eq!(run_w2c_fn_ext(0x005c_ddcf, &a_w2c, t_w2c, 0, 0), run_wt_fn_ext(0x005c_ddcf, &a_wt, t_wt, 0, 0), "{mode_label}: 0x005cddcf multi-dom+append");
            // 9f: DF=1 fallback
            let (t_wt, a_wt) = setup_dirty_rect(&wt_mem, &[(0, 0, 16, 16)], 2, 8, (20, 10, 36, 40));
            let (t_w2c, a_w2c) = setup_dirty_rect(&w2c_mem, &[(0, 0, 16, 16)], 2, 8, (20, 10, 36, 40));
            assert_eq!(run_w2c_fn_ext(0x005c_ddcf, &a_w2c, t_w2c, 0, 0x400), run_wt_fn_ext(0x005c_ddcf, &a_wt, t_wt, 0, 0x400), "{mode_label}: 0x005cddcf DF=1 fb");

            // 10. 0x004bd781 (IsoZSpriteFlippedClipped): clipped RLE with 0x2000 (<16 & >=16) + 0x4000 (<16 & >=16) + 0x6000 + 0x8000 + DF=1 fb
            let setup_zspr_flip = |mem: &SharedGuestMemory| -> Vec<u32> {
                seed_shared_tables(mem);
                let c_surf = WORK_BASE + 0x100;
                let z_surf = WORK_BASE + 0x110;
                let clip_va = WORK_BASE + 0x120;
                let pal_va = WORK_BASE + 0x200;
                let z_lut_va = WORK_BASE + 0x500;
                let spr_va = WORK_BASE + 0x1000;
                let c_buf = WORK_BASE + 0x4000;
                let z_buf = WORK_BASE + 0x8000;
                let pitch_px = 40u32;
                put_u32(mem, c_surf, c_buf);
                put_u32(mem, c_surf + 4, pitch_px);
                put_u32(mem, z_surf, z_buf);
                put_u32(mem, z_surf + 4, pitch_px);
                // clip_rect: left=2, top=1, right=3, bottom=1
                put_u32(mem, clip_va, 2);
                put_u32(mem, clip_va + 4, 1);
                put_u32(mem, clip_va + 8, 3);
                put_u32(mem, clip_va + 12, 1);
                for i in 0..256u32 {
                    put_u16(mem, pal_va + i * 2, ((i * 313 + 7) & 0xffff) as u16);
                    put_u16(mem, z_lut_va + i * 2, (i as i16 * 2 - 40) as u16);
                }
                for i in 0..(pitch_px * 8) {
                    put_u16(mem, z_buf + i * 2, if i % 5 == 0 { 5 } else { 8000 });
                    put_u16(mem, c_buf + i * 2, (0x1234u16).wrapping_add(i as u16 * 9));
                }
                // Sprite 28x6
                put_u16(mem, spr_va, 28);
                put_u16(mem, spr_va + 2, 6);
                let mut p = spr_va + 0x10;
                // Row 0 (top-clipped): 1 opaque pixel (len = 2 hdr + 2 cmd + 2 data = 6)
                put_u16(mem, p, 0x0000 | 6);
                p += 2;
                put_u16(mem, p, 0x2000 | 1);
                p += 2;
                put_u8(mem, p, 10);
                put_u8(mem, p + 1, 20);
                p += 2;
                // Row 1: skip 1, opaque 22px (clipped right by 2 -> 20px >= 16 -> calls iso_zspan!), then 3px alpha (<16)
                let r1_hdr = p;
                p += 2;
                put_u16(mem, p, 0x6000 | 1);
                p += 2;
                put_u16(mem, p, 0x2000 | 22);
                p += 2;
                for k in 0..22u8 {
                    put_u8(mem, p, k * 5);
                    put_u8(mem, p + 1, k * 7 + 1);
                    p += 2;
                }
                put_u16(mem, p, 0x4000 | 3);
                p += 2;
                for k in 0..3u8 {
                    put_u8(mem, p, k * 3 + 2);
                    put_u8(mem, p + 1, k * 11 + 4);
                    put_u8(mem, p + 2, if k == 1 { 0x55 } else { 0xfe });
                    p += 3;
                }
                put_u8(mem, p, 0); // odd-byte pad for 3*3=9 bytes
                p += 1;
                put_u16(mem, r1_hdr, 0x0000 | ((p - r1_hdr) as u16));
                // Row 2: 24px alpha run (clipped right by 3 & left by 1 -> 20px >= 16 -> calls iso_zspan_alpha_rev!)
                let r2_hdr = p;
                p += 2;
                put_u16(mem, p, 0x4000 | 24);
                p += 2;
                for k in 0..24u8 {
                    put_u8(mem, p, k * 4 + 1);
                    put_u8(mem, p + 1, k * 9 + 3);
                    put_u8(mem, p + 2, match k % 3 { 0 => 0x03, 1 => 0x6b, _ => 0xf9 });
                    p += 3;
                }
                put_u16(mem, r2_hdr, 0x0000 | ((p - r2_hdr) as u16));
                // Skip 1 row (Row 3)
                put_u16(mem, p, 0x8000 | 1);
                p += 2;
                // Row 4: 5px opaque (<16)
                put_u16(mem, p, 0x0000 | 14);
                p += 2;
                put_u16(mem, p, 0x2000 | 5);
                p += 2;
                for k in 0..5u8 {
                    put_u8(mem, p, k * 6);
                    put_u8(mem, p + 1, k * 13 + 2);
                    p += 2;
                }
                // Row 5 (bottom-clipped) + EOF
                put_u16(mem, p, 0x0000 | 2);
                p += 2;
                put_u16(mem, p, 0xa000);
                vec![c_surf, z_surf, spr_va, pal_va, 150, z_lut_va, clip_va]
            };
            let a_fl_wt = setup_zspr_flip(&wt_mem);
            let a_fl_w2c = setup_zspr_flip(&w2c_mem);
            assert_eq!(
                run_w2c_fn(0x004b_d781, &a_fl_w2c),
                run_wt_fn!(0x004b_d781, &a_fl_wt),
                "{mode_label}: 0x004bd781 clipped RLE ok"
            );
            let a_fl_df_wt = setup_zspr_flip(&wt_mem);
            let a_fl_df_w2c = setup_zspr_flip(&w2c_mem);
            assert_eq!(
                run_w2c_fn_flags(0x004b_d781, &a_fl_df_w2c, 0x400),
                run_wt_fn!(0x004b_d781, &a_fl_df_wt, 0x400),
                "{mode_label}: 0x004bd781 DF=1 fallback"
            );
            // Adversarial inverted horizontal clip rect (`clip_l + clip_r > spr_w` => `vis < 0`):
            // must fall back cleanly without Phase 1 / Phase 2 `edi` divergence.
            let a_fl_inv_wt = setup_zspr_flip(&wt_mem);
            let a_fl_inv_w2c = setup_zspr_flip(&w2c_mem);
            let inv_clip_va = a_fl_inv_wt[6];
            put_u32(&wt_mem, inv_clip_va, 16);
            put_u32(&wt_mem, inv_clip_va + 8, 16);
            put_u32(&w2c_mem, inv_clip_va, 16);
            put_u32(&w2c_mem, inv_clip_va + 8, 16);
            assert_eq!(
                run_w2c_fn(0x004b_d781, &a_fl_inv_w2c),
                run_wt_fn!(0x004b_d781, &a_fl_inv_wt),
                "{mode_label}: 0x004bd781 inverted clip (vis<0) fallback"
            );

            let stats = overrides_stats();
            for &(va, expected_fast, expected_fb, expected_force_orig_fb) in &[
                (0x004b_6f85u32, 2u64, 1u64, 3u64),
                (0x004b_738du32, 1u64, 1u64, 2u64),
                (0x004b_7808u32, 2u64, 4u64, 6u64),
                (0x0049_f7a1u32, 1u64, 1u64, 2u64),
                (0x0049_fac2u32, 1u64, 1u64, 2u64),
                // In Mode A, `0x004bd781` ok dispatches directly to C helpers; in Mode B (`CALL_ORIG`),
                // `0x004bd781` ok + DF=1 run original wasm2c and invoke `0x004bcef1` and `0x004bd1e9`.
                (0x004b_cef1u32, 8u64, 5u64, 14u64),
                (0x004b_d1e9u32, 5u64, 1u64, 7u64),
                (0x0049_911au32, 5u64, 1u64, 6u64),
                (0x005c_ddcfu32, 5u64, 1u64, 6u64),
                (0x004b_d781u32, 1u64, 2u64, 3u64),
            ] {
                let (_, name, fast, fb) = stats
                    .iter()
                    .find(|s| s.0 == va)
                    .expect("override stat entry present")
                    .clone();
                if expect_hits {
                    assert_eq!(fast, expected_fast, "{mode_label} {name} (0x{va:08x}) fast_hits");
                    assert_eq!(fb, expected_fb, "{mode_label} {name} (0x{va:08x}) orig_fallbacks");
                } else if expect_fbs {
                    assert_eq!(fast, 0, "{mode_label} {name} (0x{va:08x}) fast_hits must be 0");
                    assert_eq!(fb, expected_force_orig_fb, "{mode_label} {name} (0x{va:08x}) force_orig fallbacks");
                } else {
                    assert_eq!(fast, 0, "{mode_label} {name} (0x{va:08x}) disabled fast_hits");
                    assert_eq!(fb, 0, "{mode_label} {name} (0x{va:08x}) disabled orig_fallbacks");
                }
            }
        };

        // Mode A: C overrides ENABLED
        lib.set_overrides_enabled_live(true);
        overrides_set_force_orig(false);
        run_all_cases("Mode A (C overrides)", true, false);

        // Mode B: `force_orig` -> CALL_ORIG()
        overrides_set_force_orig(true);
        run_all_cases("Mode B (CALL_ORIG)", false, true);

        // Mode C: `--no-c-overrides`
        overrides_set_force_orig(false);
        lib.set_overrides_enabled_live(false);
        run_all_cases("Mode C (--no-c-overrides)", false, false);

        lib.set_overrides_enabled_live(true);
        unsafe { lib.destroy_thread(handle) };
    }
}
