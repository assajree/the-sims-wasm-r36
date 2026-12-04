//! Promote repeated CPU-global accesses within straight-line Wasm.
//! Publish dirty values before every possible trap, but retain clean locals
//! across memory operations: guest memory cannot modify CPU-register globals.
use super::{
    emit_helpers::{local_get, local_set, reg, set_reg},
    layout::CACHED_REGISTERS,
};
use wasmparser::{BinaryReader, Operator, OperatorsReader};

const REGISTERS: usize = 11;

#[derive(Clone, Copy)]
enum Access {
    Read(usize),
    Write(usize),
    Memory,
    Pure,
    Barrier,
}
struct Instruction {
    start: usize,
    end: usize,
    access: Access,
}

pub(super) fn promote(code: &[u8]) -> (Vec<u8>, Vec<(u32, u32)>) {
    promote_inner(code, true, &[false; REGISTERS])
}

/// Aggressive register promotion for native AOT targets (e.g. R36H ARM64):
/// keeps CPU-register globals in Wasm locals (hardware registers) across guest
/// memory loads/stores and, when cost-effective, across control flow and loops
/// for the entire function, publishing at real calls, returns, and traps.
#[cfg(test)]
pub(super) fn promote_native(code: &[u8]) -> (Vec<u8>, Vec<(u32, u32)>) {
    promote_native_function(code, None, true, false)
}

#[derive(Clone, Copy)]
enum NativeOp {
    Read(usize),
    Write(usize),
    Pure,
    Control,
    Call,
    Return,
    Trap,
}

struct NativeInstruction {
    start: usize,
    end: usize,
    op: NativeOp,
}

/// Function-wide + straight-line register promotion for native AOT targets.
///
/// - `block_trace_import`: Wasm function index of `env.blockTrace`, which never
///   reads or writes CPU-register globals `0..11` in `native-host`.
/// - `allow_func_wide`: disabled for functions with a whole-function entry
///   kernel (`i == 0`) so fallback-body registers are not loaded/flushed on the
///   kernel fast path.
/// - `has_loops`: allows +1 static global op for 0-call loop functions to keep
///   loop-carried registers in ARM64 hardware registers across backedges.
pub(super) fn promote_native_function(
    code: &[u8],
    block_trace_import: Option<u32>,
    allow_func_wide: bool,
    has_loops: bool,
) -> (Vec<u8>, Vec<(u32, u32)>) {
    if !allow_func_wide || code.is_empty() {
        return promote_inner(code, false, &[false; REGISTERS]);
    }

    let mut reader = OperatorsReader::new(BinaryReader::new(code, 0));
    let mut instructions = Vec::new();
    let mut control_depth: u32 = 0;
    let mut exits_implicit_body = false;

    let mut reads = [0usize; REGISTERS];
    let mut writes = [0usize; REGISTERS];
    let mut real_calls = 0usize;
    let mut returns = 0usize;
    let mut traps = 0usize;

    while !reader.eof() {
        let start = reader.original_position();
        let operator = reader
            .read()
            .expect("compiler emitted a malformed operator");
        let op = match operator {
            Operator::GlobalGet { global_index } if global_index < REGISTERS as u32 => {
                let r = global_index as usize;
                reads[r] += 1;
                NativeOp::Read(r)
            }
            Operator::GlobalSet { global_index } if global_index < REGISTERS as u32 => {
                let r = global_index as usize;
                writes[r] += 1;
                NativeOp::Write(r)
            }
            Operator::Call { function_index } => {
                if Some(function_index) == block_trace_import {
                    NativeOp::Pure
                } else {
                    real_calls += 1;
                    NativeOp::Call
                }
            }
            Operator::CallIndirect { .. } => {
                real_calls += 1;
                NativeOp::Call
            }
            Operator::Return => {
                returns += 1;
                NativeOp::Return
            }
            Operator::Block { .. } | Operator::Loop { .. } | Operator::If { .. } => {
                control_depth += 1;
                NativeOp::Control
            }
            Operator::Else => NativeOp::Control,
            Operator::End => {
                control_depth = control_depth.saturating_sub(1);
                NativeOp::Control
            }
            Operator::Br { relative_depth } | Operator::BrIf { relative_depth } => {
                if relative_depth >= control_depth {
                    exits_implicit_body = true;
                }
                NativeOp::Control
            }
            Operator::BrTable { targets } => {
                if targets.default() >= control_depth
                    || targets
                        .targets()
                        .any(|t| t.map_or(true, |d| d >= control_depth))
                {
                    exits_implicit_body = true;
                }
                NativeOp::Control
            }
            Operator::Unreachable => {
                traps += 1;
                NativeOp::Trap
            }
            _ => match code[start] {
                0x01
                | 0x1a..=0x24
                | 0x28..=0x40
                | 0x41..=0x6c
                | 0x71..=0x7e
                | 0x83..=0xa7
                | 0xac..=0xad
                | 0xb2..=0xbf => NativeOp::Pure,
                0x6d..=0x70 | 0x7f..=0x82 | 0xa8..=0xab | 0xae..=0xb1 => {
                    traps += 1;
                    NativeOp::Trap
                }
                _ => {
                    real_calls += 1;
                    NativeOp::Call
                }
            },
        };
        instructions.push(NativeInstruction {
            start,
            end: reader.original_position(),
            op,
        });
    }

    if exits_implicit_body || instructions.is_empty() {
        return promote_inner(code, false, &[false; REGISTERS]);
    }

    // Estimate exact static global-op count that straight-line `promote_inner`
    // would emit for each register, plus how many straight-line segments touch it.
    let mut straight_line_ops = [0usize; REGISTERS];
    let mut segments_using = [0usize; REGISTERS];
    let mut begin = 0;
    while begin < instructions.len() {
        let mut end = begin;
        while end < instructions.len()
            && matches!(
                instructions[end].op,
                NativeOp::Read(_) | NativeOp::Write(_) | NativeOp::Pure
            )
        {
            end += 1;
        }
        if begin != end {
            let mut run_uses = [0usize; REGISTERS];
            let mut run_written = [false; REGISTERS];
            let mut run_needs_load = [false; REGISTERS];
            for insn in &instructions[begin..end] {
                match insn.op {
                    NativeOp::Read(r) => {
                        run_uses[r] += 1;
                        run_needs_load[r] |= !run_written[r];
                    }
                    NativeOp::Write(r) => {
                        run_uses[r] += 1;
                        run_written[r] = true;
                    }
                    _ => {}
                }
            }
            for r in 0..REGISTERS {
                if run_uses[r] > 0 {
                    segments_using[r] += 1;
                    let sl_cost = usize::from(run_needs_load[r]) + usize::from(run_written[r]);
                    if run_uses[r] >= 2 && run_uses[r] > sl_cost {
                        straight_line_ops[r] += sl_cost;
                    } else {
                        straight_line_ops[r] += run_uses[r];
                    }
                }
            }
        }
        begin = if end < instructions.len() { end + 1 } else { end };
    }

    // Select registers where function-wide promotion eliminates cross-segment
    // global traffic (or hoists single-segment loop traffic out of 0-call loops)
    // without bloating code size (Cortex-A35 32 KiB L1I guard).
    let mut func_promoted = [false; REGISTERS];
    let mut any_promoted = false;
    for r in 0..REGISTERS {
        if segments_using[r] == 0 {
            continue;
        }
        let written = usize::from(writes[r] > 0);
        let sync_ops = 1
            + real_calls * (1 + written)
            + (returns + 1) * written
            + traps * written;
        let eligible = if segments_using[r] >= 2 {
            let loop_slack = usize::from(has_loops && real_calls == 0);
            sync_ops <= straight_line_ops[r] + loop_slack
        } else {
            // Single-segment register in a 0-call loop function: hoist out of
            // the loop only at zero static code-size cost.
            has_loops && real_calls == 0 && sync_ops <= straight_line_ops[r]
        };
        if eligible {
            func_promoted[r] = true;
            any_promoted = true;
        }
    }

    if !any_promoted {
        return promote_inner(code, false, &[false; REGISTERS]);
    }

    let publish_promoted = |out: &mut Vec<u8>| {
        for r in 0..REGISTERS {
            if func_promoted[r] && writes[r] > 0 {
                out.extend(set_reg(r as u8, local_get(CACHED_REGISTERS + r as u32)));
            }
        }
    };
    let reload_promoted = |out: &mut Vec<u8>| {
        for r in 0..REGISTERS {
            if func_promoted[r] {
                out.extend(reg(r as u8));
                out.extend(local_set(CACHED_REGISTERS + r as u32));
            }
        }
    };

    let mut pass1 = Vec::with_capacity(code.len());
    let mut offsets1 = Vec::with_capacity(instructions.len() + 1);
    for (idx, insn) in instructions.iter().enumerate() {
        offsets1.push((insn.start as u32, pass1.len() as u32));
        if idx == 0 {
            reload_promoted(&mut pass1);
        }
        match insn.op {
            NativeOp::Read(r) if func_promoted[r] => {
                pass1.extend(local_get(CACHED_REGISTERS + r as u32));
            }
            NativeOp::Write(r) if func_promoted[r] => {
                pass1.extend(local_set(CACHED_REGISTERS + r as u32));
            }
            NativeOp::Call => {
                publish_promoted(&mut pass1);
                pass1.extend_from_slice(&code[insn.start..insn.end]);
                reload_promoted(&mut pass1);
            }
            NativeOp::Return | NativeOp::Trap => {
                publish_promoted(&mut pass1);
                pass1.extend_from_slice(&code[insn.start..insn.end]);
            }
            _ => {
                pass1.extend_from_slice(&code[insn.start..insn.end]);
            }
        }
    }
    publish_promoted(&mut pass1);
    offsets1.push((code.len() as u32, pass1.len() as u32));

    // Pass 2: straight-line promotion for registers not promoted function-wide.
    let (pass2, offsets2) = promote_inner(&pass1, false, &func_promoted);
    let composed = offsets1
        .into_iter()
        .map(|(orig, mid)| {
            let idx = offsets2
                .binary_search_by_key(&mid, |&(before, _)| before)
                .expect("pass1 offset must point at a pass2 operator boundary");
            (orig, offsets2[idx].1)
        })
        .collect();
    (pass2, composed)
}

fn promote_inner(
    code: &[u8],
    publish_on_memory: bool,
    skip_registers: &[bool; REGISTERS],
) -> (Vec<u8>, Vec<(u32, u32)>) {
    let mut reader = OperatorsReader::new(BinaryReader::new(code, 0));
    let mut instructions = Vec::new();
    while !reader.eof() {
        let start = reader.original_position();
        let operator = reader
            .read()
            .expect("compiler emitted a malformed operator");
        let access = match operator {
            Operator::GlobalGet { global_index } if global_index < REGISTERS as u32 => {
                Access::Read(global_index as usize)
            }
            Operator::GlobalSet { global_index } if global_index < REGISTERS as u32 => {
                Access::Write(global_index as usize)
            }
            _ => match code[start] {
                0x28..=0x3e => {
                    if publish_on_memory {
                        Access::Memory
                    } else {
                        Access::Pure
                    }
                }
                // All other instructions are barriers, including integer
                // division, float-to-integer truncation and control.
                0x01
                | 0x1a..=0x24
                | 0x41..=0x6c
                | 0x71..=0x7e
                | 0x83..=0xa7
                | 0xac..=0xad
                | 0xb2..=0xbf => Access::Pure,
                _ => Access::Barrier,
            },
        };
        instructions.push(Instruction {
            start,
            end: reader.original_position(),
            access,
        });
    }
    let mut output = Vec::with_capacity(code.len());
    let mut offsets = Vec::with_capacity(instructions.len() + 1);
    let mut begin = 0;
    while begin < instructions.len() {
        let mut end = begin;
        while end < instructions.len() && !matches!(instructions[end].access, Access::Barrier) {
            end += 1;
        }
        if begin != end {
            let run = &instructions[begin..end];
            let mut uses = [0; REGISTERS];
            let mut written = [false; REGISTERS];
            let mut needs_load = [false; REGISTERS];
            let mut pending = [false; REGISTERS];
            let mut publications = [0; REGISTERS];
            for insn in run {
                match insn.access {
                    Access::Read(r) => {
                        uses[r] += 1;
                        needs_load[r] |= !written[r];
                    }
                    Access::Write(r) => {
                        uses[r] += 1;
                        written[r] = true;
                        pending[r] = true;
                    }
                    Access::Memory => {
                        for r in 0..REGISTERS {
                            publications[r] += usize::from(pending[r]);
                            pending[r] = false;
                        }
                    }
                    _ => {}
                }
            }
            // A write-only register published at every access saves nothing.
            // Cache only when hoisting actually removes a global operation.
            let min_uses = if publish_on_memory { 3 } else { 2 };
            let cached: [bool; REGISTERS] = std::array::from_fn(|r| {
                if skip_registers[r] {
                    return false;
                }
                let published = publications[r] + usize::from(pending[r]);
                uses[r] >= min_uses && uses[r] > published + usize::from(needs_load[r])
            });
            let mut dirty = [false; REGISTERS];
            offsets.push((run[0].start as u32, output.len() as u32));
            for r in 0..REGISTERS {
                if cached[r] && needs_load[r] {
                    output.extend(reg(r as u8));
                    output.extend(local_set(CACHED_REGISTERS + r as u32));
                }
            }
            for (position, insn) in run.iter().enumerate() {
                if position != 0 {
                    offsets.push((insn.start as u32, output.len() as u32));
                }
                match insn.access {
                    Access::Read(r) if cached[r] => {
                        output.extend(local_get(CACHED_REGISTERS + r as u32))
                    }
                    Access::Write(r) if cached[r] => {
                        output.extend(local_set(CACHED_REGISTERS + r as u32));
                        dirty[r] = true;
                    }
                    Access::Memory => {
                        publish(&mut output, &mut dirty);
                        output.extend_from_slice(&code[insn.start..insn.end]);
                    }
                    _ => output.extend_from_slice(&code[insn.start..insn.end]),
                }
            }
            publish(&mut output, &mut dirty);
        }
        if end < instructions.len() {
            let insn = &instructions[end];
            offsets.push((insn.start as u32, output.len() as u32));
            output.extend_from_slice(&code[insn.start..insn.end]);
            end += 1;
        }
        begin = end;
    }
    offsets.push((code.len() as u32, output.len() as u32));
    (output, offsets)
}

fn publish(output: &mut Vec<u8>, dirty: &mut [bool; REGISTERS]) {
    for (r, changed) in dirty.iter_mut().enumerate() {
        if *changed {
            output.extend(set_reg(r as u8, local_get(CACHED_REGISTERS + r as u32)));
            *changed = false;
        }
    }
}

#[doc(hidden)]
pub fn promote_native_wasm_for_test(
    code: &[u8],
    block_trace_import: Option<u32>,
    allow_func_wide: bool,
    has_loops: bool,
) -> (Vec<u8>, Vec<(u32, u32)>) {
    promote_native_function(code, block_trace_import, allow_func_wide, has_loops)
}

#[cfg(test)]
#[path = "../../tests/unit/translate/optimize.rs"]
mod tests;
