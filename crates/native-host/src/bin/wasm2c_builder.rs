//! Built-in sharded `wasm2c` + C-override patcher & ARM64/x86_64 `.so` builder for `sims-builder`.
//!
//! Replaces `scripts/patch_wasm2c_overrides.py` and `scripts/build_wasm2c_so.sh` with a pure-Rust
//! cross-platform pipeline (Windows + Linux) so end users can produce `sims_guest.aarch64.so`
//! via drag-and-drop without Docker, Python, or a Rust toolchain.

use anyhow::{bail, Context, Result};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Instant;

const EMBEDDED_OVERRIDES_TXT: &str = include_str!("../../../../overrides/overrides.txt");
const EMBEDDED_SIMS_TYPES_H: &str = include_str!("../../../../overrides/include/sims_types.h");
const EMBEDDED_WASM2C_GLUE_C: &str = include_str!("../../../../overrides/runtime/wasm2c_glue.c");

const NUM_SHARDS: usize = 256;
const WASM2C_PREFIX: &str = "simsguest";

#[derive(Debug, Clone)]
pub struct Wasm2cToolchain {
    pub wasm2c: PathBuf,
    pub clang: PathBuf,
    pub strip: Option<PathBuf>,
    pub wabt_include: PathBuf,
    pub wabt_wasm2c: PathBuf,
    pub sysroot: Option<PathBuf>,
    pub lld_dir: Option<PathBuf>,
}

fn exe_name(base: &str) -> String {
    if cfg!(windows) {
        format!("{base}.exe")
    } else {
        base.to_string()
    }
}

fn find_in_path(bin: &str) -> Option<PathBuf> {
    let name = exe_name(bin);
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(&name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

fn try_toolchain_root(root: &Path) -> Option<Wasm2cToolchain> {
    let wasm2c = [root.join("bin").join(exe_name("wasm2c")), root.join(exe_name("wasm2c"))]
        .into_iter()
        .find(|p| p.is_file())?;
    let clang = [root.join("bin").join(exe_name("clang")), root.join(exe_name("clang"))]
        .into_iter()
        .find(|p| p.is_file())?;

    let wabt_include = [
        root.join("wabt").join("include"),
        root.join("include"),
    ]
    .into_iter()
    .find(|p| p.join("wasm-rt.h").is_file())?;

    let wabt_wasm2c = [
        root.join("wabt").join("wasm2c"),
        root.join("share").join("wabt").join("wasm2c"),
        root.join("wasm2c"),
    ]
    .into_iter()
    .find(|p| p.join("wasm-rt-impl.h").is_file())?;

    let sysroot = [root.join("sysroot"), root.join("aarch64-linux-gnu")]
        .into_iter()
        .find(|p| p.is_dir());

    let strip = [
        root.join("bin").join(exe_name("llvm-strip")),
        root.join("bin").join(exe_name("aarch64-linux-gnu-strip")),
        root.join(exe_name("llvm-strip")),
    ]
    .into_iter()
    .find(|p| p.is_file());

    let lld_dir = clang.parent().map(|p| p.to_path_buf());

    Some(Wasm2cToolchain {
        wasm2c,
        clang,
        strip,
        wabt_include,
        wabt_wasm2c,
        sysroot,
        lld_dir,
    })
}

/// Discover a `wasm2c` + `clang` + `lld` toolchain from `--toolchain-dir`, `SIMS_WASM2C_TOOLCHAIN`,
/// `<exe_dir>/toolchain/`, or system/Docker `PATH` (`/usr/local/wabt`).
pub fn discover_toolchain(explicit_dir: Option<&Path>, target_triple: &str) -> Option<Wasm2cToolchain> {
    if let Some(dir) = explicit_dir {
        if let Some(tc) = try_toolchain_root(dir) {
            return Some(tc);
        }
    }
    if let Ok(env_dir) = std::env::var("SIMS_WASM2C_TOOLCHAIN") {
        if let Some(tc) = try_toolchain_root(Path::new(&env_dir)) {
            return Some(tc);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            for sub in ["toolchain", "wasm2c-toolchain", "."] {
                let cand = exe_dir.join(sub);
                if let Some(tc) = try_toolchain_root(&cand) {
                    return Some(tc);
                }
            }
        }
    }

    // Fallback: system / Docker PATH + /usr/local/wabt
    let wasm2c = find_in_path("wasm2c").or_else(|| {
        let p = PathBuf::from("/usr/local/wabt/bin/wasm2c");
        p.is_file().then_some(p)
    })?;
    let clang = find_in_path("clang")?;
    let wabt_root = std::env::var_os("WABT_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/usr/local/wabt"));
    let wabt_include = wabt_root.join("include");
    let wabt_wasm2c = wabt_root.join("share/wabt/wasm2c");
    if !wabt_include.join("wasm-rt.h").is_file() || !wabt_wasm2c.join("wasm-rt-impl.h").is_file() {
        return None;
    }

    let strip = if target_triple.starts_with("aarch64") {
        find_in_path("aarch64-linux-gnu-strip").or_else(|| find_in_path("llvm-strip"))
    } else {
        find_in_path("strip").or_else(|| find_in_path("llvm-strip"))
    };

    Some(Wasm2cToolchain {
        wasm2c,
        clang,
        strip,
        wabt_include,
        wabt_wasm2c,
        sysroot: None,
        lld_dir: None,
    })
}

/// Parse `overrides.txt` format (`0x005b8dba = sims_override_string_hash`).
pub fn parse_overrides_txt(src: &str) -> Result<Vec<(u32, String)>> {
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    for (idx, raw) in src.lines().enumerate() {
        let lineno = idx + 1;
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let Some((va_raw, name_raw)) = line.split_once('=') else {
            bail!("overrides.txt:{lineno}: invalid override line: {raw:?}");
        };
        let va_hex = va_raw.trim().trim_start_matches("0x").trim_start_matches("0X");
        let va = u32::from_str_radix(va_hex, 16)
            .with_context(|| format!("overrides.txt:{lineno}: invalid hex VA {va_raw:?}"))?;
        let name = name_raw.trim().to_string();
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            bail!("overrides.txt:{lineno}: invalid C identifier {name:?}");
        }
        if !seen.insert(va) {
            bail!("overrides.txt:{lineno}: duplicate override VA 0x{va:08x}");
        }
        entries.push((va, name));
    }
    Ok(entries)
}

/// Generate `sims_override_slots.h` and patch only the `wasm2c` shards containing hooked guest VAs.
pub fn patch_wasm2c_shards(
    entries: &[(u32, String)],
    raw_dir: &Path,
    patched_dir: &Path,
    prefix: &str,
) -> Result<usize> {
    fs::create_dir_all(patched_dir)?;

    // 1. Generate sims_override_slots.h
    let mut slots_h = String::new();
    slots_h.push_str("/* Auto-generated from overrides/overrides.txt — do not edit manually. */\n");
    slots_h.push_str("#ifndef SIMS_OVERRIDE_SLOTS_H\n");
    slots_h.push_str("#define SIMS_OVERRIDE_SLOTS_H\n\n");
    slots_h.push_str("#include <stdint.h>\n\n");
    slots_h.push_str(&format!(
        "#define SIMS_OVERRIDE_SLOT_COUNT {}u\n\n",
        entries.len()
    ));
    if !entries.is_empty() {
        slots_h.push_str(&format!(
            "static const uint32_t g_sims_override_vas[{}] = {{\n",
            entries.len()
        ));
        for (va, name) in entries {
            slots_h.push_str(&format!("    0x{va:08x}u, /* {name} */\n"));
        }
        slots_h.push_str("};\n");
    }
    slots_h.push_str("\n#endif /* SIMS_OVERRIDE_SLOTS_H */\n");
    fs::write(patched_dir.join("sims_override_slots.h"), slots_h)?;

    if entries.is_empty() {
        return Ok(0);
    }

    // 2. Map symbol name -> (slot_idx, va, func_name)
    let mut wanted: BTreeMap<String, (usize, u32, &str)> = BTreeMap::new();
    for (slot_idx, (va, name)) in entries.iter().enumerate() {
        let sym = format!("w2c_{prefix}_guest_{va:08x}");
        wanted.insert(sym, (slot_idx, *va, name.as_str()));
    }

    let sig_suffix = format!("(w2c_{prefix}* instance) {{");
    let sig_prefix = format!("void w2c_{prefix}_guest_");

    let mut found_syms: HashSet<String> = HashSet::new();
    let mut patched_shards = 0usize;

    for i in 0..NUM_SHARDS {
        let shard_name = format!("sims_guest_{i}.c");
        let raw_path = raw_dir.join(&shard_name);
        if !raw_path.is_file() {
            continue;
        }
        let txt = fs::read_to_string(&raw_path)
            .with_context(|| format!("read {}", raw_path.display()))?;

        // Quick pre-scan: only parse lines if the shard contains `void w2c_<prefix>_guest_`
        if !txt.contains(&sig_prefix) {
            continue;
        }

        let mut hooks: Vec<(String, usize, u32, &str)> = Vec::new();
        for line in txt.lines() {
            let trimmed = line.trim_end_matches('\r');
            if let Some(rest) = trimmed.strip_prefix("void ") {
                if let Some(sym) = rest.strip_suffix(&sig_suffix) {
                    if let Some(&(slot_idx, va, name)) = wanted.get(sym) {
                        hooks.push((sym.to_string(), slot_idx, va, name));
                        found_syms.insert(sym.to_string());
                    }
                }
            }
        }

        if hooks.is_empty() {
            continue;
        }

        let mut out_txt = txt;
        let mut wrappers = String::new();
        wrappers.push_str("\n/* === SIMS_OVERRIDE_DISPATCH_WRAPPERS (auto-generated) === */\n");
        wrappers.push_str("#include \"sims_types.h\"\n");
        wrappers.push_str(
            "extern __attribute__((visibility(\"hidden\"))) sims_override_fn_t g_sims_overrides[];\n",
        );

        for (sym, slot_idx, va, name) in &hooks {
            let orig_sig = format!("void {sym}(w2c_{prefix}* instance) {{");
            let renamed_sig = format!("static void {sym}__orig(w2c_{prefix}* instance) {{");
            let match_count = out_txt.matches(&orig_sig).count();
            if match_count != 1 {
                bail!(
                    "expected 1 definition of {sym} in {shard_name}, got {match_count}"
                );
            }
            out_txt = out_txt.replacen(&orig_sig, &renamed_sig, 1);
            wrappers.push_str(&format!(
                "\n/* Hook slot {slot_idx}: 0x{va:08x} -> {name} */\n\
                 void {sym}(w2c_{prefix}* instance) {{\n  \
                   sims_override_fn_t fn = __atomic_load_n(&g_sims_overrides[{slot_idx}u], __ATOMIC_ACQUIRE);\n  \
                   if (__builtin_expect(fn != NULL && instance->w2c_resume_next == 0u, 1)) {{\n    \
                     fn((sims_guest_ctx_t*)instance->w2c_env_instance, (sims_orig_fn_t){sym}__orig);\n    \
                     return;\n  \
                   }}\n  \
                   {sym}__orig(instance);\n\
                 }}\n"
            ));
        }

        out_txt.push_str(&wrappers);
        fs::write(patched_dir.join(&shard_name), out_txt)?;
        patched_shards += 1;
    }

    let missing: Vec<&String> = wanted
        .keys()
        .filter(|sym| !found_syms.contains(*sym))
        .collect();
    if !missing.is_empty() {
        bail!("hooked function(s) not found in wasm2c shards: {missing:?}");
    }

    Ok(patched_shards)
}

pub fn so_filename_for_target(target: &str) -> String {
    let arch = target.split('-').next().unwrap_or("aarch64");
    format!("sims_guest.{arch}.so")
}

/// Compile `wasm_bytes` -> sharded `wasm2c` -> patch overrides -> `sims_guest.<arch>.so`.
pub fn build_wasm2c_so(
    tc: &Wasm2cToolchain,
    wasm_path: &Path,
    out_dir: &Path,
    target_triple: &str,
    jobs: usize,
) -> Result<PathBuf> {
    let work_dir = out_dir.join(".wasm2c_work");
    if work_dir.exists() {
        let _ = fs::remove_dir_all(&work_dir);
    }
    let raw_dir = work_dir.join("raw");
    let patched_dir = work_dir.join("patched");
    let obj_dir = work_dir.join("obj");
    let inc_dir = work_dir.join("inc");
    fs::create_dir_all(&raw_dir)?;
    fs::create_dir_all(&patched_dir)?;
    fs::create_dir_all(&obj_dir)?;
    fs::create_dir_all(&inc_dir)?;

    fs::write(inc_dir.join("sims_types.h"), EMBEDDED_SIMS_TYPES_H)?;
    let glue_c = work_dir.join("wasm2c_glue.c");
    fs::write(&glue_c, EMBEDDED_WASM2C_GLUE_C)?;

    // 1. Run `wasm2c --num-outputs=256 -n simsguest`
    println!("      [1/4] Running wasm2c (256 shards)...");
    let t_w2c = Instant::now();
    let status = Command::new(&tc.wasm2c)
        .arg(format!("--num-outputs={NUM_SHARDS}"))
        .arg("-n")
        .arg(WASM2C_PREFIX)
        .arg(wasm_path)
        .arg("-o")
        .arg(raw_dir.join("sims_guest.c"))
        .status()
        .with_context(|| format!("failed to launch {}", tc.wasm2c.display()))?;
    if !status.success() {
        bail!("wasm2c exited with {status}");
    }
    println!("            wasm2c finished in {:.2?}", t_w2c.elapsed());

    // 2. Patch C override slots
    println!("      [2/4] Patching C override slots (overrides.txt)...");
    let entries = parse_overrides_txt(EMBEDDED_OVERRIDES_TXT)?;
    let patched_shards = patch_wasm2c_shards(&entries, &raw_dir, &patched_dir, WASM2C_PREFIX)?;
    println!(
        "            {} override(s) patched across {} shard(s)",
        entries.len(),
        patched_shards
    );

    // 3. Compile 256 shards + wasm2c_glue.c in parallel with clang -O2
    let is_aarch64 = target_triple.starts_with("aarch64");
    let mut cflags: Vec<String> = vec![
        format!(
            "--target={}",
            if is_aarch64 {
                "aarch64-linux-gnu"
            } else {
                "x86_64-linux-gnu"
            }
        ),
    ];
    if is_aarch64 {
        cflags.push("-mcpu=cortex-a35".into());
    }
    if let Some(sysroot) = &tc.sysroot {
        cflags.push(format!("--sysroot={}", sysroot.display()));
        let multiarch = if is_aarch64 {
            "aarch64-linux-gnu"
        } else {
            "x86_64-linux-gnu"
        };
        let multi_inc = sysroot.join("usr").join("include").join(multiarch);
        if multi_inc.is_dir() {
            cflags.push("-isystem".into());
            cflags.push(multi_inc.display().to_string());
        }
        let usr_inc = sysroot.join("usr").join("include");
        if usr_inc.is_dir() {
            cflags.push("-isystem".into());
            cflags.push(usr_inc.display().to_string());
        }
    }
    cflags.extend([
        "-O2".into(),
        "-fPIC".into(),
        "-fvisibility=hidden".into(),
        "-std=gnu11".into(),
        "-DNDEBUG".into(),
        "-DWASM_RT_USE_MMAP=1".into(),
        "-DWASM_RT_MEMCHECK_GUARD_PAGES=1".into(),
        "-DWASM_RT_USE_SEGUE=0".into(),
        "-DWASM_RT_STACK_EXHAUSTION_HANDLER=1".into(),
        "-I".into(),
        tc.wabt_include.display().to_string(),
        "-I".into(),
        tc.wabt_wasm2c.display().to_string(),
        "-I".into(),
        inc_dir.display().to_string(),
        "-I".into(),
        raw_dir.display().to_string(),
        "-I".into(),
        patched_dir.display().to_string(),
        "-Wno-unused-function".into(),
        "-Wno-unused-variable".into(),
        "-Wno-unused-parameter".into(),
        "-Wno-tautological-constant-out-of-range-compare".into(),
    ]);

    let mut tasks: Vec<(PathBuf, PathBuf)> = Vec::with_capacity(NUM_SHARDS + 1);
    let mut all_objs: Vec<PathBuf> = Vec::with_capacity(NUM_SHARDS + 1);
    for i in 0..NUM_SHARDS {
        let patched_src = patched_dir.join(format!("sims_guest_{i}.c"));
        let src = if patched_src.is_file() {
            patched_src
        } else {
            raw_dir.join(format!("sims_guest_{i}.c"))
        };
        let obj = obj_dir.join(format!("sims_guest_{i}.o"));
        all_objs.push(obj.clone());
        tasks.push((src, obj));
    }
    let glue_obj = obj_dir.join("wasm2c_glue.o");
    all_objs.push(glue_obj.clone());
    tasks.push((glue_c, glue_obj));

    let n_jobs = jobs.max(1);
    println!(
        "      [3/4] Compiling {} C units with clang -O2 ({n_jobs} threads)...",
        tasks.len()
    );
    let t_cc = Instant::now();
    let next_idx = AtomicUsize::new(0);
    let first_err: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    let total_tasks = tasks.len();

    std::thread::scope(|s| {
        for _ in 0..n_jobs.min(total_tasks) {
            s.spawn(|| loop {
                if first_err.lock().unwrap().is_some() {
                    break;
                }
                let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                if idx >= total_tasks {
                    break;
                }
                let (src, obj) = &tasks[idx];
                let out = Command::new(&tc.clang)
                    .args(&cflags)
                    .arg("-c")
                    .arg(src)
                    .arg("-o")
                    .arg(obj)
                    .output();
                match out {
                    Ok(o) if o.status.success() => {}
                    Ok(o) => {
                        let stderr = String::from_utf8_lossy(&o.stderr);
                        let mut guard = first_err.lock().unwrap();
                        if guard.is_none() {
                            *guard = Some(anyhow::anyhow!(
                                "clang failed on {} ({}):\n{}",
                                src.display(),
                                o.status,
                                stderr
                            ));
                        }
                        break;
                    }
                    Err(e) => {
                        let mut guard = first_err.lock().unwrap();
                        if guard.is_none() {
                            *guard = Some(anyhow::anyhow!(
                                "failed to invoke {}: {e}",
                                tc.clang.display()
                            ));
                        }
                        break;
                    }
                }
            });
        }
    });
    if let Some(e) = first_err.into_inner().unwrap() {
        return Err(e);
    }
    println!("            compiled {} objects in {:.2?}", tasks.len(), t_cc.elapsed());

    // 4. Link with ld.lld -shared
    let so_name = so_filename_for_target(target_triple);
    let out_so = out_dir.join(&so_name);
    let tmp_so = out_dir.join(format!("{so_name}.tmp"));
    let rsp_file = work_dir.join("objects.rsp");
    let rsp_body: String = all_objs
        .iter()
        .map(|p| {
            let s = p.display().to_string().replace('\\', "/");
            format!("\"{s}\"\n")
        })
        .collect();
    fs::write(&rsp_file, rsp_body)?;

    println!("      [4/4] Linking {so_name} with ld.lld...");
    let t_ld = Instant::now();
    let mut ld_cmd = Command::new(&tc.clang);
    ld_cmd
        .arg(format!(
            "--target={}",
            if is_aarch64 {
                "aarch64-linux-gnu"
            } else {
                "x86_64-linux-gnu"
            }
        ))
        .arg("-shared")
        .arg("-fuse-ld=lld");
    if let Some(sysroot) = &tc.sysroot {
        ld_cmd.arg(format!("--sysroot={}", sysroot.display()));
        let sys_lib = sysroot.join("usr").join("lib");
        if sys_lib.is_dir() {
            ld_cmd.arg(format!("-B{}", sys_lib.display()));
            ld_cmd.arg(format!("-L{}", sys_lib.display()));
        }
    }
    if let Some(lld_dir) = &tc.lld_dir {
        ld_cmd.arg(format!("-B{}", lld_dir.display()));
    }
    let ld_out = ld_cmd
        .arg(format!("-Wl,-soname,{so_name}"))
        .arg("-Wl,--build-id=none")
        .arg(format!("@{}", rsp_file.display()))
        .arg("-lm")
        .arg("-lpthread")
        .arg("-o")
        .arg(&tmp_so)
        .output()
        .with_context(|| format!("failed to invoke linker {}", tc.clang.display()))?;
    if !ld_out.status.success() {
        let stderr = String::from_utf8_lossy(&ld_out.stderr);
        bail!("ld.lld failed ({}):\n{stderr}", ld_out.status);
    }

    if let Some(strip_bin) = &tc.strip {
        let st = Command::new(strip_bin)
            .arg("--strip-unneeded")
            .arg(&tmp_so)
            .status();
        if !matches!(st, Ok(s) if s.success()) {
            eprintln!(
                "      [warn] {} failed on {}, keeping unstripped .so",
                strip_bin.display(),
                tmp_so.display()
            );
        }
    }

    if out_so.exists() {
        let _ = fs::remove_file(&out_so);
    }
    fs::rename(&tmp_so, &out_so)?;
    let _ = fs::remove_dir_all(&work_dir);
    println!(
        "            linked {so_name} ({:.2} MiB) in {:.2?}",
        fs::metadata(&out_so)?.len() as f64 / 1_048_576.0,
        t_ld.elapsed()
    );
    Ok(out_so)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_embedded_overrides_txt() {
        let entries = parse_overrides_txt(EMBEDDED_OVERRIDES_TXT).expect("parse embedded overrides.txt");
        assert_eq!(entries.len(), 11);
        assert_eq!(entries[0], (0x005b8dba, "sims_override_string_hash".to_string()));
        assert_eq!(entries[10], (0x004bd781, "sims_override_iso_zsprite_flipped_clipped".to_string()));
    }

    #[test]
    fn patches_shard_and_generates_slots_header() {
        let tmp = std::env::temp_dir().join("sims_wasm2c_patch_test");
        let _ = fs::remove_dir_all(&tmp);
        let raw = tmp.join("raw");
        let patched = tmp.join("patched");
        fs::create_dir_all(&raw).unwrap();

        fs::write(
            raw.join("sims_guest_0.c"),
            "void w2c_simsguest_guest_005b8dba(w2c_simsguest* instance) {\n  return;\n}\n",
        )
        .unwrap();
        fs::write(
            raw.join("sims_guest_1.c"),
            "void w2c_simsguest_guest_00401000(w2c_simsguest* instance) {\n  return;\n}\n",
        )
        .unwrap();

        let entries = vec![(0x005b8dba, "sims_override_string_hash".to_string())];
        let count = patch_wasm2c_shards(&entries, &raw, &patched, WASM2C_PREFIX).unwrap();
        assert_eq!(count, 1);
        assert!(patched.join("sims_override_slots.h").is_file());
        assert!(patched.join("sims_guest_0.c").is_file());
        assert!(!patched.join("sims_guest_1.c").is_file());

        let shard0 = fs::read_to_string(patched.join("sims_guest_0.c")).unwrap();
        assert!(shard0.contains("static void w2c_simsguest_guest_005b8dba__orig(w2c_simsguest* instance) {"));
        assert!(shard0.contains("g_sims_overrides[0u]"));
        assert!(shard0.contains("instance->w2c_resume_next == 0u"));

        let _ = fs::remove_dir_all(&tmp);
    }
}
