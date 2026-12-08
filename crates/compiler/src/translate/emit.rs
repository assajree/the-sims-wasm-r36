//! Per-instruction translation: x86 → wasm code sequences.

use super::abi;
use super::cond::emit_cond;
use super::emit_flags::*;
use super::emit_fpu::emit_fpu;
use super::emit_helpers::{
    emit_address, emit_load, emit_store, i32c, i64c, reg, set_reg, size_mask, Seq,
};
use super::emit_helpers::{local_get, local_set};
use super::error::EmitError;
use super::layout::{A, B, ENTRY_SP, FULL, NEXT, RES, T1, T2, T3};
use crate::wasm::leb::sleb;
use crate::wasm::opcodes::Op;
use crate::x86::types::{Insn, MemOp, Operand, Reg};

/// Static IAT entries use a host shim, an inline Wasm shim, or an instruction-level CRT ABI.
#[derive(Clone, Copy)]
pub enum ImportTarget {
    Table(i32),
    InlineFunc(i32),
    Ftol,
}

/// Function-local bindings used during instruction emission.
pub struct EmitCtx<'a> {
    /// Minimum pages required by this module's imported memory declaration.
    pub memory_minimum_pages: u32,
    /// segment-start VA → dispatch id (per function)
    pub id: std::collections::BTreeMap<u32, i32>,
    /// sorted function VA → wasm func idx (guest callee)
    pub func_idx_of: &'a std::collections::HashMap<u32, i32>,
    /// wasm function index of the $idxOf helper
    pub idx_of: i32,
    /// IAT slot VA → host table entry or compiler intrinsic.
    pub iat_shim: &'a std::collections::HashMap<u32, ImportTarget>,
    /// Imported cooperative checkpoint, linked as env.blockTrace (index 1).
    pub block_trace: Option<u32>,
}

/// Opt-in emission knobs for native AOT mode (default preserves exact upstream codegen).
#[derive(Clone, Copy, Debug)]
pub(crate) struct EmitOptions {
    pub native_mode: bool,
    pub emit_pf: bool,
}

impl Default for EmitOptions {
    fn default() -> Self {
        Self {
            native_mode: false,
            emit_pf: true,
        }
    }
}

const ESP: u8 = abi::ESP;

/// A narrow peephole: both instructions must be nonfaulting 32-bit ALU
/// operations and the second must overwrite every flag produced by the first.
/// The caller must not cross a checkpoint or segment boundary.
pub(crate) fn emit_overwritten_flags(insn: &Insn, next: &Insn) -> Option<Seq> {
    use crate::x86::types::Mnem::*;
    let pure_alu = |i: &Insn| {
        matches!(i.mnem, Add | Sub | And | Or | Xor | Cmp | Test)
            && matches!(i.ops.first(), Some(Operand::Reg { size: 4, .. }))
            && matches!(
                i.ops.get(1),
                Some(Operand::Reg { size: 4, .. } | Operand::Imm(_))
            )
    };
    if !pure_alu(insn) || !pure_alu(next) {
        return None;
    }
    if matches!(insn.mnem, Cmp | Test) {
        return Some(Vec::new());
    }
    let op = match insn.mnem {
        Add => Op::I32_ADD,
        Sub => Op::I32_SUB,
        And => Op::I32_AND,
        Or => Op::I32_OR,
        Xor => Op::I32_XOR,
        _ => unreachable!(),
    };
    let mut value = read_op(&insn.ops[0]);
    value.extend(read_op(&insn.ops[1]));
    value.push(op);
    Some(write_op(&insn.ops[0], value))
}

/// Backward flag-liveness analysis for one segment in native AOT mode.
///
/// Returns `(dead, live_after, live_in)`:
/// - `dead[i] == true` when instruction `i`'s arithmetic flag writes
///   (`CF, PF, AF, ZF, SF, OF`) are provably overwritten/unused before any flag read.
/// - `live_after[i] == true` when arithmetic flags may be read after instruction `i`.
/// - `live_in == true` when arithmetic flags may be read on entry to this segment
///   before being overwritten.
pub(crate) fn compute_segment_flag_liveness(
    insns: &[&Insn],
    checkpoint_interval: usize,
    live_out: bool,
    call_reads_flags: bool,
    preserve_af: bool,
) -> (Vec<bool>, Vec<bool>, bool) {
    use crate::x86::types::Mnem::*;
    let n = insns.len();
    let mut dead = vec![false; n];
    let mut live_after = vec![true; n];
    let mut flags_live = live_out;
    for i in (0..n).rev() {
        // Conservative reset at straight-line checkpoint boundaries.
        if (i + 1) % checkpoint_interval == 0 {
            flags_live = true;
        }
        live_after[i] = flags_live;
        let insn = insns[i];
        let op0_size = match insn.ops.first() {
            Some(Operand::Reg { size, .. }) => *size,
            Some(Operand::Mem(m)) => m.size,
            _ => 4,
        };
        match insn.mnem {
            // Overwrite all arithmetic flags (including AF) without reading any flag.
            Add | Sub | Cmp | Neg => {
                dead[i] = !flags_live;
                flags_live = false;
            }
            // 32-bit logic overwrites FLAGS wholesale; narrow 8/16-bit logic preserves AF
            // in `flag_narrow_alu_opt`, so only kill upstream `flags_live` when narrow if
            // AF cannot be observed (`!preserve_af`, i.e., no `lahf`/`pushf` reachable).
            And | Or | Xor | Test => {
                dead[i] = !flags_live;
                if op0_size == 4 || !preserve_af {
                    flags_live = false;
                }
            }
            // Write arithmetic flags except CF; safe to elide when flags are already dead.
            Inc | Dec => {
                dead[i] = !flags_live;
            }
            // Shifts never read flags. Non-zero immediate 32-bit shifts overwrite all
            // arithmetic flags; narrow count==1 shifts overwrite CF/OF/SF/ZF/PF and only
            // preserve AF (observable solely via `lahf`/`pushf`, tracked by `preserve_af`).
            Shl | Shr | Sar => {
                if let Some(Operand::Imm(c)) = insn.ops.get(1) {
                    let count = c & 31;
                    if count != 0 {
                        dead[i] = !flags_live;
                        if op0_size == 4 || (count == 1 && !preserve_af) {
                            flags_live = false;
                        }
                    } else if op0_size == 4 && !flags_live {
                        dead[i] = true;
                    }
                } else if op0_size == 4 && !flags_live {
                    dead[i] = true;
                } else {
                    flags_live = true;
                }
            }
            // Popf overwrites all flags without reading them (cannot elide popf itself).
            Popf => {
                flags_live = false;
            }
            // Call: flags before call are live iff callee may read flags on entry OR
            // caller reads flags after call (since callee might not overwrite flags).
            Call => {
                flags_live = flags_live || call_reads_flags;
            }
            // Jmp / Ret do not read flags themselves; liveness comes from `live_out`.
            Jmp | Ret => {}
            // Pure flag-preserving instructions: propagate liveness unchanged.
            Mov | Lea | Push | Pop | Movzx | Movsx | Nop | Cwde | Cdq | Xchg | Bswap | Not
            | Leave | Jcxz | Fpu | Xlat | Pushad | Popad => {}
            // Everything else (Jcc, Setcc, Adc, Sbb, Rol/Ror/Rcl/Rcr, Pushf, Lahf,
            // Sahf, Clc/Stc/Cmc/Cld/Std, Bt*, Bs*, Mul/Imul/Div/Idiv, Shld/Shrd,
            // Xadd, Cmpxchg, string ops, traps, etc.)
            _ => {
                flags_live = true;
            }
        }
    }
    (dead, live_after, flags_live)
}

/// Backward Parity-Flag (`PF`, bit 2) liveness for one segment in native AOT mode.
/// Returns `pf_live_in == true` iff `PF` on entry to this segment may be read
/// (`jp`/`jnp`/`setp`/`setnp`/`pushf`/`lahf`, PF-reading callee, or PF-live `ret`)
/// before being overwritten.
pub(crate) fn compute_segment_pf_liveness(
    insns: &[&Insn],
    live_out: bool,
    call_reads_pf: bool,
) -> bool {
    use crate::x86::types::Mnem::*;
    let mut pf_live = live_out;
    for insn in insns.iter().rev() {
        match insn.mnem {
            // Observe PF directly.
            Pushf | Lahf => {
                pf_live = true;
            }
            Jcc | Setcc if matches!(insn.cc, Some(10 | 11)) => {
                pf_live = true;
            }
            // Overwrite PF unconditionally without reading PF.
            Add | Sub | And | Or | Xor | Cmp | Test | Neg | Inc | Dec | Popf | Sahf => {
                pf_live = false;
            }
            Shl | Shr | Sar => {
                if let Some(Operand::Imm(c)) = insn.ops.get(1) {
                    if (c & 31) != 0 {
                        pf_live = false;
                    }
                }
            }
            Call => {
                pf_live = pf_live || call_reads_pf;
            }
            // All other instructions either preserve PF or conditionally write PF
            // without reading it (`pf_live` propagates conservatively).
            _ => {}
        }
    }
    pf_live
}

/// Emit an ALU/shift instruction without computing EFLAGS when `compute_segment_flag_liveness`
/// proved its flag outputs are dead. Returns `None` to fall back to full emission.
pub(crate) fn emit_alu_no_flags(insn: &Insn) -> Option<Seq> {
    use crate::x86::types::Mnem::*;
    let a = insn.ops.first()?;
    match insn.mnem {
        Cmp | Test => {
            let b = insn.ops.get(1)?;
            // Only drop non-faulting register/immediate comparisons.
            if !matches!(a, Operand::Mem(_)) && !matches!(b, Operand::Mem(_)) {
                return Some(Vec::new());
            }
            None
        }
        Add | Sub | And | Or | Xor => {
            let b = insn.ops.get(1)?;
            let op = match insn.mnem {
                Add => Op::I32_ADD,
                Sub => Op::I32_SUB,
                And => Op::I32_AND,
                Or => Op::I32_OR,
                Xor => Op::I32_XOR,
                _ => unreachable!(),
            };
            if matches!(a, Operand::Reg { size: 4, .. }) && !matches!(b, Operand::Mem(_)) {
                let mut value = read_op(a);
                value.extend(read_op(b));
                value.push(op);
                return Some(write_op(a, value));
            }
            let mut out = stash(a, A);
            out.extend(stash(b, B));
            out.extend(local_get(A));
            out.extend(local_get(B));
            out.push(op);
            out.extend(local_set(RES));
            out.extend(write_op(a, local_get(RES)));
            Some(out)
        }
        Inc | Dec => {
            let op = if insn.mnem == Inc {
                Op::I32_ADD
            } else {
                Op::I32_SUB
            };
            if matches!(a, Operand::Reg { size: 4, .. }) {
                let mut value = read_op(a);
                value.extend(i32c(1));
                value.push(op);
                return Some(write_op(a, value));
            }
            let mut out = stash(a, A);
            out.extend(local_get(A));
            out.extend(i32c(1));
            out.push(op);
            out.extend(local_set(RES));
            out.extend(write_op(a, local_get(RES)));
            Some(out)
        }
        Neg => {
            let mut out = i32c(0);
            out.extend(read_op(a));
            out.push(Op::I32_SUB);
            out.extend(local_set(RES));
            out.extend(write_op(a, local_get(RES)));
            Some(out)
        }
        Shl | Shr | Sar => {
            let size = match a {
                Operand::Reg { size, .. } => *size,
                Operand::Mem(m) => m.size,
                _ => return None,
            };
            if size != 4 {
                return None;
            }
            let b = insn.ops.get(1)?;
            let op = match insn.mnem {
                Shl => Op::I32_SHL,
                Shr => Op::I32_SHR_U,
                Sar => Op::I32_SHR_S,
                _ => unreachable!(),
            };
            match *b {
                Operand::Imm(c) => {
                    let count = c & 31;
                    if count == 0 {
                        if !matches!(a, Operand::Mem(_)) {
                            return Some(Vec::new());
                        }
                        return None;
                    }
                    let mut value = read_op(a);
                    value.extend(i32c(count));
                    value.push(op);
                    Some(write_op(a, value))
                }
                Operand::Reg { .. } => {
                    let mut out = stash(a, A);
                    out.extend(stash(b, B));
                    out.extend(local_get(A));
                    out.extend(local_get(B));
                    out.push(op);
                    out.extend(local_set(RES));
                    out.extend(write_op(a, local_get(RES)));
                    Some(out)
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// Fuse a flag-producing instruction (`cmp`/`test`/`sub`/`and`/`or`/`xor`/`inc`/`dec`/`add`)
/// with a following `jcc` or `setcc` condition code `cc`, returning `(setup_and_writeback, cond_i32)`
/// when flags are provably dead after the consumer.
pub(crate) fn emit_fused_producer_and_cond(producer: &Insn, cc: u8) -> Option<(Seq, Seq)> {
    use crate::x86::types::Mnem::*;
    let a = producer.ops.first()?;
    let size = match a {
        Operand::Reg { size, .. } => *size,
        Operand::Mem(m) => m.size,
        _ => 4,
    };
    if !matches!(size, 1 | 2 | 4) {
        return None;
    }
    let mask = if size == 1 {
        0xff
    } else if size == 2 {
        0xffff
    } else {
        -1
    };
    let sign = if size == 1 { 0x80 } else { 0x8000 };

    let read_u = |op: &Operand| -> Seq {
        if size == 4 {
            read_op(op)
        } else if let Operand::Imm(v) = op {
            i32c(*v & mask)
        } else {
            read_op(op)
        }
    };
    let read_s = |op: &Operand| -> Seq {
        if size == 4 {
            read_op(op)
        } else if let Operand::Imm(v) = op {
            let sh = if size == 1 { 24 } else { 16 };
            i32c((*v << sh) >> sh)
        } else {
            sign_extend(read_op(op), size)
        }
    };

    match producer.mnem {
        Cmp => {
            let b = producer.ops.get(1)?;
            let cond = match cc {
                2 => {
                    let mut v = read_u(a);
                    v.extend(read_u(b));
                    v.push(Op::I32_LT_U);
                    v
                }
                3 => {
                    let mut v = read_u(a);
                    v.extend(read_u(b));
                    v.push(Op::I32_GE_U);
                    v
                }
                4 => {
                    if matches!(b, Operand::Imm(0)) {
                        let mut v = read_u(a);
                        v.push(Op::I32_EQZ);
                        v
                    } else {
                        let mut v = read_u(a);
                        v.extend(read_u(b));
                        v.push(Op::I32_EQ);
                        v
                    }
                }
                5 => {
                    let mut v = read_u(a);
                    v.extend(read_u(b));
                    v.push(Op::I32_NE);
                    v
                }
                6 => {
                    let mut v = read_u(a);
                    v.extend(read_u(b));
                    v.push(Op::I32_LE_U);
                    v
                }
                7 => {
                    let mut v = read_u(a);
                    v.extend(read_u(b));
                    v.push(Op::I32_GT_U);
                    v
                }
                8 if size == 4 => {
                    let mut v = read_op(a);
                    v.extend(read_op(b));
                    v.push(Op::I32_SUB);
                    v.extend(i32c(0));
                    v.push(Op::I32_LT_S);
                    v
                }
                9 if size == 4 => {
                    let mut v = read_op(a);
                    v.extend(read_op(b));
                    v.push(Op::I32_SUB);
                    v.extend(i32c(0));
                    v.push(Op::I32_GE_S);
                    v
                }
                12 => {
                    let mut v = read_s(a);
                    v.extend(read_s(b));
                    v.push(Op::I32_LT_S);
                    v
                }
                13 => {
                    let mut v = read_s(a);
                    v.extend(read_s(b));
                    v.push(Op::I32_GE_S);
                    v
                }
                14 => {
                    let mut v = read_s(a);
                    v.extend(read_s(b));
                    v.push(Op::I32_LE_S);
                    v
                }
                15 => {
                    let mut v = read_s(a);
                    v.extend(read_s(b));
                    v.push(Op::I32_GT_S);
                    v
                }
                _ => return None,
            };
            Some((Vec::new(), cond))
        }
        Test => {
            let b = producer.ops.get(1)?;
            if matches!(cc, 0..=3) {
                if matches!(a, Operand::Mem(_)) || matches!(b, Operand::Mem(_)) {
                    return None;
                }
                return Some((Vec::new(), i32c(i32::from(matches!(cc, 1 | 3)))));
            }
            let res_expr = if a == b && matches!(a, Operand::Reg { .. }) {
                read_u(a)
            } else {
                let mut v = read_u(a);
                v.extend(read_u(b));
                v.push(Op::I32_AND);
                v
            };
            let cond = match cc {
                4 | 6 => {
                    let mut v = res_expr;
                    v.push(Op::I32_EQZ);
                    v
                }
                5 | 7 => {
                    let mut v = res_expr;
                    v.extend(i32c(0));
                    v.push(Op::I32_NE);
                    v
                }
                8 | 12 => {
                    let mut v = res_expr;
                    if size == 4 {
                        v.extend(i32c(0));
                        v.push(Op::I32_LT_S);
                    } else {
                        v.extend(i32c(sign));
                        v.push(Op::I32_AND);
                        v.extend(i32c(0));
                        v.push(Op::I32_NE);
                    }
                    v
                }
                9 | 13 => {
                    let mut v = res_expr;
                    if size == 4 {
                        v.extend(i32c(0));
                        v.push(Op::I32_GE_S);
                    } else {
                        v.extend(i32c(sign));
                        v.push(Op::I32_AND);
                        v.push(Op::I32_EQZ);
                    }
                    v
                }
                14 => {
                    let mut v = if size == 4 {
                        res_expr
                    } else {
                        sign_extend(res_expr, size)
                    };
                    v.extend(i32c(0));
                    v.push(Op::I32_LE_S);
                    v
                }
                15 => {
                    let mut v = if size == 4 {
                        res_expr
                    } else {
                        sign_extend(res_expr, size)
                    };
                    v.extend(i32c(0));
                    v.push(Op::I32_GT_S);
                    v
                }
                _ => return None,
            };
            Some((Vec::new(), cond))
        }
        Sub if size == 4 => {
            if !matches!(cc, 2..=9 | 12..=15) {
                return None;
            }
            let b = producer.ops.get(1)?;
            let mut setup = stash(a, A);
            setup.extend(stash(b, B));
            setup.extend(local_get(A));
            setup.extend(local_get(B));
            setup.push(Op::I32_SUB);
            setup.extend(local_set(RES));
            setup.extend(write_op(a, local_get(RES)));
            let cond = match cc {
                2 => {
                    let mut v = local_get(A);
                    v.extend(local_get(B));
                    v.push(Op::I32_LT_U);
                    v
                }
                3 => {
                    let mut v = local_get(A);
                    v.extend(local_get(B));
                    v.push(Op::I32_GE_U);
                    v
                }
                4 => {
                    let mut v = local_get(RES);
                    v.push(Op::I32_EQZ);
                    v
                }
                5 => {
                    let mut v = local_get(RES);
                    v.extend(i32c(0));
                    v.push(Op::I32_NE);
                    v
                }
                6 => {
                    let mut v = local_get(A);
                    v.extend(local_get(B));
                    v.push(Op::I32_LE_U);
                    v
                }
                7 => {
                    let mut v = local_get(A);
                    v.extend(local_get(B));
                    v.push(Op::I32_GT_U);
                    v
                }
                8 => {
                    let mut v = local_get(RES);
                    v.extend(i32c(0));
                    v.push(Op::I32_LT_S);
                    v
                }
                9 => {
                    let mut v = local_get(RES);
                    v.extend(i32c(0));
                    v.push(Op::I32_GE_S);
                    v
                }
                12 => {
                    let mut v = local_get(A);
                    v.extend(local_get(B));
                    v.push(Op::I32_LT_S);
                    v
                }
                13 => {
                    let mut v = local_get(A);
                    v.extend(local_get(B));
                    v.push(Op::I32_GE_S);
                    v
                }
                14 => {
                    let mut v = local_get(A);
                    v.extend(local_get(B));
                    v.push(Op::I32_LE_S);
                    v
                }
                15 => {
                    let mut v = local_get(A);
                    v.extend(local_get(B));
                    v.push(Op::I32_GT_S);
                    v
                }
                _ => unreachable!(),
            };
            Some((setup, cond))
        }
        And | Or | Xor if size == 4 => {
            if !matches!(cc, 4..=9 | 12..=15) {
                return None;
            }
            let b = producer.ops.get(1)?;
            let op = match producer.mnem {
                And => Op::I32_AND,
                Or => Op::I32_OR,
                Xor => Op::I32_XOR,
                _ => unreachable!(),
            };
            let mut setup = stash(a, A);
            setup.extend(stash(b, B));
            setup.extend(local_get(A));
            setup.extend(local_get(B));
            setup.push(op);
            setup.extend(local_set(RES));
            setup.extend(write_op(a, local_get(RES)));
            let cond = match cc {
                4 | 6 => {
                    let mut v = local_get(RES);
                    v.push(Op::I32_EQZ);
                    v
                }
                5 | 7 => {
                    let mut v = local_get(RES);
                    v.extend(i32c(0));
                    v.push(Op::I32_NE);
                    v
                }
                8 | 12 => {
                    let mut v = local_get(RES);
                    v.extend(i32c(0));
                    v.push(Op::I32_LT_S);
                    v
                }
                9 | 13 => {
                    let mut v = local_get(RES);
                    v.extend(i32c(0));
                    v.push(Op::I32_GE_S);
                    v
                }
                14 => {
                    let mut v = local_get(RES);
                    v.extend(i32c(0));
                    v.push(Op::I32_LE_S);
                    v
                }
                15 => {
                    let mut v = local_get(RES);
                    v.extend(i32c(0));
                    v.push(Op::I32_GT_S);
                    v
                }
                _ => unreachable!(),
            };
            Some((setup, cond))
        }
        Inc | Dec if size == 4 => {
            if !matches!(cc, 4 | 5 | 8 | 9) {
                return None;
            }
            let op = if producer.mnem == Inc {
                Op::I32_ADD
            } else {
                Op::I32_SUB
            };
            let mut setup = stash(a, A);
            setup.extend(local_get(A));
            setup.extend(i32c(1));
            setup.push(op);
            setup.extend(local_set(RES));
            setup.extend(write_op(a, local_get(RES)));
            let cond = match cc {
                4 => {
                    let mut v = local_get(RES);
                    v.push(Op::I32_EQZ);
                    v
                }
                5 => {
                    let mut v = local_get(RES);
                    v.extend(i32c(0));
                    v.push(Op::I32_NE);
                    v
                }
                8 => {
                    let mut v = local_get(RES);
                    v.extend(i32c(0));
                    v.push(Op::I32_LT_S);
                    v
                }
                9 => {
                    let mut v = local_get(RES);
                    v.extend(i32c(0));
                    v.push(Op::I32_GE_S);
                    v
                }
                _ => unreachable!(),
            };
            Some((setup, cond))
        }
        Add if size == 4 => {
            if !matches!(cc, 2..=5 | 8 | 9) {
                return None;
            }
            let b = producer.ops.get(1)?;
            let mut setup = stash(a, A);
            setup.extend(stash(b, B));
            setup.extend(local_get(A));
            setup.extend(local_get(B));
            setup.push(Op::I32_ADD);
            setup.extend(local_set(RES));
            setup.extend(write_op(a, local_get(RES)));
            let cond = match cc {
                2 => {
                    let mut v = local_get(RES);
                    v.extend(local_get(A));
                    v.push(Op::I32_LT_U);
                    v
                }
                3 => {
                    let mut v = local_get(RES);
                    v.extend(local_get(A));
                    v.push(Op::I32_GE_U);
                    v
                }
                4 => {
                    let mut v = local_get(RES);
                    v.push(Op::I32_EQZ);
                    v
                }
                5 => {
                    let mut v = local_get(RES);
                    v.extend(i32c(0));
                    v.push(Op::I32_NE);
                    v
                }
                8 => {
                    let mut v = local_get(RES);
                    v.extend(i32c(0));
                    v.push(Op::I32_LT_S);
                    v
                }
                9 => {
                    let mut v = local_get(RES);
                    v.extend(i32c(0));
                    v.push(Op::I32_GE_S);
                    v
                }
                _ => unreachable!(),
            };
            Some((setup, cond))
        }
        _ => None,
    }
}

/// Fuse a flag-producing instruction directly into a following `Setcc` when flags are dead after `Setcc`.
pub(crate) fn emit_fused_setcc(producer: &Insn, setcc: &Insn) -> Option<(Seq, u32)> {
    if setcc.mnem != crate::x86::types::Mnem::Setcc {
        return None;
    }
    let cc = setcc.cc.unwrap_or(0);
    let (mut code, cond) = emit_fused_producer_and_cond(producer, cc)?;
    let setcc_off = code.len() as u32;
    let dest = setcc.ops.first()?;
    code.extend(write_op(dest, cond));
    Some((code, setcc_off))
}

/// Emit one instruction. Sets NEXT=succId on fallthrough; returns for terminators.
pub fn emit_insn(
    insn: &Insn,
    ctx: &EmitCtx,
    succ_id: i32,
    br_depth: i32,
) -> Result<Seq, EmitError> {
    emit_insn_with_options(insn, ctx, succ_id, br_depth, EmitOptions::default())
}

pub(crate) fn emit_insn_with_options(
    insn: &Insn,
    ctx: &EmitCtx,
    succ_id: i32,
    br_depth: i32,
    opts: EmitOptions,
) -> Result<Seq, EmitError> {
    let mut out: Seq = Vec::new();
    let a = insn.ops.first();
    let b = insn.ops.get(1);

    match insn.mnem {
        crate::x86::types::Mnem::Nop => {}
        crate::x86::types::Mnem::Fpu => out.extend(emit_fpu(insn)?),
        crate::x86::types::Mnem::Pushad => {
            let orig_esp = {
                let mut v = reg(ESP);
                v.extend(local_set(T3));
                v
            };
            out.extend(orig_esp);
            for r in [abi::EAX, abi::ECX, abi::EDX, abi::EBX] {
                let mut esp_upd = reg(ESP);
                esp_upd.extend(i32c(-4));
                esp_upd.push(Op::I32_ADD);
                out.extend(set_reg(ESP, esp_upd));
                out.extend(emit_store(&mem_at(ESP, 0, 4), reg(r)));
            }
            let mut esp_upd = reg(ESP);
            esp_upd.extend(i32c(-4));
            esp_upd.push(Op::I32_ADD);
            out.extend(set_reg(ESP, esp_upd));
            out.extend(emit_store(&mem_at(ESP, 0, 4), local_get(T3)));
            for r in [abi::EBP, abi::ESI, abi::EDI] {
                let mut esp_upd = reg(ESP);
                esp_upd.extend(i32c(-4));
                esp_upd.push(Op::I32_ADD);
                out.extend(set_reg(ESP, esp_upd));
                out.extend(emit_store(&mem_at(ESP, 0, 4), reg(r)));
            }
        }
        crate::x86::types::Mnem::Popad => {
            for r in [abi::EDI, abi::ESI, abi::EBP] {
                out.extend(write_op(
                    &Operand::Reg { r, size: 4 },
                    emit_load(&mem_at(ESP, 0, 4)),
                ));
                let mut esp_upd = reg(ESP);
                esp_upd.extend(i32c(4));
                esp_upd.push(Op::I32_ADD);
                out.extend(set_reg(ESP, esp_upd));
            }
            // skip pushed esp
            let mut esp_upd = reg(ESP);
            esp_upd.extend(i32c(4));
            esp_upd.push(Op::I32_ADD);
            out.extend(set_reg(ESP, esp_upd));
            for r in [abi::EBX, abi::EDX, abi::ECX, abi::EAX] {
                out.extend(write_op(
                    &Operand::Reg { r, size: 4 },
                    emit_load(&mem_at(ESP, 0, 4)),
                ));
                let mut esp_upd = reg(ESP);
                esp_upd.extend(i32c(4));
                esp_upd.push(Op::I32_ADD);
                out.extend(set_reg(ESP, esp_upd));
            }
        }
        crate::x86::types::Mnem::Mov => out.extend(write_op(a.unwrap(), read_op(b.unwrap()))),
        crate::x86::types::Mnem::Xchg => {
            // decoder yields reg/reg, no mem form (XCHG eAX,r path)
            out.extend(stash(b.unwrap(), T1));
            out.extend(write_op(b.unwrap(), read_op(a.unwrap())));
            out.extend(write_op(a.unwrap(), local_get(T1)));
        }
        crate::x86::types::Mnem::Lea => {
            let m = match b {
                Some(Operand::Mem(m)) => m.clone(),
                _ => return Err(EmitError::new(insn.va, "LEA requires a memory operand")),
            };
            out.extend(write_op(a.unwrap(), emit_address(&m)));
        }
        crate::x86::types::Mnem::Push => out.extend(stack::emit_push(insn)),
        crate::x86::types::Mnem::Pop => out.extend(stack::emit_pop(insn)),
        crate::x86::types::Mnem::Call => {
            let fake_ret = insn.va + insn.size;
            out.extend(set_reg(abi::ACTUAL_RETURN, i32c(-1)));
            if let Some(rel) = insn.rel {
                let fi = ctx.func_idx_of.get(&rel).copied().unwrap_or(-1);
                if fi >= 0 {
                    out.extend(call_direct(fi, Some(fake_ret)));
                } else {
                    out.extend(call_indirect(
                        &Operand::Imm(rel as i32),
                        ctx,
                        Some(fake_ret),
                    ));
                }
            } else {
                out.extend(call_indirect(a.unwrap(), ctx, Some(fake_ret)));
            }
            if opts.native_mode && fake_ret != u32::MAX {
                // Fast path: check `ACTUAL_RETURN != fake_ret || ESP > ENTRY_SP` once;
                // move the `ACTUAL_RETURN == -1` trap into the cold branch.
                out.extend(reg(abi::ACTUAL_RETURN));
                out.extend(i32c(fake_ret as i32));
                out.push(Op::I32_NE);
                out.extend(reg(ESP));
                out.extend(local_get(ENTRY_SP));
                out.push(Op::I32_GT_U);
                out.push(Op::I32_OR);
                out.push(Op::IF);
                out.push(0x40);
                out.extend(reg(abi::ACTUAL_RETURN));
                out.extend(i32c(-1));
                out.push(Op::I32_EQ);
                out.push(Op::IF);
                out.push(0x40);
                out.extend(set_reg(abi::TRAP_VA, i32c(insn.va as i32)));
                out.push(Op::UNREACHABLE);
                out.push(Op::END);
                out.push(Op::RETURN);
                out.push(Op::END);
                out.extend(set_reg(abi::ACTUAL_RETURN, i32c(-1)));
            } else {
                // Falling out of a callee without a native RET is never a valid
                // return (zero itself is a valid top-level return sentinel).
                out.extend(reg(abi::ACTUAL_RETURN));
                out.extend(i32c(-1));
                out.push(Op::I32_EQ);
                out.push(Op::IF);
                out.push(0x40);
                out.extend(set_reg(abi::TRAP_VA, i32c(insn.va as i32)));
                out.push(Op::UNREACHABLE);
                out.push(Op::END);
                // Native SEH and longjmp can return through a different guest frame.
                // Preserve the returned CPU state while discarding stale Wasm frames.
                // The stack bound disambiguates recursive calls at the same x86 VA.
                out.extend(reg(abi::ACTUAL_RETURN));
                out.extend(i32c(fake_ret as i32));
                out.push(Op::I32_NE);
                out.extend(reg(ESP));
                out.extend(local_get(ENTRY_SP));
                out.push(Op::I32_GT_U);
                out.push(Op::I32_OR);
                out.push(Op::IF);
                out.push(0x40);
                out.push(Op::RETURN);
                out.push(Op::END);
                out.extend(set_reg(abi::ACTUAL_RETURN, i32c(-1)));
            }
        }
        crate::x86::types::Mnem::Jmp => {
            if let Some(rel) = insn.rel {
                let target = ctx.id.get(&rel).copied();
                let fi = ctx.func_idx_of.get(&rel).copied().unwrap_or(-1);
                if let Some(target) = target {
                    out.extend(to(target, br_depth));
                } else {
                    if fi >= 0 {
                        out.extend(call_direct(fi, None)); // no fakeRet (tail transfer)
                    } else {
                        out.extend(call_indirect(&Operand::Imm(rel as i32), ctx, None));
                    }
                    out.push(Op::RETURN);
                }
            } else {
                let entries = &insn.switch_targets;
                if !entries.is_empty() {
                    let inner = br_depth + 1; // one extra if-frame for the match guard
                    out.extend(stash(a.unwrap(), T1));
                    for e in entries {
                        let id = ctx.id.get(e).copied();
                        if id.is_none() {
                            continue;
                        }
                        let mut piece = local_get(T1);
                        piece.extend(i32c(*e as i32));
                        piece.push(Op::I32_EQ);
                        piece.push(Op::IF);
                        piece.push(0x40);
                        piece.extend(to(id.unwrap(), inner));
                        piece.push(Op::END);
                        out.extend(piece);
                    }
                    out.push(Op::UNREACHABLE);
                } else {
                    out.extend(call_indirect(a.unwrap(), ctx, None));
                    out.push(Op::RETURN);
                }
            }
        }
        crate::x86::types::Mnem::Ret => {
            out.extend(set_reg(abi::ACTUAL_RETURN, emit_load(&mem_at(ESP, 0, 4))));
            let n = match a {
                Some(Operand::Imm(v)) => *v,
                _ => 0,
            };
            let mut esp_upd = reg(ESP);
            esp_upd.extend(i32c(4 + n));
            esp_upd.push(Op::I32_ADD);
            out.extend(set_reg(ESP, esp_upd));
            out.push(Op::RETURN);
        }
        crate::x86::types::Mnem::Leave => {
            out.extend(set_reg(ESP, reg(abi::EBP)));
            out.extend(set_reg(abi::EBP, emit_load(&mem_at(ESP, 0, 4))));
            let mut esp_upd = reg(ESP);
            esp_upd.extend(i32c(4));
            esp_upd.push(Op::I32_ADD);
            out.extend(set_reg(ESP, esp_upd));
        }
        crate::x86::types::Mnem::Jcc | crate::x86::types::Mnem::Jcxz => {
            let cond = if insn.mnem == crate::x86::types::Mnem::Jcxz {
                let mut v = reg(abi::ECX);
                v.push(Op::I32_EQZ);
                v
            } else {
                emit_cond(insn.cc.unwrap_or(0))
            };
            let t_id = insn
                .rel
                .and_then(|rel| ctx.id.get(&rel).copied())
                .unwrap_or(succ_id);
            out.extend(i32c(t_id));
            out.extend(i32c(succ_id));
            out.extend(cond);
            out.push(Op::SELECT);
            out.extend(local_set(NEXT));
            out.push(Op::BR);
            out.extend(sleb(br_depth));
        }
        crate::x86::types::Mnem::Setcc => {
            let mut v = emit_cond(insn.cc.unwrap_or(0));
            v.extend(i32c(1));
            v.push(Op::I32_AND);
            out.extend(write_op(a.unwrap(), v));
        }
        _ => out.extend(emit_alu(insn, ctx, opts)?),
    }
    Ok(out)
}

/// synthetic helpers via the dispatch import (index 0)
fn helper_call(k: i32) -> Seq {
    let mut v = i32c(k);
    v.push(Op::CALL);
    v.push(0);
    v
}

mod alu;
mod arithmetic;
mod bits;
mod calls;
mod exchange;
mod operands;
mod stack;
mod strings;
use alu::emit_alu;
use arithmetic::{
    binop, carry_in, emit_div, emit_imul, emit_mul_long, emit_shift, sign_extend, unop,
};
use bits::{emit_bs, emit_bswap, emit_bt};
use calls::{call_direct, call_indirect};
use exchange::{emit_cmpxchg, emit_xadd, emit_xchg};
use operands::{mem_at, pick, read_op, stash, to, write_op};
use strings::emit_string;
