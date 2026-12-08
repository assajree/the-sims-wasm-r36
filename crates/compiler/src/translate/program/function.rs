//! Emit one guest function and its instruction diagnostics.

use super::flow::{
    build_loop_regions, emit_region_dispatcher, ForwardFlow, Label, RegionItem, StructuredFlow,
};
use super::model::InsnMapEntry;
use super::segments::{build_segments, seg_ids, Seg};
use crate::translate::emit::{
    compute_segment_flag_liveness, compute_segment_pf_liveness, emit_alu_no_flags,
    emit_fused_producer_and_cond, emit_fused_setcc, emit_insn, emit_insn_with_options,
    emit_overwritten_flags, EmitCtx, EmitOptions,
};
use crate::translate::emit_helpers::{i32c, local_set, reg, set_reg, Seq};
use crate::translate::error::EmitError;
use crate::translate::layout::{ENTRY_SP, NEXT};
use crate::translate::scheduling::{
    block_checkpoint_with_interval, checkpoint, BLOCK_INTERVAL, STRAIGHT_LINE_INTERVAL,
};
use crate::translate::{abi, blocks::Block};
use crate::wasm::{
    leb::{sleb, uleb},
    opcodes::Op,
};
use crate::x86::types::{Insn, Mnem, Operand};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Whole-program interprocedural analysis passed to `emit_function_native`.
pub(super) struct NativeFuncAnalysis<'a> {
    pub skip_entry_checkpoint: bool,
    pub ret_flags_live: bool,
    pub emit_pf: bool,
    pub reads_flags_on_entry: &'a HashSet<u32>,
    pub known_funcs: &'a HashSet<u32>,
    pub indirect_reads_flags: bool,
}

/// Dispatch resumable segments with a jump table inside the checkpointed loop.
#[allow(dead_code)]
pub(super) fn emit_function(
    blocks: &[Block],
    block_index: &HashMap<u32, usize>,
    ctx: &EmitCtx,
    entry_va: u32,
    map: &mut Vec<InsnMapEntry>,
    diagnostics: &mut Vec<String>,
    kernel: Option<&crate::translate::kernels::Kernel>,
) -> Result<Seq, EmitError> {
    emit_function_with_options(
        blocks,
        block_index,
        ctx,
        entry_va,
        map,
        diagnostics,
        kernel,
        None,
        BLOCK_INTERVAL,
        None,
    )
}

/// Compute per-segment backward flag liveness across a function's segment CFG.
/// Returns `(seg_dead, seg_live_after, seg_live_in)` indexed by segment id `0..ordered.len()`.
#[allow(clippy::too_many_arguments)]
pub(super) fn compute_func_flag_liveness(
    blocks: &[Block],
    segs: &BTreeMap<u32, Seg>,
    ordered: &[u32],
    id_map: &BTreeMap<u32, i32>,
    iat_shim: &HashMap<u32, crate::translate::emit::ImportTarget>,
    ret_flags_live: bool,
    reads_flags_on_entry: &HashSet<u32>,
    known_funcs: &HashSet<u32>,
    indirect_reads_flags: bool,
    preserve_af: bool,
) -> (Vec<Vec<bool>>, Vec<Vec<bool>>, Vec<bool>) {
    let n = ordered.len();
    let mut internal_succs: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut external_live_out: Vec<bool> = vec![false; n];
    let mut call_reads_flags: Vec<bool> = vec![false; n];
    let mut seg_insns_list: Vec<Vec<&Insn>> = Vec::with_capacity(n);

    for (s, va) in ordered.iter().enumerate() {
        let seg = &segs[va];
        let insns: Vec<&Insn> = seg
            .insn_indices
            .iter()
            .map(|&(bi, ii)| &blocks[bi].insns[ii])
            .collect();
        let last = *insns.last().unwrap();
        let mut add_succ_va = |target_va: u32| {
            if let Some(&tid) = id_map.get(&target_va) {
                if tid >= 0 && (tid as usize) < n {
                    internal_succs[s].push(tid as usize);
                } else {
                    external_live_out[s] = true;
                }
            } else {
                external_live_out[s] = true;
            }
        };

        match last.mnem {
            Mnem::Ret => {
                external_live_out[s] = ret_flags_live;
            }
            Mnem::Int3 | Mnem::Ud2 => {
                external_live_out[s] = true;
            }
            Mnem::Jmp => {
                if let Some(rel) = last.rel {
                    if let Some(&tid) = id_map.get(&rel) {
                        internal_succs[s].push(tid as usize);
                    } else if known_funcs.contains(&rel) {
                        external_live_out[s] = reads_flags_on_entry.contains(&rel);
                    } else {
                        external_live_out[s] = true;
                    }
                } else if !last.switch_targets.is_empty() {
                    for &e in &last.switch_targets {
                        if let Some(&tid) = id_map.get(&e) {
                            internal_succs[s].push(tid as usize);
                        }
                    }
                } else {
                    let is_iat = matches!(
                        last.ops.first(),
                        Some(Operand::Mem(m))
                            if m.base == -1
                                && m.index == -1
                                && !m.fs
                                && m.size == 4
                                && iat_shim.contains_key(&(m.disp as u32))
                    );
                    external_live_out[s] = !is_iat && indirect_reads_flags;
                }
            }
            Mnem::Jcc | Mnem::Jcxz => {
                if let Some(sv) = seg.succ_va {
                    add_succ_va(sv);
                } else {
                    external_live_out[s] = true;
                }
                if let Some(rel) = last.rel {
                    if let Some(&tid) = id_map.get(&rel) {
                        internal_succs[s].push(tid as usize);
                    }
                    // Unresolved Jcc falls back to succ_va (already added above).
                }
            }
            Mnem::Call => {
                if let Some(sv) = seg.succ_va {
                    add_succ_va(sv);
                } else {
                    external_live_out[s] = true;
                }
                if let Some(rel) = last.rel {
                    call_reads_flags[s] =
                        !known_funcs.contains(&rel) || reads_flags_on_entry.contains(&rel);
                } else {
                    let is_iat = matches!(
                        last.ops.first(),
                        Some(Operand::Mem(m))
                            if m.base == -1
                                && m.index == -1
                                && !m.fs
                                && m.size == 4
                                && iat_shim.contains_key(&(m.disp as u32))
                    );
                    call_reads_flags[s] = !is_iat && indirect_reads_flags;
                }
            }
            _ => {
                if let Some(sv) = seg.succ_va {
                    add_succ_va(sv);
                } else if !seg.ends_flow {
                    external_live_out[s] = true;
                }
            }
        }
        seg_insns_list.push(insns);
    }

    let mut seg_live_in = vec![false; n];
    let mut seg_dead: Vec<Vec<bool>> = vec![Vec::new(); n];
    let mut seg_live_after: Vec<Vec<bool>> = vec![Vec::new(); n];

    loop {
        let mut changed = false;
        for s in (0..n).rev() {
            let live_out =
                external_live_out[s] || internal_succs[s].iter().any(|&t| seg_live_in[t]);
            let (dead, live_after, new_in) = compute_segment_flag_liveness(
                &seg_insns_list[s],
                STRAIGHT_LINE_INTERVAL,
                live_out,
                call_reads_flags[s],
                preserve_af,
            );
            seg_dead[s] = dead;
            seg_live_after[s] = live_after;
            if new_in != seg_live_in[s] {
                seg_live_in[s] = new_in;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    (seg_dead, seg_live_after, seg_live_in)
}

/// Compute per-segment backward Parity-Flag (`PF`) liveness across a function's segment CFG.
/// Returns `seg_pf_live_in` indexed by segment id `0..ordered.len()`.
#[allow(clippy::too_many_arguments)]
pub(super) fn compute_func_pf_liveness(
    blocks: &[Block],
    segs: &BTreeMap<u32, Seg>,
    ordered: &[u32],
    id_map: &BTreeMap<u32, i32>,
    iat_shim: &HashMap<u32, crate::translate::emit::ImportTarget>,
    ret_pf_live: bool,
    reads_pf_on_entry: &HashSet<u32>,
    known_funcs: &HashSet<u32>,
    indirect_reads_pf: bool,
) -> Vec<bool> {
    let n = ordered.len();
    let mut internal_succs: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut external_live_out: Vec<bool> = vec![false; n];
    let mut call_reads_pf: Vec<bool> = vec![false; n];
    let mut seg_insns_list: Vec<Vec<&Insn>> = Vec::with_capacity(n);

    for (s, va) in ordered.iter().enumerate() {
        let seg = &segs[va];
        let insns: Vec<&Insn> = seg
            .insn_indices
            .iter()
            .map(|&(bi, ii)| &blocks[bi].insns[ii])
            .collect();
        let last = *insns.last().unwrap();
        let mut add_succ_va = |target_va: u32| {
            if let Some(&tid) = id_map.get(&target_va) {
                if tid >= 0 && (tid as usize) < n {
                    internal_succs[s].push(tid as usize);
                }
            }
        };

        match last.mnem {
            Mnem::Ret => {
                external_live_out[s] = ret_pf_live;
            }
            Mnem::Int3 | Mnem::Ud2 => {}
            Mnem::Jmp => {
                if let Some(rel) = last.rel {
                    if let Some(&tid) = id_map.get(&rel) {
                        internal_succs[s].push(tid as usize);
                    } else if known_funcs.contains(&rel) {
                        external_live_out[s] = reads_pf_on_entry.contains(&rel);
                    } else {
                        external_live_out[s] = indirect_reads_pf;
                    }
                } else if !last.switch_targets.is_empty() {
                    for &e in &last.switch_targets {
                        if let Some(&tid) = id_map.get(&e) {
                            internal_succs[s].push(tid as usize);
                        }
                    }
                } else {
                    let is_iat = matches!(
                        last.ops.first(),
                        Some(Operand::Mem(m))
                            if m.base == -1
                                && m.index == -1
                                && !m.fs
                                && m.size == 4
                                && iat_shim.contains_key(&(m.disp as u32))
                    );
                    external_live_out[s] = !is_iat && indirect_reads_pf;
                }
            }
            Mnem::Jcc | Mnem::Jcxz => {
                if let Some(sv) = seg.succ_va {
                    add_succ_va(sv);
                }
                if let Some(rel) = last.rel {
                    if let Some(&tid) = id_map.get(&rel) {
                        internal_succs[s].push(tid as usize);
                    }
                }
            }
            Mnem::Call => {
                if let Some(sv) = seg.succ_va {
                    add_succ_va(sv);
                }
                if let Some(rel) = last.rel {
                    call_reads_pf[s] = if known_funcs.contains(&rel) {
                        reads_pf_on_entry.contains(&rel)
                    } else {
                        indirect_reads_pf
                    };
                } else {
                    let is_iat = matches!(
                        last.ops.first(),
                        Some(Operand::Mem(m))
                            if m.base == -1
                                && m.index == -1
                                && !m.fs
                                && m.size == 4
                                && iat_shim.contains_key(&(m.disp as u32))
                    );
                    call_reads_pf[s] = !is_iat && indirect_reads_pf;
                }
            }
            _ => {
                if let Some(sv) = seg.succ_va {
                    add_succ_va(sv);
                }
            }
        }
        seg_insns_list.push(insns);
    }

    let mut seg_pf_live_in = vec![false; n];
    loop {
        let mut changed = false;
        for s in (0..n).rev() {
            let live_out =
                external_live_out[s] || internal_succs[s].iter().any(|&t| seg_pf_live_in[t]);
            let new_in = compute_segment_pf_liveness(
                &seg_insns_list[s],
                live_out,
                call_reads_pf[s],
            );
            if new_in != seg_pf_live_in[s] {
                seg_pf_live_in[s] = new_in;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    seg_pf_live_in
}

#[allow(clippy::too_many_arguments)]
pub(super) fn emit_function_with_options(
    blocks: &[Block],
    block_index: &HashMap<u32, usize>,
    ctx: &EmitCtx,
    entry_va: u32,
    map: &mut Vec<InsnMapEntry>,
    diagnostics: &mut Vec<String>,
    kernel: Option<&crate::translate::kernels::Kernel>,
    native_kernel: Option<u32>,
    block_interval: i32,
    native_analysis: Option<&NativeFuncAnalysis<'_>>,
) -> Result<Seq, EmitError> {
    let (id_map, _) = seg_ids(blocks, block_index);
    let segs = build_segments(blocks, block_index);
    let ordered: Vec<u32> = segs.keys().copied().collect();
    let entry_id = id_map.get(&entry_va).copied().unwrap_or(0);
    let native_mode = native_kernel.is_some();

    if !native_mode {
        return emit_function_upstream(
            blocks,
            &id_map,
            &segs,
            &ordered,
            ctx,
            entry_id,
            map,
            diagnostics,
            kernel,
            block_interval,
        );
    }

    let loop_headers: HashSet<u32> = {
        let mut headers = HashSet::new();
        for va in &ordered {
            let seg = &segs[va];
            if let Some(sv) = seg.succ_va {
                if sv <= *va && id_map.contains_key(&sv) {
                    headers.insert(sv);
                }
            }
            for &(bi, ii) in &seg.insn_indices {
                let insn = &blocks[bi].insns[ii];
                if matches!(insn.mnem, Mnem::Jmp | Mnem::Jcc | Mnem::Jcxz) {
                    if let Some(target) = insn.rel {
                        if target <= *va && id_map.contains_key(&target) {
                            headers.insert(target);
                        }
                    }
                    for &st in &insn.switch_targets {
                        if st <= *va && id_map.contains_key(&st) {
                            headers.insert(st);
                        }
                    }
                }
            }
        }
        headers
    };

    let skip_entry_checkpoint = match native_analysis {
        Some(a) => a.skip_entry_checkpoint,
        None => {
            loop_headers.is_empty()
                && ordered.iter().all(|va| {
                    segs[va].insn_indices.iter().all(|&(bi, ii)| {
                        let insn = &blocks[bi].insns[ii];
                        match insn.mnem {
                            Mnem::Call
                            | Mnem::Movs
                            | Mnem::Stos
                            | Mnem::Lods
                            | Mnem::Scas
                            | Mnem::Cmps => false,
                            Mnem::Jmp => insn.rel.is_some_and(|t| id_map.contains_key(&t)),
                            _ => true,
                        }
                    })
                })
        }
    };

    // Emit Parity Flag (NEON `cnt`/`addv` on ARM64) strictly in functions that
    // observe PF locally, return PF to a PF-observing caller, or pass PF into a
    // callee/tail-target that reads PF on entry.
    let emit_pf = match native_analysis {
        Some(a) => a.emit_pf,
        None => blocks.iter().any(|b| {
            b.insns.iter().any(|insn| {
                matches!(insn.mnem, Mnem::Pushf | Mnem::Lahf)
                    || (matches!(insn.mnem, Mnem::Jcc | Mnem::Setcc)
                        && matches!(insn.cc, Some(10 | 11)))
            })
        }),
    };

    let empty_set = HashSet::new();
    let (ret_flags_live, reads_flags_on_entry, known_funcs, indirect_reads_flags) =
        match native_analysis {
            Some(a) => (
                a.ret_flags_live,
                a.reads_flags_on_entry,
                a.known_funcs,
                a.indirect_reads_flags,
            ),
            None => (true, &empty_set, &empty_set, true),
        };
    let (seg_dead_all, seg_live_after_all, _) = compute_func_flag_liveness(
        blocks,
        &segs,
        &ordered,
        &id_map,
        ctx.iat_shim,
        ret_flags_live,
        reads_flags_on_entry,
        known_funcs,
        indirect_reads_flags,
        emit_pf,
    );

    let has_call = ordered.iter().any(|va| {
        segs[va]
            .insn_indices
            .iter()
            .any(|&(bi, ii)| blocks[bi].insns[ii].mnem == Mnem::Call)
    });

    // Ultra-slim fast-path for 1-segment acyclic functions without switches/kernels:
    // no `$exit`, no `$top`, no `br_table`, and no `ENTRY_SP` when there is no `Call`.
    let simple_single_seg = ordered.len() == 1
        && entry_id == 0
        && loop_headers.is_empty()
        && kernel.is_none()
        && segs[&ordered[0]].ends_flow
        && segs[&ordered[0]].insn_indices.iter().all(|&(bi, ii)| {
            let insn = &blocks[bi].insns[ii];
            insn.switch_targets.is_empty()
                && !matches!(insn.mnem, Mnem::Jcc | Mnem::Jcxz)
                && !(insn.mnem == Mnem::Jmp
                    && insn.rel.is_some_and(|r| id_map.contains_key(&r)))
        });

    let mut out: Seq = Vec::new();
    let mut has_entry_kernel = false;
    let emit_opts = EmitOptions {
        native_mode: true,
        emit_pf,
    };

    if has_call {
        out.extend(reg(abi::ESP));
        out.extend(local_set(ENTRY_SP));
    }

    if simple_single_seg {
        // Check `RESUME_NEXT != 0`: only invalid non-zero resume IDs can reach here
        // (single segment has ID 0), so clear `RESUME_NEXT` and return immediately.
        out.extend(reg(abi::RESUME_NEXT));
        out.extend([Op::IF, 0x40]);
        out.extend(set_reg(abi::RESUME_NEXT, i32c(0)));
        out.push(Op::RETURN);
        out.push(Op::END);

        let va = ordered[0];
        let seg = &segs[&va];
        if !skip_entry_checkpoint {
            out.extend(block_checkpoint_with_interval(
                ctx.block_trace,
                va,
                block_interval,
                false,
            ));
        }
        emit_native_segment_body(
            blocks,
            seg,
            ctx,
            -1,
            0,
            None,
            &seg_dead_all[0],
            &seg_live_after_all[0],
            emit_opts,
            map,
            kernel,
            &mut out,
        )?;
    } else {
        // Prologue: avoid storing `RESUME_NEXT = 0` on normal calls where it is already 0.
        out.extend(reg(abi::RESUME_NEXT));
        out.push(Op::LOCAL_TEE);
        out.extend(sleb(NEXT as i32));
        out.extend([Op::IF, 0x40]);
        out.extend(set_reg(abi::RESUME_NEXT, i32c(0)));
        if entry_id != 0 {
            out.push(Op::ELSE);
            out.extend(i32c(entry_id));
            out.extend(local_set(NEXT));
        }
        out.push(Op::END);

        // Collect all internal CFG edges for natural single-entry loop discovery.
        let mut edges: Vec<(i32, i32)> = Vec::new();
        for (i, va) in ordered.iter().enumerate() {
            let src = i as i32;
            let seg = &segs[va];
            if let Some(sv) = seg.succ_va {
                if let Some(&dst) = id_map.get(&sv) {
                    edges.push((src, dst));
                }
            }
            for &(bi, ii) in &seg.insn_indices {
                let insn = &blocks[bi].insns[ii];
                if matches!(insn.mnem, Mnem::Jmp | Mnem::Jcc | Mnem::Jcxz) {
                    if let Some(rel) = insn.rel {
                        if let Some(&dst) = id_map.get(&rel) {
                            edges.push((src, dst));
                        }
                    }
                    for &st in &insn.switch_targets {
                        if let Some(&dst) = id_map.get(&st) {
                            edges.push((src, dst));
                        }
                    }
                }
            }
        }
        let regions = build_loop_regions(ordered.len(), entry_id, &edges);

        out.extend([Op::BLOCK, 0x40]); // $exit
        out.extend([Op::LOOP, 0x40]); // $top
        let mut label_stack = vec![Label::Exit, Label::Top];

        struct NativeEmitState<'a> {
            blocks: &'a [Block],
            segs: &'a BTreeMap<u32, Seg>,
            ordered: &'a [u32],
            id_map: &'a BTreeMap<u32, i32>,
            entry_id: i32,
            ctx: &'a EmitCtx<'a>,
            kernel: Option<&'a crate::translate::kernels::Kernel>,
            native_kernel: Option<u32>,
            block_interval: i32,
            skip_entry_checkpoint: bool,
            loop_headers: &'a HashSet<u32>,
            seg_dead_all: &'a [Vec<bool>],
            seg_live_after_all: &'a [Vec<bool>],
            emit_opts: EmitOptions,
            map: &'a mut Vec<InsnMapEntry>,
            diagnostics: &'a mut Vec<String>,
            has_entry_kernel: bool,
        }

        fn emit_one_seg(
            seg_id: i32,
            label_stack: &[Label],
            st: &mut NativeEmitState<'_>,
            out: &mut Seq,
        ) -> Result<(), EmitError> {
            let i = seg_id as usize;
            let va = st.ordered[i];
            let seg = &st.segs[&va];
            let flow = StructuredFlow::new(label_stack);
            let top_depth = flow.top_depth() as i32;
            let emitted_kernel = st
                .kernel
                .and_then(|k| k.emit(va, st.ctx, top_depth, st.native_kernel));
            if let Some(ref kcode) = emitted_kernel {
                if i == 0 {
                    st.has_entry_kernel = true;
                    let first =
                        &st.blocks[seg.insn_indices[0].0].insns[seg.insn_indices[0].1];
                    st.map.push(InsnMapEntry {
                        wasm_off: out.len() as u32,
                        guest_va: first.va,
                        mnem: first.mnem,
                        flags: first.flags,
                        rel: first.rel.map(|r| r as i32),
                    });
                    out.extend_from_slice(kcode);
                }
            }
            if (!st.skip_entry_checkpoint && seg_id == st.entry_id) || st.loop_headers.contains(&va)
            {
                out.extend(block_checkpoint_with_interval(
                    st.ctx.block_trace,
                    va,
                    st.block_interval,
                    false,
                ));
            }
            if let Some(kcode) = emitted_kernel {
                if i != 0 {
                    let first =
                        &st.blocks[seg.insn_indices[0].0].insns[seg.insn_indices[0].1];
                    st.map.push(InsnMapEntry {
                        wasm_off: out.len() as u32,
                        guest_va: first.va,
                        mnem: first.mnem,
                        flags: first.flags,
                        rel: first.rel.map(|r| r as i32),
                    });
                    out.extend_from_slice(&kcode);
                }
            }
            let succ_id = seg
                .succ_va
                .and_then(|sv| st.id_map.get(&sv).copied())
                .unwrap_or(-1);
            if succ_id == -1 && !seg.ends_flow {
                st.diagnostics
                    .push(format!("unresolved successor in block {va:#x}"));
            }
            emit_native_segment_body(
                st.blocks,
                seg,
                st.ctx,
                succ_id,
                top_depth,
                Some(&flow),
                &st.seg_dead_all[i],
                &st.seg_live_after_all[i],
                st.emit_opts,
                st.map,
                st.kernel,
                out,
            )?;
            let &(bi, ii) = seg.insn_indices.last().unwrap();
            if !seg.ends_flow && !matches!(st.blocks[bi].insns[ii].mnem, Mnem::Jcc | Mnem::Jcxz) {
                out.extend(flow.transfer(succ_id));
            }
            Ok(())
        }

        fn emit_region(
            items: &[RegionItem],
            label_stack: &mut Vec<Label>,
            st: &mut NativeEmitState<'_>,
            out: &mut Seq,
        ) -> Result<(), EmitError> {
            for item in items.iter().rev() {
                out.extend([Op::BLOCK, 0x40]);
                label_stack.push(Label::Seg(item.entry_id(), item.end_id()));
            }
            emit_region_dispatcher(out, items, label_stack);
            for item in items {
                out.push(Op::END);
                let popped = label_stack.pop();
                debug_assert_eq!(popped, Some(Label::Seg(item.entry_id(), item.end_id())));
                match item {
                    RegionItem::Seg(seg_id) => {
                        emit_one_seg(*seg_id, label_stack, st, out)?;
                    }
                    RegionItem::Loop {
                        header, children, ..
                    } => {
                        out.extend([Op::LOOP, 0x40]);
                        label_stack.push(Label::LoopHeader(*header));
                        if children.len() == 1 {
                            if let RegionItem::Seg(seg_id) = children[0] {
                                emit_one_seg(seg_id, label_stack, st, out)?;
                            } else {
                                emit_region(children, label_stack, st, out)?;
                            }
                        } else {
                            emit_region(children, label_stack, st, out)?;
                        }
                        out.push(Op::END);
                        let popped_loop = label_stack.pop();
                        debug_assert_eq!(popped_loop, Some(Label::LoopHeader(*header)));
                    }
                }
            }
            Ok(())
        }

        let mut state = NativeEmitState {
            blocks,
            segs: &segs,
            ordered: &ordered,
            id_map: &id_map,
            entry_id,
            ctx,
            kernel,
            native_kernel,
            block_interval,
            skip_entry_checkpoint,
            loop_headers: &loop_headers,
            seg_dead_all: &seg_dead_all,
            seg_live_after_all: &seg_live_after_all,
            emit_opts,
            map,
            diagnostics,
            has_entry_kernel: false,
        };
        emit_region(&regions, &mut label_stack, &mut state, &mut out)?;
        has_entry_kernel = state.has_entry_kernel;

        debug_assert_eq!(label_stack, vec![Label::Exit, Label::Top]);
        out.push(Op::BR); // defensive fallthrough to $exit
        out.push(1);
        out.push(Op::END); // loop $top
        out.push(Op::END); // block $exit
    }

    let (out, offsets) = crate::translate::optimize::promote_native_function(
        &out,
        ctx.block_trace,
        !has_entry_kernel,
        !loop_headers.is_empty(),
    );
    for instruction in map {
        let index = offsets
            .binary_search_by_key(&instruction.wasm_off, |&(before, _)| before)
            .expect("instruction map must point at an operator boundary");
        instruction.wasm_off = offsets[index].1;
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn emit_native_segment_body(
    blocks: &[Block],
    seg: &Seg,
    ctx: &EmitCtx,
    succ_id: i32,
    top_depth: i32,
    flow: Option<&StructuredFlow<'_>>,
    seg_dead: &[bool],
    seg_live_after: &[bool],
    emit_opts: EmitOptions,
    map: &mut Vec<InsnMapEntry>,
    kernel: Option<&crate::translate::kernels::Kernel>,
    out: &mut Seq,
) -> Result<(), EmitError> {
    let mut position = 0;
    while position < seg.insn_indices.len() {
        let (bi, ii) = seg.insn_indices[position];
        let insn = &blocks[bi].insns[ii];
        if position > 0 && position % STRAIGHT_LINE_INTERVAL == 0 {
            out.extend(checkpoint(ctx.block_trace, insn.va));
        }
        if let Some(kernel) = kernel.filter(|kernel| kernel.sequence_end(insn.va).is_some()) {
            let end = ((position / STRAIGHT_LINE_INTERVAL + 1) * STRAIGHT_LINE_INTERVAL)
                .min(seg.insn_indices.len());
            let candidates: Vec<_> = seg.insn_indices[position..end]
                .iter()
                .map(|&(bi, ii)| &blocks[bi].insns[ii])
                .collect();
            if let Some(run) = kernel.sequence(&candidates, ctx) {
                for (index, offset) in run.offsets {
                    let insn = candidates[index];
                    map.push(InsnMapEntry {
                        wasm_off: out.len() as u32 + offset,
                        guest_va: insn.va,
                        mnem: insn.mnem,
                        flags: insn.flags,
                        rel: insn.rel.map(|r| r as i32),
                    });
                }
                out.extend(run.code);
                position += run.count;
                continue;
            }
        }
        if insn.mnem == Mnem::Fpu {
            let end = ((position / STRAIGHT_LINE_INTERVAL + 1) * STRAIGHT_LINE_INTERVAL)
                .min(seg.insn_indices.len());
            let candidates: Vec<_> = seg.insn_indices[position..end]
                .iter()
                .map(|&(bi, ii)| &blocks[bi].insns[ii])
                .collect();
            let run = crate::translate::emit_fpu::integer_copy::emit(&candidates)
                .or_else(|| crate::translate::emit_fpu::runs::emit(&candidates));
            if let Some(run) = run {
                for (index, offset) in run.offsets {
                    let insn = candidates[index];
                    map.push(InsnMapEntry {
                        wasm_off: out.len() as u32 + offset,
                        guest_va: insn.va,
                        mnem: insn.mnem,
                        flags: insn.flags,
                        rel: insn.rel.map(|r| r as i32),
                    });
                }
                out.extend(run.code);
                position += run.count;
                continue;
            }
        }

        // C1.3: Fuse `cmp`/`test`/`sub`/`and`/`or`/`xor`/`inc`/`dec`/`add` + `jcc`/`setcc`
        // directly into Wasm comparisons when flags are provably dead after the consumer.
        if let Some(&(nb, ni)) = seg
            .insn_indices
            .get(position + 1)
            .filter(|_| (position + 1) % STRAIGHT_LINE_INTERVAL != 0)
        {
            if !seg_live_after.get(position + 1).copied().unwrap_or(true) {
                let next_insn = &blocks[nb].insns[ni];
                if next_insn.mnem == Mnem::Jcc {
                    if let Some(flow) = flow {
                        if let Some((setup, cond)) =
                            emit_fused_producer_and_cond(insn, next_insn.cc.unwrap_or(0))
                        {
                            let base_off = out.len() as u32;
                            let (code, jcc_off) =
                                flow.fused_jcc(setup, cond, next_insn, ctx, succ_id);
                            map.push(InsnMapEntry {
                                wasm_off: base_off,
                                guest_va: insn.va,
                                mnem: insn.mnem,
                                flags: insn.flags,
                                rel: insn.rel.map(|r| r as i32),
                            });
                            map.push(InsnMapEntry {
                                wasm_off: base_off + jcc_off,
                                guest_va: next_insn.va,
                                mnem: next_insn.mnem,
                                flags: next_insn.flags,
                                rel: next_insn.rel.map(|r| r as i32),
                            });
                            out.extend(code);
                            position += 2;
                            continue;
                        }
                    }
                } else if next_insn.mnem == Mnem::Setcc {
                    if let Some((code, setcc_off)) = emit_fused_setcc(insn, next_insn) {
                        let base_off = out.len() as u32;
                        map.push(InsnMapEntry {
                            wasm_off: base_off,
                            guest_va: insn.va,
                            mnem: insn.mnem,
                            flags: insn.flags,
                            rel: insn.rel.map(|r| r as i32),
                        });
                        map.push(InsnMapEntry {
                            wasm_off: base_off + setcc_off,
                            guest_va: next_insn.va,
                            mnem: next_insn.mnem,
                            flags: next_insn.flags,
                            rel: next_insn.rel.map(|r| r as i32),
                        });
                        out.extend(code);
                        position += 2;
                        continue;
                    }
                }
            }
        }

        map.push(InsnMapEntry {
            wasm_off: out.len() as u32,
            guest_va: insn.va,
            mnem: insn.mnem,
            flags: insn.flags,
            rel: insn.rel.map(|r| r as i32),
        });
        let optimized = flow
            .and_then(|f| f.instruction(insn, ctx, succ_id))
            .or_else(|| {
                seg_dead
                    .get(position)
                    .copied()
                    .filter(|&dead| dead)
                    .and_then(|_| emit_alu_no_flags(insn))
            })
            .or_else(|| {
                seg.insn_indices
                    .get(position + 1)
                    .filter(|_| (position + 1) % STRAIGHT_LINE_INTERVAL != 0)
                    .and_then(|&(next_block, next_insn)| {
                        emit_overwritten_flags(insn, &blocks[next_block].insns[next_insn])
                    })
            });
        let piece = match optimized {
            Some(piece) => piece,
            None => emit_insn_with_options(insn, ctx, succ_id, top_depth, emit_opts)?,
        };
        out.extend(piece);
        position += 1;
    }
    Ok(())
}

/// Exact upstream emitter (`native_mode == false`), preserved unchanged.
#[allow(clippy::too_many_arguments)]
fn emit_function_upstream(
    blocks: &[Block],
    id_map: &BTreeMap<u32, i32>,
    segs: &BTreeMap<u32, Seg>,
    ordered: &[u32],
    ctx: &EmitCtx,
    entry_id: i32,
    map: &mut Vec<InsnMapEntry>,
    diagnostics: &mut Vec<String>,
    kernel: Option<&crate::translate::kernels::Kernel>,
    block_interval: i32,
) -> Result<Seq, EmitError> {
    let mut out: Seq = Vec::new();
    out.extend(reg(abi::ESP));
    out.extend(local_set(ENTRY_SP));
    out.extend(reg(abi::RESUME_NEXT)); // resume entry: block id from the one-shot global
    out.extend(local_set(NEXT)); // …then clear it
    out.extend(set_reg(abi::RESUME_NEXT, i32c(0)));
    out.push(Op::LOCAL_GET);
    out.extend(sleb(NEXT as i32));
    out.push(Op::I32_EQZ);
    out.push(Op::IF);
    out.push(0x40);
    out.extend(i32c(entry_id));
    out.extend(local_set(NEXT));
    out.push(Op::END);
    out.push(Op::BLOCK);
    out.push(0x40); // $exit
    out.push(Op::LOOP);
    out.push(0x40); // $top

    for _ in ordered {
        out.extend([Op::BLOCK, 0x40]);
    }
    out.extend(crate::translate::emit_helpers::local_get(NEXT));
    out.push(Op::BR_TABLE);
    out.extend(uleb(ordered.len() as u32));
    for depth in 0..ordered.len() {
        out.extend(uleb(depth as u32));
    }
    out.extend(uleb(ordered.len() as u32 + 1)); // invalid NEXT exits the function

    for (i, va) in ordered.iter().enumerate() {
        out.push(Op::END); // close this segment's entry label
        let flow = ForwardFlow::new(i, ordered.len());
        let loop_depth = flow.loop_depth() as i32;
        let seg = &segs[va];
        out.extend(block_checkpoint_with_interval(
            ctx.block_trace,
            *va,
            block_interval,
            true,
        ));
        if let Some(kcode) = kernel.and_then(|k| k.emit(*va, ctx, loop_depth, None)) {
            let first = &blocks[seg.insn_indices[0].0].insns[seg.insn_indices[0].1];
            map.push(InsnMapEntry {
                wasm_off: out.len() as u32,
                guest_va: first.va,
                mnem: first.mnem,
                flags: first.flags,
                rel: first.rel.map(|r| r as i32),
            });
            out.extend_from_slice(&kcode);
        }
        let succ_id = seg
            .succ_va
            .and_then(|sv| id_map.get(&sv).copied())
            .unwrap_or(-1);
        if succ_id == -1 && !seg.ends_flow {
            diagnostics.push(format!("unresolved successor in block {va:#x}"));
        }
        let mut position = 0;
        while position < seg.insn_indices.len() {
            let (bi, ii) = seg.insn_indices[position];
            let insn = &blocks[bi].insns[ii];
            if position > 0 && position % STRAIGHT_LINE_INTERVAL == 0 {
                out.extend(checkpoint(ctx.block_trace, insn.va));
            }
            if let Some(kernel) = kernel.filter(|kernel| kernel.sequence_end(insn.va).is_some()) {
                let end = ((position / STRAIGHT_LINE_INTERVAL + 1) * STRAIGHT_LINE_INTERVAL)
                    .min(seg.insn_indices.len());
                let candidates: Vec<_> = seg.insn_indices[position..end]
                    .iter()
                    .map(|&(bi, ii)| &blocks[bi].insns[ii])
                    .collect();
                if let Some(run) = kernel.sequence(&candidates, ctx) {
                    for (index, offset) in run.offsets {
                        let insn = candidates[index];
                        map.push(InsnMapEntry {
                            wasm_off: out.len() as u32 + offset,
                            guest_va: insn.va,
                            mnem: insn.mnem,
                            flags: insn.flags,
                            rel: insn.rel.map(|r| r as i32),
                        });
                    }
                    out.extend(run.code);
                    position += run.count;
                    continue;
                }
            }
            if insn.mnem == Mnem::Fpu {
                let end = ((position / STRAIGHT_LINE_INTERVAL + 1) * STRAIGHT_LINE_INTERVAL)
                    .min(seg.insn_indices.len());
                let candidates: Vec<_> = seg.insn_indices[position..end]
                    .iter()
                    .map(|&(bi, ii)| &blocks[bi].insns[ii])
                    .collect();
                let run = crate::translate::emit_fpu::integer_copy::emit(&candidates)
                    .or_else(|| crate::translate::emit_fpu::runs::emit(&candidates));
                if let Some(run) = run {
                    for (index, offset) in run.offsets {
                        let insn = candidates[index];
                        map.push(InsnMapEntry {
                            wasm_off: out.len() as u32 + offset,
                            guest_va: insn.va,
                            mnem: insn.mnem,
                            flags: insn.flags,
                            rel: insn.rel.map(|r| r as i32),
                        });
                    }
                    out.extend(run.code);
                    position += run.count;
                    continue;
                }
            }
            map.push(InsnMapEntry {
                wasm_off: out.len() as u32,
                guest_va: insn.va,
                mnem: insn.mnem,
                flags: insn.flags,
                rel: insn.rel.map(|r| r as i32),
            });
            let optimized = flow.instruction(insn, ctx, succ_id).or_else(|| {
                seg.insn_indices
                    .get(position + 1)
                    .filter(|_| (position + 1) % STRAIGHT_LINE_INTERVAL != 0)
                    .and_then(|&(next_block, next_insn)| {
                        emit_overwritten_flags(insn, &blocks[next_block].insns[next_insn])
                    })
            });
            let piece = match optimized {
                Some(piece) => piece,
                None => emit_insn(insn, ctx, succ_id, loop_depth)?,
            };
            out.extend(piece);
            position += 1;
        }
        let &(bi, ii) = seg.insn_indices.last().unwrap();
        if !seg.ends_flow && !matches!(blocks[bi].insns[ii].mnem, Mnem::Jcc | Mnem::Jcxz) {
            out.extend(flow.transfer(succ_id));
        }
    }

    out.push(Op::BR); // defensive fallthrough to $exit
    out.push(1);
    out.push(Op::END); // loop
    out.push(Op::END); // $exit
    let (out, offsets) = crate::translate::optimize::promote(&out);
    for instruction in map {
        let index = offsets
            .binary_search_by_key(&instruction.wasm_off, |&(before, _)| before)
            .expect("instruction map must point at an operator boundary");
        instruction.wasm_off = offsets[index].1;
    }
    Ok(out)
}
