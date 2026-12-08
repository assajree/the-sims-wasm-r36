//! Guest address lookup, entry points, and host-call trampolines.

use crate::translate::abi;
use crate::translate::emit_helpers::{
    emit_store, i32c, i64c, local_get, local_set, reg, set_reg, Seq,
};
use crate::translate::layout::locals_list;
use crate::wasm::{
    builder::{FuncDef, WasmBuilder},
    leb::sleb,
    opcodes::{Op, I32, I64},
};

/// Emit `$idxOf(addr) → table index`: API identity range + binary search.
pub(super) fn emit_idx_of(
    b: &mut WasmBuilder,
    _self_idx: i32,
    func_count: u32,
    table_addr: u32,
) -> u32 {
    let t = b.add_type(&[I32], &[I32]);
    let locals: Vec<u8> = vec![I32, I32, I32]; // lo, hi, mid
    let mut body: Vec<u8> = Vec::new();
    let p = |body: &mut Vec<u8>| {
        body.push(Op::LOCAL_GET);
        body.push(0);
    };

    // API identity range → identity slot (a RANGE check, not a floor)
    p(&mut body);
    body.extend(i32c(abi::API_BASE as i32));
    body.push(Op::I32_GE_U);
    p(&mut body);
    body.extend(i32c(abi::API_END as i32));
    body.push(Op::I32_LT_U);
    body.push(Op::I32_AND);
    body.push(Op::IF);
    body.push(0x40);
    p(&mut body);
    body.extend(i32c(abi::API_BASE as i32));
    body.push(Op::I32_SUB);
    body.extend(i32c(2));
    body.push(Op::I32_SHR_U);
    body.extend(i32c(func_count as i32 + 1));
    body.push(Op::I32_ADD);
    body.push(Op::RETURN);
    body.push(Op::END);

    // binary search: largest A[i] <= addr
    body.extend(i32c(0));
    body.extend(local_set(1)); // lo
    body.extend(i32c(func_count as i32));
    body.extend(local_set(2)); // hi
    body.push(Op::BLOCK);
    body.push(0x40);
    body.push(Op::LOOP);
    body.push(0x40);
    body.extend(local_get(1));
    body.extend(local_get(2));
    body.push(Op::I32_LT_U);
    body.push(Op::I32_EQZ);
    body.push(Op::BR_IF);
    body.push(1);
    body.extend(local_get(1));
    body.extend(local_get(2));
    body.push(Op::I32_ADD);
    body.extend(i32c(1));
    body.push(Op::I32_SHR_U);
    body.extend(local_set(3));
    body.extend(i32c(table_addr as i32));
    body.extend(local_get(3));
    body.extend(i32c(4));
    body.push(Op::I32_MUL);
    body.push(Op::I32_ADD);
    body.push(Op::I32_LOAD);
    body.push(2);
    body.push(0);
    p(&mut body);
    body.push(Op::I32_LE_U);
    body.push(Op::IF);
    body.push(0x40);
    body.extend(local_get(3));
    body.extend(i32c(1));
    body.push(Op::I32_ADD);
    body.extend(local_set(1));
    body.push(Op::ELSE);
    body.extend(local_get(3));
    body.extend(local_set(2));
    body.push(Op::END);
    body.push(Op::BR);
    body.push(0);
    body.push(Op::END);
    body.push(Op::END);
    body.extend(i32c(table_addr as i32));
    body.extend(local_get(1));
    body.extend(i32c(1));
    body.push(Op::I32_SUB);
    body.extend(i32c(4));
    body.push(Op::I32_MUL);
    body.push(Op::I32_ADD);
    body.push(Op::I32_LOAD);
    body.push(2);
    body.push(0);
    p(&mut body);
    body.push(Op::I32_EQ);
    body.push(Op::IF);
    body.push(0x40);
    body.extend(local_get(1));
    body.push(Op::RETURN);
    body.push(Op::END);
    body.extend(i32c(0)); // unknown

    b.add_func(FuncDef {
        type_idx: t,
        locals,
        body,
    })
}

/// Emit `$idxOf(addr) → table index` with a 16 KiB L1D-resident direct-mapped cache
/// (`2048 × 8 B` `(va_tag, table_idx)` slots at `cache_addr`, opt-in `native_mode`).
/// Cache hits return in 1 single 64-bit load with 0 loop iterations; misses fall back
/// to exact binary search and populate the cache for valid functions (`Sims.exe`,
/// `gimex.dll`, `ijl10.dll`).
pub(super) fn emit_idx_of_cached(
    b: &mut WasmBuilder,
    _self_idx: i32,
    func_count: u32,
    table_addr: u32,
    cache_addr: u32,
) -> u32 {
    let t = b.add_type(&[I32], &[I32]);
    // 1: lo, 2: hi, 3: mid, 4: slot_addr (i32), 5: entry (i64)
    let locals: Vec<u8> = vec![I32, I32, I32, I32, I64];
    let mut body: Vec<u8> = Vec::new();
    let p = |body: &mut Vec<u8>| {
        body.push(Op::LOCAL_GET);
        body.push(0);
    };

    // 1. API identity range → identity slot (0 memory loads).
    p(&mut body);
    body.extend(i32c(abi::API_BASE as i32));
    body.push(Op::I32_GE_U);
    p(&mut body);
    body.extend(i32c(abi::API_END as i32));
    body.push(Op::I32_LT_U);
    body.push(Op::I32_AND);
    body.push(Op::IF);
    body.push(0x40);
    p(&mut body);
    body.extend(i32c(abi::API_BASE as i32));
    body.push(Op::I32_SUB);
    body.extend(i32c(2));
    body.push(Op::I32_SHR_U);
    body.extend(i32c(func_count as i32 + 1));
    body.push(Op::I32_ADD);
    body.push(Op::RETURN);
    body.push(Op::END);

    // 2. Direct-mapped 2048-entry L1D cache probe (`(va ^ (va >> 11)) & 2047`).
    // Using `(va ^ (va >> 11))` avoids collisions on 1-byte-aligned x86 functions
    // (>58% of Sims.exe entries are non-4-byte aligned) and saves 1 shift per lookup.
    p(&mut body);
    p(&mut body);
    body.extend(i32c(11));
    body.push(Op::I32_SHR_U);
    body.push(Op::I32_XOR);
    body.extend(i32c(abi::IDX_CACHE_MASK as i32));
    body.push(Op::I32_AND);
    body.extend(i32c(3));
    body.push(Op::I32_SHL);
    body.extend(i32c(cache_addr as i32));
    body.push(Op::I32_ADD);
    body.push(Op::LOCAL_TEE);
    body.push(4); // slot_addr
    body.push(Op::I64_LOAD);
    body.push(3); // 8-byte aligned
    body.push(0);
    body.push(Op::LOCAL_TEE);
    body.push(5); // entry = (table_idx << 32) | va_tag
    body.push(Op::I32_WRAP_I64);
    p(&mut body);
    body.push(Op::I32_EQ);
    body.push(Op::IF);
    body.push(0x40);
    body.push(Op::LOCAL_GET);
    body.push(5);
    body.extend(i64c(32));
    body.push(Op::I64_SHR_U);
    body.push(Op::I32_WRAP_I64);
    body.push(Op::RETURN);
    body.push(Op::END);

    // 3. Cache miss: exact binary search for largest A[i] <= addr.
    body.extend(i32c(0));
    body.extend(local_set(1)); // lo
    body.extend(i32c(func_count as i32));
    body.extend(local_set(2)); // hi
    body.push(Op::BLOCK);
    body.push(0x40);
    body.push(Op::LOOP);
    body.push(0x40);
    body.extend(local_get(1));
    body.extend(local_get(2));
    body.push(Op::I32_LT_U);
    body.push(Op::I32_EQZ);
    body.push(Op::BR_IF);
    body.push(1);
    body.extend(local_get(1));
    body.extend(local_get(2));
    body.push(Op::I32_ADD);
    body.extend(i32c(1));
    body.push(Op::I32_SHR_U);
    body.extend(local_set(3));
    body.extend(i32c(table_addr as i32));
    body.extend(local_get(3));
    body.extend(i32c(2));
    body.push(Op::I32_SHL);
    body.push(Op::I32_ADD);
    body.push(Op::I32_LOAD);
    body.push(2);
    body.push(0);
    p(&mut body);
    body.push(Op::I32_LE_U);
    body.push(Op::IF);
    body.push(0x40);
    body.extend(local_get(3));
    body.extend(i32c(1));
    body.push(Op::I32_ADD);
    body.extend(local_set(1));
    body.push(Op::ELSE);
    body.extend(local_get(3));
    body.extend(local_set(2));
    body.push(Op::END);
    body.push(Op::BR);
    body.push(0);
    body.push(Op::END);
    body.push(Op::END);

    // Only check & populate when `lo != 0` (avoids reading table_addr - 4 or caching unknown 0).
    body.extend(local_get(1));
    body.push(Op::IF);
    body.push(0x40);
    body.extend(i32c(table_addr as i32));
    body.extend(local_get(1));
    body.extend(i32c(1));
    body.push(Op::I32_SUB);
    body.extend(i32c(2));
    body.push(Op::I32_SHL);
    body.push(Op::I32_ADD);
    body.push(Op::I32_LOAD);
    body.push(2);
    body.push(0);
    p(&mut body);
    body.push(Op::I32_EQ);
    body.push(Op::IF);
    body.push(0x40);
    // Populate cache slot: (table_idx << 32) | va_tag
    body.extend(local_get(4));
    p(&mut body);
    body.push(Op::I64_EXTEND_I32_U);
    body.extend(local_get(1));
    body.push(Op::I64_EXTEND_I32_U);
    body.extend(i64c(32));
    body.push(Op::I64_SHL);
    body.push(Op::I64_OR);
    body.push(Op::I64_STORE);
    body.push(3); // 8-byte aligned
    body.push(0);
    body.extend(local_get(1));
    body.push(Op::RETURN);
    body.push(Op::END);
    body.push(Op::END);

    body.extend(i32c(0)); // unknown

    b.add_func(FuncDef {
        type_idx: t,
        locals,
        body,
    })
}

/// Exported `run(addr)`: dispatch into the table.
pub(super) fn emit_run(b: &mut WasmBuilder, void_type: u32, idx_of: i32) -> u32 {
    const ESP: u8 = 4; // R.ESP
    let push_stack = |value: Seq| -> Seq {
        let mut esp_upd = reg(ESP);
        esp_upd.extend(i32c(-4));
        esp_upd.push(Op::I32_ADD);
        let mut v = set_reg(ESP, esp_upd);
        v.extend(emit_store(
            &crate::x86::types::MemOp {
                base: ESP as i8,
                index: -1,
                scale: 1,
                disp: 0,
                size: 4,
                fs: false,
            },
            value,
        ));
        v
    };
    let mut body: Seq = set_reg(abi::RESUME_NEXT, i32c(0));
    body.extend(push_stack(i32c(10))); // nCmdShow = SW_SHOW
    body.extend(push_stack(i32c(abi::COMMAND_LINE_ADDR as i32))); // lpCmdLine → host string
    body.extend(push_stack(i32c(0))); // hPrevInstance
    body.extend(push_stack(i32c(0x400000))); // hInstance
    body.extend(push_stack(i32c(0))); // fake return address
    body.push(Op::LOCAL_GET);
    body.push(0);
    body.push(Op::CALL);
    body.extend(sleb(idx_of));
    body.push(Op::CALL_INDIRECT);
    body.push(0);
    body.push(0);
    b.add_func(FuncDef {
        type_idx: void_type,
        locals: locals_list(),
        body,
    })
}

/// Exported `runAt(funcVa)`: dispatch into the table like `run`, no WinMain args.
pub(super) fn emit_run_at(b: &mut WasmBuilder, void_type: u32, idx_of: i32) -> u32 {
    let mut body: Seq = Vec::new();
    body.push(Op::LOCAL_GET);
    body.push(0);
    body.push(Op::CALL);
    body.extend(sleb(idx_of));
    body.push(Op::CALL_INDIRECT);
    body.push(0);
    body.push(0);
    b.add_func(FuncDef {
        type_idx: void_type,
        locals: vec![],
        body,
    })
}

pub(super) fn tramp_body(k: u32, dispatch_import: i32) -> Vec<u8> {
    let mut v = i32c(k as i32);
    v.push(Op::CALL);
    v.extend(sleb(dispatch_import));
    v
}
