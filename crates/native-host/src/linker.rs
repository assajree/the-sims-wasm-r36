//! Guest PE image mapper, IAT patcher, and Wasmtime import trampoline installer.
//!
//! Direct Rust port of `web/runtime/machine.js` and `web/runtime/linker.js`.

use crate::host_memory::SharedGuestMemory;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sims_compiler::{complete_profile_json, Compiler, LoadPlan, ModuleMetadata};
use sims_runtime::{
    kernel::{manifest, resolve, Api, Kernel},
    Process,
};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use wasmtime::{Global, Instance, StoreContextMut, Table, Val};

pub const API_BASE: u32 = 0x0080_0000;
pub const IDX_CACHE_ADDR: u32 = 0x00a2_0000;
pub const IDX_CACHE_SIZE: u32 = 2048 * 8;
pub const HOST_FLAGS_ADDR: u32 = 0x00a2_4000;
pub const HOST_FLAGS_SIZE: u32 = 4096;
pub const HOST_FLAG_PAN_LOD_OFFSET: u32 = 0x00;
pub const HOST_FLAG_ISO_CULL_DISABLED_OFFSET: u32 = 0x04;
pub const HOST_FLAG_LOD_SHADOW_SKIP_COUNT_OFFSET: u32 = 0x08;
pub const ALLOCATION_START: u32 = 0x0100_0000;
pub const ADDRESS_LIMIT: u64 = 0x8000_0000;
pub const MAIN_TEB: u32 = 0x1f00_0000;
pub const MAIN_STACK_BASE: u32 = 0x00ef_f010;
pub const TRAMPOLINE_CAPACITY: u32 = 16_384;

pub const REGISTER_NAMES: [&str; 16] = [
    "eax",
    "ecx",
    "edx",
    "ebx",
    "esp",
    "ebp",
    "esi",
    "edi",
    "flags",
    "fp_top",
    "fp_status",
    "trap_va",
    "call_target",
    "resume_next",
    "actual_return",
    "teb_base",
];

/// Compact runtime linking metadata (compatible with both full `sims_guest.json`
/// and compact `sims_guest.meta.json`).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeMetadata {
    pub func_addrs: Vec<u32>,
    pub func_count: u32,
    pub table_addr: u32,
    pub tramp_base: u32,
    pub entry: u32,
    pub command_line_addr: u32,
}

impl RuntimeMetadata {
    pub fn load(path: &Path) -> Result<Self> {
        let file = fs::File::open(path)
            .with_context(|| format!("open metadata {}", path.display()))?;
        let reader = std::io::BufReader::with_capacity(256 * 1024, file);
        serde_json::from_reader(reader)
            .with_context(|| format!("parse metadata JSON {}", path.display()))
    }

    pub fn save_compact(&self, path: &Path) -> Result<()> {
        let json = serde_json::to_string(self)?;
        fs::write(path, json).with_context(|| format!("write compact metadata {}", path.display()))
    }
}

/// Build `LoadPlan` (relocated PE bytes + module exports/imports) directly from
/// `game_dir/{Sims.exe, gimex.dll, ijl10.dll}` using the Complete Collection profile.
pub fn build_load_plan(game_dir: &Path) -> Result<(LoadPlan, Vec<String>)> {
    let profile: serde_json::Value =
        serde_json::from_str(complete_profile_json()).context("parse profile JSON")?;

    let exe_path = game_dir.join("Sims.exe");
    let exe_bytes =
        fs::read(&exe_path).with_context(|| format!("read {}", exe_path.display()))?;

    let mut compiler = Compiler::new(&exe_bytes).map_err(|e| anyhow::anyhow!("Compiler::new: {e}"))?;
    let mut image_paths = vec!["C:\\Sims\\Sims.exe".to_string()];

    if let Some(mods) = profile["modules"].as_array() {
        for m in mods {
            let name = m["name"].as_str().context("module name missing")?;
            let base = m["base"].as_u64().context("module base missing")? as u32;
            let mod_path = game_dir.join(name);
            let mod_bytes =
                fs::read(&mod_path).with_context(|| format!("read {}", mod_path.display()))?;
            compiler
                .add_module(&mod_bytes, base)
                .map_err(|e| anyhow::anyhow!("add_module({name} @ {base:#x}): {e}"))?;
            image_paths.push(format!("C:\\Sims\\{name}"));
        }
    }

    let plan = compiler.load_plan();
    Ok((plan, image_paths))
}

/// Reserve/adopt guest regions, copy PE spans, write command line, TEB, and function address table.
pub fn map_guest_memory<M: sims_runtime::GuestMemory>(
    process: &mut Process<M>,
    kernel: &mut Kernel,
    shared_mem: &SharedGuestMemory,
    metadata: &RuntimeMetadata,
    plan: &LoadPlan,
    command_line: &str,
) -> Result<()> {
    let cmd_addr = metadata.command_line_addr;
    if !(0x10000..=0xffff_f000).contains(&cmd_addr) || cmd_addr % 4096 != 0 {
        anyhow::bail!("invalid commandLineAddr {cmd_addr:#x}");
    }
    if command_line.contains('\0') || command_line.len() + 1 > 4096 {
        anyhow::bail!("command line must fit in 4096 bytes with no NULs");
    }

    process
        .reserve(0, 0x10000)
        .map_err(|e| anyhow::anyhow!("reserve(0): {e}"))?;
    process
        .reserve(API_BASE, 0x10_0000)
        .map_err(|e| anyhow::anyhow!("reserve(API_BASE): {e}"))?;
    process
        .adopt(0x00e0_0000, 0x10_0000, true)
        .map_err(|e| anyhow::anyhow!("adopt(stack): {e}"))?;
    process
        .adopt(MAIN_TEB, 0x10000, true)
        .map_err(|e| anyhow::anyhow!("adopt(TEB): {e}"))?;
    process
        .adopt(cmd_addr, 4096, true)
        .map_err(|e| anyhow::anyhow!("adopt(commandLine): {e}"))?;
    let func_table_size = (metadata.func_count + 4) * 4;
    process
        .adopt(metadata.table_addr, func_table_size, true)
        .map_err(|e| anyhow::anyhow!("adopt(funcTable): {e}"))?;
    if metadata.table_addr.saturating_add(func_table_size) <= IDX_CACHE_ADDR {
        process
            .adopt(IDX_CACHE_ADDR, IDX_CACHE_SIZE, true)
            .map_err(|e| anyhow::anyhow!("adopt(idxCache): {e}"))?;
    }
    if IDX_CACHE_ADDR.saturating_add(IDX_CACHE_SIZE) <= HOST_FLAGS_ADDR {
        process
            .adopt(HOST_FLAGS_ADDR, HOST_FLAGS_SIZE, true)
            .map_err(|e| anyhow::anyhow!("adopt(hostFlags): {e}"))?;
    }

    for image in &plan.images {
        process
            .adopt(image.base, image.size_of_image, true)
            .map_err(|e| anyhow::anyhow!("adopt(image @ {:#x}): {e}", image.base))?;
    }

    for span in &plan.spans {
        let slice = &plan.bytes[span.offset..span.offset + span.length as usize];
        shared_mem
            .write_bytes(span.address, slice)
            .map_err(|e| anyhow::anyhow!("write span @ {:#x}: {e}", span.address))?;
    }

    let mut cmd_bytes = command_line.as_bytes().to_vec();
    cmd_bytes.push(0);
    process
        .write(cmd_addr, &cmd_bytes)
        .map_err(|e| anyhow::anyhow!("write commandLine: {e}"))?;
    kernel
        .set_command_line(process, cmd_addr)
        .map_err(|e| anyhow::anyhow!("set_command_line: {e}"))?;

    // Initialize main thread TEB fields matching `web/runtime/machine.js`.
    for (offset, value) in [
        (0x00u32, 0xffff_ffffu32),
        (0x04, 0x00f0_0000),
        (0x08, 0x00e0_0000),
        (0x18, MAIN_TEB),
        (0x24, 1),
    ] {
        shared_mem
            .write_u32(MAIN_TEB + offset, value)
            .map_err(|e| anyhow::anyhow!("write TEB+{offset:#x}: {e}"))?;
    }

    for (index, &addr) in metadata.func_addrs.iter().enumerate() {
        shared_mem
            .write_u32(metadata.table_addr + (index as u32) * 4, addr)
            .map_err(|e| anyhow::anyhow!("write funcTable[{index}]: {e}"))?;
    }

    Ok(())
}

#[derive(Clone, Debug)]
pub struct Binding {
    pub label: String,
    pub api: Option<Api>,
}

#[derive(Clone)]
pub struct PreparedImports {
    pub bindings: Vec<Binding>,
    pub aliases: Vec<(u32, u32)>,
    pub trap_slot: u32,
}

/// Resolve all static PE imports + native runtime API bindings, install module catalog
/// into `kernel`, patch IAT entries in guest memory, and build table alias mapping.
pub fn prepare_imports(
    kernel: &mut Kernel,
    plan: &LoadPlan,
    image_paths: &[String],
    metadata: &RuntimeMetadata,
    shared_mem: &SharedGuestMemory,
) -> Result<PreparedImports> {
    let mut static_imports = Vec::new();
    for image in &plan.images {
        for imp in &image.imports {
            static_imports.push(imp.clone());
        }
    }

    let mut bindings: Vec<Binding> = static_imports
        .iter()
        .map(|imp| {
            let name = match &imp.name {
                Some(n) => n.clone(),
                None => format!("#{}", imp.ordinal.unwrap_or(0)),
            };
            let api = resolve(&imp.dll, &name);
            Binding {
                label: format!("{}!{name}", imp.dll),
                api,
            }
        })
        .collect();

    let native_apis = manifest();
    let mut native_dlls = HashSet::new();
    let mut native_bindings_json = Vec::with_capacity(native_apis.len());

    for &api in native_apis {
        let address = API_BASE + (bindings.len() as u32) * 4;
        bindings.push(Binding {
            label: format!("{}!{}", api.dll, api.name),
            api: Some(api),
        });
        native_dlls.insert(api.dll.to_string());
        native_bindings_json.push(serde_json::json!({
            "dll": api.dll,
            "name": api.name,
            "address": address,
        }));
    }

    if bindings.len() as u32 + 16 > TRAMPOLINE_CAPACITY {
        anyhow::bail!(
            "Import trampoline capacity exceeded: {} + 16 > {}",
            bindings.len(),
            TRAMPOLINE_CAPACITY
        );
    }

    // Build `ModuleCatalog` JSON configuration matching `crates/runtime/src/modules/config.rs`.
    let mut images_json = Vec::with_capacity(plan.images.len());
    for (idx, image) in plan.images.iter().enumerate() {
        let mut val = serde_json::to_value(image)?;
        if let Some(obj) = val.as_object_mut() {
            if let Some(path) = image_paths.get(idx) {
                obj.insert("path".to_string(), serde_json::Value::String(path.clone()));
            }
        }
        images_json.push(val);
    }
    let mut native_dlls_vec: Vec<String> = native_dlls.into_iter().collect();
    native_dlls_vec.sort();

    let module_config = serde_json::json!({
        "images": images_json,
        "nativeDlls": native_dlls_vec,
        "nativeBindings": native_bindings_json,
    });
    kernel
        .install_modules(&module_config.to_string())
        .map_err(|e| anyhow::anyhow!("install_modules: {e}"))?;

    let mut aliases: Vec<(u32, u32)> = (0..bindings.len() as u32)
        .map(|index| (metadata.func_count + 1 + index, metadata.tramp_base + index + 16))
        .collect();

    let func_index: HashMap<u32, u32> = metadata
        .func_addrs
        .iter()
        .enumerate()
        .map(|(i, &va)| (va, i as u32 + 1))
        .collect();

    for (index, imp) in static_imports.iter().enumerate() {
        let resolved = match &imp.name {
            Some(name) => kernel.export_address(&imp.dll, Some(name), None),
            None => kernel.export_address(&imp.dll, None, imp.ordinal),
        };
        let address = resolved.unwrap_or(API_BASE + (index as u32) * 4);
        shared_mem
            .write_u32(imp.iat_va, address)
            .map_err(|e| anyhow::anyhow!("patch IAT {:#x}: {e}", imp.iat_va))?;

        if let Some(&func_slot) = func_index.get(&address) {
            aliases[index].1 = func_slot;
        } else if address >= API_BASE && address < API_BASE + (bindings.len() as u32) * 4 {
            let slot = (address - API_BASE) / 4;
            aliases[index].1 = metadata.tramp_base + slot + 16;
        } else {
            anyhow::bail!(
                "Import {}!{:?} targets an untranslated function {address:#x}",
                imp.dll,
                imp.name
            );
        }
    }

    Ok(PreparedImports {
        bindings,
        aliases,
        trap_slot: metadata.tramp_base,
    })
}

/// Bind the 16 guest CPU register globals for a freshly-instantiated thread `Instance`.
///
/// Native AOT modules (Phase C2.1) define and export all 16 register globals inline inside
/// `VMContext` for 1-load access; legacy/upstream modules import them from `env`.
/// When exported globals are present, they are initialized from `init_values` and returned;
/// otherwise `imported_fallback` is returned unchanged.
pub fn resolve_register_globals<T>(
    mut store: StoreContextMut<'_, T>,
    instance: &Instance,
    imported_fallback: [Global; 16],
    init_values: [i32; 16],
) -> Result<[Global; 16]> {
    if instance.get_global(&mut store, REGISTER_NAMES[0]).is_none() {
        return Ok(imported_fallback);
    }
    let mut exported = Vec::with_capacity(16);
    for (i, &name) in REGISTER_NAMES.iter().enumerate() {
        let g = instance
            .get_global(&mut store, name)
            .with_context(|| format!("missing exported register global `{name}`"))?;
        if init_values[i] != 0 {
            g.set(&mut store, Val::I32(init_values[i]))
                .map_err(|e| anyhow::anyhow!("init exported global {name}: {e:?}"))?;
        }
        exported.push(g);
    }
    Ok(exported.try_into().unwrap())
}

/// Wire each guest thread's private `Table` slots to its instance's trampolines & trap handler.
pub fn attach_imports<T>(
    mut store: StoreContextMut<'_, T>,
    table: &Table,
    imports: &PreparedImports,
) -> Result<()> {
    let trap = table
        .get(&mut store, u64::from(imports.trap_slot))
        .context("missing trap trampoline in table")?;
    table
        .set(&mut store, 0, trap)
        .map_err(|e| anyhow::anyhow!("table.set(0): {e:?}"))?;

    for &(dest, src) in &imports.aliases {
        let func = table
            .get(&mut store, u64::from(src))
            .with_context(|| format!("missing source table entry {src}"))?;
        table
            .set(&mut store, u64::from(dest), func)
            .map_err(|e| anyhow::anyhow!("table.set({dest} <- {src}): {e:?}"))?;
    }
    Ok(())
}

/// Topological DLL initialization order matching `web/runtime/linker.js:initializationOrder`.
/// Returns `(name, base, entry)` for each DLL that has an entry point.
pub fn initialization_order(images: &[ModuleMetadata]) -> Vec<(String, u32, u32)> {
    let mut by_name: HashMap<String, &ModuleMetadata> = HashMap::new();
    for img in images.iter().filter(|i| i.is_dll) {
        if let Some(name) = &img.name {
            by_name.insert(name.to_ascii_lowercase(), img);
        }
    }

    let mut visited = HashSet::new();
    let mut order = Vec::new();

    fn visit(
        img: &ModuleMetadata,
        by_name: &HashMap<String, &ModuleMetadata>,
        visited: &mut HashSet<u32>,
        order: &mut Vec<(String, u32, u32)>,
    ) {
        if !visited.insert(img.base) {
            return;
        }
        for dep in &img.imports {
            if let Some(&dep_mod) = by_name.get(&dep.dll.to_ascii_lowercase()) {
                visit(dep_mod, by_name, visited, order);
            }
        }
        if let Some(entry) = img.entry {
            let name = img.name.clone().unwrap_or_else(|| format!("dll@{:#x}", img.base));
            order.push((name, img.base, entry));
        }
    }

    for img in images.iter().filter(|i| i.is_dll) {
        visit(img, &by_name, &mut visited, &mut order);
    }

    order
}
