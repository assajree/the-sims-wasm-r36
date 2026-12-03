//! Whole-function inline Wasm kernels for ultra-hot leaf routines (native AOT mode).
//! Avoids both host-crossing overhead and per-iteration `block_checkpoint` budget drain.
use super::*;
use crate::translate::layout::{FTMP, FULL};

fn f64c(v: f64) -> Seq {
    let mut out = vec![Op::F64_CONST];
    out.extend(v.to_le_bytes());
    out
}

/// Whole-function inline Wasm replacement for `0x63604c` (`_ftol`, 39 bytes).
/// Truncates `st(0)` toward zero into signed 64-bit `EDX:EAX`, pops x87 stack,
/// and returns (`cdecl`), eliminating 4× `cpu_helper` host crossings per call.
/// Falls back cleanly to the original translation on NaN, ±Inf, or out-of-range values.
pub(super) fn emit_ftol_native() -> Seq {
    let mut code = vec![Op::BLOCK, 0x40]; // outer fallback block (br 0 -> fallback)

    // Guard 1: esp + 4 <= memory_bytes()
    code.extend(within_length(reg(abi::ESP), i64c(4)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // T1 = slot_addr = TEB_BASE + FP_OFFSET + ((FP_TOP & 7) << 3)
    code.extend(binary(
        binary(reg(abi::TEB_BASE), i32c(abi::FP_OFFSET), Op::I32_ADD),
        binary(
            binary(reg(abi::FP_TOP), i32c(7), Op::I32_AND),
            i32c(3),
            Op::I32_SHL,
        ),
        Op::I32_ADD,
    ));
    code.extend(local_set(T1));

    // Guard 2: slot_addr + 8 <= memory_bytes()
    code.extend(within_length(local_get(T1), i64c(8)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // FTMP = f64.load(slot_addr)
    code.extend(load(local_get(T1), Op::F64_LOAD, 3));
    code.extend(local_set(FTMP));

    // Guard 3: -2^63 <= FTMP < +2^63 (also rejects NaN and ±Inf so i64.trunc_f64_s never traps)
    code.extend(binary(local_get(FTMP), f64c(-9223372036854775808.0), Op::F64_GE));
    code.extend(binary(local_get(FTMP), f64c(9223372036854775808.0), Op::F64_LT));
    code.push(Op::I32_AND);
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // FULL = i64.trunc_f64_s(FTMP)
    code.extend(local_get(FTMP));
    code.push(Op::I64_TRUNC_F64_S);
    code.extend(local_set(FULL));

    // Pop x87 stack: FP_TOP = (FP_TOP + 1) & 7
    code.extend(set_reg(
        abi::FP_TOP,
        binary(
            binary(reg(abi::FP_TOP), i32c(1), Op::I32_ADD),
            i32c(7),
            Op::I32_AND,
        ),
    ));

    // EAX = low 32 bits, EDX = high 32 bits
    let mut eax_val = local_get(FULL);
    eax_val.push(Op::I32_WRAP_I64);
    code.extend(set_reg(abi::EAX, eax_val));

    let mut edx_val = binary(local_get(FULL), i64c(32), Op::I64_SHR_U);
    edx_val.push(Op::I32_WRAP_I64);
    code.extend(set_reg(abi::EDX, edx_val));

    // cdecl return: ACTUAL_RETURN = [ESP], ESP += 4, return
    code.extend(set_reg(
        abi::ACTUAL_RETURN,
        load(reg(abi::ESP), Op::I32_LOAD, 2),
    ));
    code.extend(set_reg(
        abi::ESP,
        binary(reg(abi::ESP), i32c(4), Op::I32_ADD),
    ));
    code.extend([Op::RETURN, Op::END]);
    code
}

/// Whole-function inline Wasm replacement for `0x580a92` (68 bytes, `thiscall(ecx, [esp+4])`, `ret 4`).
/// Scans `[ecx+4]..[ecx+8]` for the first non-null `u32` bucket pointer, stores `{found, ecx}`
/// to `out_iter = [esp+4]`, returns `eax = out_iter`, and pops 4 bytes of stack arguments.
pub(super) fn emit_bucket_scan_native() -> Seq {
    let mut code = vec![Op::BLOCK, 0x40]; // outer fallback block (br 0 -> fallback)

    // Guard 1: esp + 8 <= mem && ecx + 12 <= mem
    code.extend(within_length(reg(abi::ESP), i64c(8)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(within_length(reg(abi::ECX), i64c(12)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // T1 = begin = [ecx+4], T2 = end = [ecx+8], T3 = out_iter = [esp+4]
    code.extend(load(
        binary(reg(abi::ECX), i32c(4), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(T1));
    code.extend(load(
        binary(reg(abi::ECX), i32c(8), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(T2));
    code.extend(load(
        binary(reg(abi::ESP), i32c(4), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(T3));

    // Guard 2: out_iter + 8 <= mem
    code.extend(within_length(local_get(T3), i64c(8)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // Guard 3: end >= begin (unsigned), (end - begin) % 4 == 0, begin + (end - begin) <= mem
    code.extend(binary(local_get(T2), local_get(T1), Op::I32_LT_U));
    code.extend([Op::BR_IF, 0]);
    code.extend(binary(local_get(T2), local_get(T1), Op::I32_SUB));
    code.extend(local_set(B)); // B = byte_len
    code.extend(binary(local_get(B), i32c(3), Op::I32_AND));
    code.extend([Op::BR_IF, 0]);
    code.extend(within_length(local_get(T1), extend(local_get(B))));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // Scan loop: A = 0; while T1 < T2 { A = [T1]; if A != 0 break; T1 += 4; }
    code.extend(i32c(0));
    code.extend(local_set(A));
    code.extend([Op::BLOCK, 0x40]); // br 1 = exit loop
    code.extend([Op::LOOP, 0x40]); // br 0 = continue
    code.extend(binary(local_get(T1), local_get(T2), Op::I32_GE_U));
    code.extend([Op::BR_IF, 1]);
    code.extend(load(local_get(T1), Op::I32_LOAD, 2));
    code.extend(local_set(A));
    code.extend(local_get(A));
    code.extend([Op::BR_IF, 1]);
    code.extend(binary(local_get(T1), i32c(4), Op::I32_ADD));
    code.extend(local_set(T1));
    code.extend([Op::BR, 0, Op::END, Op::END]);

    // Store out_iter[0] = A, out_iter[4] = ECX
    code.extend(store(local_get(T3), local_get(A)));
    code.extend(store(
        binary(local_get(T3), i32c(4), Op::I32_ADD),
        reg(abi::ECX),
    ));

    // EAX = out_iter, ACTUAL_RETURN = [ESP], ESP += 8, return
    code.extend(set_reg(abi::EAX, local_get(T3)));
    code.extend(set_reg(
        abi::ACTUAL_RETURN,
        load(reg(abi::ESP), Op::I32_LOAD, 2),
    ));
    code.extend(set_reg(
        abi::ESP,
        binary(reg(abi::ESP), i32c(8), Op::I32_ADD),
    ));
    code.extend([Op::RETURN, Op::END]);
    code
}
