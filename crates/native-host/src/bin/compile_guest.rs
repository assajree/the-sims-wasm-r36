//! One-command guest builder for The Sims 1: The Complete Collection (v1.9.1.0).
//!
//! Translates the user's local `Sims.exe`, `gimex.dll`, and `ijl10.dll` into:
//! - `sims_guest.aarch64.cwasm` (Wasmtime 51 AOT ARM64 binary, `OptLevel::Speed`, no addrmap)
//! - `sims_guest.meta.json`     (compact runtime linking metadata)
//! - `sims_guest.blocks.bin`    (compact basic-block table for Warm-Start Snapshot resume)
//!
//! Supports Linux and Windows (`drag-and-drop` a `The Sims` folder onto the `.exe` on Windows).

use anyhow::{Context, Result};
use clap::Parser;
use serde::Serialize;
use sims_compiler::{complete_profile_json, Compiler};
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Parser, Debug)]
#[command(
    name = "sims-builder",
    about = "Build R36H/R36S ARM64 AOT guest artifacts from your local copy of The Sims 1: Complete Collection (v1.9.1.0)"
)]
struct Args {
    /// Path to your local The Sims: Complete Collection folder (containing Sims.exe, gimex.dll, ijl10.dll)
    game_dir: PathBuf,

    /// Output directory for generated artifacts (default: ./sims_r36h_out)
    out_dir: Option<PathBuf>,

    /// Target triple for Wasmtime AOT precompilation
    #[arg(long, default_value = "aarch64-unknown-linux-gnu")]
    target: String,

    /// Also save the intermediate sims_guest.wasm file
    #[arg(long, default_value_t = false)]
    keep_wasm: bool,

    /// Skip Wasmtime AOT .cwasm compilation (only emit .wasm, .meta.json, .blocks.bin)
    #[arg(long, default_value_t = false)]
    no_aot: bool,

    /// Optional in-RAM Sims.exe default resolution patch (e.g. `640x480`; never modifies Sims.exe on disk)
    #[arg(long)]
    res: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CompactMetadata<'a> {
    func_addrs: &'a [u32],
    func_count: u32,
    table_addr: u32,
    tramp_base: u32,
    entry: u32,
    command_line_addr: u32,
}

fn write_blocks_bin(path: &Path, blocks_by_func: &[(u32, Vec<u32>)]) -> Result<usize> {
    let f = File::create(path).with_context(|| format!("create {}", path.display()))?;
    let mut w = BufWriter::with_capacity(256 * 1024, f);
    w.write_all(b"SIMSBLK1")?;
    w.write_all(&(blocks_by_func.len() as u32).to_le_bytes())?;
    let mut total_blocks = 0usize;
    for (func_va, blocks) in blocks_by_func {
        w.write_all(&func_va.to_le_bytes())?;
        w.write_all(&(blocks.len() as u32).to_le_bytes())?;
        for bva in blocks {
            w.write_all(&bva.to_le_bytes())?;
        }
        total_blocks += blocks.len();
    }
    w.flush()?;
    Ok(total_blocks)
}

fn cwasm_filename_for_target(target: &str) -> String {
    let arch = target.split('-').next().unwrap_or("aarch64");
    format!("sims_guest.{arch}.cwasm")
}

fn run(args: &Args) -> Result<PathBuf> {
    let total_t0 = Instant::now();

    let out_dir = match &args.out_dir {
        Some(p) => p.clone(),
        None => {
            // Default to `sims_r36h_out` next to the executable if writable, else current directory.
            std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.join("sims_r36h_out")))
                .unwrap_or_else(|| PathBuf::from("sims_r36h_out"))
        }
    };
    fs::create_dir_all(&out_dir)
        .with_context(|| format!("create output directory {}", out_dir.display()))?;

    let profile: serde_json::Value = serde_json::from_str(complete_profile_json())?;
    let expected_sha = profile["sha256"].as_str().unwrap_or("");
    let roots: Vec<u32> = profile["roots"]
        .as_array()
        .context("missing roots in profile")?
        .iter()
        .filter_map(|v| {
            if let Some(n) = v.as_u64() {
                Some(n as u32)
            } else if let Some(s) = v.as_str() {
                u32::from_str_radix(s.trim_start_matches("0x"), 16).ok()
            } else {
                None
            }
        })
        .collect();

    println!("=== The Sims 1 R36H/R36S Guest Builder ===");
    println!("Game directory : {}", args.game_dir.display());
    println!("Output dir     : {}", out_dir.display());
    println!("Target triple  : {}", args.target);
    println!("Profile SHA256 : {expected_sha}");
    println!("Profile roots  : {}", roots.len());

    let exe_path = args.game_dir.join("Sims.exe");
    let mut exe_bytes = fs::read(&exe_path).with_context(|| {
        format!(
            "Failed to read {} (make sure you pass the folder containing Sims.exe, gimex.dll, ijl10.dll)",
            exe_path.display()
        )
    })?;

    if let Some(res_str) = &args.res {
        let (w_str, h_str) = res_str
            .split_once('x')
            .or_else(|| res_str.split_once('X'))
            .with_context(|| format!("invalid --res '{res_str}' (expected WxH, e.g. 640x480)"))?;
        let target_w: u32 = w_str
            .parse()
            .with_context(|| format!("invalid width in --res '{res_str}'"))?;
        let target_h: u32 = h_str
            .parse()
            .with_context(|| format!("invalid height in --res '{res_str}'"))?;
        if (target_w, target_h) != (800, 600) {
            const OFF_W: usize = 0xf485b;
            const OFF_H: usize = 0xf4862;
            anyhow::ensure!(
                exe_bytes.len() > OFF_H + 4,
                "Sims.exe too small for resolution patch"
            );
            let cur_w = u32::from_le_bytes(exe_bytes[OFF_W..OFF_W + 4].try_into().unwrap());
            let cur_h = u32::from_le_bytes(exe_bytes[OFF_H..OFF_H + 4].try_into().unwrap());
            anyhow::ensure!(
                cur_w == 800 && cur_h == 600,
                "unexpected bytes at 0xf485b/0xf4862: got {cur_w}x{cur_h}, expected 800x600"
            );
            exe_bytes[OFF_W..OFF_W + 4].copy_from_slice(&target_w.to_le_bytes());
            exe_bytes[OFF_H..OFF_H + 4].copy_from_slice(&target_h.to_le_bytes());
            println!(
                "Patched in-RAM : 0xf485b/0xf4862 = 800x600 -> {target_w}x{target_h} (Sims.exe on disk untouched)"
            );
        }
    }

    println!("\n[1/3] Translating x86 PE binaries -> WebAssembly 1.0...");
    let t_wasm = Instant::now();
    let mut compiler = Compiler::new(&exe_bytes)?;
    compiler.with_native_kernels(true);

    if let Some(mods) = profile["modules"].as_array() {
        for m in mods {
            let name = m["name"].as_str().context("module name")?;
            let base = m["base"].as_u64().context("module base")? as u32;
            let mod_path = args.game_dir.join(name);
            let mod_bytes = fs::read(&mod_path)
                .with_context(|| format!("Failed to read {}", mod_path.display()))?;
            println!(
                "      Adding module: {name} ({} bytes) @ {base:#010x}",
                mod_bytes.len()
            );
            compiler.add_module(&mod_bytes, base)?;
        }
    }

    let artifact = compiler.compile(&roots)?;
    println!(
        "      Compiled {} functions ({:.2} MiB WASM) in {:.2?}",
        artifact.metadata.func_count,
        artifact.wasm.len() as f64 / 1_048_576.0,
        t_wasm.elapsed()
    );

    println!("\n[2/3] Writing compact runtime metadata & Warm-Start block table...");
    let meta_path = out_dir.join("sims_guest.meta.json");
    let compact = CompactMetadata {
        func_addrs: &artifact.metadata.func_addrs,
        func_count: artifact.metadata.func_count,
        table_addr: artifact.metadata.table_addr,
        tramp_base: artifact.metadata.tramp_base,
        entry: artifact.metadata.entry,
        command_line_addr: artifact.metadata.command_line_addr,
    };
    let meta_json = serde_json::to_string(&compact)?;
    fs::write(&meta_path, &meta_json)
        .with_context(|| format!("write {}", meta_path.display()))?;
    println!(
        "      Wrote {} ({:.1} KiB)",
        meta_path.display(),
        meta_json.len() as f64 / 1024.0
    );

    let blocks_path = out_dir.join("sims_guest.blocks.bin");
    let total_blocks = write_blocks_bin(&blocks_path, &artifact.metadata.blocks_by_func)?;
    let blocks_size = fs::metadata(&blocks_path)?.len();
    println!(
        "      Wrote {} ({:.2} MiB, {} blocks across {} funcs)",
        blocks_path.display(),
        blocks_size as f64 / 1_048_576.0,
        total_blocks,
        artifact.metadata.blocks_by_func.len()
    );

    if args.keep_wasm || args.no_aot {
        let wasm_path = out_dir.join("sims_guest.wasm");
        fs::write(&wasm_path, &artifact.wasm)
            .with_context(|| format!("write {}", wasm_path.display()))?;
        println!(
            "      Wrote {} ({:.2} MiB)",
            wasm_path.display(),
            artifact.wasm.len() as f64 / 1_048_576.0
        );
    }

    if !args.no_aot {
        #[cfg(feature = "jit")]
        {
            println!(
                "\n[3/3] Cross-compiling AOT binary for {} (OptLevel::Speed, parallel Cranelift, no address map)...",
                args.target
            );
            println!("      Using all available CPU cores (set RAYON_NUM_THREADS to limit)...");
            let t_aot = Instant::now();
            let mut config = wasmtime::Config::new();
            config.parallel_compilation(true);
            config.generate_address_map(false);
            config.cranelift_opt_level(wasmtime::OptLevel::Speed);
            config
                .target(&args.target)
                .map_err(|e| anyhow::anyhow!("Config::target({}): {e:?}", args.target))?;
            let engine = wasmtime::Engine::new(&config)
                .map_err(|e| anyhow::anyhow!("Engine::new: {e:?}"))?;
            let cwasm = engine
                .precompile_module(&artifact.wasm)
                .map_err(|e| anyhow::anyhow!("precompile_module: {e:?}"))?;
            let cwasm_path = out_dir.join(cwasm_filename_for_target(&args.target));
            fs::write(&cwasm_path, &cwasm)
                .with_context(|| format!("write {}", cwasm_path.display()))?;
            println!(
                "      Wrote {} ({:.2} MiB) in {:.2?}",
                cwasm_path.display(),
                cwasm.len() as f64 / 1_048_576.0,
                t_aot.elapsed()
            );
        }
        #[cfg(not(feature = "jit"))]
        {
            anyhow::bail!(
                "AOT compilation requires building sims-builder with `--features jit` (or pass --no-aot)"
            );
        }
    } else {
        println!("\n[3/3] Skipped AOT compilation (--no-aot).");
    }

    println!("\n=== BUILD COMPLETE in {:.2?} ===", total_t0.elapsed());
    println!("Copy the generated files from:");
    println!("  {}", out_dir.display());
    println!("into your R36H/R36S SD card folder:");
    println!("  /roms/ports/sims/");
    Ok(out_dir)
}

fn main() {
    let raw_args: Vec<String> = std::env::args().collect();
    let drag_and_drop_mode = cfg!(windows) && raw_args.len() == 2;

    let res = match Args::try_parse() {
        Ok(args) => run(&args).map(|_| ()),
        Err(e) => {
            let _ = e.print();
            if drag_and_drop_mode {
                Err(anyhow::anyhow!("invalid arguments"))
            } else {
                std::process::exit(e.exit_code());
            }
        }
    };

    if let Err(err) = &res {
        eprintln!("\nERROR: {err:#}");
    }

    if drag_and_drop_mode {
        println!("\nPress Enter to close...");
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
    }

    if res.is_err() {
        std::process::exit(1);
    }
}
