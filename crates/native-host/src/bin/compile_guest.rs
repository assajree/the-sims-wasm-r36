//! CLI helper to compile `Sims.exe` + `gimex.dll` + `ijl10.dll` into `sims_guest.wasm`
//! + `sims_guest.json` using the official Complete Collection v1.9.1.0 profile.

use anyhow::{Context, Result};
use sims_compiler::{complete_profile_json, Compiler};
use std::{fs, path::Path, time::Instant};

fn main() -> Result<()> {
    let game_dir = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "/mnt/d/Game/The Sims".to_string());
    let out_wasm = std::env::args()
        .nth(2)
        .unwrap_or_else(|| "build_cache/sims_guest.wasm".to_string());

    let profile: serde_json::Value = serde_json::from_str(complete_profile_json())?;
    let expected_sha = profile["sha256"].as_str().unwrap_or("");
    let roots: Vec<u32> = profile["roots"]
        .as_array()
        .context("missing roots")?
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

    println!("Profile expected sha256: {expected_sha}");
    println!("Profile roots parsed   : {}", roots.len());

    let exe_path = Path::new(&game_dir).join("Sims.exe");
    let exe_bytes = fs::read(&exe_path).with_context(|| format!("read {}", exe_path.display()))?;

    let t0 = Instant::now();
    let mut compiler = Compiler::new(&exe_bytes)?;

    if let Some(mods) = profile["modules"].as_array() {
        for m in mods {
            let name = m["name"].as_str().context("module name")?;
            let base = m["base"].as_u64().context("module base")? as u32;
            let mod_path = Path::new(&game_dir).join(name);
            let mod_bytes =
                fs::read(&mod_path).with_context(|| format!("read {}", mod_path.display()))?;
            println!(
                "Adding module: {name} ({} bytes) @ {base:#010x}",
                mod_bytes.len()
            );
            compiler.add_module(&mod_bytes, base)?;
        }
    }

    let artifact = compiler.compile(&roots)?;
    let elapsed = t0.elapsed();

    println!("=== COMPILE SUCCESS ===");
    println!("Elapsed time   : {:.2?}", elapsed);
    println!("Functions      : {}", artifact.metadata.func_count);
    println!("Imports        : {}", artifact.metadata.imports.len());
    println!("Modules        : {}", artifact.metadata.modules.len());
    println!("Entry VA       : {:#010x}", artifact.metadata.entry);
    println!(
        "WASM size      : {} bytes ({:.2} MiB)",
        artifact.wasm.len(),
        artifact.wasm.len() as f64 / 1_048_576.0
    );
    println!("Diagnostics    : {}", artifact.metadata.diagnostics.len());

    let out_path = Path::new(&out_wasm);
    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(out_path, &artifact.wasm)?;
    fs::write(out_path.with_extension("json"), artifact.metadata_json()?)?;
    println!("Wrote {} and metadata JSON", out_path.display());
    Ok(())
}
