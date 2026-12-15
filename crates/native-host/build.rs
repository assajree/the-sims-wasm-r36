fn main() {
    println!("cargo:rerun-if-changed=../../overrides/include/sims_types.h");
    println!("cargo:rerun-if-changed=../../overrides/include/sims_guest_api.h");
    println!("cargo:rerun-if-changed=../../overrides/overrides.txt");

    // Gate C override compilation strictly to Linux targets so Windows MSVC
    // `compile_guest` (`sims-builder`) CI builds stay unaffected.
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "linux" {
        return;
    }

    let manifest_dir = std::path::PathBuf::from(
        std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"),
    );
    let overrides_dir = manifest_dir.join("../../overrides");
    let include_dir = overrides_dir.join("include");
    let src_dir = overrides_dir.join("src");

    let mut c_files = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&src_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) == Some("c") {
                println!("cargo:rerun-if-changed={}", p.display());
                c_files.push(p);
            }
        }
    }
    c_files.sort();
    if c_files.is_empty() {
        return;
    }

    let mut build = cc::Build::new();
    build.include(&include_dir);
    build.opt_level(2);
    build.flag_if_supported("-std=c11");
    build.flag_if_supported("-Wall");
    build.flag_if_supported("-Wextra");
    for p in &c_files {
        build.file(p);
    }
    build.compile("sims_host_overrides");
}
