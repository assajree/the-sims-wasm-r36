//! Compile PE32 x86 images to WebAssembly, without filesystem or browser dependencies.

mod guestmem;
mod pe;
mod translate;
mod wasm;
mod x86;

#[cfg(feature = "browser")]
mod browser;
mod compiler;

pub use compiler::{Artifact, CompileError, Compiler, Metadata, ModuleMetadata};

mod profile;
pub use profile::complete_profile_json;

mod load;
pub use load::{LoadPlan, LoadSpan};
pub use pe::{ExportTarget, PeExport};

#[doc(hidden)]
pub fn promote_native_wasm_for_test(
    code: &[u8],
    block_trace_import: Option<u32>,
    allow_func_wide: bool,
    has_loops: bool,
) -> (Vec<u8>, Vec<(u32, u32)>) {
    translate::optimize::promote_native_wasm_for_test(
        code,
        block_trace_import,
        allow_func_wide,
        has_loops,
    )
}

/// Compile a synthetic x86 PE + optional DLL with `native_kernels = true` for Wasmtime JIT tests.
/// Returns `(wasm_bytes, func_addrs, table_addr, tramp_base)`.
#[doc(hidden)]
#[allow(clippy::type_complexity)]
pub fn compile_native_test_module(
    code_writes: &[(u32, &[u8])],
    entry_va: u32,
    extra_roots: &[u32],
    imports: &[(&str, &str, u32)],
    dll_base: Option<(u32, &[(&str, &str, u32)], &[(u32, &[u8])])>,
) -> Result<(Vec<u8>, Vec<u32>, u32, u32), String> {
    compile_test_module_with_mode(code_writes, entry_va, extra_roots, imports, dll_base, true)
        .map(|(w, f, t, tr, _)| (w, f, t, tr))
}

/// Compile a synthetic x86 PE + optional DLL with configurable `native_mode` for differential tests.
/// Returns `(wasm_bytes, func_addrs, table_addr, tramp_base, blocks_by_func)`.
#[doc(hidden)]
#[allow(clippy::type_complexity)]
pub fn compile_test_module_with_mode(
    code_writes: &[(u32, &[u8])],
    entry_va: u32,
    extra_roots: &[u32],
    imports: &[(&str, &str, u32)],
    dll_base: Option<(u32, &[(&str, &str, u32)], &[(u32, &[u8])])>,
    native_mode: bool,
) -> Result<(Vec<u8>, Vec<u32>, u32, u32, Vec<(u32, Vec<u32>)>), String> {
    let mut mem = guestmem::GuestMem::new();
    for &(va, bytes) in code_writes {
        mem.write(va as usize, bytes);
    }
    let exe_imports: Vec<pe::PeImport> = imports
        .iter()
        .map(|&(dll, name, iat_va)| pe::PeImport {
            dll: dll.to_string(),
            name: Some(name.to_string()),
            ordinal: None,
            hint: None,
            iat_va,
        })
        .collect();
    let max_end = code_writes
        .iter()
        .map(|&(va, b)| va.saturating_add(b.len() as u32))
        .max()
        .unwrap_or(0x0050_0000);
    let image_end = max_end.max(0x0050_0000).saturating_add(0xfff) & !0xfff;
    let size_of_image = image_end.saturating_sub(0x0040_0000);
    let text_size = size_of_image.saturating_sub(0x1000).max(0x000f_0000);
    let info = pe::PeInfo {
        name: None,
        is_dll: false,
        exports: vec![],
        entry_va,
        image_base: 0x0040_0000,
        size_of_image,
        size_of_headers: 0,
        reloc_rva: 0,
        reloc_size: 0,
        imports: exe_imports,
        sections: vec![pe::PeSection {
            name: ".text".into(),
            rva: 0x1000,
            virtual_size: text_size,
            file_offset: 0,
            size_of_raw_data: text_size,
            characteristics: 0x6000_0020,
            va: 0x0040_1000,
        }],
    };

    let dll_info_opt = dll_base.map(|(base, dll_imps, dll_writes)| {
        for &(va, bytes) in dll_writes {
            mem.write(va as usize, bytes);
        }
        let pe_imps = dll_imps
            .iter()
            .map(|&(dll, name, iat_va)| pe::PeImport {
                dll: dll.to_string(),
                name: Some(name.to_string()),
                ordinal: None,
                hint: None,
                iat_va,
            })
            .collect();
        (
            base,
            pe::PeInfo {
                name: Some("test.dll".into()),
                is_dll: true,
                exports: vec![],
                entry_va: base + 0x1000,
                image_base: base,
                size_of_image: 0x0002_0000,
                size_of_headers: 0,
                reloc_rva: 0,
                reloc_size: 0,
                imports: pe_imps,
                sections: vec![pe::PeSection {
                    name: ".text".into(),
                    rva: 0x1000,
                    virtual_size: 0x0001_0000,
                    file_offset: 0,
                    size_of_raw_data: 0x0001_0000,
                    characteristics: 0x6000_0020,
                    va: base + 0x1000,
                }],
            },
        )
    });

    let modules: Vec<translate::program::ModuleImage<'_>> = dll_info_opt
        .as_ref()
        .map(|(base, dinfo)| {
            vec![translate::program::ModuleImage {
                base: *base,
                size_of_image: dinfo.size_of_image,
                info: dinfo,
            }]
        })
        .unwrap_or_default();

    let program = translate::program::translate_program_native(
        &mem,
        0,
        entry_va,
        &info,
        extra_roots,
        &modules,
        native_mode,
    )
    .map_err(|e| e.to_string())?;
    wasmparser::Validator::new_with_features(wasmparser::WasmFeatures::WASM1)
        .validate_all(&program.wasm)
        .map_err(|e| format!("wasm validation failed: {e}"))?;
    Ok((
        program.wasm,
        program.func_addrs,
        program.table_addr,
        program.tramp_base,
        program.blocks_by_func,
    ))
}

/// Structural Wasm stats for `sims-native-host` differential tests.
/// Returns `(imported_globals, per_func: Vec<(popcnt, br_table, call_idx_1, loop_count)>)`.
#[doc(hidden)]
#[allow(clippy::type_complexity)]
pub fn inspect_wasm_for_test(wasm: &[u8]) -> (usize, Vec<(usize, usize, usize, usize)>) {
    let mut imported_globals = 0usize;
    let mut per_func = Vec::new();
    for payload in wasmparser::Parser::new(0).parse_all(wasm) {
        match payload.expect("valid wasm") {
            wasmparser::Payload::ImportSection(reader) => {
                for imp in reader {
                    if matches!(imp.expect("valid import").ty, wasmparser::TypeRef::Global(_)) {
                        imported_globals += 1;
                    }
                }
            }
            wasmparser::Payload::CodeSectionEntry(body) => {
                let mut reader = body.get_operators_reader().expect("valid body");
                let (mut popcnt, mut br_table, mut call1, mut loops) = (0, 0, 0, 0);
                while !reader.eof() {
                    match reader.read().expect("valid op") {
                        wasmparser::Operator::I32Popcnt => popcnt += 1,
                        wasmparser::Operator::BrTable { .. } => br_table += 1,
                        wasmparser::Operator::Call { function_index: 1 } => call1 += 1,
                        wasmparser::Operator::Loop { .. } => loops += 1,
                        _ => {}
                    }
                }
                per_func.push((popcnt, br_table, call1, loops));
            }
            _ => {}
        }
    }
    (imported_globals, per_func)
}
