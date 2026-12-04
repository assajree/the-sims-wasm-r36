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
