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

/// Shared inline Wasm 8-bit indexed -> 16-bit palette span copy loop.
/// Replaces per-pixel stack-spilled loops (`0x49fbdb` & `0x49f832`) with a zero-checkpoint
/// register-resident Wasm loop jumping straight to `successor`.
fn emit_iso_pal_span_common(
    idx_ebp_off: i32,
    dst_ebp_off: i32,
    pal_ebp_off: i32,
    src_expr: Seq,
    count_expr: Seq,
    successor: i32,
    depth: i32,
) -> Seq {
    let mut code = vec![Op::BLOCK, 0x40]; // outer fallback block (br 0 -> fallback)

    // Guard stack frame slots: [ebp - 0x10 .. ebp + 0x18] inside memory.
    code.extend(within_length(
        binary(reg(abi::EBP), i32c(-0x10), Op::I32_ADD),
        i64c(0x28),
    ));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // T1 = i = [ebp + idx_ebp_off], T2 = dst = [ebp + dst_ebp_off], T3 = pal = [ebp + pal_ebp_off]
    // A = src, B = count
    code.extend(load(
        binary(reg(abi::EBP), i32c(idx_ebp_off), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(T1));
    code.extend(load(
        binary(reg(abi::EBP), i32c(dst_ebp_off), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(T2));
    code.extend(load(
        binary(reg(abi::EBP), i32c(pal_ebp_off), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(T3));
    code.extend(src_expr);
    code.extend(local_set(A));
    code.extend(count_expr);
    code.extend(local_set(B));

    // Guard: 0 <= i < count (signed)
    code.extend(binary(local_get(T1), i32c(0), Op::I32_LT_S));
    code.extend([Op::BR_IF, 0]);
    code.extend(binary(local_get(T1), local_get(B), Op::I32_LT_S));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // RES = rem = count - i
    code.extend(binary(local_get(B), local_get(T1), Op::I32_SUB));
    code.extend(local_set(RES));

    // Guard: pal + 512 <= mem, src + count <= mem, dst + rem*2 <= mem
    code.extend(within_length(local_get(T3), i64c(512)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(within_length(local_get(A), extend(local_get(B))));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(within_length(
        local_get(T2),
        binary(extend(local_get(RES)), i64c(1), Op::I64_SHL),
    ));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // Guard: dst does not overlap palette (pal..pal+512) or src (src..src+count)
    code.extend(disjoint(
        local_get(T2),
        binary(local_get(RES), i32c(1), Op::I32_SHL),
        local_get(T3),
        i32c(512),
    ));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(disjoint(
        local_get(T2),
        binary(local_get(RES), i32c(1), Op::I32_SHL),
        local_get(A),
        local_get(B),
    ));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // Tight loop: while T1 < B { *T2 = pal[src[T1]]; T2 += 2; T1 += 1; }
    code.extend([Op::LOOP, 0x40]);
    code.extend(local_get(T2)); // store addr
    // px = u16[T3 + (u8[A + T1] << 1)]
    let idx_byte = load(
        binary(local_get(A), local_get(T1), Op::I32_ADD),
        Op::I32_LOAD8_U,
        0,
    );
    let pal_addr = binary(
        local_get(T3),
        binary(idx_byte, i32c(1), Op::I32_SHL),
        Op::I32_ADD,
    );
    code.extend(load(pal_addr, Op::I32_LOAD16_U, 1));
    code.extend([Op::I32_STORE16, 1, 0]);

    code.extend(binary(local_get(T2), i32c(2), Op::I32_ADD));
    code.extend(local_set(T2));
    code.extend(binary(local_get(T1), i32c(1), Op::I32_ADD));
    code.extend(local_set(T1));
    code.extend(binary(local_get(T1), local_get(B), Op::I32_LT_S));
    code.extend([Op::BR_IF, 0, Op::END]);

    // Write back final loop vars [ebp + idx_ebp_off] = B, [ebp + dst_ebp_off] = T2
    code.extend(store(
        binary(reg(abi::EBP), i32c(idx_ebp_off), Op::I32_ADD),
        local_get(B),
    ));
    code.extend(store(
        binary(reg(abi::EBP), i32c(dst_ebp_off), Op::I32_ADD),
        local_get(T2),
    ));

    // Jump straight to successor block
    code.extend(i32c(successor));
    code.extend(local_set(crate::translate::layout::NEXT));
    code.push(Op::BR);
    code.extend(crate::wasm::leb::uleb(depth as u32 + 1));
    code.push(Op::END);
    code
}

/// Inline Wasm span loop for `0x49fbdb -> 0x49fbfb` inside `0x49fac2` (clipped isometric sprite).
pub(super) fn emit_iso_pal_span_clipped(successor: i32, depth: i32) -> Seq {
    emit_iso_pal_span_common(-0x08, -0x10, 0x14, reg(abi::EBX), reg(abi::ESI), successor, depth)
}

/// Inline Wasm span loop for `0x49f832 -> 0x49f855` inside `0x49f7a1` (unclipped isometric sprite).
pub(super) fn emit_iso_pal_span_unclipped(successor: i32, depth: i32) -> Seq {
    let src_expr = load(
        binary(reg(abi::EBP), i32c(0x10), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    );
    emit_iso_pal_span_common(-0x0c, -0x10, 0x14, src_expr, reg(abi::ECX), successor, depth)
}

/// Inline Wasm span loop for `0x4ba845 -> 0x4ba862` inside `0x4ba7cf` (SPR2 8->16bpp span).
pub(super) fn emit_spr2_pal_span(successor: i32, depth: i32) -> Seq {
    let mut code = vec![Op::BLOCK, 0x40]; // outer fallback block (br 0 -> fallback)

    // Guard [ebp+8] and [edx+8..edx+0x14]
    code.extend(within_length(
        binary(reg(abi::EBP), i32c(8), Op::I32_ADD),
        i64c(4),
    ));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(within_length(reg(abi::EDX), i64c(0x14)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // T1 = i = EAX, B = count = ESI (unsigned)
    code.extend(reg(abi::EAX));
    code.extend(local_set(T1));
    code.extend(reg(abi::ESI));
    code.extend(local_set(B));

    // Guard: T1 < B (unsigned)
    code.extend(binary(local_get(T1), local_get(B), Op::I32_LT_U));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // T2 = dst = [ebp+8], A = src = [edx+8], T3 = pal = [edx+0x10]
    code.extend(load(
        binary(reg(abi::EBP), i32c(8), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(T2));
    code.extend(load(
        binary(reg(abi::EDX), i32c(8), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(A));
    code.extend(load(
        binary(reg(abi::EDX), i32c(0x10), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(T3));

    // RES = rem = B - T1
    code.extend(binary(local_get(B), local_get(T1), Op::I32_SUB));
    code.extend(local_set(RES));

    // Bounds & disjoint guards
    code.extend(within_length(local_get(T3), i64c(512)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(within_length(local_get(A), extend(local_get(B))));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(within_length(
        local_get(T2),
        binary(extend(local_get(RES)), i64c(1), Op::I64_SHL),
    ));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(disjoint(
        local_get(T2),
        binary(local_get(RES), i32c(1), Op::I32_SHL),
        local_get(T3),
        i32c(512),
    ));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(disjoint(
        local_get(T2),
        binary(local_get(RES), i32c(1), Op::I32_SHL),
        local_get(A),
        local_get(B),
    ));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // Tight loop: while T1 < B { *T2 = pal[src[T1]]; T2 += 2; T1 += 1; }
    code.extend([Op::LOOP, 0x40]);
    code.extend(local_get(T2));
    let idx_byte = load(
        binary(local_get(A), local_get(T1), Op::I32_ADD),
        Op::I32_LOAD8_U,
        0,
    );
    let pal_addr = binary(
        local_get(T3),
        binary(idx_byte, i32c(1), Op::I32_SHL),
        Op::I32_ADD,
    );
    code.extend(load(pal_addr, Op::I32_LOAD16_U, 1));
    code.extend([Op::I32_STORE16, 1, 0]);

    code.extend(binary(local_get(T2), i32c(2), Op::I32_ADD));
    code.extend(local_set(T2));
    code.extend(binary(local_get(T1), i32c(1), Op::I32_ADD));
    code.extend(local_set(T1));
    code.extend(binary(local_get(T1), local_get(B), Op::I32_LT_U));
    code.extend([Op::BR_IF, 0, Op::END]);

    // Write back EAX = B, [ebp+8] = T2, jump to successor
    code.extend(set_reg(abi::EAX, local_get(B)));
    code.extend(store(
        binary(reg(abi::EBP), i32c(8), Op::I32_ADD),
        local_get(T2),
    ));
    code.extend(i32c(successor));
    code.extend(local_set(crate::translate::layout::NEXT));
    code.push(Op::BR);
    code.extend(crate::wasm::leb::uleb(depth as u32 + 1));
    code.push(Op::END);
    code
}

/// Inline Wasm `u32` vector scan for `0x5da3c9 -> 0x5da3d6` inside `0x5da398` (81 bytes).
/// Scans `ESI..EDI` (step 4) for `EBP`; writes final `ESI` and jumps to `0x5da3d6`.
pub(super) fn emit_vec_scan_u32(successor: i32, depth: i32) -> Seq {
    let mut code = vec![Op::BLOCK, 0x40]; // outer fallback block (br 0 -> fallback)

    code.extend(reg(abi::ESI));
    code.extend(local_set(T1));
    code.extend(reg(abi::EDI));
    code.extend(local_set(T2));
    code.extend(reg(abi::EBP));
    code.extend(local_set(T3));

    // Guard: T2 >= T1 (unsigned), (T2 - T1) % 4 == 0, within_length(T1, T2 - T1)
    code.extend(binary(local_get(T2), local_get(T1), Op::I32_LT_U));
    code.extend([Op::BR_IF, 0]);
    code.extend(binary(local_get(T2), local_get(T1), Op::I32_SUB));
    code.extend(local_set(B));
    code.extend(binary(local_get(B), i32c(3), Op::I32_AND));
    code.extend([Op::BR_IF, 0]);
    code.extend(within_length(local_get(T1), extend(local_get(B))));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // Tight scan loop: while T1 < T2 { if [T1] == T3 break; T1 += 4; }
    code.extend([Op::BLOCK, 0x40]); // br 1 = break
    code.extend([Op::LOOP, 0x40]); // br 0 = continue
    code.extend(binary(local_get(T1), local_get(T2), Op::I32_GE_U));
    code.extend([Op::BR_IF, 1]);
    code.extend(binary(
        load(local_get(T1), Op::I32_LOAD, 2),
        local_get(T3),
        Op::I32_EQ,
    ));
    code.extend([Op::BR_IF, 1]);
    code.extend(binary(local_get(T1), i32c(4), Op::I32_ADD));
    code.extend(local_set(T1));
    code.extend([Op::BR, 0, Op::END, Op::END]);

    code.extend(set_reg(abi::ESI, local_get(T1)));
    code.extend(i32c(successor));
    code.extend(local_set(crate::translate::layout::NEXT));
    code.push(Op::BR);
    code.extend(crate::wasm::leb::uleb(depth as u32 + 1));
    code.push(Op::END);
    code
}

/// Whole-function inline Wasm replacement for `0x4796d9` (94 bytes, `thiscall`, `ret 8`).
/// Inlines rotation lookup `0x434ffd` (table `0x6de81c`), fetches 4-byte tile quad from
/// `[[[ecx+0x14]+0x0c]+x*4]+y*4`, rotates bytes via `I32_ROTL(val, rot_raw << 3)`,
/// stores to `out_ptr = [esp+4]`, and returns `EAX = out_ptr`.
pub(super) fn emit_rot_tile_quad_native() -> Seq {
    let mut code = vec![Op::BLOCK, 0x40]; // outer fallback block (br 0 -> fallback)

    code.extend(within_length(reg(abi::ESP), i64c(12)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(within_length(reg(abi::ECX), i64c(0x88)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // T1 = rot_raw = [ecx + 0x84]; guard rot_raw <= 3 (unsigned)
    code.extend(load(
        binary(reg(abi::ECX), i32c(0x84), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(T1));
    code.extend(binary(local_get(T1), i32c(3), Op::I32_GT_U));
    code.extend([Op::BR_IF, 0]);

    // T2 = out_ptr = [esp + 4]; guard within_length(T2, 4)
    code.extend(load(
        binary(reg(abi::ESP), i32c(4), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(T2));
    code.extend(within_length(local_get(T2), i64c(4)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // A = i8([esp + 8]), B = i8([esp + 9])
    code.extend(load(
        binary(reg(abi::ESP), i32c(8), Op::I32_ADD),
        Op::I32_LOAD8_S,
        0,
    ));
    code.extend(local_set(A));
    code.extend(load(
        binary(reg(abi::ESP), i32c(9), Op::I32_ADD),
        Op::I32_LOAD8_S,
        0,
    ));
    code.extend(local_set(B));

    // RES = rot = (0 - rot_raw) & 3; inline 0x434ffd if rot != 0
    code.extend(binary(
        binary(i32c(0), local_get(T1), Op::I32_SUB),
        i32c(3),
        Op::I32_AND,
    ));
    code.extend(local_set(RES));
    code.extend(local_get(RES));
    code.extend([Op::IF, 0x40]); // outer fallback is br 1
    // T3 = 0x6de81c + (((((RES - 1) << 6) + A) << 6) + B) << 1
    let idx = binary(
        binary(
            binary(
                binary(
                    binary(local_get(RES), i32c(1), Op::I32_SUB),
                    i32c(6),
                    Op::I32_SHL,
                ),
                local_get(A),
                Op::I32_ADD,
            ),
            i32c(6),
            Op::I32_SHL,
        ),
        local_get(B),
        Op::I32_ADD,
    );
    code.extend(binary(
        binary(idx, i32c(1), Op::I32_SHL),
        i32c(0x6de81c),
        Op::I32_ADD,
    ));
    code.extend(local_set(T3));
    code.extend(within_length(local_get(T3), i64c(2)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 1]);
    code.extend(load(local_get(T3), Op::I32_LOAD8_S, 0));
    code.extend(local_set(A));
    code.extend(load(
        binary(local_get(T3), i32c(1), Op::I32_ADD),
        Op::I32_LOAD8_S,
        0,
    ));
    code.extend(local_set(B));
    code.push(Op::END);

    // T3 = [ecx + 0x14] -> [T3 + 0x0c] -> [T3 + A*4] -> [T3 + B*4]
    code.extend(load(
        binary(reg(abi::ECX), i32c(0x14), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(T3));
    code.extend(within_length(local_get(T3), i64c(0x10)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(load(
        binary(local_get(T3), i32c(0x0c), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(binary(local_get(A), i32c(2), Op::I32_SHL));
    code.push(Op::I32_ADD);
    code.extend(local_set(T3));
    code.extend(within_length(local_get(T3), i64c(4)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(load(local_get(T3), Op::I32_LOAD, 2));
    code.extend(binary(local_get(B), i32c(2), Op::I32_SHL));
    code.push(Op::I32_ADD);
    code.extend(local_set(T3));
    code.extend(within_length(local_get(T3), i64c(4)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // Store ROTL(i32.load(T3), T1 << 3) to out_ptr (T2)
    let val = binary(
        load(local_get(T3), Op::I32_LOAD, 2),
        binary(local_get(T1), i32c(3), Op::I32_SHL),
        Op::I32_ROTL,
    );
    code.extend(store(local_get(T2), val));

    // EAX = out_ptr, ACTUAL_RETURN = [ESP], ESP += 12, return
    code.extend(set_reg(abi::EAX, local_get(T2)));
    code.extend(set_reg(
        abi::ACTUAL_RETURN,
        load(reg(abi::ESP), Op::I32_LOAD, 2),
    ));
    code.extend(set_reg(
        abi::ESP,
        binary(reg(abi::ESP), i32c(12), Op::I32_ADD),
    ));
    code.extend([Op::RETURN, Op::END]);
    code
}

/// Whole-function inline Wasm replacement for `0x48d490` (50 bytes, `thiscall`, `ret 4`).
/// Inlines rotation lookup `0x434ffd` (table `0x6de81c`), fetches byte `[[[ecx+0x1c]+0x0c]+x*4]+y`,
/// sets `EAX = (row & 0xffffff00) | byte`, and returns.
pub(super) fn emit_rot_tile_byte_native() -> Seq {
    let mut code = vec![Op::BLOCK, 0x40]; // outer fallback block (br 0 -> fallback)

    code.extend(within_length(reg(abi::ESP), i64c(8)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(within_length(reg(abi::ECX), i64c(0x88)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // RES = rot = (0 - [ecx + 0x84]) & 3
    code.extend(binary(
        binary(
            i32c(0),
            load(
                binary(reg(abi::ECX), i32c(0x84), Op::I32_ADD),
                Op::I32_LOAD,
                2,
            ),
            Op::I32_SUB,
        ),
        i32c(3),
        Op::I32_AND,
    ));
    code.extend(local_set(RES));

    // A = i8([esp + 4]), B = i8([esp + 5])
    code.extend(load(
        binary(reg(abi::ESP), i32c(4), Op::I32_ADD),
        Op::I32_LOAD8_S,
        0,
    ));
    code.extend(local_set(A));
    code.extend(load(
        binary(reg(abi::ESP), i32c(5), Op::I32_ADD),
        Op::I32_LOAD8_S,
        0,
    ));
    code.extend(local_set(B));

    // Inline 0x434ffd if rot != 0
    code.extend(local_get(RES));
    code.extend([Op::IF, 0x40]); // outer fallback is br 1
    let idx = binary(
        binary(
            binary(
                binary(
                    binary(local_get(RES), i32c(1), Op::I32_SUB),
                    i32c(6),
                    Op::I32_SHL,
                ),
                local_get(A),
                Op::I32_ADD,
            ),
            i32c(6),
            Op::I32_SHL,
        ),
        local_get(B),
        Op::I32_ADD,
    );
    code.extend(binary(
        binary(idx, i32c(1), Op::I32_SHL),
        i32c(0x6de81c),
        Op::I32_ADD,
    ));
    code.extend(local_set(T3));
    code.extend(within_length(local_get(T3), i64c(2)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 1]);
    code.extend(load(local_get(T3), Op::I32_LOAD8_S, 0));
    code.extend(local_set(A));
    code.extend(load(
        binary(local_get(T3), i32c(1), Op::I32_ADD),
        Op::I32_LOAD8_S,
        0,
    ));
    code.extend(local_set(B));
    code.push(Op::END);

    // T3 = [ecx + 0x1c] -> [T3 + 0x0c] -> T1 = [T3 + A*4] -> T2 = T1 + B
    code.extend(load(
        binary(reg(abi::ECX), i32c(0x1c), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(T3));
    code.extend(within_length(local_get(T3), i64c(0x10)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(load(
        binary(local_get(T3), i32c(0x0c), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(binary(local_get(A), i32c(2), Op::I32_SHL));
    code.push(Op::I32_ADD);
    code.extend(local_set(T3));
    code.extend(within_length(local_get(T3), i64c(4)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(load(local_get(T3), Op::I32_LOAD, 2));
    code.extend(local_set(T1));
    code.extend(binary(local_get(T1), local_get(B), Op::I32_ADD));
    code.extend(local_set(T2));
    code.extend(within_length(local_get(T2), i64c(1)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // EAX = (T1 & 0xffffff00) | u8[T2]
    let eax_val = binary(
        binary(local_get(T1), i32c(-256), Op::I32_AND),
        load(local_get(T2), Op::I32_LOAD8_U, 0),
        Op::I32_OR,
    );
    code.extend(set_reg(abi::EAX, eax_val));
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

/// Inline Wasm null-bucket skipper for `0x5824c8` inside `0x5824b6` (`hashtable::clear`, 75 bytes).
/// Skips contiguous null buckets in `[esi+4]..[esi+8]` without checkpoint drain; jumps to
/// `non_null_succ` (`0x5824d2`) with `EAX = node` on a non-null bucket, or `done_succ` (`0x5824f9`).
pub(super) fn emit_hash_clear_skip_null(non_null_succ: i32, done_succ: i32, depth: i32) -> Seq {
    let mut code = vec![Op::BLOCK, 0x40]; // outer fallback block (br 0 -> fallback)

    code.extend(within_length(reg(abi::ESI), i64c(0x14)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // T1 = EDI (idx), T2 = start = [esi+4], T3 = count = ([esi+8] - start) >>s 2
    code.extend(reg(abi::EDI));
    code.extend(local_set(T1));
    code.extend(load(
        binary(reg(abi::ESI), i32c(4), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(T2));
    code.extend(binary(
        binary(
            load(
                binary(reg(abi::ESI), i32c(8), Op::I32_ADD),
                Op::I32_LOAD,
                2,
            ),
            local_get(T2),
            Op::I32_SUB,
        ),
        i32c(2),
        Op::I32_SHR_S,
    ));
    code.extend(local_set(T3));

    // Guard: T3 >= 0 (signed), T1 < T3 (unsigned), within_length(T2, T3 << 2)
    code.extend(binary(local_get(T3), i32c(0), Op::I32_LT_S));
    code.extend([Op::BR_IF, 0]);
    code.extend(binary(local_get(T1), local_get(T3), Op::I32_GE_U));
    code.extend([Op::BR_IF, 0]);
    code.extend(within_length(
        local_get(T2),
        binary(extend(local_get(T3)), i64c(2), Op::I64_SHL),
    ));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // Scan loop: A = 0; while T1 < T3 { A = [T2 + T1*4]; if A != 0 break; T1 += 1; }
    code.extend(i32c(0));
    code.extend(local_set(A));
    code.extend([Op::BLOCK, 0x40]); // br 1 = break
    code.extend([Op::LOOP, 0x40]); // br 0 = continue
    code.extend(binary(local_get(T1), local_get(T3), Op::I32_GE_U));
    code.extend([Op::BR_IF, 1]);
    code.extend(load(
        binary(
            local_get(T2),
            binary(local_get(T1), i32c(2), Op::I32_SHL),
            Op::I32_ADD,
        ),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(A));
    code.extend(local_get(A));
    code.extend([Op::BR_IF, 1]);
    code.extend(binary(local_get(T1), i32c(1), Op::I32_ADD));
    code.extend(local_set(T1));
    code.extend([Op::BR, 0, Op::END, Op::END]);

    code.extend(set_reg(abi::EDI, local_get(T1)));
    code.extend(local_get(A));
    code.extend([Op::IF, 0x40]);
    code.extend(set_reg(abi::EAX, local_get(A)));
    code.extend(i32c(non_null_succ));
    code.extend(local_set(crate::translate::layout::NEXT));
    code.push(Op::ELSE);
    code.extend(i32c(done_succ));
    code.extend(local_set(crate::translate::layout::NEXT));
    code.push(Op::END);

    code.push(Op::BR);
    code.extend(crate::wasm::leb::uleb(depth as u32 + 1));
    code.push(Op::END);
    code
}

/// Whole-function inline Wasm replacement for `0x4e988f` (49 bytes, `cdecl`, `ret`).
/// Scans `[0x6f2648]..[0x6f264c]` (stride `0x44`) for `[elem] == [esp+4]`, returning index or `-1`.
pub(super) fn emit_stride68_scan_native() -> Seq {
    let mut code = vec![Op::BLOCK, 0x40]; // outer fallback block (br 0 -> fallback)

    code.extend(within_length(reg(abi::ESP), i64c(8)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(within_length(i32c(0x6f2648), i64c(8)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // T1 = start = [0x6f2648], T2 = end = [0x6f264c], T3 = target = [esp+4]
    code.extend(load(i32c(0x6f2648), Op::I32_LOAD, 2));
    code.extend(local_set(T1));
    code.extend(load(i32c(0x6f264c), Op::I32_LOAD, 2));
    code.extend(local_set(T2));
    code.extend(load(
        binary(reg(abi::ESP), i32c(4), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(T3));

    // Guard: T2 >= T1 (u), B = T2 - T1 >= 0 (s), B %u 0x44 == 0, within_length(T1, B)
    code.extend(binary(local_get(T2), local_get(T1), Op::I32_LT_U));
    code.extend([Op::BR_IF, 0]);
    code.extend(binary(local_get(T2), local_get(T1), Op::I32_SUB));
    code.extend(local_set(B));
    code.extend(binary(local_get(B), i32c(0), Op::I32_LT_S));
    code.extend([Op::BR_IF, 0]);
    code.extend(binary(local_get(B), i32c(0x44), Op::I32_REM_U));
    code.extend([Op::BR_IF, 0]);
    code.extend(within_length(local_get(T1), extend(local_get(B))));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // A = idx = 0, RES = -1
    code.extend(i32c(0));
    code.extend(local_set(A));
    code.extend(i32c(-1));
    code.extend(local_set(RES));

    code.extend([Op::BLOCK, 0x40]); // br 1 from LOOP, br 2 from IF
    code.extend([Op::LOOP, 0x40]); // br 0 from LOOP
    code.extend(binary(local_get(T1), local_get(T2), Op::I32_GE_U));
    code.extend([Op::BR_IF, 1]);
    code.extend(binary(
        load(local_get(T1), Op::I32_LOAD, 2),
        local_get(T3),
        Op::I32_EQ,
    ));
    code.extend([Op::IF, 0x40]);
    code.extend(local_get(A));
    code.extend(local_set(RES));
    code.extend([Op::BR, 2, Op::END]);
    code.extend(binary(local_get(T1), i32c(0x44), Op::I32_ADD));
    code.extend(local_set(T1));
    code.extend(binary(local_get(A), i32c(1), Op::I32_ADD));
    code.extend(local_set(A));
    code.extend([Op::BR, 0, Op::END, Op::END]);

    code.extend(set_reg(abi::EAX, local_get(RES)));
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

/// Whole-function inline Wasm replacement for `0x49da22` (80 bytes, `thiscall`, `ret 8`).
/// Binary search over stride-40 array `[ecx]..[ecx+4]` comparing `i32[elem+4] < [esp+4]`.
pub(super) fn emit_bin_search_40_native() -> Seq {
    let mut code = vec![Op::BLOCK, 0x40]; // outer fallback block (br 0 -> fallback)

    code.extend(within_length(reg(abi::ESP), i64c(12)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(within_length(reg(abi::ECX), i64c(8)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // T1 = base = [ecx], B = [ecx+4] - base
    code.extend(load(reg(abi::ECX), Op::I32_LOAD, 2));
    code.extend(local_set(T1));
    code.extend(binary(
        load(
            binary(reg(abi::ECX), i32c(4), Op::I32_ADD),
            Op::I32_LOAD,
            2,
        ),
        local_get(T1),
        Op::I32_SUB,
    ));
    code.extend(local_set(B));

    // Guard: B >= 0 (s); T2 = count = B /s 40; within_length(T1, T2 * 40)
    code.extend(binary(local_get(B), i32c(0), Op::I32_LT_S));
    code.extend([Op::BR_IF, 0]);
    code.extend(binary(local_get(B), i32c(40), Op::I32_DIV_S));
    code.extend(local_set(T2));
    code.extend(within_length(
        local_get(T1),
        binary(extend(local_get(T2)), i64c(40), Op::I64_MUL),
    ));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // T3 = pos = ([esp+8] - base) /s 40; guard T3 >= 0 (s)
    code.extend(binary(
        binary(
            load(
                binary(reg(abi::ESP), i32c(8), Op::I32_ADD),
                Op::I32_LOAD,
                2,
            ),
            local_get(T1),
            Op::I32_SUB,
        ),
        i32c(40),
        Op::I32_DIV_S,
    ));
    code.extend(local_set(T3));
    code.extend(binary(local_get(T3), i32c(0), Op::I32_LT_S));
    code.extend([Op::BR_IF, 0]);

    // A = key = [esp+4], RES = step = count >>u 1
    code.extend(load(
        binary(reg(abi::ESP), i32c(4), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(A));
    code.extend(binary(local_get(T2), i32c(1), Op::I32_SHR_U));
    code.extend(local_set(RES));

    // Binary search loop
    code.extend([Op::BLOCK, 0x40]); // br 1 = break
    code.extend([Op::LOOP, 0x40]); // br 0 = continue
    code.extend(local_get(RES));
    code.extend([Op::I32_EQZ, Op::BR_IF, 1]);
    code.extend(binary(local_get(T3), local_get(RES), Op::I32_ADD));
    code.extend(local_set(B)); // B = mid
    code.extend(binary(local_get(B), local_get(T2), Op::I32_LT_S));
    code.extend([Op::IF, 0x40]); // br 1 = LOOP
    let val_addr = binary(
        binary(local_get(T1), binary(local_get(B), i32c(40), Op::I32_MUL), Op::I32_ADD),
        i32c(4),
        Op::I32_ADD,
    );
    code.extend(binary(
        load(val_addr, Op::I32_LOAD, 2),
        local_get(A),
        Op::I32_LT_S,
    ));
    code.extend([Op::IF, 0x40]); // br 2 = LOOP
    code.extend(local_get(B));
    code.extend(local_set(T3));
    code.extend([Op::BR, 2, Op::END, Op::END]);
    code.extend(binary(local_get(RES), i32c(1), Op::I32_SHR_U));
    code.extend(local_set(RES));
    code.extend([Op::BR, 0, Op::END, Op::END]);

    // EAX = base + pos * 40, ACTUAL_RETURN = [ESP], ESP += 12, return
    code.extend(set_reg(
        abi::EAX,
        binary(
            local_get(T1),
            binary(local_get(T3), i32c(40), Op::I32_MUL),
            Op::I32_ADD,
        ),
    ));
    code.extend(set_reg(
        abi::ACTUAL_RETURN,
        load(reg(abi::ESP), Op::I32_LOAD, 2),
    ));
    code.extend(set_reg(
        abi::ESP,
        binary(reg(abi::ESP), i32c(12), Op::I32_ADD),
    ));
    code.extend([Op::RETURN, Op::END]);
    code
}

/// Whole-function inline Wasm replacement for `0x41ddb4` (69 bytes, `thiscall(ecx)`, `ret 0`).
/// Advances a hash-table iterator `this` (`{node_ptr, table_ptr}`) to the next non-null bucket
/// node (using `movsx key, word [node+4]` unsigned modulo `num_buckets`), returning `eax = ecx`.
pub(super) fn emit_hash_iter_next2_native() -> Seq {
    let mut code = vec![Op::BLOCK, 0x40]; // outer fallback block (br 0 -> fallback)

    // Guard 1: esp + 4 <= mem && ecx + 8 <= mem
    code.extend(within_length(reg(abi::ESP), i64c(4)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(within_length(reg(abi::ECX), i64c(8)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // T1 = node = [ecx]
    code.extend(load(reg(abi::ECX), Op::I32_LOAD, 2));
    code.extend(local_set(T1));

    // Guard 2: node + 6 <= mem (covers [node] u32 and [node+4] i16)
    code.extend(within_length(local_get(T1), i64c(6)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // T2 = next = [node]
    code.extend(load(local_get(T1), Op::I32_LOAD, 2));
    code.extend(local_set(T2));

    // If next == 0, scan subsequent hash buckets; otherwise just store [ecx] = next.
    code.extend(local_get(T2));
    code.extend([Op::I32_EQZ, Op::IF, 0x40]); // br 1 = outer fallback

    // A = table = [ecx + 4]
    code.extend(load(
        binary(reg(abi::ECX), i32c(4), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(A));
    code.extend(within_length(local_get(A), i64c(12)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 1]);

    // B = buckets_begin = [table + 4], RES = buckets_end = [table + 8]
    code.extend(load(
        binary(local_get(A), i32c(4), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(B));
    code.extend(load(
        binary(local_get(A), i32c(8), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(RES));

    // RES = num_buckets = (buckets_end - buckets_begin) >> 2 (arithmetic, matches `sar ebx, 2`)
    code.extend(binary(
        binary(local_get(RES), local_get(B), Op::I32_SUB),
        i32c(2),
        Op::I32_SHR_S,
    ));
    code.extend(local_set(RES));
    code.extend(binary(local_get(RES), i32c(0), Op::I32_GT_S));
    code.extend([Op::I32_EQZ, Op::BR_IF, 1]);
    code.extend(within_length(
        local_get(B),
        binary(extend(local_get(RES)), i64c(2), Op::I64_SHL),
    ));
    code.extend([Op::I32_EQZ, Op::BR_IF, 1]);

    // All guards passed: store [ecx] = 0, compute starting bucket_idx = (key as u32) % num_buckets
    code.extend(store(reg(abi::ECX), i32c(0)));
    code.extend(binary(
        load(
            binary(local_get(T1), i32c(4), Op::I32_ADD),
            Op::I32_LOAD16_S,
            1,
        ),
        local_get(RES),
        Op::I32_REM_U,
    ));
    code.extend(local_set(T3));

    // Bucket scan loop: while ++bucket_idx < num_buckets (unsigned)
    code.extend([Op::BLOCK, 0x40]); // br 1 = break
    code.extend([Op::LOOP, 0x40]); // br 0 = continue
    code.extend(binary(local_get(T3), i32c(1), Op::I32_ADD));
    code.extend(local_set(T3));
    code.extend(binary(local_get(T3), local_get(RES), Op::I32_GE_U));
    code.extend([Op::BR_IF, 1]);
    code.extend(load(
        binary(
            local_get(B),
            binary(local_get(T3), i32c(2), Op::I32_SHL),
            Op::I32_ADD,
        ),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(T2));
    code.extend(store(reg(abi::ECX), local_get(T2)));
    code.extend(local_get(T2));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend([Op::BR, 1, Op::END, Op::END]);

    code.push(Op::ELSE);
    // Fast path: next != 0 -> [ecx] = next
    code.extend(store(reg(abi::ECX), local_get(T2)));
    code.push(Op::END);

    // Return EAX = ECX, ACTUAL_RETURN = [ESP], ESP += 4
    code.extend(set_reg(abi::EAX, reg(abi::ECX)));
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

/// Whole-function inline Wasm replacement for `0x6369f9` (MSVC CRT `floor(double)`, 207 B, `cdecl`).
/// Replaces 2× `_ctrlfp` (`fstcw`/`fldcw`) + `frndint` with single-instruction `f64.floor` (ARM64 `frintm`)
/// when `ds:0x6da920 == 0x173f`, PE is masked (`(FP_CONTROL & 0x20) != 0`), and `x` is finite.
pub(super) fn emit_crt_floor_native() -> Seq {
    let mut code = vec![Op::BLOCK, 0x40]; // outer fallback block (br 0 -> fallback)

    // Guard 1: esp + 12 <= mem && 0x6da920 + 4 <= mem
    code.extend(within_length(reg(abi::ESP), i64c(12)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(within_length(i32c(0x6da920), i64c(4)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // Guard 2: ds:0x6da920 == 0x173f (round-down CW) && (FP_CONTROL & 0x20) != 0 (PE masked)
    code.extend(binary(
        load(i32c(0x6da920), Op::I32_LOAD, 2),
        i32c(0x173f),
        Op::I32_NE,
    ));
    code.extend([Op::BR_IF, 0]);
    code.extend(binary(reg(abi::FP_CONTROL), i32c(0x20), Op::I32_AND));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // Guard 3: finite x -> (hi_word & 0x7ff0_0000) != 0x7ff0_0000
    code.extend(binary(
        binary(
            load(
                binary(reg(abi::ESP), i32c(8), Op::I32_ADD),
                Op::I32_LOAD,
                2,
            ),
            i32c(0x7ff0_0000),
            Op::I32_AND,
        ),
        i32c(0x7ff0_0000),
        Op::I32_EQ,
    ));
    code.extend([Op::BR_IF, 0]);

    // T2 = new_top = (FP_TOP - 1) & 7; T1 = slot_addr = TEB_BASE + FP_OFFSET + (new_top << 3)
    code.extend(binary(
        binary(reg(abi::FP_TOP), i32c(1), Op::I32_SUB),
        i32c(7),
        Op::I32_AND,
    ));
    code.extend(local_set(T2));
    code.extend(binary(
        binary(reg(abi::TEB_BASE), i32c(abi::FP_OFFSET), Op::I32_ADD),
        binary(local_get(T2), i32c(3), Op::I32_SHL),
        Op::I32_ADD,
    ));
    code.extend(local_set(T1));

    // Guard 4: slot_addr + 8 <= mem
    code.extend(within_length(local_get(T1), i64c(8)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // FTMP = f64.floor(f64.load(esp + 4))
    code.extend(load(
        binary(reg(abi::ESP), i32c(4), Op::I32_ADD),
        Op::F64_LOAD,
        3,
    ));
    code.push(Op::F64_FLOOR);
    code.extend(local_set(FTMP));

    // Push onto x87 stack
    code.extend(set_reg(abi::FP_TOP, local_get(T2)));
    code.extend(local_get(T1));
    code.extend(local_get(FTMP));
    code.extend([Op::F64_STORE, 3, 0]);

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

/// Whole-function inline Wasm replacement for `0x47c29a` (69 bytes, `thiscall`, `ret 4`).
/// Inlines `0x434ffd` rotation + checks `z == 1 && [ecx+0x60] != 0 && grid[x][y] < 0x10`.
pub(super) fn emit_iso_tile_flag_check_native() -> Seq {
    let mut code = vec![Op::BLOCK, 0x40]; // outer fallback block (br 0 -> fallback)

    code.extend(within_length(reg(abi::ESP), i64c(8)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(within_length(reg(abi::ECX), i64c(0x88)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // Check z == 1 && [ecx+0x60] != 0
    code.extend(binary(
        load(
            binary(reg(abi::ESP), i32c(6), Op::I32_ADD),
            Op::I32_LOAD8_U,
            0,
        ),
        i32c(1),
        Op::I32_EQ,
    ));
    code.extend([Op::IF, 0x40]); // depth +1 (outer fallback = br 1)
    code.extend(load(
        binary(reg(abi::ECX), i32c(0x60), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(T2));
    code.extend(local_get(T2));
    code.extend([Op::IF, 0x40]); // depth +2 (outer fallback = br 2)

    // Guard [T2 + 0x10]
    code.extend(within_length(local_get(T2), i64c(0x14)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 2]);

    // RES = rot = (0 - [ecx + 0x84]) & 3
    code.extend(binary(
        binary(
            i32c(0),
            load(
                binary(reg(abi::ECX), i32c(0x84), Op::I32_ADD),
                Op::I32_LOAD,
                2,
            ),
            Op::I32_SUB,
        ),
        i32c(3),
        Op::I32_AND,
    ));
    code.extend(local_set(RES));

    // A = i8([esp+4]), B = i8([esp+5])
    code.extend(load(
        binary(reg(abi::ESP), i32c(4), Op::I32_ADD),
        Op::I32_LOAD8_S,
        0,
    ));
    code.extend(local_set(A));
    code.extend(load(
        binary(reg(abi::ESP), i32c(5), Op::I32_ADD),
        Op::I32_LOAD8_S,
        0,
    ));
    code.extend(local_set(B));

    // Inline 0x434ffd rotation if rot != 0
    code.extend(local_get(RES));
    code.extend([Op::IF, 0x40]); // depth +3 (outer fallback = br 3)
    let idx = binary(
        binary(
            binary(
                binary(
                    binary(local_get(RES), i32c(1), Op::I32_SUB),
                    i32c(6),
                    Op::I32_SHL,
                ),
                local_get(A),
                Op::I32_ADD,
            ),
            i32c(6),
            Op::I32_SHL,
        ),
        local_get(B),
        Op::I32_ADD,
    );
    code.extend(binary(
        binary(idx, i32c(1), Op::I32_SHL),
        i32c(0x6de81c),
        Op::I32_ADD,
    ));
    code.extend(local_set(T3));
    code.extend(within_length(local_get(T3), i64c(2)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 3]);
    code.extend(load(local_get(T3), Op::I32_LOAD8_S, 0));
    code.extend(local_set(A));
    code.extend(load(
        binary(local_get(T3), i32c(1), Op::I32_ADD),
        Op::I32_LOAD8_S,
        0,
    ));
    code.extend(local_set(B));
    code.push(Op::END);

    // T3 = [[T2 + 0x10] + A*4] + B
    code.extend(binary(
        load(
            binary(local_get(T2), i32c(0x10), Op::I32_ADD),
            Op::I32_LOAD,
            2,
        ),
        binary(local_get(A), i32c(2), Op::I32_SHL),
        Op::I32_ADD,
    ));
    code.extend(local_set(T3));
    code.extend(within_length(local_get(T3), i64c(4)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 2]);
    code.extend(binary(
        load(local_get(T3), Op::I32_LOAD, 2),
        local_get(B),
        Op::I32_ADD,
    ));
    code.extend(local_set(T3));
    code.extend(within_length(local_get(T3), i64c(1)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 2]);

    // al = (u8([T3]) < 0x10) ? 1 : 0
    code.extend(binary(
        load(local_get(T3), Op::I32_LOAD8_U, 0),
        i32c(0x10),
        Op::I32_LT_U,
    ));
    code.extend(local_set(T1));
    code.push(Op::ELSE);
    code.extend(i32c(0));
    code.extend(local_set(T1));
    code.push(Op::END);
    code.push(Op::ELSE);
    code.extend(i32c(0));
    code.extend(local_set(T1));
    code.push(Op::END);

    // EAX = (EAX & !0xff) | T1, ACTUAL_RETURN = [ESP], ESP += 8, return
    code.extend(set_reg(
        abi::EAX,
        binary(
            binary(reg(abi::EAX), i32c(!0xff), Op::I32_AND),
            local_get(T1),
            Op::I32_OR,
        ),
    ));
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

/// Whole-function inline Wasm replacement for `0x49ceba` (198 bytes, `thiscall`, `ret 8`).
/// Inlines all 4 `0x48d490` (`RotTileByte`) calls for `(x,y)`, `(x-1,y)`, `(x-1,y-1)`, `(x,y-1)`,
/// computes `clamp(((sum / 4) + 128) * [ecx+0x7c] / 256, 0, [ecx+0x7c] - 1)`, and returns in `EAX`.
pub(super) fn emit_iso_tile_light_avg_native() -> Seq {
    const L_ROT: u32 = 15;
    const L_ROWS: u32 = 16;
    const L_X: u32 = 17;
    const L_Y: u32 = 18;
    const L_SUM: u32 = 19;
    const L_LIM: u32 = 20;

    let mut code = vec![Op::BLOCK, 0x40]; // outer fallback block (br 0 -> fallback)

    code.extend(within_length(reg(abi::ESP), i64c(12)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(within_length(reg(abi::ECX), i64c(0x80)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(within_length(i32c(0x6e54d8), i64c(4)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // T1 = world = [0x6e54d8]
    code.extend(load(i32c(0x6e54d8), Op::I32_LOAD, 2));
    code.extend(local_set(T1));
    code.extend(within_length(local_get(T1), i64c(0x88)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // L_ROT = (0 - [world + 0x84]) & 3
    code.extend(binary(
        binary(
            i32c(0),
            load(
                binary(local_get(T1), i32c(0x84), Op::I32_ADD),
                Op::I32_LOAD,
                2,
            ),
            Op::I32_SUB,
        ),
        i32c(3),
        Op::I32_AND,
    ));
    code.extend(local_set(L_ROT));

    // T2 = [world + 0x1c]; L_ROWS = [T2 + 0x0c]
    code.extend(load(
        binary(local_get(T1), i32c(0x1c), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(T2));
    code.extend(within_length(local_get(T2), i64c(0x10)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(load(
        binary(local_get(T2), i32c(0x0c), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(L_ROWS));

    // L_X = u8([esp+4]), L_Y = u8([esp+8]), L_SUM = 0
    code.extend(load(
        binary(reg(abi::ESP), i32c(4), Op::I32_ADD),
        Op::I32_LOAD8_U,
        0,
    ));
    code.extend(local_set(L_X));
    code.extend(load(
        binary(reg(abi::ESP), i32c(8), Op::I32_ADD),
        Op::I32_LOAD8_U,
        0,
    ));
    code.extend(local_set(L_Y));
    code.extend(i32c(0));
    code.extend(local_set(L_SUM));

    // Emit 4 corner lookups: (x, y), (x-1, y), (x-1, y-1), (x, y-1)
    for (dx, dy) in [(0i32, 0i32), (-1, 0), (-1, -1), (0, -1)] {
        // Sign-extend 8-bit wrapping (x + dx) and (y + dy)
        let cx = if dx == 0 {
            local_get(L_X)
        } else {
            binary(local_get(L_X), i32c(dx), Op::I32_ADD)
        };
        code.extend(binary(
            binary(cx, i32c(24), Op::I32_SHL),
            i32c(24),
            Op::I32_SHR_S,
        ));
        code.extend(local_set(A));

        let cy = if dy == 0 {
            local_get(L_Y)
        } else {
            binary(local_get(L_Y), i32c(dy), Op::I32_ADD)
        };
        code.extend(binary(
            binary(cy, i32c(24), Op::I32_SHL),
            i32c(24),
            Op::I32_SHR_S,
        ));
        code.extend(local_set(B));

        code.extend(local_get(L_ROT));
        code.extend([Op::IF, 0x40]); // outer fallback = br 1
        let idx = binary(
            binary(
                binary(
                    binary(
                        binary(local_get(L_ROT), i32c(1), Op::I32_SUB),
                        i32c(6),
                        Op::I32_SHL,
                    ),
                    local_get(A),
                    Op::I32_ADD,
                ),
                i32c(6),
                Op::I32_SHL,
            ),
            local_get(B),
            Op::I32_ADD,
        );
        code.extend(binary(
            binary(idx, i32c(1), Op::I32_SHL),
            i32c(0x6de81c),
            Op::I32_ADD,
        ));
        code.extend(local_set(T3));
        code.extend(within_length(local_get(T3), i64c(2)));
        code.extend([Op::I32_EQZ, Op::BR_IF, 1]);
        code.extend(load(local_get(T3), Op::I32_LOAD8_S, 0));
        code.extend(local_set(A));
        code.extend(load(
            binary(local_get(T3), i32c(1), Op::I32_ADD),
            Op::I32_LOAD8_S,
            0,
        ));
        code.extend(local_set(B));
        code.push(Op::END);

        // T3 = [L_ROWS + A*4] + B
        code.extend(binary(
            local_get(L_ROWS),
            binary(local_get(A), i32c(2), Op::I32_SHL),
            Op::I32_ADD,
        ));
        code.extend(local_set(T3));
        code.extend(within_length(local_get(T3), i64c(4)));
        code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
        code.extend(binary(
            load(local_get(T3), Op::I32_LOAD, 2),
            local_get(B),
            Op::I32_ADD,
        ));
        code.extend(local_set(T3));
        code.extend(within_length(local_get(T3), i64c(1)));
        code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

        code.extend(binary(
            local_get(L_SUM),
            load(local_get(T3), Op::I32_LOAD8_S, 0),
            Op::I32_ADD,
        ));
        code.extend(local_set(L_SUM));
    }

    // L_LIM = [ecx + 0x7c]
    code.extend(load(
        binary(reg(abi::ECX), i32c(0x7c), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(L_LIM));

    // RES = (((L_SUM / 4) + 128) * L_LIM) / 256
    code.extend(binary(
        binary(
            binary(
                binary(local_get(L_SUM), i32c(4), Op::I32_DIV_S),
                i32c(128),
                Op::I32_ADD,
            ),
            local_get(L_LIM),
            Op::I32_MUL,
        ),
        i32c(256),
        Op::I32_DIV_S,
    ));
    code.extend(local_set(RES));

    // Clamp: if RES < 0 { RES = 0; } if RES >= L_LIM { RES = L_LIM - 1; }
    code.extend(binary(local_get(RES), i32c(0), Op::I32_LT_S));
    code.extend([Op::IF, 0x40]);
    code.extend(i32c(0));
    code.extend(local_set(RES));
    code.push(Op::END);

    code.extend(binary(local_get(RES), local_get(L_LIM), Op::I32_GE_S));
    code.extend([Op::IF, 0x40]);
    code.extend(binary(local_get(L_LIM), i32c(1), Op::I32_SUB));
    code.extend(local_set(RES));
    code.push(Op::END);

    // Return EAX = RES, ACTUAL_RETURN = [ESP], ESP += 12
    code.extend(set_reg(abi::EAX, local_get(RES)));
    code.extend(set_reg(
        abi::ACTUAL_RETURN,
        load(reg(abi::ESP), Op::I32_LOAD, 2),
    ));
    code.extend(set_reg(
        abi::ESP,
        binary(reg(abi::ESP), i32c(12), Op::I32_ADD),
    ));
    code.extend([Op::RETURN, Op::END]);
    code
}

/// Mid-function inline Wasm block-jump kernel `0x4ad80f -> 0x4ad851` inside `0x4ad6cc`.
/// Eliminates the #1 hottest loop (`3.43%`) that called `0x494e66` + `0x46185f` per `edi--`.
pub(super) fn emit_iso_bounds_search(successor: i32, depth: i32) -> Seq {
    const L_BX: u32 = 15;
    const L_BY: u32 = 16;
    const L_DX: u32 = 17;
    const L_DY: u32 = 18;
    const L_MINX: u32 = 19;
    const L_MAXX: u32 = 20;
    const L_MINY: u32 = 21;
    const L_MAXY: u32 = 22;
    const L_EDI: u32 = 23;
    const L_STEPS: u32 = 24;

    let mut code = vec![Op::BLOCK, 0x40]; // outer fallback block (br 0 -> fallback)

    // Guard ebp >= 0x20, within(ebp-0x20, 0x20), within(0x6e54d8, 4)
    code.extend(binary(reg(abi::EBP), i32c(0x20), Op::I32_LT_U));
    code.extend([Op::BR_IF, 0]);
    code.extend(within_length(
        binary(reg(abi::EBP), i32c(0x20), Op::I32_SUB),
        i64c(0x20),
    ));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(within_length(i32c(0x6e54d8), i64c(4)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // T1 = world = [0x6e54d8], guard within(world, 0x80)
    code.extend(load(i32c(0x6e54d8), Op::I32_LOAD, 2));
    code.extend(local_set(T1));
    code.extend(within_length(local_get(T1), i64c(0x80)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // Load bounds [world+0x70..0x7c]
    code.extend(load(binary(local_get(T1), i32c(0x70), Op::I32_ADD), Op::I32_LOAD, 2));
    code.extend(local_set(L_MINX));
    code.extend(load(binary(local_get(T1), i32c(0x74), Op::I32_ADD), Op::I32_LOAD, 2));
    code.extend(local_set(L_MAXX));
    code.extend(load(binary(local_get(T1), i32c(0x78), Op::I32_ADD), Op::I32_LOAD, 2));
    code.extend(local_set(L_MINY));
    code.extend(load(binary(local_get(T1), i32c(0x7c), Op::I32_ADD), Op::I32_LOAD, 2));
    code.extend(local_set(L_MAXY));

    // Load dir = [ebp-0x20] and base = [ebp-0x18]
    code.extend(load(binary(reg(abi::EBP), i32c(0x20), Op::I32_SUB), Op::I32_LOAD8_S, 0));
    code.extend(local_set(L_DX));
    code.extend(load(binary(reg(abi::EBP), i32c(0x1f), Op::I32_SUB), Op::I32_LOAD8_S, 0));
    code.extend(local_set(L_DY));
    code.extend(load(binary(reg(abi::EBP), i32c(0x18), Op::I32_SUB), Op::I32_LOAD8_S, 0));
    code.extend(local_set(L_BX));
    code.extend(load(binary(reg(abi::EBP), i32c(0x17), Op::I32_SUB), Op::I32_LOAD8_S, 0));
    code.extend(local_set(L_BY));

    code.extend(reg(abi::EDI));
    code.extend(local_set(L_EDI));
    code.extend(i32c(512));
    code.extend(local_set(L_STEPS));

    // Loop: compute sx=(dx*edi) as i8, sy=(dy*edi) as i8, rx=(bx+sx) as i8, ry=(by+sy) as i8
    code.extend([Op::BLOCK, 0x40]); // br 1 = found (depth +1 -> outer fallback is br 2)
    code.extend([Op::LOOP, 0x40]); // br 0 = continue (depth +2 -> outer fallback is br 2)

    // A = sx = (i8)(L_DX * L_EDI)
    code.extend(binary(
        binary(
            binary(local_get(L_DX), local_get(L_EDI), Op::I32_MUL),
            i32c(24),
            Op::I32_SHL,
        ),
        i32c(24),
        Op::I32_SHR_S,
    ));
    code.extend(local_set(A));

    // B = sy = (i8)(L_DY * L_EDI)
    code.extend(binary(
        binary(
            binary(local_get(L_DY), local_get(L_EDI), Op::I32_MUL),
            i32c(24),
            Op::I32_SHL,
        ),
        i32c(24),
        Op::I32_SHR_S,
    ));
    code.extend(local_set(B));

    // T2 = rx = (i8)(L_BX + A), T3 = ry = (i8)(L_BY + B)
    code.extend(binary(
        binary(
            binary(local_get(L_BX), local_get(A), Op::I32_ADD),
            i32c(24),
            Op::I32_SHL,
        ),
        i32c(24),
        Op::I32_SHR_S,
    ));
    code.extend(local_set(T2));
    code.extend(binary(
        binary(
            binary(local_get(L_BY), local_get(B), Op::I32_ADD),
            i32c(24),
            Op::I32_SHL,
        ),
        i32c(24),
        Op::I32_SHR_S,
    ));
    code.extend(local_set(T3));

    // If rx >= min_x && rx <= max_x && ry >= min_y && ry <= max_y -> break (br 1)
    code.extend(binary(local_get(T2), local_get(L_MINX), Op::I32_GE_S));
    code.extend(binary(local_get(T2), local_get(L_MAXX), Op::I32_LE_S));
    code.push(Op::I32_AND);
    code.extend(binary(local_get(T3), local_get(L_MINY), Op::I32_GE_S));
    code.push(Op::I32_AND);
    code.extend(binary(local_get(T3), local_get(L_MAXY), Op::I32_LE_S));
    code.push(Op::I32_AND);
    code.extend([Op::BR_IF, 1]);

    // Step guard (avoid infinite loop on corrupt bounds)
    code.extend(binary(local_get(L_STEPS), i32c(1), Op::I32_SUB));
    code.extend(local_set(L_STEPS));
    code.extend(local_get(L_STEPS));
    code.extend([Op::I32_EQZ, Op::BR_IF, 2]); // fallback to original Wasm

    code.extend(binary(local_get(L_EDI), i32c(1), Op::I32_SUB));
    code.extend(local_set(L_EDI));
    code.extend([Op::BR, 0, Op::END, Op::END]);

    // Write exact final outputs matching 0x494e66 ([ebp-0x10]) and 0x46185f ([ebp-0x14])
    code.extend(binary(reg(abi::EBP), i32c(0x10), Op::I32_SUB));
    code.extend(local_get(A));
    code.extend([Op::I32_STORE8, 0, 0]);
    code.extend(binary(reg(abi::EBP), i32c(0x0f), Op::I32_SUB));
    code.extend(local_get(B));
    code.extend([Op::I32_STORE8, 0, 0]);
    code.extend(binary(reg(abi::EBP), i32c(0x0e), Op::I32_SUB));
    code.extend(load(binary(reg(abi::EBP), i32c(0x1e), Op::I32_SUB), Op::I32_LOAD8_U, 0));
    code.extend([Op::I32_STORE8, 0, 0]);

    code.extend(binary(reg(abi::EBP), i32c(0x14), Op::I32_SUB));
    code.extend(local_get(T2));
    code.extend([Op::I32_STORE8, 0, 0]);
    code.extend(binary(reg(abi::EBP), i32c(0x13), Op::I32_SUB));
    code.extend(local_get(T3));
    code.extend([Op::I32_STORE8, 0, 0]);
    code.extend(binary(reg(abi::EBP), i32c(0x12), Op::I32_SUB));
    code.extend(load(binary(reg(abi::EBP), i32c(0x16), Op::I32_SUB), Op::I32_LOAD8_U, 0));
    code.extend([Op::I32_STORE8, 0, 0]);

    code.extend(set_reg(abi::EDI, local_get(L_EDI)));
    code.extend(i32c(successor));
    code.extend(local_set(crate::translate::layout::NEXT));
    code.push(Op::BR);
    code.extend(crate::wasm::leb::uleb(depth as u32 + 1));
    code.push(Op::END);
    code
}

/// Whole-function inline Wasm replacement for `0x575b11` (56 bytes, `thiscall`, `ret 8`).
/// Hash-table bucket lookup: `key = *arg2`, `bucket = key % (([ecx+8]-[ecx+4])>>2)`,
/// walks `[edx]`, writes `{node, ecx}` to `out = arg1`, returns `EAX = out`.
pub(super) fn emit_hash_find32_native() -> Seq {
    let mut code = vec![Op::BLOCK, 0x40]; // outer fallback (br 0)

    code.extend(within_length(reg(abi::ESP), i64c(12)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(within_length(reg(abi::ECX), i64c(12)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // T1 = out_iter = [esp+4], T2 = key_ptr = [esp+8]
    code.extend(load(binary(reg(abi::ESP), i32c(4), Op::I32_ADD), Op::I32_LOAD, 2));
    code.extend(local_set(T1));
    code.extend(load(binary(reg(abi::ESP), i32c(8), Op::I32_ADD), Op::I32_LOAD, 2));
    code.extend(local_set(T2));
    code.extend(within_length(local_get(T1), i64c(8)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(within_length(local_get(T2), i64c(4)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // A = key = [key_ptr]
    code.extend(load(local_get(T2), Op::I32_LOAD, 2));
    code.extend(local_set(A));

    // B = begin = [ecx+4], RES = num_buckets = ([ecx+8] - begin) >> 2
    code.extend(load(binary(reg(abi::ECX), i32c(4), Op::I32_ADD), Op::I32_LOAD, 2));
    code.extend(local_set(B));
    code.extend(binary(
        binary(
            load(binary(reg(abi::ECX), i32c(8), Op::I32_ADD), Op::I32_LOAD, 2),
            local_get(B),
            Op::I32_SUB,
        ),
        i32c(2),
        Op::I32_SHR_S,
    ));
    code.extend(local_set(RES));
    code.extend(local_get(RES));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]); // avoid div-by-zero

    // T3 = bucket_addr = B + ((A as u32 % RES as u32) << 2)
    code.extend(binary(
        local_get(B),
        binary(
            binary(local_get(A), local_get(RES), Op::I32_REM_U),
            i32c(2),
            Op::I32_SHL,
        ),
        Op::I32_ADD,
    ));
    code.extend(local_set(T3));
    code.extend(within_length(local_get(T3), i64c(4)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // T2 = node = [T3]; walk linked list with step guard (4096)
    code.extend(load(local_get(T3), Op::I32_LOAD, 2));
    code.extend(local_set(T2));
    code.extend(i32c(4096));
    code.extend(local_set(T3));

    code.extend([Op::BLOCK, 0x40]); // br 1 = done (outer fallback = br 2)
    code.extend([Op::LOOP, 0x40]); // br 0 = continue
    code.extend(local_get(T2));
    code.extend([Op::I32_EQZ, Op::BR_IF, 1]);
    code.extend(within_length(local_get(T2), i64c(8)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 2]);
    code.extend(binary(
        load(binary(local_get(T2), i32c(4), Op::I32_ADD), Op::I32_LOAD, 2),
        local_get(A),
        Op::I32_EQ,
    ));
    code.extend([Op::BR_IF, 1]);
    code.extend(binary(local_get(T3), i32c(1), Op::I32_SUB));
    code.extend(local_set(T3));
    code.extend(local_get(T3));
    code.extend([Op::I32_EQZ, Op::BR_IF, 2]);
    code.extend(load(local_get(T2), Op::I32_LOAD, 2));
    code.extend(local_set(T2));
    code.extend([Op::BR, 0, Op::END, Op::END]);

    // Store [out_iter] = node, [out_iter+4] = ecx
    code.extend(store(local_get(T1), local_get(T2)));
    code.extend(store(
        binary(local_get(T1), i32c(4), Op::I32_ADD),
        reg(abi::ECX),
    ));

    code.extend(set_reg(abi::EAX, local_get(T1)));
    code.extend(set_reg(
        abi::ACTUAL_RETURN,
        load(reg(abi::ESP), Op::I32_LOAD, 2),
    ));
    code.extend(set_reg(
        abi::ESP,
        binary(reg(abi::ESP), i32c(12), Op::I32_ADD),
    ));
    code.extend([Op::RETURN, Op::END]);
    code
}

/// Whole-function inline Wasm replacement for `0x41f12e` (44 bytes, `thiscall`, `ret 4`).
/// Linearly scans `arr = [ecx+0x10]` of length `count = [ecx+4]` for `elem` with `[elem+0x18] == arg`.
pub(super) fn emit_ptr_array_find18_native() -> Seq {
    let mut code = vec![Op::BLOCK, 0x40]; // outer fallback (br 0)

    code.extend(within_length(reg(abi::ESP), i64c(8)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(within_length(reg(abi::ECX), i64c(0x14)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // T1 = arr = [ecx+0x10], T2 = count = [ecx+4], A = target = [esp+4], RES = 0
    code.extend(load(binary(reg(abi::ECX), i32c(0x10), Op::I32_ADD), Op::I32_LOAD, 2));
    code.extend(local_set(T1));
    code.extend(load(binary(reg(abi::ECX), i32c(4), Op::I32_ADD), Op::I32_LOAD, 2));
    code.extend(local_set(T2));
    code.extend(load(binary(reg(abi::ESP), i32c(4), Op::I32_ADD), Op::I32_LOAD, 2));
    code.extend(local_set(A));
    code.extend(i32c(0));
    code.extend(local_set(RES));

    // If arr != 0 && count > 0
    code.extend(binary(local_get(T1), i32c(0), Op::I32_NE));
    code.extend(binary(local_get(T2), i32c(0), Op::I32_GT_S));
    code.push(Op::I32_AND);
    code.extend([Op::IF, 0x40]); // depth +1 (outer fallback = br 1)

    // Guard within(arr, count * 4)
    let bytes = binary(extend(local_get(T2)), i64c(4), Op::I64_MUL);
    code.extend(within_length(local_get(T1), bytes));
    code.extend([Op::I32_EQZ, Op::BR_IF, 1]);

    // T3 = end = arr + count * 4
    code.extend(binary(
        local_get(T1),
        binary(local_get(T2), i32c(2), Op::I32_SHL),
        Op::I32_ADD,
    ));
    code.extend(local_set(T3));

    code.extend([Op::BLOCK, 0x40]); // br 1 = break (outer fallback = br 3)
    code.extend([Op::LOOP, 0x40]); // br 0 = continue
    code.extend(load(local_get(T1), Op::I32_LOAD, 2));
    code.extend(local_set(B));
    code.extend(within_length(local_get(B), i64c(0x1c)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 3]);
    code.extend(binary(
        load(binary(local_get(B), i32c(0x18), Op::I32_ADD), Op::I32_LOAD, 2),
        local_get(A),
        Op::I32_EQ,
    ));
    code.extend([Op::IF, 0x40]);
    code.extend(local_get(B));
    code.extend(local_set(RES));
    code.extend([Op::BR, 2, Op::END]);
    code.extend(binary(local_get(T1), i32c(4), Op::I32_ADD));
    code.extend(local_set(T1));
    code.extend(binary(local_get(T1), local_get(T3), Op::I32_LT_U));
    code.extend([Op::BR_IF, 0, Op::END, Op::END]);

    code.push(Op::END); // end if

    code.extend(set_reg(abi::EAX, local_get(RES)));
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

/// Whole-function inline Wasm replacement for `0x410285` (38 bytes, `thiscall`, `ret 4`).
/// Linearly scans `u32` vector `[ecx+0x12c]..[ecx+0x130]` for `arg`, returns `al = 1` or `0`.
pub(super) fn emit_vec_contains_u32_native() -> Seq {
    let mut code = vec![Op::BLOCK, 0x40]; // outer fallback (br 0)

    code.extend(within_length(reg(abi::ESP), i64c(8)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(within_length(reg(abi::ECX), i64c(0x134)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // T1 = cur = [ecx+0x12c], T2 = end = [ecx+0x130], A = target = [esp+4], RES = 0
    code.extend(load(binary(reg(abi::ECX), i32c(0x12c), Op::I32_ADD), Op::I32_LOAD, 2));
    code.extend(local_set(T1));
    code.extend(load(binary(reg(abi::ECX), i32c(0x130), Op::I32_ADD), Op::I32_LOAD, 2));
    code.extend(local_set(T2));
    code.extend(load(binary(reg(abi::ESP), i32c(4), Op::I32_ADD), Op::I32_LOAD, 2));
    code.extend(local_set(A));
    code.extend(i32c(0));
    code.extend(local_set(RES));

    code.extend(binary(local_get(T1), local_get(T2), Op::I32_NE));
    code.extend([Op::IF, 0x40]); // depth +1 (outer fallback = br 1)
    code.extend(binary(local_get(T1), local_get(T2), Op::I32_GT_U));
    code.extend([Op::BR_IF, 1]);
    code.extend(binary(
        binary(local_get(T2), local_get(T1), Op::I32_SUB),
        i32c(3),
        Op::I32_AND,
    ));
    code.extend([Op::BR_IF, 1]);
    code.extend(within_length(
        local_get(T1),
        extend(binary(local_get(T2), local_get(T1), Op::I32_SUB)),
    ));
    code.extend([Op::I32_EQZ, Op::BR_IF, 1]);

    code.extend([Op::BLOCK, 0x40]); // br 1 = break
    code.extend([Op::LOOP, 0x40]); // br 0 = continue
    code.extend(binary(
        load(local_get(T1), Op::I32_LOAD, 2),
        local_get(A),
        Op::I32_EQ,
    ));
    code.extend([Op::IF, 0x40]);
    code.extend(i32c(1));
    code.extend(local_set(RES));
    code.extend([Op::BR, 2, Op::END]);
    code.extend(binary(local_get(T1), i32c(4), Op::I32_ADD));
    code.extend(local_set(T1));
    code.extend(binary(local_get(T1), local_get(T2), Op::I32_LT_U));
    code.extend([Op::BR_IF, 0, Op::END, Op::END]);
    code.push(Op::END);

    code.extend(set_reg(
        abi::EAX,
        binary(
            binary(reg(abi::EAX), i32c(!0xff), Op::I32_AND),
            local_get(RES),
            Op::I32_OR,
        ),
    ));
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

/// Whole-function inline Wasm replacement for `0x4ba71b` (180 bytes, `thiscall`, `ret 4`).
/// SPR2 sprite stream row-skipper (eliminates `0x4ba75f` 1.12% with zero host crossings).
/// Keeps `ptr`/`rem`/`eof` in Wasm locals until commit so any guard fallback is 100% atomic.
pub(super) fn emit_spr2_row_skip_native() -> Seq {
    const L_SKIP: u32 = 15;
    const L_PTR: u32 = 16;
    const L_CMD: u32 = 17;
    const L_ARG: u32 = 18;
    const L_STEPS: u32 = 19;
    const L_REM: u32 = 20;
    const L_EOF: u32 = 21;

    let mut code = vec![Op::BLOCK, 0x40]; // outer fallback (br 0)

    code.extend(within_length(reg(abi::ESP), i64c(8)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(within_length(reg(abi::ECX), i64c(0x18)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // Load inputs into locals (zero guest memory writes until commit)
    code.extend(load(binary(reg(abi::ESP), i32c(4), Op::I32_ADD), Op::I32_LOAD, 2));
    code.extend(local_set(L_SKIP));
    code.extend(load(binary(reg(abi::ECX), i32c(8), Op::I32_ADD), Op::I32_LOAD, 2));
    code.extend(local_set(L_PTR));
    code.extend(load(binary(reg(abi::ECX), i32c(0x0c), Op::I32_ADD), Op::I32_LOAD, 2));
    code.extend(local_set(L_REM));
    code.extend(load(binary(reg(abi::ECX), i32c(0x14), Op::I32_ADD), Op::I32_LOAD8_U, 0));
    code.extend(local_set(L_EOF));

    // Done block: br 0 -> commit & return, br 1 -> outer fallback (unmodified guest state)
    code.extend([Op::BLOCK, 0x40]); // depth +1

    // If skip == 0 || eof == 1 -> done
    code.extend(local_get(L_SKIP));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(binary(local_get(L_EOF), i32c(1), Op::I32_EQ));
    code.extend([Op::BR_IF, 0]);

    // If rem >= skip (signed)
    code.extend(binary(local_get(L_REM), local_get(L_SKIP), Op::I32_GE_S));
    code.extend([Op::IF, 0x40]); // depth +2 (done = br 1)
    code.extend(binary(local_get(L_REM), local_get(L_SKIP), Op::I32_SUB));
    code.extend(local_set(L_REM));
    code.extend(local_get(L_REM));
    code.extend([Op::I32_EQZ, Op::IF, 0x40]);
    code.extend(binary(local_get(L_PTR), i32c(2), Op::I32_ADD));
    code.extend(local_set(L_PTR));
    code.push(Op::END);
    code.extend([Op::BR, 1, Op::END]);

    // Else: if rem != 0 { skip -= rem; rem = 0; ptr += 2; }
    code.extend(local_get(L_REM));
    code.extend([Op::IF, 0x40]);
    code.extend(binary(local_get(L_SKIP), local_get(L_REM), Op::I32_SUB));
    code.extend(local_set(L_SKIP));
    code.extend(i32c(0));
    code.extend(local_set(L_REM));
    code.extend(binary(local_get(L_PTR), i32c(2), Op::I32_ADD));
    code.extend(local_set(L_PTR));
    code.push(Op::END);

    // If skip <= 0 -> done
    code.extend(binary(local_get(L_SKIP), i32c(0), Op::I32_LE_S));
    code.extend([Op::BR_IF, 0]);

    // Main loop: L_STEPS = 65536
    code.extend(i32c(65536));
    code.extend(local_set(L_STEPS));

    code.extend([Op::LOOP, 0x40]); // depth +2 (continue = br 0, done = br 1, fallback = br 2)
    code.extend(binary(local_get(L_STEPS), i32c(1), Op::I32_SUB));
    code.extend(local_set(L_STEPS));
    code.extend(local_get(L_STEPS));
    code.extend([Op::I32_EQZ, Op::BR_IF, 2]);

    code.extend(within_length(local_get(L_PTR), i64c(2)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 2]);

    code.extend(load(local_get(L_PTR), Op::I32_LOAD8_U, 0));
    code.extend(local_set(L_CMD));
    code.extend(load(binary(local_get(L_PTR), i32c(1), Op::I32_ADD), Op::I32_LOAD8_U, 0));
    code.extend(local_set(L_ARG));
    code.extend(binary(local_get(L_PTR), i32c(2), Op::I32_ADD));
    code.extend(local_set(L_PTR));

    // cmd == 4: row packet
    code.extend(binary(local_get(L_CMD), i32c(4), Op::I32_EQ));
    code.extend([Op::IF, 0x40]); // depth +3 (fallback = br 3)
    code.extend(binary(local_get(L_ARG), i32c(2), Op::I32_EQ));
    code.extend([Op::IF, 0x40]); // depth +4 (fallback = br 4)
    code.extend(within_length(local_get(L_PTR), i64c(4)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 4]);
    code.extend(binary(load(local_get(L_PTR), Op::I32_LOAD8_U, 0), i32c(5), Op::I32_EQ));
    code.extend(binary(
        load(binary(local_get(L_PTR), i32c(1), Op::I32_ADD), Op::I32_LOAD8_U, 0),
        i32c(0xff),
        Op::I32_EQ,
    ));
    code.push(Op::I32_AND);
    code.extend([Op::IF, 0x40]);
    code.extend(binary(
        binary(
            load(binary(local_get(L_PTR), i32c(2), Op::I32_ADD), Op::I32_LOAD8_U, 0),
            i32c(8),
            Op::I32_SHL,
        ),
        load(binary(local_get(L_PTR), i32c(3), Op::I32_ADD), Op::I32_LOAD8_U, 0),
        Op::I32_OR,
    ));
    code.extend(local_set(L_ARG));
    code.push(Op::END);
    code.push(Op::END);
    code.extend(binary(
        binary(local_get(L_PTR), local_get(L_ARG), Op::I32_ADD),
        i32c(2),
        Op::I32_SUB,
    ));
    code.extend(local_set(L_PTR));
    code.push(Op::ELSE);
    // cmd == 5: end of sprite
    code.extend(binary(local_get(L_CMD), i32c(5), Op::I32_EQ));
    code.extend([Op::IF, 0x40]); // depth +4 (done = br 3)
    code.extend(i32c(1));
    code.extend(local_set(L_EOF));
    code.extend([Op::BR, 3, Op::ELSE]);
    // cmd == 9: skip empty rows
    code.extend(binary(local_get(L_CMD), i32c(9), Op::I32_EQ));
    code.extend([Op::IF, 0x40]);
    code.extend(local_get(L_ARG));
    code.extend([Op::I32_EQZ, Op::IF, 0x40]);
    code.extend(binary(local_get(L_SKIP), i32c(1), Op::I32_SUB));
    code.extend(local_set(L_SKIP));
    code.push(Op::ELSE);
    code.extend(binary(local_get(L_ARG), local_get(L_SKIP), Op::I32_LE_U));
    code.extend([Op::IF, 0x40]);
    code.extend(binary(
        local_get(L_SKIP),
        binary(i32c(1), local_get(L_ARG), Op::I32_SUB),
        Op::I32_ADD,
    ));
    code.extend(local_set(L_SKIP));
    code.push(Op::ELSE);
    code.extend(binary(local_get(L_PTR), i32c(2), Op::I32_SUB));
    code.extend(local_set(L_PTR));
    code.extend(binary(local_get(L_ARG), local_get(L_SKIP), Op::I32_SUB));
    code.extend(local_set(L_REM));
    code.extend(i32c(1));
    code.extend(local_set(L_SKIP));
    code.push(Op::END);
    code.push(Op::END);
    code.push(Op::END); // end cmd == 9
    code.push(Op::END); // end cmd == 5
    code.push(Op::END); // end cmd == 4

    // L_SKIP -= 1; if L_SKIP > 0 -> continue (br 0)
    code.extend(binary(local_get(L_SKIP), i32c(1), Op::I32_SUB));
    code.extend(local_set(L_SKIP));
    code.extend(binary(local_get(L_SKIP), i32c(0), Op::I32_GT_S));
    code.extend([Op::BR_IF, 0, Op::END]); // end loop

    code.push(Op::END); // end done block

    // Commit final state atomically
    code.extend(store(
        binary(reg(abi::ECX), i32c(8), Op::I32_ADD),
        local_get(L_PTR),
    ));
    code.extend(store(
        binary(reg(abi::ECX), i32c(0x0c), Op::I32_ADD),
        local_get(L_REM),
    ));
    code.extend(binary(reg(abi::ECX), i32c(0x14), Op::I32_ADD));
    code.extend(local_get(L_EOF));
    code.extend([Op::I32_STORE8, 0, 0]);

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

/// Mid-function inline Wasm block-jump kernel `0x49d957 -> 0x49d9e7` inside `0x49d914` (`IsoUvSpan`).
/// Eliminates ~996k Wasm->Host crossings by running the pure scalar f64+int UV loop directly in Wasm locals.
pub(super) fn emit_iso_uv_span_native(successor: i32, depth: i32) -> Seq {
    const L_ESI: u32 = 15;
    const L_END: u32 = 16;
    const L_ARGC: u32 = 17;
    const L_ARG10: u32 = 18;
    const L_UBASE: u32 = 19;
    const L_USTEP: u32 = 20;
    const L_VBASE: u32 = 21;
    const L_VSTEP: u32 = 22;
    const L_UMAX: u32 = 23;
    const L_VMAX: u32 = 24;
    const L_ROWS: u32 = 25;
    const L_DEC: u32 = 26;
    const L_FSCALE: u32 = 40; // FP_LOCALS + 0 (f64)

    let mut code = vec![Op::BLOCK, 0x40]; // outer fallback (br 0)

    // Guard ebp, ebx, edi
    code.extend(within_length(reg(abi::EBP), i64c(0x24)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(within_length(reg(abi::EBX), i64c(0x14)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(within_length(reg(abi::EDI), i64c(0x37c)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    code.extend(reg(abi::ESI));
    code.extend(local_set(L_ESI));
    code.extend(load(binary(reg(abi::EBX), i32c(0x10), Op::I32_ADD), Op::I32_LOAD, 2));
    code.extend(local_set(L_END));

    // Guard esi < end, (end - esi) % 40 == 0, within(esi, end - esi)
    code.extend(binary(local_get(L_ESI), local_get(L_END), Op::I32_GE_U));
    code.extend([Op::BR_IF, 0]);
    code.extend(binary(local_get(L_END), local_get(L_ESI), Op::I32_SUB));
    code.extend(local_set(T1)); // span_bytes
    code.extend(binary(local_get(T1), i32c(40), Op::I32_REM_U));
    code.extend([Op::BR_IF, 0]);
    code.extend(within_length(local_get(L_ESI), extend(local_get(T1))));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // Load u_params = [ebp+0x1c], v_params = [ebp+0x20]
    code.extend(load(binary(reg(abi::EBP), i32c(0x1c), Op::I32_ADD), Op::I32_LOAD, 2));
    code.extend(local_set(T2));
    code.extend(load(binary(reg(abi::EBP), i32c(0x20), Op::I32_ADD), Op::I32_LOAD, 2));
    code.extend(local_set(T3));
    code.extend(within_length(local_get(T2), i64c(8)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(within_length(local_get(T3), i64c(8)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // Disjoint checks for hoisted read-only structs
    code.extend(disjoint(local_get(L_ESI), local_get(T1), reg(abi::EDI), i32c(0x37c)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(disjoint(local_get(L_ESI), local_get(T1), local_get(T2), i32c(8)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(disjoint(local_get(L_ESI), local_get(T1), local_get(T3), i32c(8)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // Load u_max = [edi+0x4c], v_max = [edi+0x7c]; guard > 0
    code.extend(load(binary(reg(abi::EDI), i32c(0x4c), Op::I32_ADD), Op::I32_LOAD, 2));
    code.extend(local_set(L_UMAX));
    code.extend(load(binary(reg(abi::EDI), i32c(0x7c), Op::I32_ADD), Op::I32_LOAD, 2));
    code.extend(local_set(L_VMAX));
    code.extend(binary(local_get(L_UMAX), i32c(0), Op::I32_LE_S));
    code.extend([Op::BR_IF, 0]);
    code.extend(binary(local_get(L_VMAX), i32c(0), Op::I32_LE_S));
    code.extend([Op::BR_IF, 0]);

    // Load row_ptrs = [edi+0x70]; guard within + disjoint
    code.extend(load(binary(reg(abi::EDI), i32c(0x70), Op::I32_ADD), Op::I32_LOAD, 2));
    code.extend(local_set(L_ROWS));
    code.extend(binary(local_get(L_VMAX), i32c(2), Op::I32_SHL));
    code.extend(local_set(A)); // row_ptrs_bytes
    code.extend(within_length(local_get(L_ROWS), extend(local_get(A))));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(disjoint(local_get(L_ESI), local_get(T1), local_get(L_ROWS), local_get(A)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // Hoist constants
    code.extend(load(local_get(T2), Op::I32_LOAD, 2));
    code.extend(local_set(L_UBASE));
    code.extend(load(binary(local_get(T2), i32c(4), Op::I32_ADD), Op::I32_LOAD, 2));
    code.extend(local_set(L_USTEP));
    code.extend(load(local_get(T3), Op::I32_LOAD, 2));
    code.extend(local_set(L_VBASE));
    code.extend(load(binary(local_get(T3), i32c(4), Op::I32_ADD), Op::I32_LOAD, 2));
    code.extend(local_set(L_VSTEP));
    code.extend(load(binary(reg(abi::EBP), i32c(0x0c), Op::I32_ADD), Op::I32_LOAD, 2));
    code.extend(local_set(L_ARGC));
    code.extend(load(binary(reg(abi::EBP), i32c(0x10), Op::I32_ADD), Op::I32_LOAD, 2));
    code.extend(local_set(L_ARG10));
    code.extend(load(binary(reg(abi::EDI), i32c(0x378), Op::I32_ADD), Op::I32_LOAD8_U, 0));
    code.extend(local_set(L_DEC));

    // L_FSCALE = f64.convert_i32_s([ebp+0x14])
    code.extend(load(binary(reg(abi::EBP), i32c(0x14), Op::I32_ADD), Op::I32_LOAD, 2));
    code.push(Op::F64_CONVERT_I32_S);
    code.extend(local_set(L_FSCALE));

    // Main loop: while L_ESI < L_END
    code.extend([Op::LOOP, 0x40]); // br 0 = continue, br 1 = outer fallback

    // FTMP = L_FSCALE * f64.promote_f32(f32.load(L_ESI + 0x10))
    code.extend(local_get(L_FSCALE));
    code.extend(load(binary(local_get(L_ESI), i32c(0x10), Op::I32_ADD), Op::F32_LOAD, 2));
    code.push(Op::F64_PROMOTE_F32);
    code.push(Op::F64_MUL);
    code.extend(local_set(FTMP));

    // Guard -2^63 <= FTMP < +2^63 (update ESI before fallback so partial progress resumes cleanly)
    code.extend(binary(local_get(FTMP), f64c(-9223372036854775808.0), Op::F64_GE));
    code.extend(binary(local_get(FTMP), f64c(9223372036854775808.0), Op::F64_LT));
    code.push(Op::I32_AND);
    code.extend([Op::I32_EQZ, Op::IF, 0x40]);
    code.extend(set_reg(abi::ESI, local_get(L_ESI)));
    code.extend([Op::BR, 2, Op::END]);

    // A = dy = i32.wrap_i64(i64.trunc_f64_s(FTMP))
    code.extend(local_get(FTMP));
    code.extend([Op::I64_TRUNC_F64_S, Op::I32_WRAP_I64]);
    code.extend(local_set(A));

    // B = u = clamp(((L_USTEP * dy + L_UBASE) >> 8) + [L_ESI + 0x14], 0, L_UMAX - 1)
    code.extend(binary(
        binary(
            binary(
                binary(local_get(L_USTEP), local_get(A), Op::I32_MUL),
                local_get(L_UBASE),
                Op::I32_ADD,
            ),
            i32c(8),
            Op::I32_SHR_S,
        ),
        load(binary(local_get(L_ESI), i32c(0x14), Op::I32_ADD), Op::I32_LOAD, 2),
        Op::I32_ADD,
    ));
    code.extend(local_set(B));
    code.extend(binary(local_get(B), i32c(0), Op::I32_LT_S));
    code.extend([Op::IF, 0x40]);
    code.extend(i32c(0));
    code.extend(local_set(B));
    code.push(Op::END);
    code.extend(binary(local_get(B), local_get(L_UMAX), Op::I32_GE_S));
    code.extend([Op::IF, 0x40]);
    code.extend(binary(local_get(L_UMAX), i32c(1), Op::I32_SUB));
    code.extend(local_set(B));
    code.push(Op::END);

    // RES = v = clamp((L_VSTEP * dy + L_VBASE) >> 8, 0, L_VMAX - 1)
    code.extend(binary(
        binary(
            binary(local_get(L_VSTEP), local_get(A), Op::I32_MUL),
            local_get(L_VBASE),
            Op::I32_ADD,
        ),
        i32c(8),
        Op::I32_SHR_S,
    ));
    code.extend(local_set(RES));
    code.extend(binary(local_get(RES), i32c(0), Op::I32_LT_S));
    code.extend([Op::IF, 0x40]);
    code.extend(i32c(0));
    code.extend(local_set(RES));
    code.push(Op::END);
    code.extend(binary(local_get(RES), local_get(L_VMAX), Op::I32_GE_S));
    code.extend([Op::IF, 0x40]);
    code.extend(binary(local_get(L_VMAX), i32c(1), Op::I32_SUB));
    code.extend(local_set(RES));
    code.push(Op::END);

    // T1 = cell_addr = [L_ROWS + v*4] + (u << 4); guard within(cell_addr, 2)
    code.extend(binary(
        load(
            binary(
                local_get(L_ROWS),
                binary(local_get(RES), i32c(2), Op::I32_SHL),
                Op::I32_ADD,
            ),
            Op::I32_LOAD,
            2,
        ),
        binary(local_get(B), i32c(4), Op::I32_SHL),
        Op::I32_ADD,
    ));
    code.extend(local_set(T1));
    code.extend(within_length(local_get(T1), i64c(2)));
    code.extend([Op::I32_EQZ, Op::IF, 0x40]);
    code.extend(set_reg(abi::ESI, local_get(L_ESI)));
    code.extend([Op::BR, 2, Op::END]);

    // T2 = color = u16([T1])
    code.extend(load(local_get(T1), Op::I32_LOAD16_U, 1));
    code.extend(local_set(T2));

    // Store [L_ESI + 0x1c] = [L_ESI + 0x0c] + L_ARGC
    code.extend(store(
        binary(local_get(L_ESI), i32c(0x1c), Op::I32_ADD),
        binary(
            load(binary(local_get(L_ESI), i32c(0x0c), Op::I32_ADD), Op::I32_LOAD, 2),
            local_get(L_ARGC),
            Op::I32_ADD,
        ),
    ));
    // Store [L_ESI + 0x18] = A + L_ARG10
    code.extend(store(
        binary(local_get(L_ESI), i32c(0x18), Op::I32_ADD),
        binary(local_get(A), local_get(L_ARG10), Op::I32_ADD),
    ));
    // T3 = f24 = [L_ESI + 0x08]; if dec_flag != 0 { f24 -= 1; if f24 == 0 { f24 = 1; } }
    code.extend(load(binary(local_get(L_ESI), i32c(0x08), Op::I32_ADD), Op::I32_LOAD, 2));
    code.extend(local_set(T3));
    code.extend(local_get(L_DEC));
    code.extend([Op::IF, 0x40]);
    code.extend(binary(local_get(T3), i32c(1), Op::I32_SUB));
    code.extend(local_set(T3));
    code.extend(local_get(T3));
    code.extend([Op::I32_EQZ, Op::IF, 0x40]);
    code.extend(i32c(1));
    code.extend(local_set(T3));
    code.push(Op::END);
    code.push(Op::END);
    code.extend(store(
        binary(local_get(L_ESI), i32c(0x24), Op::I32_ADD),
        local_get(T3),
    ));
    // Store u16([L_ESI + 0x20]) = T2
    code.extend(binary(local_get(L_ESI), i32c(0x20), Op::I32_ADD));
    code.extend(local_get(T2));
    code.extend([Op::I32_STORE16, 1, 0]);

    // L_ESI += 40; if L_ESI < L_END -> continue
    code.extend(binary(local_get(L_ESI), i32c(40), Op::I32_ADD));
    code.extend(local_set(L_ESI));
    code.extend(binary(local_get(L_ESI), local_get(L_END), Op::I32_LT_U));
    code.extend([Op::BR_IF, 0, Op::END]);

    // Done: ESI = L_ESI, jump to successor (0x49d9e7)
    code.extend(set_reg(abi::ESI, local_get(L_ESI)));
    code.extend(i32c(successor));
    code.extend(local_set(crate::translate::layout::NEXT));
    code.push(Op::BR);
    code.extend(crate::wasm::leb::uleb(depth as u32 + 1));
    code.push(Op::END);
    code
}

/// Whole-function `IsoWallCols` (`0x49da72`) with inline Wasm fast early-out for
/// `[ecx+0x37c] != 0` or empty column list `[list+0xc] == [list+0x10]`, avoiding ~400k+
/// no-op Wasm->Host crossings before calling `env.nativeKernel(14, ...)`.
pub(super) fn emit_iso_wall_cols_with_early_out(nk_import: u32) -> Seq {
    let mut code = vec![Op::BLOCK, 0x40]; // br 0 -> call nativeKernel(14)

    // Guard esp + 12 <= mem && ecx + 0x380 <= mem
    code.extend(within_length(reg(abi::ESP), i64c(12)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(within_length(reg(abi::ECX), i64c(0x380)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // Fast path 1: [ecx + 0x37c] != 0 -> ret 8
    code.extend(load(binary(reg(abi::ECX), i32c(0x37c), Op::I32_ADD), Op::I32_LOAD, 2));
    code.extend([Op::IF, 0x40]);
    code.extend(set_reg(
        abi::ACTUAL_RETURN,
        load(reg(abi::ESP), Op::I32_LOAD, 2),
    ));
    code.extend(set_reg(
        abi::ESP,
        binary(reg(abi::ESP), i32c(12), Op::I32_ADD),
    ));
    code.extend([Op::RETURN, Op::END]);

    // Fast path 2: list = [esp + 4]; within(list, 0x14) && [list + 0xc] == [list + 0x10] -> ret 8
    code.extend(load(binary(reg(abi::ESP), i32c(4), Op::I32_ADD), Op::I32_LOAD, 2));
    code.extend(local_set(T1));
    code.extend(within_length(local_get(T1), i64c(0x14)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(binary(
        load(binary(local_get(T1), i32c(0x0c), Op::I32_ADD), Op::I32_LOAD, 2),
        load(binary(local_get(T1), i32c(0x10), Op::I32_ADD), Op::I32_LOAD, 2),
        Op::I32_EQ,
    ));
    code.extend([Op::IF, 0x40]);
    code.extend(set_reg(
        abi::ACTUAL_RETURN,
        load(reg(abi::ESP), Op::I32_LOAD, 2),
    ));
    code.extend(set_reg(
        abi::ESP,
        binary(reg(abi::ESP), i32c(12), Op::I32_ADD),
    ));
    code.extend([Op::RETURN, Op::END]);

    code.push(Op::END); // end early-out block -> call env.nativeKernel(14, 0, 0, 0)

    code.extend([Op::BLOCK, 0x40]);
    code.extend(i32c(14));
    code.extend(i32c(0));
    code.extend(i32c(0));
    code.extend(i32c(0));
    code.push(Op::CALL);
    code.extend(crate::wasm::leb::uleb(nk_import));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0, Op::RETURN, Op::END]);
    code
}

// =============================================================================
// Sub-phase E2.1 — Dirty-Rect Top-Cull, Empty-Tile Skip, Shadow LOD Pre-check,
// and 0-FFI Inline Wasm Leaf Kernels (`0x4aef32`, `0x46755a`, `0x4a9e60`, `0x4b97eb`)
// =============================================================================

fn sign_extend_i8(val: Seq) -> Seq {
    binary(binary(val, i32c(24), Op::I32_SHL), i32c(24), Op::I32_SHR_S)
}

fn sign_extend_i16(val: Seq) -> Seq {
    binary(binary(val, i32c(16), Op::I32_SHL), i32c(16), Op::I32_SHR_S)
}

fn load_f32_as_f64(addr: Seq) -> Seq {
    let mut code = load(addr, Op::F32_LOAD, 2);
    code.push(Op::F64_PROMOTE_F32);
    code
}

fn f64_round_f32(val: Seq) -> Seq {
    let mut code = val;
    code.push(Op::F32_DEMOTE_F64);
    code.push(Op::F64_PROMOTE_F32);
    code
}

fn store_f64_as_f32(addr: Seq, val: Seq) -> Seq {
    let mut code = addr;
    code.extend(val);
    code.push(Op::F32_DEMOTE_F64);
    code.extend([Op::F32_STORE, 2, 0]);
    code
}

fn store_u8(addr: Seq, val: Seq) -> Seq {
    let mut code = addr;
    code.extend(val);
    code.extend([Op::I32_STORE8, 0, 0]);
    code
}

/// Emit guard: branch to `fallback_depth` unless `f64` local `l` is finite (`l - l == 0.0`).
fn guard_f64_finite(l: u32, fallback_depth: u32) -> Seq {
    let mut code = binary(
        binary(local_get(l), local_get(l), Op::F64_SUB),
        f64c(0.0),
        Op::F64_EQ,
    );
    code.push(Op::I32_EQZ);
    code.push(Op::BR_IF);
    code.extend(crate::wasm::leb::uleb(fallback_depth));
    code
}

/// Emit guard: branch to `fallback_depth` unless `lo <= l <= hi` (also rejects NaN/±Inf).
fn guard_f64_range(l: u32, lo: f64, hi: f64, fallback_depth: u32) -> Seq {
    let mut code = binary(local_get(l), f64c(lo), Op::F64_GE);
    code.extend(binary(local_get(l), f64c(hi), Op::F64_LE));
    code.push(Op::I32_AND);
    code.push(Op::I32_EQZ);
    code.push(Op::BR_IF);
    code.extend(crate::wasm::leb::uleb(fallback_depth));
    code
}

/// Emit guard: branch to `fallback_depth` if `within_length(addr, len)` is false.
fn guard_within(addr: Seq, len: Seq, fallback_depth: u32) -> Seq {
    let mut code = within_length(addr, len);
    code.push(Op::I32_EQZ);
    code.push(Op::BR_IF);
    code.extend(crate::wasm::leb::uleb(fallback_depth));
    code
}

/// Rotate `(rx_local, ry_local)` (holding low-byte tile coordinates) by `neg_rot_local` (`0..=3`)
/// via the `0x6de81c` LUT (exact mirror of `0x434ffd`). Uses `T1` as scratch.
fn emit_rot_tile_xy_lut(
    rx_local: u32,
    ry_local: u32,
    neg_rot_local: u32,
    fallback_depth: u32,
) -> Seq {
    let mut code = local_get(neg_rot_local);
    code.extend([Op::IF, 0x40]); // depth +1
    // row = (neg_rot << 6) + (i8)rx - 0x40
    let sx = sign_extend_i8(local_get(rx_local));
    let sy = sign_extend_i8(local_get(ry_local));
    let row = binary(
        binary(
            binary(local_get(neg_rot_local), i32c(6), Op::I32_SHL),
            sx,
            Op::I32_ADD,
        ),
        i32c(0x40),
        Op::I32_SUB,
    );
    let idx = binary(
        binary(binary(row, i32c(6), Op::I32_SHL), sy, Op::I32_ADD),
        i32c(1),
        Op::I32_SHL,
    );
    code.extend(binary(i32c(0x6de81cu32 as i32), idx, Op::I32_ADD));
    code.extend(local_set(T1));
    code.extend(guard_within(local_get(T1), i64c(2), fallback_depth + 1));
    code.extend(load(local_get(T1), Op::I32_LOAD8_U, 0));
    code.extend(local_set(rx_local));
    code.extend(load(
        binary(local_get(T1), i32c(1), Op::I32_ADD),
        Op::I32_LOAD8_U,
        0,
    ));
    code.extend(local_set(ry_local));
    code.push(Op::END);
    code
}

/// Mid-function inline Wasm `rect.top` cull at `0x4ad76a -> 0x4ad798` inside `0x4ad6cc` Loop 1.
/// Mirrors Loop 2's exact check (`0x4ad924..0x4ad92f`): skips diagonal rows entirely above
/// `rect.top` (`y_screen + [esi + 0x60] < (i16)[ebx]`) when `iso_cull_disabled == 0`.
pub(super) fn emit_iso_bounds_top_cull(successor: i32, depth: i32) -> Seq {
    let mut code = vec![Op::BLOCK, 0x40]; // br 0 -> fall through to normal 0x4ad76a

    // Check shared host flag: `iso_cull_disabled == 0`.
    let flag_addr = (abi::HOST_FLAGS_ADDR + abi::HOST_FLAG_ISO_CULL_DISABLED_OFFSET) as i32;
    code.extend(guard_within(i32c(flag_addr), i64c(4), 0));
    code.extend(load(i32c(flag_addr), Op::I32_LOAD, 2));
    code.extend([Op::BR_IF, 0]);

    // Guard ebp >= 0x24, esi != 0, ebx != 0, and memory bounds.
    code.extend(binary(reg(abi::EBP), i32c(0x24), Op::I32_LT_U));
    code.extend([Op::BR_IF, 0]);
    code.extend(reg(abi::ESI));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(reg(abi::EBX));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(guard_within(
        binary(reg(abi::EBP), i32c(0x24), Op::I32_SUB),
        i64c(4),
        0,
    ));
    code.extend(guard_within(reg(abi::ESI), i64c(0x64), 0));
    code.extend(guard_within(reg(abi::EBX), i64c(2), 0));

    // T1 = y_screen ([ebp - 0x24]) + max_tile_h ([esi + 0x60])
    code.extend(binary(
        load(
            binary(reg(abi::EBP), i32c(0x24), Op::I32_SUB),
            Op::I32_LOAD,
            2,
        ),
        load(
            binary(reg(abi::ESI), i32c(0x60), Op::I32_ADD),
            Op::I32_LOAD,
            2,
        ),
        Op::I32_ADD,
    ));
    // T2 = rect.top ((i16)[ebx])
    code.extend(load(reg(abi::EBX), Op::I32_LOAD16_S, 1));
    // If T1 >= rect.top -> cannot cull, fall through (br 0).
    code.extend([Op::I32_GE_S, Op::BR_IF, 0]);

    // Cull entire diagonal row: jump directly to `0x4ad798` (`and [ebp-4], 0; jmp 0x4ad8c1`).
    code.extend(i32c(successor));
    code.extend(local_set(crate::translate::layout::NEXT));
    code.push(Op::BR);
    code.extend(crate::wasm::leb::uleb(depth as u32 + 1));
    code.push(Op::END);
    code
}

/// Mid-function inline Wasm empty-tile fast-skip at `0x4adba1 -> 0x4aedfc` inside `0x4adabb`.
/// When `iso_cull_disabled == 0`, checks `obj_id == 0` plus floor-specific visibility conditions
/// (Floor 1 overlay/pool, Floor >= 2 floor_id & build-mode grid) before jumping straight to
/// `0x4aedfc`, skipping 6 redundant per-tile helper calls on empty tiles.
pub(super) fn emit_iso_floor_tile_skip(successor: i32, depth: i32) -> Seq {
    const L_RX: u32 = 15;
    const L_RY: u32 = 16;
    const L_RZ: u32 = 17;
    const L_FLOOR: u32 = 18;
    const L_WORLD: u32 = 19;
    const L_LOT: u32 = 20;
    const L_PTR: u32 = 21;

    let mut code = vec![Op::BLOCK, 0x40]; // br 0 -> fall through to normal 0x4adba1

    // 1. Check shared host flag: `iso_cull_disabled == 0`.
    let flag_addr = (abi::HOST_FLAGS_ADDR + abi::HOST_FLAG_ISO_CULL_DISABLED_OFFSET) as i32;
    code.extend(guard_within(i32c(flag_addr), i64c(4), 0));
    code.extend(load(i32c(flag_addr), Op::I32_LOAD, 2));
    code.extend([Op::BR_IF, 0]);

    // 2. Guard stack frame `[ebp - 0xdc .. ebp + 0x28]` (0x104 bytes) and world/lot globals.
    code.extend(binary(reg(abi::EBP), i32c(0xdc), Op::I32_LT_U));
    code.extend([Op::BR_IF, 0]);
    code.extend(guard_within(
        binary(reg(abi::EBP), i32c(0xdc), Op::I32_SUB),
        i64c(0x104),
        0,
    ));
    code.extend(guard_within(i32c(0x6e54d8), i64c(8), 0));

    // 3. Load rotated tile coords `(rx, ry, rz)` (`[ebp-0x14..ebp-0x12]`) and `floor` (`[ebp+0x24]`).
    code.extend(load(
        binary(reg(abi::EBP), i32c(0x14), Op::I32_SUB),
        Op::I32_LOAD8_S,
        0,
    ));
    code.extend(local_set(L_RX));
    code.extend(load(
        binary(reg(abi::EBP), i32c(0x13), Op::I32_SUB),
        Op::I32_LOAD8_S,
        0,
    ));
    code.extend(local_set(L_RY));
    code.extend(load(
        binary(reg(abi::EBP), i32c(0x12), Op::I32_SUB),
        Op::I32_LOAD8_S,
        0,
    ));
    code.extend(local_set(L_RZ));
    code.extend(load(
        binary(reg(abi::EBP), i32c(0x24), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(L_FLOOR));

    // Guard rx >= 0, ry >= 0, 0 <= rz <= 8, floor >= 1.
    code.extend(binary(local_get(L_RX), i32c(0), Op::I32_LT_S));
    code.extend([Op::BR_IF, 0]);
    code.extend(binary(local_get(L_RY), i32c(0), Op::I32_LT_S));
    code.extend([Op::BR_IF, 0]);
    code.extend(binary(local_get(L_RZ), i32c(8), Op::I32_GT_U));
    code.extend([Op::BR_IF, 0]);
    code.extend(binary(local_get(L_FLOOR), i32c(1), Op::I32_LT_S));
    code.extend([Op::BR_IF, 0]);

    // 4. Load `world = [0x6e54d8]` and `lot = [0x6e54dc]`.
    code.extend(load(i32c(0x6e54d8), Op::I32_LOAD, 2));
    code.extend(local_set(L_WORLD));
    code.extend(load(i32c(0x6e54dc), Op::I32_LOAD, 2));
    code.extend(local_set(L_LOT));
    code.extend(local_get(L_WORLD));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(local_get(L_LOT));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    // world needs up to `0x38 + 8*4 + 4 = 0x5c`; lot needs up to `0x60 + 4 = 0x64`.
    code.extend(guard_within(local_get(L_WORLD), i64c(0x5c), 0));
    code.extend(guard_within(local_get(L_LOT), i64c(0x64), 0));

    // Helper closure to dereference a 2D `[grid + 0x0c][rx][ry]` table (or `[pool_obj + 0x10][rx][ry]`).
    let emit_2d_elem_addr = |code: &mut Seq,
                             grid_addr: Seq,
                             rows_off: i32,
                             elem_shift: i32,
                             fb: u32| {
        code.extend(load(grid_addr, Op::I32_LOAD, 2));
        code.extend(local_set(L_PTR));
        code.extend(local_get(L_PTR));
        code.push(Op::I32_EQZ);
        code.push(Op::BR_IF);
        code.extend(crate::wasm::leb::uleb(fb));
        code.extend(guard_within(local_get(L_PTR), i64c((rows_off + 4) as i64), fb));

        code.extend(load(
            binary(local_get(L_PTR), i32c(rows_off), Op::I32_ADD),
            Op::I32_LOAD,
            2,
        ));
        code.extend(local_set(L_PTR));
        code.extend(local_get(L_PTR));
        code.push(Op::I32_EQZ);
        code.push(Op::BR_IF);
        code.extend(crate::wasm::leb::uleb(fb));
        code.extend(guard_within(
            local_get(L_PTR),
            binary(
                extend(binary(local_get(L_RX), i32c(1), Op::I32_ADD)),
                i64c(2),
                Op::I64_SHL,
            ),
            fb,
        ));

        code.extend(load(
            binary(
                local_get(L_PTR),
                binary(local_get(L_RX), i32c(2), Op::I32_SHL),
                Op::I32_ADD,
            ),
            Op::I32_LOAD,
            2,
        ));
        code.extend(local_set(L_PTR));
        code.extend(local_get(L_PTR));
        code.push(Op::I32_EQZ);
        code.push(Op::BR_IF);
        code.extend(crate::wasm::leb::uleb(fb));
        let row_need = if elem_shift == 0 {
            extend(binary(local_get(L_RY), i32c(1), Op::I32_ADD))
        } else {
            binary(
                extend(binary(local_get(L_RY), i32c(1), Op::I32_ADD)),
                i64c(i64::from(elem_shift)),
                Op::I64_SHL,
            )
        };
        code.extend(guard_within(local_get(L_PTR), row_need, fb));
        let elem_off = if elem_shift == 0 {
            local_get(L_RY)
        } else {
            binary(local_get(L_RY), i32c(elem_shift), Op::I32_SHL)
        };
        code.extend(binary(local_get(L_PTR), elem_off, Op::I32_ADD));
        code.extend(local_set(L_PTR));
    };

    // 5. Check `obj_id == 0`: `u16[[[[world + rz*4 + 0x38] + 0x0c] + rx*4] + ry*2]` (`0x492b33`).
    emit_2d_elem_addr(
        &mut code,
        binary(
            binary(local_get(L_WORLD), i32c(0x38), Op::I32_ADD),
            binary(local_get(L_RZ), i32c(2), Op::I32_SHL),
            Op::I32_ADD,
        ),
        0x0c,
        1,
        0,
    );
    code.extend(load(local_get(L_PTR), Op::I32_LOAD16_U, 1));
    code.extend([Op::BR_IF, 0]); // obj_id != 0 -> fall through

    // 6. Branch on `floor == 1` vs `floor >= 2`.
    code.extend(binary(local_get(L_FLOOR), i32c(1), Op::I32_EQ));
    code.extend([Op::IF, 0x40]); // depth +1 (fallback = br 1)

    // 6a. Floor 1 overlay flag `[0x6f0668]` must be 0.
    code.extend(guard_within(i32c(0x6f0668), i64c(4), 1));
    code.extend(load(i32c(0x6f0668), Op::I32_LOAD, 2));
    code.extend([Op::BR_IF, 1]);

    // 6b. Floor 1 pool byte `u8[[[[lot + 0x60] + 0x10] + rx*4] + ry]` must be > 0x10 (unsigned).
    emit_2d_elem_addr(
        &mut code,
        binary(local_get(L_LOT), i32c(0x60), Op::I32_ADD),
        0x10,
        0,
        1,
    );
    code.extend(binary(
        load(local_get(L_PTR), Op::I32_LOAD8_U, 0),
        i32c(0x10),
        Op::I32_LE_U,
    ));
    code.extend([Op::BR_IF, 1]);

    code.push(Op::ELSE); // Floor >= 2 (depth +1, fallback = br 1)

    // 6c. Guard `0x6c7238..0x6c723c` (covers `u16[0x6c7238]` build grid + `u8[0x6c723b]` draw floors).
    code.extend(guard_within(i32c(0x6c7238), i64c(4), 1));

    // If `u8[0x6c723b] != 0`, check `floor_id == 0`: `u16[[[[lot + rz*4 + 0x20] + 0x0c] + rx*4] + ry*2]`.
    code.extend(load(i32c(0x6c723b), Op::I32_LOAD8_U, 0));
    code.extend([Op::IF, 0x40]); // depth +2 (fallback = br 2)
    emit_2d_elem_addr(
        &mut code,
        binary(
            binary(local_get(L_LOT), i32c(0x20), Op::I32_ADD),
            binary(local_get(L_RZ), i32c(2), Op::I32_SHL),
            Op::I32_ADD,
        ),
        0x0c,
        1,
        2,
    );
    code.extend(load(local_get(L_PTR), Op::I32_LOAD16_U, 1));
    code.extend([Op::BR_IF, 2]); // floor_id != 0 -> fall through
    code.push(Op::END);

    // 6d. Build-mode grid guard (`0x4ae76f..0x4ae7bb`):
    //     if `u16[0x6c7238] != 0 && u32[ebp - 0xdc] != 0 && floor == [this + 0x18]`:
    //       if `(grid_byte & 1) != 0` -> fall through!
    code.extend(load(i32c(0x6c7238), Op::I32_LOAD16_U, 1));
    code.extend([Op::IF, 0x40]); // depth +2 (fallback = br 2)
    code.extend(load(
        binary(reg(abi::EBP), i32c(0xdc), Op::I32_SUB),
        Op::I32_LOAD,
        2,
    ));
    code.extend([Op::IF, 0x40]); // depth +3 (fallback = br 3)
    code.extend(load(
        binary(reg(abi::EBP), i32c(0x1c), Op::I32_SUB),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(L_PTR));
    code.extend(local_get(L_PTR));
    code.extend([Op::I32_EQZ, Op::BR_IF, 3]);
    code.extend(guard_within(local_get(L_PTR), i64c(0x1c), 3));
    code.extend(binary(
        local_get(L_FLOOR),
        load(
            binary(local_get(L_PTR), i32c(0x18), Op::I32_ADD),
            Op::I32_LOAD,
            2,
        ),
        Op::I32_EQ,
    ));
    code.extend([Op::IF, 0x40]); // depth +4 (fallback = br 4)
    emit_2d_elem_addr(
        &mut code,
        binary(
            binary(local_get(L_LOT), i32c(0x30), Op::I32_ADD),
            binary(local_get(L_RZ), i32c(2), Op::I32_SHL),
            Op::I32_ADD,
        ),
        0x0c,
        0,
        4,
    );
    code.extend(binary(
        load(local_get(L_PTR), Op::I32_LOAD8_U, 0),
        i32c(1),
        Op::I32_AND,
    ));
    code.extend([Op::BR_IF, 4]); // build grid visible -> fall through
    code.push(Op::END); // floor == [this+0x18]
    code.push(Op::END); // [ebp-0xdc] != 0
    code.push(Op::END); // [0x6c7238] != 0

    code.push(Op::END); // end floor == 1 / else

    // Empty tile confirmed: jump straight to `0x4aedfc` (tile loop advance).
    code.extend(i32c(successor));
    code.extend(local_set(crate::translate::layout::NEXT));
    code.push(Op::BR);
    code.extend(crate::wasm::leb::uleb(depth as u32 + 1));
    code.push(Op::END);
    code
}

/// Mid-function `IsoShadowSpan` (`0x4b14c7 -> 0x4b1555`) with a 0-FFI inline Wasm pre-check
/// on `HOST_FLAGS_ADDR + 0` (`pan_lod_active`). When Dynamic Pan LOD is active, loads
/// `EAX = [ebp - 0x1c]`, increments `HOST_FLAGS_ADDR + 8`, and jumps straight to `0x4b1555`
/// without crossing `env.nativeKernel(21)`.
pub(super) fn emit_iso_shadow_span_with_lod_precheck(
    successor: i32,
    depth: i32,
    nk_import: u32,
) -> Seq {
    let flags_base = abi::HOST_FLAGS_ADDR as i32;
    let pan_lod_addr = (abi::HOST_FLAGS_ADDR + abi::HOST_FLAG_PAN_LOD_OFFSET) as i32;
    let skip_cnt_addr =
        (abi::HOST_FLAGS_ADDR + abi::HOST_FLAG_LOD_SHADOW_SKIP_COUNT_OFFSET) as i32;

    let mut code = vec![Op::BLOCK, 0x40]; // br 0 -> not LOD-skipped, call nativeKernel(21)
    code.extend(guard_within(i32c(flags_base), i64c(12), 0));
    code.extend(load(i32c(pan_lod_addr), Op::I32_LOAD, 2));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(binary(reg(abi::EBP), i32c(0x24), Op::I32_LT_U));
    code.extend([Op::BR_IF, 0]);
    code.extend(guard_within(
        binary(reg(abi::EBP), i32c(0x1c), Op::I32_SUB),
        i64c(4),
        0,
    ));

    // Mirror `0x4b155e`: EAX = [ebp - 0x1c] (`color_stride_px`).
    code.extend(set_reg(
        abi::EAX,
        load(
            binary(reg(abi::EBP), i32c(0x1c), Op::I32_SUB),
            Op::I32_LOAD,
            2,
        ),
    ));
    // Increment inline shadow-skip counter at `HOST_FLAGS_ADDR + 8` (drained by `op=31`).
    code.extend(store(
        i32c(skip_cnt_addr),
        binary(load(i32c(skip_cnt_addr), Op::I32_LOAD, 2), i32c(1), Op::I32_ADD),
    ));
    code.extend(i32c(successor));
    code.extend(local_set(crate::translate::layout::NEXT));
    code.push(Op::BR);
    code.extend(crate::wasm::leb::uleb(depth as u32 + 1));
    code.push(Op::END);

    // Normal path: call `env.nativeKernel(21, 0, 0, 0)`.
    code.extend([Op::BLOCK, 0x40]);
    code.extend(i32c(21));
    code.extend(i32c(0));
    code.extend(i32c(0));
    code.extend(i32c(0));
    code.push(Op::CALL);
    code.extend(crate::wasm::leb::uleb(nk_import));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(i32c(successor));
    code.extend(local_set(crate::translate::layout::NEXT));
    code.push(Op::BR);
    code.extend(crate::wasm::leb::uleb(depth as u32 + 1));
    code.push(Op::END);
    code
}

/// Whole-function 0-FFI inline Wasm replacement for `0x4aef32` (`IsoWallFlagsRot`, 159 B).
/// Eliminates ~1,735 Wasm->Host FFI crossings/pan-frame while staying bit-exact with x86.
pub(super) fn emit_iso_wall_flags_rot_native() -> Seq {
    const L_OUT: u32 = 15;
    const L_XYZ: u32 = 16;
    const L_ROT: u32 = 17;
    const L_NEGROT: u32 = 18;
    const L_RX: u32 = 19;
    const L_RY: u32 = 20;
    const L_B0: u32 = 21;
    const L_B1: u32 = 22;
    const L_B2: u32 = 23;
    const L_B3: u32 = 24;
    const L_CNT: u32 = 25;

    let mut code = vec![Op::BLOCK, 0x40]; // br 0 -> fallback to original x86

    // Guard esp + 12 <= mem, ecx != 0, ecx + 0x88 <= mem.
    code.extend(guard_within(reg(abi::ESP), i64c(12), 0));
    code.extend(reg(abi::ECX));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(guard_within(reg(abi::ECX), i64c(0x88), 0));

    // Load args: out_ptr = [esp+4], packed_xyz = [esp+8].
    code.extend(load(
        binary(reg(abi::ESP), i32c(4), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(L_OUT));
    code.extend(load(
        binary(reg(abi::ESP), i32c(8), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(L_XYZ));
    code.extend(local_get(L_OUT));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(guard_within(local_get(L_OUT), i64c(4), 0));

    // rot = [this + 0x84], neg_rot = (0 - rot) & 3.
    code.extend(load(
        binary(reg(abi::ECX), i32c(0x84), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(L_ROT));
    code.extend(binary(
        binary(i32c(0), local_get(L_ROT), Op::I32_SUB),
        i32c(3),
        Op::I32_AND,
    ));
    code.extend(local_set(L_NEGROT));

    // slot_off = 0x68 + (((i8)(xyz >> 16)) - 1) * 4; guard 0 <= slot_off <= 0x1000.
    let z_i8 = sign_extend_i8(binary(local_get(L_XYZ), i32c(16), Op::I32_SHR_U));
    code.extend(binary(
        i32c(0x68),
        binary(binary(z_i8, i32c(1), Op::I32_SUB), i32c(2), Op::I32_SHL),
        Op::I32_ADD,
    ));
    code.extend(local_set(T2)); // T2 = slot_off
    code.extend(binary(local_get(T2), i32c(0x1000), Op::I32_GT_U));
    code.extend([Op::BR_IF, 0]);
    code.extend(guard_within(
        reg(abi::ECX),
        extend(binary(local_get(T2), i32c(4), Op::I32_ADD)),
        0,
    ));

    // Rotate (x, y) via `0x6de81c` LUT.
    code.extend(binary(local_get(L_XYZ), i32c(0xff), Op::I32_AND));
    code.extend(local_set(L_RX));
    code.extend(binary(
        binary(local_get(L_XYZ), i32c(8), Op::I32_SHR_U),
        i32c(0xff),
        Op::I32_AND,
    ));
    code.extend(local_set(L_RY));
    code.extend(emit_rot_tile_xy_lut(L_RX, L_RY, L_NEGROT, 0));

    // slot_ptr = [ecx + slot_off]; guard non-null & within 4.
    code.extend(load(
        binary(reg(abi::ECX), local_get(T2), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(T2));
    code.extend(local_get(T2));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(guard_within(local_get(T2), i64c(4), 0));

    // arr = [slot_ptr]; flat_idx = ((i8)ry << 6) + (i8)rx; guard arr != 0, flat_idx >= 0.
    code.extend(load(local_get(T2), Op::I32_LOAD, 2));
    code.extend(local_set(T2));
    code.extend(local_get(T2));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(binary(
        binary(sign_extend_i8(local_get(L_RY)), i32c(6), Op::I32_SHL),
        sign_extend_i8(local_get(L_RX)),
        Op::I32_ADD,
    ));
    code.extend(local_set(T3)); // flat_idx
    code.extend(binary(local_get(T3), i32c(0), Op::I32_LT_S));
    code.extend([Op::BR_IF, 0]);
    code.extend(guard_within(
        local_get(T2),
        binary(
            extend(binary(local_get(T3), i32c(1), Op::I32_ADD)),
            i64c(2),
            Op::I64_SHL,
        ),
        0,
    ));

    // T1 = elem_addr = arr + (flat_idx << 2); load b0..b3.
    code.extend(binary(
        local_get(T2),
        binary(local_get(T3), i32c(2), Op::I32_SHL),
        Op::I32_ADD,
    ));
    code.extend(local_set(T1));
    code.extend(load(local_get(T1), Op::I32_LOAD8_U, 0));
    code.extend(local_set(L_B0));
    code.extend(load(
        binary(local_get(T1), i32c(1), Op::I32_ADD),
        Op::I32_LOAD8_U,
        0,
    ));
    code.extend(local_set(L_B1));
    code.extend(load(
        binary(local_get(T1), i32c(2), Op::I32_ADD),
        Op::I32_LOAD8_U,
        0,
    ));
    code.extend(local_set(L_B2));
    code.extend(load(
        binary(local_get(T1), i32c(3), Op::I32_ADD),
        Op::I32_LOAD8_U,
        0,
    ));
    code.extend(local_set(L_B3));

    // count = (b0 != 0x7f) + (b2 != 0x7f).
    code.extend(binary(
        binary(local_get(L_B0), i32c(0x7f), Op::I32_NE),
        binary(local_get(L_B2), i32c(0x7f), Op::I32_NE),
        Op::I32_ADD,
    ));
    code.extend(local_set(L_CNT));

    // Rotate 2D normal vectors if `rot != 0 && count != 0`.
    code.extend(binary(
        binary(local_get(L_ROT), i32c(0), Op::I32_NE),
        binary(local_get(L_CNT), i32c(0), Op::I32_NE),
        Op::I32_AND,
    ));
    code.extend([Op::IF, 0x40]);

    // rot == 1: (b0, b1) = (-b1, b0); if count > 1: (b2, b3) = (-b3, b2)
    code.extend(binary(local_get(L_ROT), i32c(1), Op::I32_EQ));
    code.extend([Op::IF, 0x40]);
    code.extend(local_get(L_B0));
    code.extend(local_set(T1));
    code.extend(binary(i32c(0), local_get(L_B1), Op::I32_SUB));
    code.extend(local_set(L_B0));
    code.extend(local_get(T1));
    code.extend(local_set(L_B1));
    code.extend(binary(local_get(L_CNT), i32c(1), Op::I32_GT_S));
    code.extend([Op::IF, 0x40]);
    code.extend(local_get(L_B2));
    code.extend(local_set(T1));
    code.extend(binary(i32c(0), local_get(L_B3), Op::I32_SUB));
    code.extend(local_set(L_B2));
    code.extend(local_get(T1));
    code.extend(local_set(L_B3));
    code.push(Op::END);
    code.push(Op::ELSE);

    // rot == 2: negate b0, b1; if count > 1: negate b2, b3
    code.extend(binary(local_get(L_ROT), i32c(2), Op::I32_EQ));
    code.extend([Op::IF, 0x40]);
    code.extend(binary(i32c(0), local_get(L_B0), Op::I32_SUB));
    code.extend(local_set(L_B0));
    code.extend(binary(i32c(0), local_get(L_B1), Op::I32_SUB));
    code.extend(local_set(L_B1));
    code.extend(binary(local_get(L_CNT), i32c(1), Op::I32_GT_S));
    code.extend([Op::IF, 0x40]);
    code.extend(binary(i32c(0), local_get(L_B2), Op::I32_SUB));
    code.extend(local_set(L_B2));
    code.extend(binary(i32c(0), local_get(L_B3), Op::I32_SUB));
    code.extend(local_set(L_B3));
    code.push(Op::END);
    code.push(Op::ELSE);

    // rot == 3: (b0, b1) = (b1, -b0); if count > 1: (b2, b3) = (b3, -b2)
    code.extend(binary(local_get(L_ROT), i32c(3), Op::I32_EQ));
    code.extend([Op::IF, 0x40]);
    code.extend(local_get(L_B0));
    code.extend(local_set(T1));
    code.extend(local_get(L_B1));
    code.extend(local_set(L_B0));
    code.extend(binary(i32c(0), local_get(T1), Op::I32_SUB));
    code.extend(local_set(L_B1));
    code.extend(binary(local_get(L_CNT), i32c(1), Op::I32_GT_S));
    code.extend([Op::IF, 0x40]);
    code.extend(local_get(L_B2));
    code.extend(local_set(T1));
    code.extend(local_get(L_B3));
    code.extend(local_set(L_B2));
    code.extend(binary(i32c(0), local_get(T1), Op::I32_SUB));
    code.extend(local_set(L_B3));
    code.push(Op::END);
    code.push(Op::END); // rot == 3
    code.push(Op::END); // rot == 2
    code.push(Op::END); // rot == 1
    code.push(Op::END); // rot != 0 && count != 0

    // Write 4 output bytes and commit `thiscall ret 8`.
    code.extend(store_u8(local_get(L_OUT), local_get(L_B0)));
    code.extend(store_u8(
        binary(local_get(L_OUT), i32c(1), Op::I32_ADD),
        local_get(L_B1),
    ));
    code.extend(store_u8(
        binary(local_get(L_OUT), i32c(2), Op::I32_ADD),
        local_get(L_B2),
    ));
    code.extend(store_u8(
        binary(local_get(L_OUT), i32c(3), Op::I32_ADD),
        local_get(L_B3),
    ));
    code.extend(set_reg(abi::EAX, local_get(L_OUT)));
    code.extend(set_reg(
        abi::ACTUAL_RETURN,
        load(reg(abi::ESP), Op::I32_LOAD, 2),
    ));
    code.extend(set_reg(
        abi::ESP,
        binary(reg(abi::ESP), i32c(12), Op::I32_ADD),
    ));
    code.extend([Op::RETURN, Op::END]);
    code
}

/// Whole-function 0-FFI inline Wasm replacement for `0x46755a` (`IsoFloorLightLookup`, 526 B).
/// Handles the 99.94% normal-tile path directly in Wasm, pushing `u8_light * f32[0x667664]` onto
/// x87 `st(0)` (`TEB_BASE + 0x400 + ((FP_TOP - 1) & 7) * 8`), and falls back cleanly to original
/// x86 translation for rare `0xfffb` sloped/stair tiles.
pub(super) fn emit_iso_floor_light_lookup_native() -> Seq {
    const L_COORD: u32 = 15;
    const L_FLOOR: u32 = 16;
    const L_NEWTOP: u32 = 17;
    const L_ST0: u32 = 18;
    const L_WORLD: u32 = 19;
    const L_LOT: u32 = 20;
    const L_NEGROT: u32 = 21;
    const L_RX: u32 = 22;
    const L_RY: u32 = 23;
    const L_TROW: u32 = 24;
    const L_LROW: u32 = 25;

    let mut code = vec![Op::BLOCK, 0x40]; // br 0 -> fallback to original x86

    // Guard ecx != 0, esp + 12 <= mem, globals [0x6e54d8..0x6e54e0] & [0x667664].
    code.extend(reg(abi::ECX));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(guard_within(reg(abi::ESP), i64c(12), 0));
    code.extend(guard_within(i32c(0x6e54d8), i64c(8), 0));
    code.extend(guard_within(i32c(0x667664), i64c(4), 0));

    // Load coord_ptr = [esp+4], floor_arg = [esp+8].
    code.extend(load(
        binary(reg(abi::ESP), i32c(4), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(L_COORD));
    code.extend(load(
        binary(reg(abi::ESP), i32c(8), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(L_FLOOR));

    // Guard coord_ptr != 0, within(coord_ptr, 8), 0 <= floor_arg <= 16.
    code.extend(local_get(L_COORD));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(guard_within(local_get(L_COORD), i64c(8), 0));
    code.extend(binary(local_get(L_FLOOR), i32c(16), Op::I32_GT_U));
    code.extend([Op::BR_IF, 0]);

    // Compute x87 push target: new_top = (FP_TOP + 7) & 7, st0 = TEB_BASE + 0x400 + (new_top << 3).
    code.extend(binary(
        binary(reg(abi::FP_TOP), i32c(7), Op::I32_ADD),
        i32c(7),
        Op::I32_AND,
    ));
    code.extend(local_set(L_NEWTOP));
    code.extend(binary(
        binary(reg(abi::TEB_BASE), i32c(abi::FP_OFFSET), Op::I32_ADD),
        binary(local_get(L_NEWTOP), i32c(3), Op::I32_SHL),
        Op::I32_ADD,
    ));
    code.extend(local_set(L_ST0));
    code.extend(guard_within(local_get(L_ST0), i64c(8), 0));

    // Load world = [0x6e54d8], lot_root = [0x6e54dc]; guard both non-null & within bounds.
    code.extend(load(i32c(0x6e54d8), Op::I32_LOAD, 2));
    code.extend(local_set(L_WORLD));
    code.extend(load(i32c(0x6e54dc), Op::I32_LOAD, 2));
    code.extend(local_set(L_LOT));
    code.extend(local_get(L_WORLD));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(local_get(L_LOT));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(guard_within(local_get(L_WORLD), i64c(0x88), 0));

    // neg_rot = (0 - [world + 0x84]) & 3.
    code.extend(binary(
        binary(
            i32c(0),
            load(
                binary(local_get(L_WORLD), i32c(0x84), Op::I32_ADD),
                Op::I32_LOAD,
                2,
            ),
            Op::I32_SUB,
        ),
        i32c(3),
        Op::I32_AND,
    ));
    code.extend(local_set(L_NEGROT));

    // raw_x = ([coord+4] >>s 4) & 0xff, raw_y = ([coord] >>s 4) & 0xff; rotate via 0x6de81c LUT.
    code.extend(binary(
        binary(
            load(
                binary(local_get(L_COORD), i32c(4), Op::I32_ADD),
                Op::I32_LOAD,
                2,
            ),
            i32c(4),
            Op::I32_SHR_S,
        ),
        i32c(0xff),
        Op::I32_AND,
    ));
    code.extend(local_set(L_RX));
    code.extend(binary(
        binary(
            load(local_get(L_COORD), Op::I32_LOAD, 2),
            i32c(4),
            Op::I32_SHR_S,
        ),
        i32c(0xff),
        Op::I32_AND,
    ));
    code.extend(local_set(L_RY));
    code.extend(emit_rot_tile_xy_lut(L_RX, L_RY, L_NEGROT, 0));

    // Sign-extend rxi, ryi; guard >= 0.
    code.extend(sign_extend_i8(local_get(L_RX)));
    code.extend(local_set(L_RX));
    code.extend(sign_extend_i8(local_get(L_RY)));
    code.extend(local_set(L_RY));
    code.extend(binary(local_get(L_RX), i32c(0), Op::I32_LT_S));
    code.extend([Op::BR_IF, 0]);
    code.extend(binary(local_get(L_RY), i32c(0), Op::I32_LT_S));
    code.extend([Op::BR_IF, 0]);

    // Guard lot_root & this slots for floor_arg (since 0 <= floor_arg <= 16, z_i8 == floor_arg).
    code.extend(guard_within(
        local_get(L_LOT),
        extend(binary(
            i32c(0x2c),
            binary(local_get(L_FLOOR), i32c(2), Op::I32_SHL),
            Op::I32_ADD,
        )),
        0,
    ));
    code.extend(guard_within(
        reg(abi::ECX),
        extend(binary(
            i32c(0x44),
            binary(local_get(L_FLOOR), i32c(2), Op::I32_SHL),
            Op::I32_ADD,
        )),
        0,
    ));

    // t_grid = [lot_root + 0x28 + floor*4], l_grid = [this + 0x40 + floor*4].
    code.extend(load(
        binary(
            binary(local_get(L_LOT), i32c(0x28), Op::I32_ADD),
            binary(local_get(L_FLOOR), i32c(2), Op::I32_SHL),
            Op::I32_ADD,
        ),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(L_TROW));
    code.extend(load(
        binary(
            binary(reg(abi::ECX), i32c(0x40), Op::I32_ADD),
            binary(local_get(L_FLOOR), i32c(2), Op::I32_SHL),
            Op::I32_ADD,
        ),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(L_LROW));
    code.extend(local_get(L_TROW));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(local_get(L_LROW));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(guard_within(local_get(L_TROW), i64c(0x10), 0));
    code.extend(guard_within(local_get(L_LROW), i64c(0x10), 0));

    // t_rows = [t_grid + 0x0c], l_rows = [l_grid + 0x0c].
    code.extend(load(
        binary(local_get(L_TROW), i32c(0x0c), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(L_TROW));
    code.extend(load(
        binary(local_get(L_LROW), i32c(0x0c), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(L_LROW));
    code.extend(local_get(L_TROW));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(local_get(L_LROW));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    let rx_need = binary(
        extend(binary(local_get(L_RX), i32c(1), Op::I32_ADD)),
        i64c(2),
        Op::I64_SHL,
    );
    code.extend(guard_within(local_get(L_TROW), rx_need.clone(), 0));
    code.extend(guard_within(local_get(L_LROW), rx_need, 0));

    // t_row = [t_rows + rx*4], l_row = [l_rows + rx*4].
    code.extend(load(
        binary(
            local_get(L_TROW),
            binary(local_get(L_RX), i32c(2), Op::I32_SHL),
            Op::I32_ADD,
        ),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(L_TROW));
    code.extend(load(
        binary(
            local_get(L_LROW),
            binary(local_get(L_RX), i32c(2), Op::I32_SHL),
            Op::I32_ADD,
        ),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(L_LROW));
    code.extend(local_get(L_TROW));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(local_get(L_LROW));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(guard_within(
        local_get(L_TROW),
        binary(
            extend(binary(local_get(L_RY), i32c(1), Op::I32_ADD)),
            i64c(1),
            Op::I64_SHL,
        ),
        0,
    ));
    code.extend(guard_within(
        local_get(L_LROW),
        extend(binary(local_get(L_RY), i32c(1), Op::I32_ADD)),
        0,
    ));

    // Check tile_type != 0xfffb (rare sloped/stair tile falls back cleanly to x86).
    code.extend(binary(
        load(
            binary(
                local_get(L_TROW),
                binary(local_get(L_RY), i32c(1), Op::I32_SHL),
                Op::I32_ADD,
            ),
            Op::I32_LOAD16_U,
            1,
        ),
        i32c(0xfffb),
        Op::I32_EQ,
    ));
    code.extend([Op::BR_IF, 0]);

    // Compute `f64(u8[l_row + ry]) * f64(f32[0x667664])`, store to x87 `st(0)`, commit FP_TOP & return.
    code.extend(local_get(L_ST0));
    code.extend(load(
        binary(local_get(L_LROW), local_get(L_RY), Op::I32_ADD),
        Op::I32_LOAD8_U,
        0,
    ));
    code.push(Op::F64_CONVERT_I32_S);
    code.extend(load_f32_as_f64(i32c(0x667664)));
    code.push(Op::F64_MUL);
    code.extend([Op::F64_STORE, 3, 0]);

    code.extend(set_reg(abi::FP_TOP, local_get(L_NEWTOP)));
    code.extend(set_reg(
        abi::ACTUAL_RETURN,
        load(reg(abi::ESP), Op::I32_LOAD, 2),
    ));
    code.extend(set_reg(
        abi::ESP,
        binary(reg(abi::ESP), i32c(12), Op::I32_ADD),
    ));
    code.extend([Op::RETURN, Op::END]);
    code
}

/// Whole-function 0-FFI inline Wasm replacement for `0x4a9e60` (`IsoTileToScreen`, 375 B).
/// Eliminates SEH, global zoom save/restore, and FFI while staying bit-exact with x86.
pub(super) fn emit_iso_tile_to_screen_native() -> Seq {
    const L_OUT: u32 = 15;
    const L_X: u32 = 16;
    const L_Y: u32 = 17;
    const L_Z: u32 = 18;
    const L_ZOOM: u32 = 19;
    const L_OPT_ALT: u32 = 20;
    const L_ALT: u32 = 21;
    const L_CAMX: u32 = 22;
    const L_CAMY: u32 = 23;
    const L_RX: u32 = 24;
    const L_RY: u32 = 25;
    const L_NEGROT: u32 = 26;
    const L_ROT: u32 = 27;

    let mut code = vec![Op::BLOCK, 0x40]; // br 0 -> fallback to original x86

    // Guard ecx != 0, esp + 28 <= mem, globals [0x6f0080..+12] & [0x6e54d8..+4].
    code.extend(reg(abi::ECX));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(guard_within(reg(abi::ESP), i64c(28), 0));
    code.extend(guard_within(i32c(0x6f0080), i64c(12), 0));
    code.extend(guard_within(i32c(0x6e54d8), i64c(4), 0));

    // Load stack args: out_ptr, x(i8), y(i8), z(i8), zoom_arg, opt_alt_ptr.
    code.extend(load(
        binary(reg(abi::ESP), i32c(4), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(L_OUT));
    code.extend(load(
        binary(reg(abi::ESP), i32c(8), Op::I32_ADD),
        Op::I32_LOAD8_S,
        0,
    ));
    code.extend(local_set(L_X));
    code.extend(load(
        binary(reg(abi::ESP), i32c(12), Op::I32_ADD),
        Op::I32_LOAD8_S,
        0,
    ));
    code.extend(local_set(L_Y));
    code.extend(load(
        binary(reg(abi::ESP), i32c(16), Op::I32_ADD),
        Op::I32_LOAD8_S,
        0,
    ));
    code.extend(local_set(L_Z));
    code.extend(load(
        binary(reg(abi::ESP), i32c(20), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(L_ZOOM));
    code.extend(load(
        binary(reg(abi::ESP), i32c(24), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(L_OPT_ALT));

    code.extend(local_get(L_OUT));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(guard_within(local_get(L_OUT), i64c(4), 0));

    // Resolve `L_ALT` (u8 terrain altitude at tile corner 1).
    code.extend(local_get(L_OPT_ALT));
    code.extend([Op::IF, 0x40]); // depth +1 (fallback = br 1)
    code.extend(guard_within(local_get(L_OPT_ALT), i64c(1), 1));
    code.extend(load(local_get(L_OPT_ALT), Op::I32_LOAD8_U, 0));
    code.extend(local_set(L_ALT));
    code.push(Op::ELSE); // opt_alt_ptr == NULL (depth +1, fallback = br 1)
    code.extend(load(i32c(0x6e54d8), Op::I32_LOAD, 2));
    code.extend(local_set(T2)); // T2 = world
    code.extend(local_get(T2));
    code.extend([Op::I32_EQZ, Op::BR_IF, 1]);
    code.extend(guard_within(local_get(T2), i64c(0x88), 1));

    // Check bounds: min_x = [world+0x70]+1, max_x = [world+0x74]-1, min_y = [world+0x78]+1, max_y = [world+0x7c]-1.
    let oob_x_lo = binary(
        local_get(L_X),
        binary(
            load(
                binary(local_get(T2), i32c(0x70), Op::I32_ADD),
                Op::I32_LOAD,
                2,
            ),
            i32c(1),
            Op::I32_ADD,
        ),
        Op::I32_LT_S,
    );
    let oob_x_hi = binary(
        local_get(L_X),
        binary(
            load(
                binary(local_get(T2), i32c(0x74), Op::I32_ADD),
                Op::I32_LOAD,
                2,
            ),
            i32c(1),
            Op::I32_SUB,
        ),
        Op::I32_GT_S,
    );
    let oob_y_lo = binary(
        local_get(L_Y),
        binary(
            load(
                binary(local_get(T2), i32c(0x78), Op::I32_ADD),
                Op::I32_LOAD,
                2,
            ),
            i32c(1),
            Op::I32_ADD,
        ),
        Op::I32_LT_S,
    );
    let oob_y_hi = binary(
        local_get(L_Y),
        binary(
            load(
                binary(local_get(T2), i32c(0x7c), Op::I32_ADD),
                Op::I32_LOAD,
                2,
            ),
            i32c(1),
            Op::I32_SUB,
        ),
        Op::I32_GT_S,
    );
    code.extend(binary(
        binary(oob_x_lo, oob_x_hi, Op::I32_OR),
        binary(oob_y_lo, oob_y_hi, Op::I32_OR),
        Op::I32_OR,
    ));
    code.extend([Op::IF, 0x40]); // depth +2 (fallback = br 2)
    code.extend(i32c(0));
    code.extend(local_set(L_ALT));
    code.push(Op::ELSE); // in-bounds: read byte 1 of rotated altitude quad (`0x4796d9`)
    code.extend(load(
        binary(local_get(T2), i32c(0x84), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(L_ROT));
    code.extend(binary(local_get(L_ROT), i32c(4), Op::I32_GE_U));
    code.extend([Op::BR_IF, 2]);
    code.extend(binary(
        binary(i32c(0), local_get(L_ROT), Op::I32_SUB),
        i32c(3),
        Op::I32_AND,
    ));
    code.extend(local_set(L_NEGROT));
    code.extend(binary(local_get(L_X), i32c(0xff), Op::I32_AND));
    code.extend(local_set(L_RX));
    code.extend(binary(local_get(L_Y), i32c(0xff), Op::I32_AND));
    code.extend(local_set(L_RY));
    code.extend(emit_rot_tile_xy_lut(L_RX, L_RY, L_NEGROT, 2));

    code.extend(sign_extend_i8(local_get(L_RX)));
    code.extend(local_set(L_RX));
    code.extend(sign_extend_i8(local_get(L_RY)));
    code.extend(local_set(L_RY));
    code.extend(binary(local_get(L_RX), i32c(0), Op::I32_LT_S));
    code.extend([Op::BR_IF, 2]);
    code.extend(binary(local_get(L_RY), i32c(0), Op::I32_LT_S));
    code.extend([Op::BR_IF, 2]);

    // grid = [world + 0x14]; rows = [grid + 0x0c]; row = [rows + rx*4]; quad = row + ry*4.
    code.extend(load(
        binary(local_get(T2), i32c(0x14), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(T2));
    code.extend(local_get(T2));
    code.extend([Op::I32_EQZ, Op::BR_IF, 2]);
    code.extend(guard_within(local_get(T2), i64c(0x10), 2));
    code.extend(load(
        binary(local_get(T2), i32c(0x0c), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(T2));
    code.extend(local_get(T2));
    code.extend([Op::I32_EQZ, Op::BR_IF, 2]);
    code.extend(guard_within(
        local_get(T2),
        binary(
            extend(binary(local_get(L_RX), i32c(1), Op::I32_ADD)),
            i64c(2),
            Op::I64_SHL,
        ),
        2,
    ));
    code.extend(load(
        binary(
            local_get(T2),
            binary(local_get(L_RX), i32c(2), Op::I32_SHL),
            Op::I32_ADD,
        ),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(T2));
    code.extend(local_get(T2));
    code.extend([Op::I32_EQZ, Op::BR_IF, 2]);
    code.extend(guard_within(
        local_get(T2),
        binary(
            extend(binary(local_get(L_RY), i32c(1), Op::I32_ADD)),
            i64c(2),
            Op::I64_SHL,
        ),
        2,
    ));
    // T3 = perm1 = u8[0x6c4eac + rot*4 + 1]; guard within & perm1 < 4.
    code.extend(binary(
        i32c(0x6c4ead),
        binary(local_get(L_ROT), i32c(2), Op::I32_SHL),
        Op::I32_ADD,
    ));
    code.extend(local_set(T3));
    code.extend(guard_within(local_get(T3), i64c(1), 2));
    code.extend(load(local_get(T3), Op::I32_LOAD8_U, 0));
    code.extend(local_set(T3));
    code.extend(binary(local_get(T3), i32c(4), Op::I32_GE_U));
    code.extend([Op::BR_IF, 2]);
    // L_ALT = u8[row + ry*4 + perm1].
    code.extend(load(
        binary(
            binary(
                local_get(T2),
                binary(local_get(L_RY), i32c(2), Op::I32_SHL),
                Op::I32_ADD,
            ),
            local_get(T3),
            Op::I32_ADD,
        ),
        Op::I32_LOAD8_U,
        0,
    ));
    code.extend(local_set(L_ALT));
    code.push(Op::END); // end oob / in-bounds
    code.push(Op::END); // end opt_alt != 0 / else

    // Load global cam_x, cam_y, cur_zoom and adjust if zoom_arg != cur_zoom.
    code.extend(load(i32c(0x6f0080), Op::I32_LOAD, 2));
    code.extend(local_set(L_CAMX));
    code.extend(load(i32c(0x6f0084), Op::I32_LOAD, 2));
    code.extend(local_set(L_CAMY));
    code.extend(load(i32c(0x6f0088), Op::I32_LOAD, 2));
    code.extend(local_set(T1)); // cur_zoom
    code.extend(binary(local_get(L_ZOOM), local_get(T1), Op::I32_NE));
    code.extend([Op::IF, 0x40]); // depth +1 (fallback = br 1)
    code.extend(binary(local_get(T1), local_get(L_ZOOM), Op::I32_SUB));
    code.extend(local_set(T2)); // diff = cur_zoom - zoom_arg
    code.extend(binary(local_get(T2), i32c(0), Op::I32_GT_S));
    code.extend([Op::IF, 0x40]); // depth +2 (fallback = br 2)
    code.extend(binary(local_get(T2), i32c(31), Op::I32_GE_S));
    code.extend([Op::BR_IF, 2]);
    code.extend(binary(i32c(1), local_get(T2), Op::I32_SHL));
    code.extend(local_set(T3)); // div = 1 << diff (2..=2^30, cannot trap)
    code.extend(binary(local_get(L_CAMX), local_get(T3), Op::I32_DIV_S));
    code.extend(local_set(L_CAMX));
    code.extend(binary(local_get(L_CAMY), local_get(T3), Op::I32_DIV_S));
    code.extend(local_set(L_CAMY));
    code.push(Op::ELSE);
    code.extend(binary(
        i32c(1),
        binary(i32c(0), local_get(T2), Op::I32_SUB),
        Op::I32_SHL,
    ));
    code.extend(local_set(T3)); // mul = 1 << (-diff & 31)
    code.extend(binary(local_get(L_CAMX), local_get(T3), Op::I32_MUL));
    code.extend(local_set(L_CAMX));
    code.extend(binary(local_get(L_CAMY), local_get(T3), Op::I32_MUL));
    code.extend(local_set(L_CAMY));
    code.push(Op::END);
    code.push(Op::END);

    // floor_h = [this + (0x4c - zoom) * 4]; guard floor_idx < 0x100 & within.
    code.extend(binary(i32c(0x4c), local_get(L_ZOOM), Op::I32_SUB));
    code.extend(local_set(T1));
    code.extend(binary(local_get(T1), i32c(0x100), Op::I32_GE_U));
    code.extend([Op::BR_IF, 0]);
    code.extend(guard_within(
        reg(abi::ECX),
        binary(
            extend(binary(local_get(T1), i32c(1), Op::I32_ADD)),
            i64c(2),
            Op::I64_SHL,
        ),
        0,
    ));
    code.extend(load(
        binary(
            reg(abi::ECX),
            binary(local_get(T1), i32c(2), Op::I32_SHL),
            Op::I32_ADD,
        ),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(T1)); // floor_h

    // sx = (x - y) * (8 << zoom) + cam_x
    code.extend(binary(
        binary(
            binary(local_get(L_X), local_get(L_Y), Op::I32_SUB),
            binary(i32c(8), local_get(L_ZOOM), Op::I32_SHL),
            Op::I32_MUL,
        ),
        local_get(L_CAMX),
        Op::I32_ADD,
    ));
    code.extend(local_set(T2)); // sx

    // sy = (x + y) * (4 << zoom) + cam_y - floor_h * (z - 1) - (alt << (zoom + 1))
    code.extend(binary(
        binary(
            binary(
                binary(
                    binary(local_get(L_X), local_get(L_Y), Op::I32_ADD),
                    binary(i32c(4), local_get(L_ZOOM), Op::I32_SHL),
                    Op::I32_MUL,
                ),
                local_get(L_CAMY),
                Op::I32_ADD,
            ),
            binary(
                local_get(T1),
                binary(local_get(L_Z), i32c(1), Op::I32_SUB),
                Op::I32_MUL,
            ),
            Op::I32_SUB,
        ),
        binary(
            local_get(L_ALT),
            binary(local_get(L_ZOOM), i32c(1), Op::I32_ADD),
            Op::I32_SHL,
        ),
        Op::I32_SUB,
    ));
    code.extend(local_set(T3)); // sy

    // Store packed `(sy & 0xffff) | ((sx & 0xffff) << 16)` to `*out_ptr` and return.
    code.extend(store(
        local_get(L_OUT),
        binary(
            binary(local_get(T3), i32c(0xffff), Op::I32_AND),
            binary(local_get(T2), i32c(16), Op::I32_SHL),
            Op::I32_OR,
        ),
    ));
    code.extend(set_reg(abi::EAX, local_get(L_OUT)));
    code.extend(set_reg(
        abi::ACTUAL_RETURN,
        load(reg(abi::ESP), Op::I32_LOAD, 2),
    ));
    code.extend(set_reg(
        abi::ESP,
        binary(reg(abi::ESP), i32c(28), Op::I32_ADD),
    ));
    code.extend([Op::RETURN, Op::END]);
    code
}

/// Whole-function 0-FFI inline Wasm replacement for `0x4b97eb` (`IsoPosSetupAndProject`, 88 B).
/// Inlines world-pos setup + `0x478f70` bilinear terrain height + `0x4b99c2` DrawContext
/// projection (including `0x4a9fd7` vtable-checked subtile projection & `0x4c9e4d` screen-Y/Z)
/// with zero FFI crossings and atomic commit (zero guest memory writes on fallback).
pub(super) fn emit_iso_pos_setup_and_project_native() -> Seq {
    const L_POS: u32 = 15;
    const L_COORD: u32 = 16;
    const L_FLOOR: u32 = 17;
    const L_CTX: u32 = 18;
    const L_OPT_ALT: u32 = 19;
    const L_ZOOM: u32 = 20;
    const L_SUBX: u32 = 21;
    const L_SUBY: u32 = 22;
    const L_NEWSX: u32 = 23;
    const L_NEWSY: u32 = 24;
    const L_SCRY: u32 = 25; // holds `flag_3_1_clear` until step 8
    const L_ZVAL: u32 = 26;
    const L_ZOBJ: u32 = 27;

    // f64 locals (40..=45, inside FP_LOCALS)
    const L_FX: u32 = 40;
    const L_FY: u32 = 41;
    const L_FZ: u32 = 42;
    const L_CHALF: u32 = 43;
    const L_SCALED_Z: u32 = 44;
    const L_H: u32 = 45;

    let mut code = vec![Op::BLOCK, 0x40]; // br 0 -> fallback to original x86 (no writes performed)

    // 1. Validate inputs & global constant addresses upfront.
    code.extend(reg(abi::ECX));
    code.extend(local_set(L_POS));
    code.extend(local_get(L_POS));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(guard_within(reg(abi::ESP), i64c(20), 0));
    code.extend(guard_within(local_get(L_POS), i64c(0x18), 0));

    code.extend(load(
        binary(reg(abi::ESP), i32c(4), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(L_COORD));
    code.extend(load(
        binary(reg(abi::ESP), i32c(8), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(L_FLOOR));
    code.extend(load(
        binary(reg(abi::ESP), i32c(12), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(L_CTX));
    code.extend(load(
        binary(reg(abi::ESP), i32c(16), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(L_OPT_ALT));

    code.extend(local_get(L_COORD));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(local_get(L_CTX));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(guard_within(local_get(L_COORD), i64c(8), 0));
    code.extend(guard_within(local_get(L_CTX), i64c(0x68), 0));
    code.extend(disjoint(
        local_get(L_COORD),
        i32c(8),
        local_get(L_POS),
        i32c(0x18),
    ));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // Guard static globals and lazy-init flags (`0x703e88` and `0x703e98`).
    code.extend(guard_within(i32c(0x6e54d8), i64c(8), 0));
    code.extend(guard_within(i32c(0x6f0080), i64c(12), 0));
    code.extend(guard_within(i32c(0x666578), i64c(4), 0));
    code.extend(guard_within(i32c(0x667278), i64c(4), 0));
    code.extend(guard_within(i32c(0x66881c), i64c(4), 0));
    code.extend(guard_within(i32c(0x668984), i64c(4), 0));
    code.extend(guard_within(i32c(0x67343c), i64c(4), 0));
    code.extend(guard_within(i32c(0x703e88), i64c(8), 0));
    code.extend(guard_within(i32c(0x703e98), i64c(8), 0));
    code.extend(binary(
        load(i32c(0x703e88), Op::I32_LOAD8_U, 0),
        i32c(1),
        Op::I32_AND,
    ));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(binary(
        load(i32c(0x703e98), Op::I32_LOAD8_U, 0),
        i32c(1),
        Op::I32_AND,
    ));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // 2. Load `cx = [coord+4]`, `cy = [coord]`, compute f32-rounded `L_FX`, `L_FY`, and `L_CHALF`.
    code.extend(load(
        binary(local_get(L_COORD), i32c(4), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(T1)); // cx
    code.extend(load(local_get(L_COORD), Op::I32_LOAD, 2));
    code.extend(local_set(T2)); // cy

    let mut fx_expr = local_get(T1);
    fx_expr.push(Op::F64_CONVERT_I32_S);
    code.extend(f64_round_f32(fx_expr));
    code.extend(local_set(L_FX));

    let mut fy_expr = local_get(T2);
    fy_expr.push(Op::F64_CONVERT_I32_S);
    code.extend(f64_round_f32(fy_expr));
    code.extend(local_set(L_FY));

    code.extend(load_f32_as_f64(i32c(0x666578)));
    code.extend(local_set(L_CHALF));

    // L_SCRY temporarily holds `flag_3_1_clear = ([draw_ctx + 0x64] & 1) == 0`.
    code.extend(binary(
        load(
            binary(local_get(L_CTX), i32c(0x64), Op::I32_ADD),
            Op::I32_LOAD,
            2,
        ),
        i32c(1),
        Op::I32_AND,
    ));
    code.push(Op::I32_EQZ);
    code.extend(local_set(L_SCRY));

    // 3. Compute `L_FZ` (exact f32-rounded f64): 0.0 / opt_alt / `0x478f70` bilinear terrain height.
    code.extend(local_get(L_SCRY));
    code.extend([Op::I32_EQZ, Op::IF, 0x40]); // depth +1
    code.extend(f64c(0.0));
    code.extend(local_set(L_FZ));
    code.push(Op::ELSE);
    code.extend(binary(local_get(L_OPT_ALT), i32c(-1), Op::I32_NE));
    code.extend([Op::IF, 0x40]); // depth +2
    let mut opt_f = local_get(L_OPT_ALT);
    opt_f.push(Op::F64_CONVERT_I32_S);
    code.extend(f64_round_f32(opt_f));
    code.extend(local_set(L_FZ));
    code.push(Op::ELSE); // `0x478f70` terrain_altitude_at_coord (depth +2 -> fallback = br 2)
    // tx = (i8)(cx >>s 4), ty = (i8)(cy >>s 4); guard tx >= 0 && ty >= 0.
    code.extend(sign_extend_i8(binary(local_get(T1), i32c(4), Op::I32_SHR_S)));
    code.extend(local_set(A)); // tx
    code.extend(sign_extend_i8(binary(local_get(T2), i32c(4), Op::I32_SHR_S)));
    code.extend(local_set(B)); // ty
    code.extend(binary(local_get(A), i32c(0), Op::I32_LT_S));
    code.extend([Op::BR_IF, 2]);
    code.extend(binary(local_get(B), i32c(0), Op::I32_LT_S));
    code.extend([Op::BR_IF, 2]);

    // lot_root = [0x6e54dc] -> grid = [lot + 0x14] -> rows = [grid + 0x0c] -> row = [rows + tx*4] -> quad = row + ty*4.
    code.extend(load(i32c(0x6e54dc), Op::I32_LOAD, 2));
    code.extend(local_set(T3));
    code.extend(local_get(T3));
    code.extend([Op::I32_EQZ, Op::BR_IF, 2]);
    code.extend(guard_within(local_get(T3), i64c(0x18), 2));
    code.extend(load(
        binary(local_get(T3), i32c(0x14), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(T3));
    code.extend(local_get(T3));
    code.extend([Op::I32_EQZ, Op::BR_IF, 2]);
    code.extend(guard_within(local_get(T3), i64c(0x10), 2));
    code.extend(load(
        binary(local_get(T3), i32c(0x0c), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(T3));
    code.extend(local_get(T3));
    code.extend([Op::I32_EQZ, Op::BR_IF, 2]);
    code.extend(guard_within(
        local_get(T3),
        binary(
            extend(binary(local_get(A), i32c(1), Op::I32_ADD)),
            i64c(2),
            Op::I64_SHL,
        ),
        2,
    ));
    code.extend(load(
        binary(
            local_get(T3),
            binary(local_get(A), i32c(2), Op::I32_SHL),
            Op::I32_ADD,
        ),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(T3));
    code.extend(local_get(T3));
    code.extend([Op::I32_EQZ, Op::BR_IF, 2]);
    code.extend(guard_within(
        local_get(T3),
        binary(
            extend(binary(local_get(B), i32c(1), Op::I32_ADD)),
            i64c(2),
            Op::I64_SHL,
        ),
        2,
    ));
    code.extend(binary(
        local_get(T3),
        binary(local_get(B), i32c(2), Op::I32_SHL),
        Op::I32_ADD,
    ));
    code.extend(local_set(T3)); // quad_addr

    // A = fx_i = cx & 0xf, B = fy_i = cy & 0xf.
    code.extend(binary(local_get(T1), i32c(0xf), Op::I32_AND));
    code.extend(local_set(A));
    code.extend(binary(local_get(T2), i32c(0xf), Op::I32_AND));
    code.extend(local_set(B));

    // RES = b1 = u8[quad + 1]; L_SCALED_Z = c_16th = f64(f32[0x667278]); L_H = f64(b1).
    code.extend(load(
        binary(local_get(T3), i32c(1), Op::I32_ADD),
        Op::I32_LOAD8_U,
        0,
    ));
    code.extend(local_set(RES));
    code.extend(load_f32_as_f64(i32c(0x667278)));
    code.extend(local_set(L_SCALED_Z));
    code.extend(local_get(RES));
    code.push(Op::F64_CONVERT_I32_S);
    code.extend(local_set(L_H));

    // fx_i == fy_i
    code.extend(binary(local_get(A), local_get(B), Op::I32_EQ));
    code.extend([Op::IF, 0x40]);
    let mut d31 = binary(
        load(
            binary(local_get(T3), i32c(3), Op::I32_ADD),
            Op::I32_LOAD8_U,
            0,
        ),
        local_get(RES),
        Op::I32_SUB,
    );
    d31.push(Op::F64_CONVERT_I32_S);
    let mut fx_d = local_get(A);
    fx_d.push(Op::F64_CONVERT_I32_S);
    code.extend(f64_round_f32(binary(
        local_get(L_H),
        binary(binary(d31, fx_d, Op::F64_MUL), local_get(L_SCALED_Z), Op::F64_MUL),
        Op::F64_ADD,
    )));
    code.extend(local_set(L_FZ));
    code.push(Op::ELSE);
    // fx_i > fy_i
    code.extend(binary(local_get(A), local_get(B), Op::I32_GT_S));
    code.extend([Op::IF, 0x40]);
    // FTMP = t1 = f64(b2 - b1) * f64(fx) * c_16th
    let mut d21 = binary(
        load(
            binary(local_get(T3), i32c(2), Op::I32_ADD),
            Op::I32_LOAD8_U,
            0,
        ),
        local_get(RES),
        Op::I32_SUB,
    );
    d21.push(Op::F64_CONVERT_I32_S);
    let mut fx_d2 = local_get(A);
    fx_d2.push(Op::F64_CONVERT_I32_S);
    code.extend(binary(
        binary(d21, fx_d2.clone(), Op::F64_MUL),
        local_get(L_SCALED_Z),
        Op::F64_MUL,
    ));
    code.extend(local_set(FTMP)); // t1
    // t2 = f64(b3 - b1) * f64(fx) * c_16th
    let mut d31_2 = binary(
        load(
            binary(local_get(T3), i32c(3), Op::I32_ADD),
            Op::I32_LOAD8_U,
            0,
        ),
        local_get(RES),
        Op::I32_SUB,
    );
    d31_2.push(Op::F64_CONVERT_I32_S);
    let t2_expr = binary(
        binary(d31_2, fx_d2.clone(), Op::F64_MUL),
        local_get(L_SCALED_Z),
        Op::F64_MUL,
    );
    let mut fy_d = local_get(B);
    fy_d.push(Op::F64_CONVERT_I32_S);
    let interp = binary(
        binary(
            binary(
                binary(t2_expr, local_get(FTMP), Op::F64_SUB),
                fy_d,
                Op::F64_MUL,
            ),
            fx_d2,
            Op::F64_DIV,
        ),
        local_get(FTMP),
        Op::F64_ADD,
    );
    code.extend(f64_round_f32(binary(interp, local_get(L_H), Op::F64_ADD)));
    code.extend(local_set(L_FZ));
    code.push(Op::ELSE);
    // fx_i < fy_i
    let mut d01 = binary(
        load(local_get(T3), Op::I32_LOAD8_U, 0),
        local_get(RES),
        Op::I32_SUB,
    );
    d01.push(Op::F64_CONVERT_I32_S);
    let mut fy_d2 = local_get(B);
    fy_d2.push(Op::F64_CONVERT_I32_S);
    code.extend(binary(
        binary(d01, fy_d2.clone(), Op::F64_MUL),
        local_get(L_SCALED_Z),
        Op::F64_MUL,
    ));
    code.extend(local_set(FTMP)); // t1
    let mut d31_3 = binary(
        load(
            binary(local_get(T3), i32c(3), Op::I32_ADD),
            Op::I32_LOAD8_U,
            0,
        ),
        local_get(RES),
        Op::I32_SUB,
    );
    d31_3.push(Op::F64_CONVERT_I32_S);
    let t2_expr2 = binary(
        binary(d31_3, fy_d2.clone(), Op::F64_MUL),
        local_get(L_SCALED_Z),
        Op::F64_MUL,
    );
    let mut fx_d3 = local_get(A);
    fx_d3.push(Op::F64_CONVERT_I32_S);
    let interp2 = binary(
        binary(
            binary(
                binary(t2_expr2, local_get(FTMP), Op::F64_SUB),
                fx_d3,
                Op::F64_MUL,
            ),
            fy_d2,
            Op::F64_DIV,
        ),
        local_get(FTMP),
        Op::F64_ADD,
    );
    code.extend(f64_round_f32(binary(interp2, local_get(L_H), Op::F64_ADD)));
    code.extend(local_set(L_FZ));
    code.push(Op::END); // fx > fy
    code.push(Op::END); // fx == fy
    code.push(Op::END); // opt_alt != -1
    code.push(Op::END); // !flag_3_1_clear

    // 4. Compute `L_SUBX`, `L_SUBY`, `L_ZOOM`, and validate `L_FZ` is finite.
    code.extend(binary(local_get(L_FX), local_get(L_CHALF), Op::F64_ADD));
    code.extend(local_set(FTMP));
    code.extend(guard_f64_range(FTMP, -2.0e9, 2.0e9, 0));
    code.extend(local_get(FTMP));
    code.push(Op::I32_TRUNC_F64_S);
    code.extend(local_set(L_SUBX));

    code.extend(binary(local_get(L_FY), local_get(L_CHALF), Op::F64_ADD));
    code.extend(local_set(FTMP));
    code.extend(guard_f64_range(FTMP, -2.0e9, 2.0e9, 0));
    code.extend(local_get(FTMP));
    code.push(Op::I32_TRUNC_F64_S);
    code.extend(local_set(L_SUBY));

    code.extend(guard_f64_finite(L_FZ, 0));
    code.extend(load(
        binary(local_get(L_CTX), i32c(0x20), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(L_ZOOM));

    // 5. Compute `(L_NEWSX, L_NEWSY)` depending on `L_SCRY` (`flag_3_1_clear`).
    code.extend(local_get(L_SCRY));
    code.extend([Op::IF, 0x40]); // depth +1 (fallback = br 1)

    // 5a. Rotate `(L_SUBX, L_SUBY)` by `world.rot` around `0x400`.
    code.extend(load(i32c(0x6e54d8), Op::I32_LOAD, 2));
    code.extend(local_set(T1)); // world
    code.extend(local_get(T1));
    code.extend([Op::I32_EQZ, Op::BR_IF, 1]);
    code.extend(guard_within(local_get(T1), i64c(0x88), 1));
    code.extend(load(
        binary(local_get(T1), i32c(0x84), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(T1)); // rot
    code.extend(binary(local_get(T1), i32c(1), Op::I32_EQ));
    code.extend([Op::IF, 0x40]);
    code.extend(local_get(L_SUBX));
    code.extend(local_set(T2));
    code.extend(binary(i32c(0x400), local_get(L_SUBY), Op::I32_SUB));
    code.extend(local_set(L_SUBX));
    code.extend(local_get(T2));
    code.extend(local_set(L_SUBY));
    code.push(Op::ELSE);
    code.extend(binary(local_get(T1), i32c(2), Op::I32_EQ));
    code.extend([Op::IF, 0x40]);
    code.extend(binary(i32c(0x400), local_get(L_SUBX), Op::I32_SUB));
    code.extend(local_set(L_SUBX));
    code.extend(binary(i32c(0x400), local_get(L_SUBY), Op::I32_SUB));
    code.extend(local_set(L_SUBY));
    code.push(Op::ELSE);
    code.extend(binary(local_get(T1), i32c(3), Op::I32_EQ));
    code.extend([Op::IF, 0x40]);
    code.extend(local_get(L_SUBY));
    code.extend(local_set(T2));
    code.extend(binary(i32c(0x400), local_get(L_SUBX), Op::I32_SUB));
    code.extend(local_set(L_SUBY));
    code.extend(local_get(T2));
    code.extend(local_set(L_SUBX));
    code.push(Op::END);
    code.push(Op::END);
    code.push(Op::END);

    // Compute `alt_u8` (`L_ZVAL` temp) = `(i32)(L_FZ + c_half) & 0xff`.
    code.extend(binary(local_get(L_FZ), local_get(L_CHALF), Op::F64_ADD));
    code.extend(local_set(FTMP));
    code.extend(guard_f64_range(FTMP, -2.0e9, 2.0e9, 1));
    code.extend(local_get(FTMP));
    code.push(Op::I32_TRUNC_F64_S);
    code.extend(i32c(0xff));
    code.push(Op::I32_AND);
    code.extend(local_set(L_ZVAL)); // alt_u8

    // Guard `viewer = [draw_ctx + 0x18]` and `[viewer[0]] == 0x4a9fd7`.
    code.extend(load(
        binary(local_get(L_CTX), i32c(0x18), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(L_ZOBJ)); // viewer temp
    code.extend(local_get(L_ZOBJ));
    code.extend([Op::I32_EQZ, Op::BR_IF, 1]);
    code.extend(guard_within(local_get(L_ZOBJ), i64c(0x60), 1));
    code.extend(load(local_get(L_ZOBJ), Op::I32_LOAD, 2));
    code.extend(local_set(T1)); // vtbl
    code.extend(local_get(T1));
    code.extend([Op::I32_EQZ, Op::BR_IF, 1]);
    code.extend(guard_within(local_get(T1), i64c(4), 1));
    code.extend(binary(
        load(local_get(T1), Op::I32_LOAD, 2),
        i32c(0x4a9fd7),
        Op::I32_NE,
    ));
    code.extend([Op::BR_IF, 1]);

    // Inline `iso_subtile_to_screen_compute` with `opt_alt_override = Some(alt_u8)`:
    // Adjust `(cam_x, cam_y)` into `(A, B)` if `L_ZOOM != cur_zoom`.
    code.extend(load(i32c(0x6f0080), Op::I32_LOAD, 2));
    code.extend(local_set(A)); // cam_x
    code.extend(load(i32c(0x6f0084), Op::I32_LOAD, 2));
    code.extend(local_set(B)); // cam_y
    code.extend(load(i32c(0x6f0088), Op::I32_LOAD, 2));
    code.extend(local_set(T1)); // cur_zoom
    code.extend(binary(local_get(L_ZOOM), local_get(T1), Op::I32_NE));
    code.extend([Op::IF, 0x40]); // depth +2 (fallback = br 2)
    code.extend(binary(local_get(T1), local_get(L_ZOOM), Op::I32_SUB));
    code.extend(local_set(T2));
    code.extend(binary(local_get(T2), i32c(0), Op::I32_GT_S));
    code.extend([Op::IF, 0x40]); // depth +3 (fallback = br 3)
    code.extend(binary(local_get(T2), i32c(31), Op::I32_GE_S));
    code.extend([Op::BR_IF, 3]);
    code.extend(binary(i32c(1), local_get(T2), Op::I32_SHL));
    code.extend(local_set(T3));
    code.extend(binary(local_get(A), local_get(T3), Op::I32_DIV_S));
    code.extend(local_set(A));
    code.extend(binary(local_get(B), local_get(T3), Op::I32_DIV_S));
    code.extend(local_set(B));
    code.push(Op::ELSE);
    code.extend(binary(
        i32c(1),
        binary(i32c(0), local_get(T2), Op::I32_SUB),
        Op::I32_SHL,
    ));
    code.extend(local_set(T3));
    code.extend(binary(local_get(A), local_get(T3), Op::I32_MUL));
    code.extend(local_set(A));
    code.extend(binary(local_get(B), local_get(T3), Op::I32_MUL));
    code.extend(local_set(B));
    code.push(Op::END);
    code.push(Op::END);

    // floor_h = [viewer + (0x4c - zoom) * 4]
    code.extend(binary(i32c(0x4c), local_get(L_ZOOM), Op::I32_SUB));
    code.extend(local_set(T1));
    code.extend(binary(local_get(T1), i32c(0x100), Op::I32_GE_U));
    code.extend([Op::BR_IF, 1]);
    code.extend(guard_within(
        local_get(L_ZOBJ),
        binary(
            extend(binary(local_get(T1), i32c(1), Op::I32_ADD)),
            i64c(2),
            Op::I64_SHL,
        ),
        1,
    ));
    code.extend(load(
        binary(
            local_get(L_ZOBJ),
            binary(local_get(T1), i32c(2), Op::I32_SHL),
            Op::I32_ADD,
        ),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(RES)); // floor_h

    // tx = (i8)(L_SUBX >>s 4), ty = (i8)(L_SUBY >>s 4), z = (i8)L_FLOOR
    code.extend(sign_extend_i8(binary(
        local_get(L_SUBX),
        i32c(4),
        Op::I32_SHR_S,
    )));
    code.extend(local_set(T1)); // tx
    code.extend(sign_extend_i8(binary(
        local_get(L_SUBY),
        i32c(4),
        Op::I32_SHR_S,
    )));
    code.extend(local_set(T2)); // ty
    code.extend(sign_extend_i8(local_get(L_FLOOR)));
    code.extend(local_set(T3)); // z

    // pt_x = (i16)((tx - ty) * (8 << zoom) + cam_x)
    code.extend(sign_extend_i16(binary(
        binary(
            binary(local_get(T1), local_get(T2), Op::I32_SUB),
            binary(i32c(8), local_get(L_ZOOM), Op::I32_SHL),
            Op::I32_MUL,
        ),
        local_get(A),
        Op::I32_ADD,
    )));
    code.extend(local_set(L_NEWSX));
    // pt_y = (i16)((tx + ty) * (4 << zoom) + cam_y - floor_h * (z - 1) - (alt_u8 << (zoom + 1)))
    code.extend(sign_extend_i16(binary(
        binary(
            binary(
                binary(
                    binary(local_get(T1), local_get(T2), Op::I32_ADD),
                    binary(i32c(4), local_get(L_ZOOM), Op::I32_SHL),
                    Op::I32_MUL,
                ),
                local_get(B),
                Op::I32_ADD,
            ),
            binary(
                local_get(RES),
                binary(local_get(T3), i32c(1), Op::I32_SUB),
                Op::I32_MUL,
            ),
            Op::I32_SUB,
        ),
        binary(
            local_get(L_ZVAL),
            binary(local_get(L_ZOOM), i32c(1), Op::I32_ADD),
            Op::I32_SHL,
        ),
        Op::I32_SUB,
    )));
    code.extend(local_set(L_NEWSY));

    // Subtile offset (since `h0 == h1 == h2 == h3 == alt_u8`, altitude differences cancel to 0!).
    // A = fx = L_SUBX & 0xf, B = fy = L_SUBY & 0xf, RES = shift = zoom + 1, T3 = half_w = [viewer+0x5c].
    code.extend(binary(local_get(L_SUBX), i32c(0xf), Op::I32_AND));
    code.extend(local_set(A));
    code.extend(binary(local_get(L_SUBY), i32c(0xf), Op::I32_AND));
    code.extend(local_set(B));
    code.extend(binary(local_get(L_ZOOM), i32c(1), Op::I32_ADD));
    code.extend(local_set(RES));
    code.extend(load(
        binary(local_get(L_ZOBJ), i32c(0x5c), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(T3));

    code.extend(binary(local_get(A), local_get(B), Op::I32_EQ));
    code.extend([Op::IF, 0x40]);
    // dy = ((4 << shift) * fx) / 16
    code.extend(sign_extend_i16(binary(
        local_get(L_NEWSY),
        binary(
            binary(
                binary(i32c(4), local_get(RES), Op::I32_SHL),
                local_get(A),
                Op::I32_MUL,
            ),
            i32c(16),
            Op::I32_DIV_S,
        ),
        Op::I32_ADD,
    )));
    code.extend(local_set(L_NEWSY));
    code.push(Op::ELSE);
    code.extend(binary(local_get(A), local_get(B), Op::I32_GT_S));
    code.extend([Op::IF, 0x40]);
    // fx > fy (so fx >= 1):
    // T1 = v1 = ((2 << shift) * fx) / 16
    code.extend(binary(
        binary(
            binary(i32c(2), local_get(RES), Op::I32_SHL),
            local_get(A),
            Op::I32_MUL,
        ),
        i32c(16),
        Op::I32_DIV_S,
    ));
    code.extend(local_set(T1));
    // T2 = v2 = ((4 << shift) * fx) / 16
    code.extend(binary(
        binary(
            binary(i32c(4), local_get(RES), Op::I32_SHL),
            local_get(A),
            Op::I32_MUL,
        ),
        i32c(16),
        Op::I32_DIV_S,
    ));
    code.extend(local_set(T2));
    // dy = v1 + ((v2 - v1) * fy) / fx
    code.extend(sign_extend_i16(binary(
        local_get(L_NEWSY),
        binary(
            local_get(T1),
            binary(
                binary(
                    binary(local_get(T2), local_get(T1), Op::I32_SUB),
                    local_get(B),
                    Op::I32_MUL,
                ),
                local_get(A),
                Op::I32_DIV_S,
            ),
            Op::I32_ADD,
        ),
        Op::I32_ADD,
    )));
    code.extend(local_set(L_NEWSY));
    // T1 = sx_part = (half_w * fx) / 16; dx = sx_part - (sx_part * fy) / fx
    code.extend(binary(
        binary(local_get(T3), local_get(A), Op::I32_MUL),
        i32c(16),
        Op::I32_DIV_S,
    ));
    code.extend(local_set(T1));
    code.extend(sign_extend_i16(binary(
        local_get(L_NEWSX),
        binary(
            local_get(T1),
            binary(
                binary(local_get(T1), local_get(B), Op::I32_MUL),
                local_get(A),
                Op::I32_DIV_S,
            ),
            Op::I32_SUB,
        ),
        Op::I32_ADD,
    )));
    code.extend(local_set(L_NEWSX));
    code.push(Op::ELSE);
    // fx < fy (so fy >= 1):
    // T1 = v1 = ((2 << shift) * fy) / 16
    code.extend(binary(
        binary(
            binary(i32c(2), local_get(RES), Op::I32_SHL),
            local_get(B),
            Op::I32_MUL,
        ),
        i32c(16),
        Op::I32_DIV_S,
    ));
    code.extend(local_set(T1));
    // T2 = v2 = ((4 << shift) * fy) / 16
    code.extend(binary(
        binary(
            binary(i32c(4), local_get(RES), Op::I32_SHL),
            local_get(B),
            Op::I32_MUL,
        ),
        i32c(16),
        Op::I32_DIV_S,
    ));
    code.extend(local_set(T2));
    // dy = v1 + ((v2 - v1) * fx) / fy
    code.extend(sign_extend_i16(binary(
        local_get(L_NEWSY),
        binary(
            local_get(T1),
            binary(
                binary(
                    binary(local_get(T2), local_get(T1), Op::I32_SUB),
                    local_get(A),
                    Op::I32_MUL,
                ),
                local_get(B),
                Op::I32_DIV_S,
            ),
            Op::I32_ADD,
        ),
        Op::I32_ADD,
    )));
    code.extend(local_set(L_NEWSY));
    // T1 = sx_part = (half_w * fy) / (-16); dx = sx_part - (sx_part * fx) / fy
    code.extend(binary(
        binary(local_get(T3), local_get(B), Op::I32_MUL),
        i32c(-16),
        Op::I32_DIV_S,
    ));
    code.extend(local_set(T1));
    code.extend(sign_extend_i16(binary(
        local_get(L_NEWSX),
        binary(
            local_get(T1),
            binary(
                binary(local_get(T1), local_get(A), Op::I32_MUL),
                local_get(B),
                Op::I32_DIV_S,
            ),
            Op::I32_SUB,
        ),
        Op::I32_ADD,
    )));
    code.extend(local_set(L_NEWSX));
    code.push(Op::END); // fx > fy
    code.push(Op::END); // fx == fy

    code.push(Op::ELSE); // !flag_3_1_clear: relative delta branch
    code.extend(sign_extend_i8(binary(
        load(
            binary(local_get(L_CTX), i32c(0x54), Op::I32_ADD),
            Op::I32_LOAD,
            2,
        ),
        i32c(4),
        Op::I32_SHR_S,
    )));
    code.extend(local_set(A)); // a_x
    code.extend(sign_extend_i8(binary(
        load(
            binary(local_get(L_CTX), i32c(0x50), Op::I32_ADD),
            Op::I32_LOAD,
            2,
        ),
        i32c(4),
        Op::I32_SHR_S,
    )));
    code.extend(local_set(B)); // a_y
    code.extend(sign_extend_i8(binary(
        local_get(L_SUBX),
        i32c(4),
        Op::I32_SHR_S,
    )));
    code.extend(local_set(T1)); // b_x
    code.extend(sign_extend_i8(binary(
        local_get(L_SUBY),
        i32c(4),
        Op::I32_SHR_S,
    )));
    code.extend(local_set(T2)); // b_y

    // dx = (b_x - a_x - b_y + a_y) * (8 << zoom)
    let bx_ax = binary(local_get(T1), local_get(A), Op::I32_SUB);
    code.extend(binary(
        load(
            binary(local_get(L_POS), i32c(0x10), Op::I32_ADD),
            Op::I32_LOAD,
            2,
        ),
        binary(
            binary(
                binary(bx_ax.clone(), local_get(T2), Op::I32_SUB),
                local_get(B),
                Op::I32_ADD,
            ),
            binary(i32c(8), local_get(L_ZOOM), Op::I32_SHL),
            Op::I32_MUL,
        ),
        Op::I32_ADD,
    ));
    code.extend(local_set(L_NEWSX));
    // dy = (b_x - a_x - a_y + b_y) * (4 << zoom)
    code.extend(binary(
        load(
            binary(local_get(L_POS), i32c(0x14), Op::I32_ADD),
            Op::I32_LOAD,
            2,
        ),
        binary(
            binary(
                binary(bx_ax, local_get(B), Op::I32_SUB),
                local_get(T2),
                Op::I32_ADD,
            ),
            binary(i32c(4), local_get(L_ZOOM), Op::I32_SHL),
            Op::I32_MUL,
        ),
        Op::I32_ADD,
    ));
    code.extend(local_set(L_NEWSY));
    code.push(Op::END); // end flag_3_1_clear

    // 6. Clamp `floor == 0 -> 1`.
    code.extend(local_get(L_FLOOR));
    code.extend([Op::I32_EQZ, Op::IF, 0x40]);
    code.extend(i32c(1));
    code.extend(local_set(L_FLOOR));
    code.push(Op::END);

    // 7. Compute `L_SCALED_Z` and `base_y` (`T1`).
    code.extend(f64_round_f32(binary(
        binary(
            load_f32_as_f64(i32c(0x703e8c)),
            local_get(L_FZ),
            Op::F64_MUL,
        ),
        load_f32_as_f64(i32c(0x66881c)),
        Op::F64_MUL,
    )));
    code.extend(local_set(L_SCALED_Z));
    code.extend(guard_f64_finite(L_SCALED_Z, 0));

    let mut alt_scale_f = binary(
        i32c(1),
        binary(local_get(L_ZOOM), i32c(1), Op::I32_ADD),
        Op::I32_SHL,
    );
    alt_scale_f.push(Op::F64_CONVERT_I32_S);
    code.extend(binary(
        binary(alt_scale_f, local_get(L_FZ), Op::F64_MUL),
        local_get(L_CHALF),
        Op::F64_ADD,
    ));
    code.extend(local_set(FTMP));
    code.extend(guard_f64_range(FTMP, -2.0e9, 2.0e9, 0));
    code.extend(local_get(FTMP));
    code.push(Op::I32_TRUNC_F64_S);
    code.extend(binary(i32c(4), local_get(L_ZOOM), Op::I32_SHL));
    code.push(Op::I32_SUB);
    code.extend(local_get(L_NEWSY));
    code.push(Op::I32_ADD);
    code.extend(local_set(T1)); // T1 = base_y

    // 8. Inline `iso_project_screen_yz_compute` (`0x4c9e4d`) -> `(L_SCRY, L_ZVAL)`.
    code.extend(load(
        binary(local_get(L_CTX), i32c(0x44), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(L_ZOBJ));
    code.extend(local_get(L_ZOBJ));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(guard_within(local_get(L_ZOBJ), i64c(0x94), 0));
    code.extend(load(
        binary(local_get(L_CTX), i32c(0x2c), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(T2)); // rect_owner
    code.extend(local_get(T2));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    code.extend(guard_within(local_get(T2), i64c(0x78), 0));
    code.extend(binary(local_get(L_ZOOM), i32c(3), Op::I32_GT_U));
    code.extend([Op::BR_IF, 0]);

    // A = edi = 3 - zoom, B = floor_m1 = floor - 1, RES = floor_y_off = [z_obj + edi*4 + 0x6c] * floor_m1.
    code.extend(binary(i32c(3), local_get(L_ZOOM), Op::I32_SUB));
    code.extend(local_set(A));
    code.extend(binary(local_get(L_FLOOR), i32c(1), Op::I32_SUB));
    code.extend(local_set(B));
    code.extend(binary(
        load(
            binary(
                binary(local_get(L_ZOBJ), i32c(0x6c), Op::I32_ADD),
                binary(local_get(A), i32c(2), Op::I32_SHL),
                Op::I32_ADD,
            ),
            Op::I32_LOAD,
            2,
        ),
        local_get(B),
        Op::I32_MUL,
    ));
    code.extend(local_set(RES)); // floor_y_off

    // T1 = esi_y = (4 << zoom) + floor_y_off + base_y.
    code.extend(binary(
        binary(
            binary(i32c(4), local_get(L_ZOOM), Op::I32_SHL),
            local_get(RES),
            Op::I32_ADD,
        ),
        local_get(T1),
        Op::I32_ADD,
    ));
    code.extend(local_set(T1));

    // h_step1 = f32(c_third * scaled_z); L_H = f32(c_scale * h_step1); guard L_H finite.
    let h_step1 = f64_round_f32(binary(
        load_f32_as_f64(i32c(0x668984)),
        local_get(L_SCALED_Z),
        Op::F64_MUL,
    ));
    code.extend(f64_round_f32(binary(
        load_f32_as_f64(i32c(0x703e9c)),
        h_step1,
        Op::F64_MUL,
    )));
    code.extend(local_set(L_H));
    code.extend(guard_f64_finite(L_H, 0));

    // T2 = min_y = -[z_obj + edi*4 + 0x1c], T3 = max_y = [z_obj + 0x28].
    code.extend(binary(
        i32c(0),
        load(
            binary(
                binary(local_get(L_ZOBJ), i32c(0x1c), Op::I32_ADD),
                binary(local_get(A), i32c(2), Op::I32_SHL),
                Op::I32_ADD,
            ),
            Op::I32_LOAD,
            2,
        ),
        Op::I32_SUB,
    ));
    code.extend(local_set(T2));
    code.extend(load(
        binary(local_get(L_ZOBJ), i32c(0x28), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(T3));

    code.extend(binary(
        binary(local_get(T1), local_get(T2), Op::I32_LT_S),
        binary(local_get(T1), local_get(T3), Op::I32_GE_S),
        Op::I32_OR,
    ));
    code.extend([Op::IF, 0x40]); // out of range -> (min_y, 0)
    code.extend(local_get(T2));
    code.extend(local_set(L_SCRY));
    code.extend(i32c(0));
    code.extend(local_set(L_ZVAL));
    code.push(Op::ELSE); // in range (depth +1 -> fallback = br 1)
    code.extend(binary(local_get(T1), local_get(RES), Op::I32_SUB));
    code.extend(local_set(L_SCRY));

    // z_row = esi_y - [0x6f0084]; z_tbl = [z_obj + (7 - zoom)*4]; z_addr = z_tbl + z_row*4.
    code.extend(load(
        binary(
            local_get(L_ZOBJ),
            binary(
                binary(i32c(7), local_get(L_ZOOM), Op::I32_SUB),
                i32c(2),
                Op::I32_SHL,
            ),
            Op::I32_ADD,
        ),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(T2)); // z_tbl
    code.extend(local_get(T2));
    code.extend([Op::I32_EQZ, Op::BR_IF, 1]);
    code.extend(binary(
        local_get(T2),
        binary(
            binary(local_get(T1), load(i32c(0x6f0084), Op::I32_LOAD, 2), Op::I32_SUB),
            i32c(2),
            Op::I32_SHL,
        ),
        Op::I32_ADD,
    ));
    code.extend(local_set(T3)); // z_addr
    code.extend(guard_within(local_get(T3), i64c(4), 1));

    code.extend(binary(
        load(local_get(T3), Op::I32_LOAD, 2),
        binary(
            load(
                binary(
                    binary(local_get(L_ZOBJ), i32c(0x84), Op::I32_ADD),
                    binary(local_get(A), i32c(2), Op::I32_SHL),
                    Op::I32_ADD,
                ),
                Op::I32_LOAD,
                2,
            ),
            local_get(B),
            Op::I32_MUL,
        ),
        Op::I32_ADD,
    ));
    code.extend(local_set(L_ZVAL));

    // If `abs(scaled_z) > f32[0x67343c]`: apply altitude Z/Y table adjustment.
    let mut abs_sz = local_get(L_SCALED_Z);
    abs_sz.push(Op::F64_ABS);
    code.extend(binary(abs_sz, load_f32_as_f64(i32c(0x67343c)), Op::F64_GT));
    code.extend([Op::IF, 0x40]); // depth +2 (fallback = br 2)
    code.extend(local_get(L_H));
    code.push(Op::F64_FLOOR);
    code.extend(local_set(FTMP));
    code.extend(guard_f64_range(FTMP, -1.0e7, 1.0e7, 2));
    code.extend(local_get(FTMP));
    code.push(Op::I32_TRUNC_F64_S);
    code.extend(local_set(T1)); // idx

    code.extend(load(
        binary(
            binary(local_get(L_ZOBJ), i32c(0x48), Op::I32_ADD),
            binary(local_get(A), i32c(2), Op::I32_SHL),
            Op::I32_ADD,
        ),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(T2)); // alt_tbl
    code.extend(local_get(T2));
    code.extend([Op::I32_EQZ, Op::BR_IF, 2]);
    code.extend(binary(
        local_get(T2),
        binary(local_get(T1), i32c(1), Op::I32_SHL),
        Op::I32_ADD,
    ));
    code.extend(local_set(T2)); // alt_addr
    code.extend(guard_within(local_get(T2), i64c(4), 2));

    // T3 = v0 = i16[alt_addr], RES = v1 = i16[alt_addr + 2].
    code.extend(load(local_get(T2), Op::I32_LOAD16_S, 1));
    code.extend(local_set(T3));
    code.extend(load(
        binary(local_get(T2), i32c(2), Op::I32_ADD),
        Op::I32_LOAD16_S,
        1,
    ));
    code.extend(local_set(RES));

    // dz_f = f64(v1 - v0) * (L_H - f64(idx)) + c_half
    let mut dv = binary(local_get(RES), local_get(T3), Op::I32_SUB);
    dv.push(Op::F64_CONVERT_I32_S);
    let mut idx_f = local_get(T1);
    idx_f.push(Op::F64_CONVERT_I32_S);
    code.extend(binary(
        binary(dv, binary(local_get(L_H), idx_f, Op::F64_SUB), Op::F64_MUL),
        local_get(L_CHALF),
        Op::F64_ADD,
    ));
    code.extend(local_set(FTMP));
    code.extend(guard_f64_range(FTMP, -2.0e9, 2.0e9, 2));
    code.extend(binary(
        local_get(L_ZVAL),
        binary(local_get(T3), {
            let mut tr = local_get(FTMP);
            tr.push(Op::I32_TRUNC_F64_S);
            tr
        }, Op::I32_ADD),
        Op::I32_ADD,
    ));
    code.extend(local_set(L_ZVAL));

    // dy_f = f64(1 << (zoom + 1)) * L_H + c_half
    let mut sc_f = binary(
        i32c(1),
        binary(local_get(L_ZOOM), i32c(1), Op::I32_ADD),
        Op::I32_SHL,
    );
    sc_f.push(Op::F64_CONVERT_I32_S);
    code.extend(binary(
        binary(sc_f, local_get(L_H), Op::F64_MUL),
        local_get(L_CHALF),
        Op::F64_ADD,
    ));
    code.extend(local_set(FTMP));
    code.extend(guard_f64_range(FTMP, -2.0e9, 2.0e9, 2));
    code.extend(binary(local_get(L_SCRY), {
        let mut tr = local_get(FTMP);
        tr.push(Op::I32_TRUNC_F64_S);
        tr
    }, Op::I32_SUB));
    code.extend(local_set(L_SCRY));
    code.push(Op::END); // end abs(scaled_z) > eps
    code.push(Op::END); // end min_y/max_y

    // 9. Commit atomically to `pos_obj[0..0x18]`, `draw_ctx[0x24..0x2c]`, and `thiscall ret 16`.
    code.extend(store_f64_as_f32(local_get(L_POS), local_get(L_FX)));
    code.extend(store_f64_as_f32(
        binary(local_get(L_POS), i32c(4), Op::I32_ADD),
        local_get(L_FY),
    ));
    code.extend(store_f64_as_f32(
        binary(local_get(L_POS), i32c(8), Op::I32_ADD),
        local_get(L_FZ),
    ));
    code.extend(store(
        binary(local_get(L_POS), i32c(0x0c), Op::I32_ADD),
        local_get(L_FLOOR),
    ));
    code.extend(store(
        binary(local_get(L_POS), i32c(0x10), Op::I32_ADD),
        local_get(L_NEWSX),
    ));
    code.extend(store(
        binary(local_get(L_POS), i32c(0x14), Op::I32_ADD),
        local_get(L_NEWSY),
    ));
    code.extend(store(
        binary(local_get(L_CTX), i32c(0x24), Op::I32_ADD),
        local_get(L_SCRY),
    ));
    code.extend(store(
        binary(local_get(L_CTX), i32c(0x28), Op::I32_ADD),
        local_get(L_ZVAL),
    ));

    code.extend(set_reg(
        abi::ACTUAL_RETURN,
        load(reg(abi::ESP), Op::I32_LOAD, 2),
    ));
    code.extend(set_reg(
        abi::ESP,
        binary(reg(abi::ESP), i32c(20), Op::I32_ADD),
    ));
    code.extend([Op::RETURN, Op::END]);
    code
}
