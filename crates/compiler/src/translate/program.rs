//! Assemble discovered guest functions into an executable Wasm module.

mod amd;
mod discovery;
mod dispatch;
#[cfg(test)]
#[path = "../../tests/unit/translate/program/dispatch.rs"]
mod dispatch_tests;
mod flow;
mod function;
#[cfg(test)]
#[path = "../../tests/unit/translate/program/geometry.rs"]
mod geometry_tests;
#[cfg(test)]
#[path = "../../tests/unit/translate/program/hash.rs"]
mod hash_tests;
mod images;
mod model;
#[cfg(test)]
#[path = "../../tests/unit/translate/program/multiply.rs"]
mod multiply_tests;
mod roots;
mod segments;
mod shims;

use super::error::EmitError;
use super::{
    abi,
    emit::{EmitCtx, ImportTarget},
    layout::{locals_list, LOCAL_RUNS},
};
use crate::wasm::{
    builder::{FuncDef, WasmBuilder},
    leb::uleb,
    opcodes::I32,
};
use crate::{guestmem::GuestMem, pe::PeInfo};
use dispatch::{emit_idx_of, emit_idx_of_cached, emit_run, emit_run_at, tramp_body};
use function::{
    compute_func_flag_liveness, compute_func_pf_liveness, emit_function_with_options,
    NativeFuncAnalysis,
};
pub use model::{InsnMapEntry, ModuleImage, Program};
use segments::{build_segments, seg_ids};
use std::collections::{BTreeMap, HashMap, HashSet};

const TRAMPOLINES: u32 = 16384;
const GUEST_MIN_PAGES: u32 = 256;
const GUEST_MAX_PAGES: u32 = 65536;

/// Discover all functions and translate to one wasm module.
#[allow(dead_code)]
pub fn translate_program(
    image: &GuestMem,
    base: u32,
    entry: u32,
    info: &PeInfo,
    extra_roots: &[u32],
    modules: &[ModuleImage],
) -> Result<Program, EmitError> {
    translate_program_native(image, base, entry, info, extra_roots, modules, false)
}

/// Discover all functions and translate to one wasm module, optionally emitting
/// `env.nativeKernel` host fast-paths and relaxed checkpoint intervals.
pub fn translate_program_native(
    image: &GuestMem,
    base: u32,
    entry: u32,
    info: &PeInfo,
    extra_roots: &[u32],
    modules: &[ModuleImage],
    native_kernels: bool,
) -> Result<Program, EmitError> {
    let mut diagnostics = Vec::new();
    let mut funcs = discovery::discover(
        image,
        base,
        entry,
        info,
        extra_roots,
        modules,
        &mut diagnostics,
    );
    let mut sorted: Vec<u32> = funcs.keys().copied().collect();
    sorted.sort_unstable();

    let n = sorted.len() as u32;
    let mut b = WasmBuilder::new();
    let void_type = b.add_type(&[], &[]);
    let i32_void = b.add_type(&[I32], &[]);
    if native_kernels {
        // C2.1: Define the 16 register globals inline inside the module's VMContext
        // and export them (1 load instead of 2 dependent loads per access; safe per-thread
        // because each guest thread owns a private Wasmtime Store/Instance).
        for (i, &gname) in abi::REG_GLOBALS.iter().enumerate() {
            let idx = b.add_private_i32_global(0);
            debug_assert_eq!(idx, i as u32);
            b.export_global(gname, idx);
        }
    } else {
        for gname in abi::REG_GLOBALS {
            b.add_imported_global(gname);
        }
    }
    let block_interval = if native_kernels {
        super::scheduling::BLOCK_INTERVAL_NATIVE
    } else {
        super::scheduling::BLOCK_INTERVAL
    };
    let budget = b.add_private_i32_global(block_interval);
    debug_assert_eq!(
        budget,
        u32::from(super::scheduling::CHECKPOINT_BUDGET_GLOBAL)
    );
    let control = b.add_private_i32_global(super::emit_fpu::CONTROL_WORD);
    debug_assert_eq!(control, u32::from(abi::FP_CONTROL));
    b.export_global("fpuControl", control);
    let table_min = 1 + n + ((abi::API_END - abi::API_BASE) >> 2) + TRAMPOLINES;
    b.add_imported_table(table_min);
    b.import_memory(GUEST_MIN_PAGES, Some(GUEST_MAX_PAGES));
    let dispatch_import = b.add_import("env", "dispatch", i32_void);
    let block_trace_import = b.add_import("env", "blockTrace", i32_void);
    let native_kernel_import = if native_kernels {
        let nk_type = b.add_type(&[I32, I32, I32, I32], &[I32]);
        Some(b.add_import("env", "nativeKernel", nk_type))
    } else {
        None
    };
    let fc = b.imported_func_count(); // 2 (or 3 with nativeKernel)

    // function index mapping
    let mut func_idx_of: HashMap<u32, i32> = HashMap::new();
    for (i, va) in sorted.iter().enumerate() {
        func_idx_of.insert(*va, i as i32 + fc as i32);
    }
    let idx_of = n as i32 + fc as i32;
    let first_shim_idx = idx_of + 1 + TRAMPOLINES as i32 + 2; // after idxOf, trampolines, run, runAt
    let mut inline_shims: Vec<(i32, shims::InlineApi, i32)> = Vec::new();

    let mut iat_shim = HashMap::new();
    for (i, imp) in info.imports.iter().enumerate() {
        iat_shim.insert(
            imp.iat_va,
            ImportTarget::Table(i as i32 + sorted.len() as i32 + 1),
        );
    }
    // _ftol consumes ST0 and returns EDX:EAX, so it cannot use a scalar host API.
    // Module import addresses are preferred VAs until mapped to their DLL base.
    // In native AOT mode, also register 0-FFI inline Wasm shims for hot Rect,
    // Interlocked, and CriticalSection imports across Sims.exe and all mapped DLLs.
    let mut global_import_idx: usize = 0;
    for (mapped, image) in std::iter::once((info.image_base, info))
        .chain(modules.iter().map(|module| (module.base, module.info)))
    {
        for import in &image.imports {
            let table_slot = global_import_idx as i32 + sorted.len() as i32 + 1;
            global_import_idx += 1;

            let Some(offset) = import.iat_va.checked_sub(image.image_base) else {
                continue;
            };
            if offset
                .checked_add(4)
                .is_none_or(|end| end > image.size_of_image)
            {
                continue;
            }
            let Some(address) = mapped.checked_add(offset) else {
                continue;
            };

            if import.dll.eq_ignore_ascii_case("msvcrt.dll")
                && import.name.as_deref() == Some("_ftol")
            {
                iat_shim.insert(address, ImportTarget::Ftol);
            } else if native_kernels {
                if let Some(name) = import.name.as_deref() {
                    if let Some(api) = shims::match_inline_api(&import.dll, name) {
                        let shim_idx = first_shim_idx + inline_shims.len() as i32;
                        inline_shims.push((shim_idx, api, table_slot));
                        iat_shim.insert(address, ImportTarget::InlineFunc(shim_idx));
                    }
                }
            }
        }
    }

    // wasm offsets in the trap map are relative to the body start including the
    // locals declaration
    let locals_decl_len: usize = uleb(LOCAL_RUNS.len() as u32).len()
        + LOCAL_RUNS
            .iter()
            .map(|(count, _ty)| uleb(*count).len() + 1)
            .sum::<usize>();

    // Whole-program native AOT analysis (C1.2 interprocedural flag liveness +
    // C3.3 cycle-free acyclic wrapper checkpoint elision).
    let program_analysis = if native_kernels {
        Some(analyze_program_native(
            image,
            base,
            &funcs,
            &sorted,
            entry,
            extra_roots,
            info,
            modules,
            &iat_shim,
        ))
    } else {
        None
    };

    let mut blocks_by_func: Vec<(u32, Vec<u32>)> = Vec::new();
    let mut insn_maps: Vec<(u32, Vec<InsnMapEntry>)> = Vec::new();
    for addr in sorted.iter() {
        let (blocks, index) = funcs.get_mut(addr).unwrap();
        let (id_map, keys) = seg_ids(blocks, index);
        blocks_by_func.push((*addr, keys));
        let mut map: Vec<InsnMapEntry> = Vec::new();
        let ctx = EmitCtx {
            memory_minimum_pages: GUEST_MIN_PAGES,
            id: id_map,
            func_idx_of: &func_idx_of,
            idx_of,
            iat_shim: &iat_shim,
            block_trace: Some(block_trace_import),
        };
        let kernel = super::kernels::recognize(image, base, *addr);
        let func_analysis = program_analysis.as_ref().map(|pa| NativeFuncAnalysis {
            skip_entry_checkpoint: pa.skip_entry_checkpoint.contains(addr),
            ret_flags_live: pa.ret_flags_live.contains(addr),
            emit_pf: pa.func_needs_pf.contains(addr),
            reads_flags_on_entry: &pa.reads_flags_on_entry,
            known_funcs: &pa.known_funcs,
            indirect_reads_flags: pa.indirect_reads_flags,
        });
        let body = emit_function_with_options(
            blocks,
            index,
            &ctx,
            *addr,
            &mut map,
            &mut diagnostics,
            kernel.as_ref(),
            native_kernel_import,
            block_interval,
            func_analysis.as_ref(),
        )
        .map_err(|error| {
            EmitError::new(
                error.guest_va,
                format!("function {addr:#x}: {}", error.message),
            )
        })?;
        for m in map.iter_mut() {
            m.wasm_off += locals_decl_len as u32;
        }
        insn_maps.push((*addr, map));
        let index = b.add_func(FuncDef {
            type_idx: void_type,
            locals: locals_list(),
            body,
        });
        b.name_func(index, format!("guest_{addr:08x}"));
    }
    // The encoder needs only emitted functions. Release discovery buffers
    // before allocating the final code section and module byte buffer.
    drop(funcs);

    let use_idx_cache = native_kernels
        && abi::TAB_ADDR.saturating_add((n + 4).saturating_mul(4)) <= abi::IDX_CACHE_ADDR;
    if use_idx_cache {
        emit_idx_of_cached(&mut b, idx_of, n, abi::TAB_ADDR, abi::IDX_CACHE_ADDR);
    } else {
        emit_idx_of(&mut b, idx_of, n, abi::TAB_ADDR);
    }

    // trampoline pool: tiny wasm funcs forwarding to the JS dispatch import
    for k in 0..TRAMPOLINES {
        b.add_func(FuncDef {
            type_idx: void_type,
            locals: vec![],
            body: tramp_body(k, dispatch_import as i32),
        });
    }
    let tramp_base = 1 + n + ((abi::API_END - abi::API_BASE) >> 2);
    b.add_element_segment(
        tramp_base,
        (0..TRAMPOLINES).map(|k| n + fc + 1 + k).collect(),
    );

    b.add_element_segment(
        1,
        sorted
            .iter()
            .enumerate()
            .map(|(i, _)| i as u32 + fc)
            .collect(),
    );
    b.export_func("idxOf", idx_of as u32);
    let run_idx = emit_run(&mut b, i32_void, idx_of);
    b.export_func("run", run_idx);
    let run_at_idx = emit_run_at(&mut b, i32_void, idx_of);
    b.export_func("runAt", run_at_idx);

    for (i, &(expected_idx, api, fallback_slot)) in inline_shims.iter().enumerate() {
        let actual_idx = shims::emit_inline_shim(&mut b, void_type, api, fallback_slot);
        debug_assert_eq!(actual_idx as i32, expected_idx);
        b.name_func(actual_idx, format!("shim_{}_{i}", api.symbol_name()));
    }

    let wasm = b.build();
    Ok(Program {
        diagnostics,
        wasm,
        func_addrs: sorted,
        table_addr: abi::TAB_ADDR,
        table_func_count: n,
        entry,
        tramp_base,
        func_body_starts: b.func_body_starts.clone(),
        blocks_by_func,
        insn_maps,
    })
}

struct ProgramAnalysis {
    known_funcs: HashSet<u32>,
    skip_entry_checkpoint: HashSet<u32>,
    ret_flags_live: HashSet<u32>,
    func_needs_pf: HashSet<u32>,
    reads_flags_on_entry: HashSet<u32>,
    indirect_reads_flags: bool,
}

/// Whole-program interprocedural analysis for opt-in `native_mode`:
/// - Cycle-free acyclic leaf (Rank 0) + small acyclic wrapper (Rank 1) checkpoint elision
/// - Sound least fixed-point post-call flag liveness (`ret_flags_live`)
/// - Sound least fixed-point callee entry flag liveness (`reads_flags_on_entry`)
/// - Exact PF-only joint fixed-point Parity Flag propagation (`func_needs_pf`, covering local
///   PF reads, PF-returning callees, and callers/tail-jumpers feeding PF-reading callees)
#[allow(clippy::too_many_arguments)]
fn analyze_program_native(
    image: &GuestMem,
    base: u32,
    funcs: &discovery::Functions,
    sorted: &[u32],
    entry: u32,
    _extra_roots: &[u32],
    info: &PeInfo,
    modules: &[ModuleImage],
    iat_shim: &HashMap<u32, ImportTarget>,
) -> ProgramAnalysis {
    use crate::pe::ExportTarget;
    use crate::x86::types::{Mnem, Operand};

    const MAX_FIXPOINT_ITERS: usize = 128;

    let known_funcs: HashSet<u32> = sorted.iter().copied().collect();

    // Only PE entry points and DLL exports are treated as external roots.
    // `extra_roots` lists 18,777+ internal discovery roots (vtables/callbacks),
    // which follow standard Win32 caller-saved EFLAGS conventions unless an
    // actual caller reads flags after calling them.
    let mut external_roots: HashSet<u32> = HashSet::new();
    external_roots.insert(entry);
    for exp in &info.exports {
        if let ExportTarget::Address { address } = exp.target {
            external_roots.insert(address);
        }
    }
    for m in modules {
        let remap = |va: u32| m.base.wrapping_add(va.wrapping_sub(m.info.image_base));
        if m.info.entry_va != 0 {
            external_roots.insert(remap(m.info.entry_va));
        }
        for exp in &m.info.exports {
            if let ExportTarget::Address { address } = exp.target {
                external_roots.insert(remap(address));
            }
        }
    }

    // Track every genuinely address-taken function (eligible to be invoked via indirect
    // call/tail-jmp): PE external roots + initialized data pointers + code immediates.
    // Note: `extra_roots` is a discovery seed list (18,777+ functions including direct-only
    // CRT helpers like CPUID `pushfd` probes), not a table of indirect targets.
    let mut address_taken: HashSet<u32> = external_roots.clone();
    let mut data_ptrs: Vec<u32> = Vec::new();
    roots::seed_data(image, base, info, modules, &mut data_ptrs);
    for va in data_ptrs {
        if known_funcs.contains(&va) {
            address_taken.insert(va);
        }
    }

    let is_static_iat = |insn: &crate::x86::types::Insn| -> bool {
        matches!(
            insn.ops.first(),
            Some(Operand::Mem(m))
                if m.base == -1
                    && m.index == -1
                    && !m.fs
                    && m.size == 4
                    && iat_shim.contains_key(&(m.disp as u32))
        )
    };

    struct CachedFunc {
        addr: u32,
        segs: BTreeMap<u32, segments::Seg>,
        ordered: Vec<u32>,
        id_map: BTreeMap<u32, i32>,
        entry_id: usize,
        direct_callees: Vec<u32>,
        tail_jumps: Vec<u32>,
        has_indirect_non_iat: bool,
        has_indirect_tail_jump: bool,
    }

    let mut cached_funcs: Vec<CachedFunc> = Vec::with_capacity(sorted.len());
    let mut rank0: HashSet<u32> = HashSet::new();
    let mut rank1_candidates: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut func_uses_pf: HashSet<u32> = HashSet::new();

    // Pass 1: build segment maps once and classify checkpoint elision, local PF use, and edges.
    for &addr in sorted {
        let (blocks, index) = &funcs[&addr];
        let segs = build_segments(blocks, index);
        let ordered: Vec<u32> = segs.keys().copied().collect();
        let id_map: BTreeMap<u32, i32> = ordered
            .iter()
            .enumerate()
            .map(|(i, &va)| (va, i as i32))
            .collect();
        let entry_id = id_map.get(&addr).copied().unwrap_or(0) as usize;

        let mut has_loops = false;
        let mut has_string_ops = false;
        let mut has_indirect_non_iat = false;
        let mut has_indirect_tail_jump = false;
        let mut has_iat_call = false;
        let mut uses_pf = false;
        let mut total_insns = 0usize;
        let mut direct_callees: Vec<u32> = Vec::new();
        let mut tail_jumps: Vec<u32> = Vec::new();

        for &va in &ordered {
            let seg = &segs[&va];
            if seg
                .succ_va
                .is_some_and(|sv| sv <= va && id_map.contains_key(&sv))
            {
                has_loops = true;
            }
            total_insns += seg.insn_indices.len();
            for &(bi, ii) in &seg.insn_indices {
                let insn = &blocks[bi].insns[ii];
                // Any code immediate or memory displacement matching a known function VA marks it address-taken.
                for op in &insn.ops {
                    let cand = match op {
                        Operand::Imm(v) => Some(*v as u32),
                        Operand::Mem(m) if !m.fs => Some(m.disp as u32),
                        _ => None,
                    };
                    if let Some(c) = cand {
                        if known_funcs.contains(&c) {
                            address_taken.insert(c);
                        }
                    }
                }
                if matches!(insn.mnem, Mnem::Jmp | Mnem::Jcc | Mnem::Jcxz)
                    && (insn
                        .rel
                        .is_some_and(|t| t <= va && id_map.contains_key(&t))
                        || insn
                            .switch_targets
                            .iter()
                            .any(|&st| st <= va && id_map.contains_key(&st)))
                {
                    has_loops = true;
                }
                if matches!(insn.mnem, Mnem::Pushf | Mnem::Lahf)
                    || (matches!(insn.mnem, Mnem::Jcc | Mnem::Setcc)
                        && matches!(insn.cc, Some(10 | 11)))
                {
                    uses_pf = true;
                }
                match insn.mnem {
                    Mnem::Movs | Mnem::Stos | Mnem::Lods | Mnem::Scas | Mnem::Cmps => {
                        has_string_ops = true;
                    }
                    Mnem::Call => {
                        if let Some(rel) = insn.rel {
                            if known_funcs.contains(&rel) {
                                direct_callees.push(rel);
                            } else {
                                has_indirect_non_iat = true;
                            }
                        } else if is_static_iat(insn) {
                            has_iat_call = true;
                        } else {
                            has_indirect_non_iat = true;
                        }
                    }
                    Mnem::Jmp => {
                        if let Some(rel) = insn.rel {
                            if !id_map.contains_key(&rel) {
                                if known_funcs.contains(&rel) {
                                    direct_callees.push(rel);
                                    tail_jumps.push(rel);
                                } else {
                                    has_indirect_non_iat = true;
                                }
                            }
                        } else if insn.switch_targets.is_empty() {
                            if is_static_iat(insn) {
                                has_iat_call = true;
                            } else {
                                has_indirect_non_iat = true;
                                has_indirect_tail_jump = true;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        if uses_pf {
            func_uses_pf.insert(addr);
        }
        if !has_loops && !has_string_ops && !has_indirect_non_iat {
            if direct_callees.is_empty() && !has_iat_call {
                rank0.insert(addr);
            } else if total_insns <= 32 && ordered.len() <= 4 {
                rank1_candidates.insert(addr, direct_callees.clone());
            }
        }
        cached_funcs.push(CachedFunc {
            addr,
            segs,
            ordered,
            id_map,
            entry_id,
            direct_callees,
            tail_jumps,
            has_indirect_non_iat,
            has_indirect_tail_jump,
        });
    }

    // Finalize cycle-free acyclic checkpoint elision (Rank 0 leaves + Rank 1 wrappers
    // whose direct callees are never Rank 1, guaranteeing DAG depth <= 2 without cycles).
    let mut skip_entry_checkpoint = rank0;
    for (addr, callees) in &rank1_candidates {
        let cycle_free = callees
            .iter()
            .all(|c| *c != *addr && !rank1_candidates.contains_key(c));
        if cycle_free {
            skip_entry_checkpoint.insert(*addr);
        }
    }

    // Pass 2+3: joint least fixed-point for `(ret_flags_live, reads_flags_on_entry)`.
    // Starting from `(∅, ∅)` and iterating monotonically avoids false cascades from
    // flag-preserving DLL exports (`external_roots` are added after convergence).
    let mut ret_flags_live: HashSet<u32> = HashSet::new();
    let mut reads_flags_on_entry: HashSet<u32> = HashSet::new();
    let mut all_ret_flags_live = false;
    let mut flags_converged = false;

    for _ in 0..MAX_FIXPOINT_ITERS {
        let mut changed = false;
        let indirect_reads = reads_flags_on_entry.iter().any(|a| address_taken.contains(a));
        for cf in &cached_funcs {
            let (blocks, _) = &funcs[&cf.addr];
            let self_ret_live = all_ret_flags_live || ret_flags_live.contains(&cf.addr);
            let (_, _, live_in) = compute_func_flag_liveness(
                blocks,
                &cf.segs,
                &cf.ordered,
                &cf.id_map,
                iat_shim,
                self_ret_live,
                &reads_flags_on_entry,
                &known_funcs,
                indirect_reads,
                true,
            );
            if live_in.get(cf.entry_id).copied().unwrap_or(true)
                && reads_flags_on_entry.insert(cf.addr)
            {
                changed = true;
            }
            for &va in &cf.ordered {
                let seg = &cf.segs[&va];
                let &(lbi, lii) = seg.insn_indices.last().unwrap();
                let last = &blocks[lbi].insns[lii];
                if last.mnem != Mnem::Call {
                    continue;
                }
                let succ_reads = seg
                    .succ_va
                    .and_then(|sv| cf.id_map.get(&sv).copied())
                    .is_none_or(|sid| live_in[sid as usize]);
                if !succ_reads {
                    continue;
                }
                if let Some(rel) = last.rel {
                    if !all_ret_flags_live && ret_flags_live.insert(rel) {
                        changed = true;
                    }
                } else if !is_static_iat(last) && !all_ret_flags_live {
                    all_ret_flags_live = true;
                    changed = true;
                }
            }
            if !all_ret_flags_live && ret_flags_live.contains(&cf.addr) {
                for &t in &cf.tail_jumps {
                    if ret_flags_live.insert(t) {
                        changed = true;
                    }
                }
                if cf.has_indirect_tail_jump {
                    all_ret_flags_live = true;
                    changed = true;
                }
            }
        }
        if !changed {
            flags_converged = true;
            break;
        }
    }
    if all_ret_flags_live || !flags_converged {
        ret_flags_live.extend(sorted.iter().copied());
    } else {
        ret_flags_live.extend(external_roots);
    }
    if !flags_converged {
        reads_flags_on_entry.extend(sorted.iter().copied());
    }

    // Pass 4: exact PF-only joint least fixed-point for `(ret_pf_live, reads_pf_on_entry,
    // func_needs_pf)`. Tracks strictly Parity-Flag reads (`jp`/`jnp`/`setp`/`setnp`/`pushf`/`lahf`)
    // so non-PF flag readers and post-`sahf` x87 compares never trigger false cascades.
    let mut func_needs_pf: HashSet<u32> = func_uses_pf;
    let mut ret_pf_live: HashSet<u32> = HashSet::new();
    let mut reads_pf_on_entry: HashSet<u32> = HashSet::new();
    let mut all_pf = false;
    let mut pf_converged = false;

    for _ in 0..MAX_FIXPOINT_ITERS {
        if all_pf {
            pf_converged = true;
            break;
        }
        let mut changed = false;
        let indirect_reads_pf = reads_pf_on_entry.iter().any(|a| address_taken.contains(a));
        for cf in &cached_funcs {
            let (blocks, _) = &funcs[&cf.addr];
            let self_ret_pf = ret_pf_live.contains(&cf.addr);
            let pf_live_in = compute_func_pf_liveness(
                blocks,
                &cf.segs,
                &cf.ordered,
                &cf.id_map,
                iat_shim,
                self_ret_pf,
                &reads_pf_on_entry,
                &known_funcs,
                indirect_reads_pf,
            );
            if pf_live_in.get(cf.entry_id).copied().unwrap_or(false)
                && reads_pf_on_entry.insert(cf.addr)
            {
                changed = true;
            }
            // If this function feeds PF into a callee/tail-target that reads PF on entry
            // (directly or via an indirect non-IAT transfer), it must emit PF.
            if !func_needs_pf.contains(&cf.addr) {
                let feeds_pf_callee = cf
                    .direct_callees
                    .iter()
                    .any(|c| reads_pf_on_entry.contains(c))
                    || (indirect_reads_pf && cf.has_indirect_non_iat);
                if feeds_pf_callee && func_needs_pf.insert(cf.addr) {
                    changed = true;
                }
            }
            for &va in &cf.ordered {
                let seg = &cf.segs[&va];
                let &(lbi, lii) = seg.insn_indices.last().unwrap();
                let last = &blocks[lbi].insns[lii];
                if last.mnem != Mnem::Call {
                    continue;
                }
                let succ_reads_pf = seg
                    .succ_va
                    .and_then(|sv| cf.id_map.get(&sv).copied())
                    .is_some_and(|sid| pf_live_in[sid as usize]);
                if !succ_reads_pf {
                    continue;
                }
                if let Some(rel) = last.rel {
                    if ret_pf_live.insert(rel) {
                        changed = true;
                    }
                    if func_needs_pf.insert(rel) {
                        changed = true;
                    }
                } else if !is_static_iat(last) {
                    all_pf = true;
                    changed = true;
                    break;
                }
            }
            if all_pf {
                break;
            }
            if ret_pf_live.contains(&cf.addr) {
                for &t in &cf.tail_jumps {
                    if ret_pf_live.insert(t) {
                        changed = true;
                    }
                    if func_needs_pf.insert(t) {
                        changed = true;
                    }
                }
                if cf.has_indirect_tail_jump {
                    all_pf = true;
                    changed = true;
                    break;
                }
            }
        }
        if !changed {
            pf_converged = true;
            break;
        }
    }
    if all_pf || !pf_converged {
        func_needs_pf.extend(sorted.iter().copied());
    }
    let indirect_reads_flags = reads_flags_on_entry.iter().any(|a| address_taken.contains(a));

    ProgramAnalysis {
        known_funcs,
        skip_entry_checkpoint,
        ret_flags_live,
        func_needs_pf,
        reads_flags_on_entry,
        indirect_reads_flags,
    }
}
