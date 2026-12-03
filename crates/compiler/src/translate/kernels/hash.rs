//! Batch a verified signed-byte string hash without crossing a checkpoint.
//! The complete native routine is fingerprinted by the parent recognizer.
use super::*;
use crate::translate::layout::NEXT;

const POINTER: u32 = 4;
const HASH: u32 = 5;
const CHARACTER: u32 = 6;
const SHIFTED: u32 = 7;
const NEXT_BYTE: u32 = 8;
const COUNT: u32 = 12;

pub(super) fn emit(
    address: u32,
    context: &crate::translate::emit::EmitCtx,
    depth: i32,
) -> Option<Seq> {
    if address != 0x5b8dc7 {
        return None;
    }
    let repeat = *context.id.get(&0x5b8dc7)?;
    let finish = *context.id.get(&0x5b8de1)?;
    let checkpointed = context.block_trace.is_some();
    let budget = crate::translate::scheduling::CHECKPOINT_BUDGET_GLOBAL;
    let mut code = vec![Op::BLOCK, 0x40];
    code.extend(i32c(64));
    if checkpointed {
        code.extend(reg(budget));
        code.extend(binary(reg(budget), i32c(64), Op::I32_GE_U));
        code.push(Op::SELECT);
    }
    code.extend(local_set(T1));
    code.extend(binary(local_get(T1), i32c(2), Op::I32_LT_U));
    code.extend([Op::BR_IF, 0]);
    // Validate the whole potential read span before mutating guest state. A
    // boundary case retains the scalar path and its partial-fault registers.
    code.extend(within_length(
        reg(abi::EDX),
        extend(binary(local_get(T1), i32c(1), Op::I32_ADD)),
    ));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);
    for (slot, value) in [
        (POINTER, reg(abi::EDX)),
        (HASH, reg(abi::EAX)),
        (CHARACTER, reg(abi::ECX)),
        (COUNT, i32c(0)),
    ] {
        code.extend(value);
        code.extend(local_set(slot));
    }
    code.extend([Op::LOOP, 0x40]);
    // MOVSX ECX,CL, including bytes >=0x80. CL is then replaced with the
    // following byte while the other 24 bits retain that sign extension.
    code.extend(sign_byte(local_get(CHARACTER)));
    code.extend(local_set(CHARACTER));
    code.extend(binary(local_get(HASH), local_get(CHARACTER), Op::I32_ADD));
    code.extend(i32c(0x401));
    code.push(Op::I32_MUL);
    code.extend(local_set(HASH));
    code.extend(load(
        binary(local_get(POINTER), i32c(1), Op::I32_ADD),
        Op::I32_LOAD8_U,
        0,
    ));
    code.extend(local_set(NEXT_BYTE));
    code.extend(binary(local_get(HASH), i32c(6), Op::I32_SHR_U));
    code.extend(local_set(SHIFTED));
    code.extend(binary(local_get(HASH), local_get(SHIFTED), Op::I32_XOR));
    code.extend(local_set(HASH));
    code.extend(binary(local_get(POINTER), i32c(1), Op::I32_ADD));
    code.extend(local_set(POINTER));
    code.extend(binary(
        binary(local_get(CHARACTER), i32c(-256), Op::I32_AND),
        local_get(NEXT_BYTE),
        Op::I32_OR,
    ));
    code.extend(local_set(CHARACTER));
    code.extend(binary(local_get(COUNT), i32c(1), Op::I32_ADD));
    code.extend(local_set(COUNT));
    code.extend(binary(local_get(COUNT), local_get(T1), Op::I32_LT_U));
    code.extend(local_get(NEXT_BYTE));
    code.push(Op::I32_EQZ);
    code.push(Op::I32_EQZ);
    code.extend([Op::I32_AND, Op::BR_IF, 0, Op::END]);
    for (register, slot) in [
        (abi::EAX, HASH),
        (abi::ECX, CHARACTER),
        (abi::EDX, POINTER),
        (abi::ESI, SHIFTED),
    ] {
        code.extend(set_reg(register, local_get(slot)));
    }
    // The preceding full-width XOR clears unrelated flags. Sign-extending the
    // final byte makes the ordinary logical-flags helper match TEST CL,CL.
    code.extend(sign_byte(local_get(NEXT_BYTE)));
    code.extend(local_set(RES));
    code.extend(flag_logic());
    if checkpointed {
        // The enclosing block consumed the first tick. Leave the next actual
        // poll to the original dispatcher, with the exact architectural state.
        code.extend(set_reg(
            budget,
            binary(
                reg(budget),
                binary(local_get(COUNT), i32c(1), Op::I32_SUB),
                Op::I32_SUB,
            ),
        ));
    }
    code.extend(i32c(repeat));
    code.extend(i32c(finish));
    code.extend(local_get(NEXT_BYTE));
    code.push(Op::SELECT);
    code.extend(local_set(NEXT));
    code.push(Op::BR);
    code.extend(crate::wasm::leb::uleb(depth as u32 + 1));
    code.push(Op::END);
    Some(code)
}

fn sign_byte(value: Seq) -> Seq {
    binary(
        binary(value, i32c(24), Op::I32_SHL),
        i32c(24),
        Op::I32_SHR_S,
    )
}

/// Whole-function inline Wasm replacement for `0x5b8dba` (57 bytes, cdecl `u32 hash(const char *s)`).
/// Avoids stack push/pop, loop-header checkpoint polls, per-byte budget drain, and host-call overhead.
/// Uses `i32.load8_s` directly in Wasm locals (compiled to ARM64 `ldrsb` registers by Cranelift).
/// Falls back cleanly to the original translation if `esp` or `s` is near linear-memory end or > 255 bytes.
pub(super) fn emit_whole_native() -> Seq {
    // Local slots: POINTER=4, HASH=5, CHARACTER=6, COUNT=12, T1=9, T2=10
    const MAX_LEN: i32 = 255;
    let mut code = vec![Op::BLOCK, 0x40]; // outer fallback block (br 0 -> fallback)

    // Guard 1: esp + 8 <= memory_bytes()
    code.extend(within_length(reg(abi::ESP), i64c(8)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // T1 = ptr = *(u32*)(esp + 4)
    code.extend(load(
        binary(reg(abi::ESP), i32c(4), Op::I32_ADD),
        Op::I32_LOAD,
        2,
    ));
    code.extend(local_set(POINTER));

    // Guard 2: ptr + 256 <= memory_bytes() (safe to read up to 256 bytes without per-byte bounds check)
    code.extend(within_length(local_get(POINTER), i64c(256)));
    code.extend([Op::I32_EQZ, Op::BR_IF, 0]);

    // HASH = 0, COUNT = 0
    code.extend(i32c(0));
    code.extend(local_set(HASH));
    code.extend(i32c(0));
    code.extend(local_set(COUNT));

    // Inner loop: read signed byte; if 0 -> break out of loop; else accumulate hash.
    code.extend([Op::BLOCK, 0x40]); // break target when NUL terminator found (br 0)
    code.extend([Op::LOOP, 0x40]); // continue target (br 0)
    code.extend(load(local_get(POINTER), Op::I32_LOAD8_S, 0));
    code.extend(local_set(CHARACTER));
    code.extend(local_get(CHARACTER));
    code.extend([Op::I32_EQZ, Op::BR_IF, 1]); // NUL -> exit inner block

    // If COUNT >= MAX_LEN (string > 255 bytes), abort to outer fallback (no guest state mutated yet).
    code.extend(binary(local_get(COUNT), i32c(MAX_LEN), Op::I32_GE_U));
    code.extend([Op::BR_IF, 2]);

    // hash = (hash + ch) * 0x401; hash ^= (hash >> 6);
    code.extend(binary(
        binary(local_get(HASH), local_get(CHARACTER), Op::I32_ADD),
        i32c(0x401),
        Op::I32_MUL,
    ));
    code.extend(local_set(HASH));
    code.extend(binary(
        local_get(HASH),
        binary(local_get(HASH), i32c(6), Op::I32_SHR_U),
        Op::I32_XOR,
    ));
    code.extend(local_set(HASH));

    // ptr += 1; count += 1; continue
    code.extend(binary(local_get(POINTER), i32c(1), Op::I32_ADD));
    code.extend(local_set(POINTER));
    code.extend(binary(local_get(COUNT), i32c(1), Op::I32_ADD));
    code.extend(local_set(COUNT));
    code.extend([Op::BR, 0, Op::END, Op::END]);

    // Final avalanche:
    //   ecx = hash * 9
    //   eax = (ecx ^ (ecx >> 11)) * 0x8001
    code.extend(binary(local_get(HASH), i32c(9), Op::I32_MUL));
    code.extend(local_set(T1));
    code.extend(binary(
        binary(
            local_get(T1),
            binary(local_get(T1), i32c(11), Op::I32_SHR_U),
            Op::I32_XOR,
        ),
        i32c(0x8001),
        Op::I32_MUL,
    ));
    code.extend(local_set(T2));

    // Commit cdecl return: EAX = result, ACTUAL_RETURN = [ESP], ESP += 4, return.
    code.extend(set_reg(abi::EAX, local_get(T2)));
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
