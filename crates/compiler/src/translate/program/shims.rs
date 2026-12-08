//! 0-FFI inline WebAssembly shims for ultra-hot Win32 leaf APIs (opt-in `native_mode`).
//!
//! Each shim follows the exact guest stdcall ABI (`() -> ()`, reading `[ESP]` as return address
//! and `[ESP + 4 + i*4]` as arguments, setting `EAX`, `ACTUAL_RETURN`, and popping `4 + arity*4`
//! from `ESP`), eliminating Wasmtime host FFI trampolines for:
//! - 9 `user32.dll` Rect APIs (`OffsetRect`, `InflateRect`, `SetRect`, `SetRectEmpty`,
//!   `CopyRect`, `IntersectRect`, `UnionRect`, `IsRectEmpty`, `PtInRect`)
//! - 5 `kernel32.dll` Interlocked APIs (`InterlockedIncrement`, `InterlockedDecrement`,
//!   `InterlockedExchange`, `InterlockedExchangeAdd`, `InterlockedCompareExchange`)
//! - 2 `kernel32.dll` CriticalSection APIs (`EnterCriticalSection`, `LeaveCriticalSection`)
//!   using a coherent 16-byte guest-RAM mirror `[owner_tid, depth, waiters, CS_MIRROR_MAGIC]`
//!   and falling back seamlessly to the host trampoline on contention, waiters, or errors.

use crate::translate::abi;
use crate::translate::emit_helpers::{i32c, local_get, local_set, reg, set_reg};
use crate::wasm::{
    builder::{FuncDef, WasmBuilder},
    leb::{sleb, uleb},
    opcodes::{Op, I32},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum InlineApi {
    OffsetRect,
    InflateRect,
    SetRect,
    SetRectEmpty,
    CopyRect,
    IntersectRect,
    UnionRect,
    IsRectEmpty,
    PtInRect,
    InterlockedIncrement,
    InterlockedDecrement,
    InterlockedExchange,
    InterlockedExchangeAdd,
    InterlockedCompareExchange,
    EnterCriticalSection,
    LeaveCriticalSection,
}

impl InlineApi {
    pub(super) fn symbol_name(self) -> &'static str {
        match self {
            Self::OffsetRect => "OffsetRect",
            Self::InflateRect => "InflateRect",
            Self::SetRect => "SetRect",
            Self::SetRectEmpty => "SetRectEmpty",
            Self::CopyRect => "CopyRect",
            Self::IntersectRect => "IntersectRect",
            Self::UnionRect => "UnionRect",
            Self::IsRectEmpty => "IsRectEmpty",
            Self::PtInRect => "PtInRect",
            Self::InterlockedIncrement => "InterlockedIncrement",
            Self::InterlockedDecrement => "InterlockedDecrement",
            Self::InterlockedExchange => "InterlockedExchange",
            Self::InterlockedExchangeAdd => "InterlockedExchangeAdd",
            Self::InterlockedCompareExchange => "InterlockedCompareExchange",
            Self::EnterCriticalSection => "EnterCriticalSection",
            Self::LeaveCriticalSection => "LeaveCriticalSection",
        }
    }
}

pub(super) fn match_inline_api(dll: &str, name: &str) -> Option<InlineApi> {
    let lower = dll.to_ascii_lowercase();
    let stem = lower.strip_suffix(".dll").unwrap_or(&lower);
    match (stem, name) {
        ("user32", "OffsetRect") => Some(InlineApi::OffsetRect),
        ("user32", "InflateRect") => Some(InlineApi::InflateRect),
        ("user32", "SetRect") => Some(InlineApi::SetRect),
        ("user32", "SetRectEmpty") => Some(InlineApi::SetRectEmpty),
        ("user32", "CopyRect") => Some(InlineApi::CopyRect),
        ("user32", "IntersectRect") => Some(InlineApi::IntersectRect),
        ("user32", "UnionRect") => Some(InlineApi::UnionRect),
        ("user32", "IsRectEmpty") => Some(InlineApi::IsRectEmpty),
        ("user32", "PtInRect") => Some(InlineApi::PtInRect),
        ("kernel32", "InterlockedIncrement") => Some(InlineApi::InterlockedIncrement),
        ("kernel32", "InterlockedDecrement") => Some(InlineApi::InterlockedDecrement),
        ("kernel32", "InterlockedExchange") => Some(InlineApi::InterlockedExchange),
        ("kernel32", "InterlockedExchangeAdd") => Some(InlineApi::InterlockedExchangeAdd),
        ("kernel32", "InterlockedCompareExchange") => Some(InlineApi::InterlockedCompareExchange),
        ("kernel32", "EnterCriticalSection") => Some(InlineApi::EnterCriticalSection),
        ("kernel32", "LeaveCriticalSection") => Some(InlineApi::LeaveCriticalSection),
        _ => None,
    }
}

fn load32(body: &mut Vec<u8>, base_local: u32, offset: u32, align: u8) {
    body.extend(local_get(base_local));
    body.push(Op::I32_LOAD);
    body.push(align);
    body.extend(uleb(offset));
}

fn store32_const(body: &mut Vec<u8>, base_local: u32, offset: u32, align: u8, val: i32) {
    body.extend(local_get(base_local));
    body.extend(i32c(val));
    body.push(Op::I32_STORE);
    body.push(align);
    body.extend(uleb(offset));
}

fn store32_local(body: &mut Vec<u8>, base_local: u32, offset: u32, align: u8, val_local: u32) {
    body.extend(local_get(base_local));
    body.extend(local_get(val_local));
    body.push(Op::I32_STORE);
    body.push(align);
    body.extend(uleb(offset));
}

/// Push `1` iff `ptr >= 0x10000 && ptr < 0xffff_ff00 && ((ptr + len - 1) >> 16) < memory.size`.
/// Rejects the Win32 null-guard region (`0..0x10000`) so bogus low pointers fall back to host checks.
fn emit_in_bounds(body: &mut Vec<u8>, ptr_local: u32, len: u32) {
    debug_assert!((1..=256).contains(&len));
    body.extend(local_get(ptr_local));
    body.extend(i32c(0x1_0000));
    body.push(Op::I32_GE_U);

    body.extend(local_get(ptr_local));
    body.extend(i32c(-256)); // 0xffff_ff00u32
    body.push(Op::I32_LT_U);
    body.push(Op::I32_AND);

    body.extend(local_get(ptr_local));
    if len > 1 {
        body.extend(i32c((len - 1) as i32));
        body.push(Op::I32_ADD);
    }
    body.extend(i32c(16));
    body.push(Op::I32_SHR_U);
    body.push(Op::MEMORY_SIZE);
    body.push(0);
    body.push(Op::I32_LT_U);
    body.push(Op::I32_AND);
}

/// Push `1` iff `ptr` is 4-byte aligned and `[ptr .. ptr + len)` is within linear memory.
fn emit_in_bounds_aligned4(body: &mut Vec<u8>, ptr_local: u32, len: u32) {
    emit_in_bounds(body, ptr_local, len);
    body.extend(local_get(ptr_local));
    body.extend(i32c(3));
    body.push(Op::I32_AND);
    body.push(Op::I32_EQZ);
    body.push(Op::I32_AND);
}

/// Emit stdcall return sequence with constant `EAX` value, restoring `ACTUAL_RETURN` and `ESP`.
fn emit_ret_const(body: &mut Vec<u8>, esp_local: u32, eax_val: i32, stack_args: u32) {
    body.extend(set_reg(abi::EAX, i32c(eax_val)));
    load32(body, esp_local, 0, 2);
    body.push(Op::GLOBAL_SET);
    body.push(abi::ACTUAL_RETURN);
    body.extend(local_get(esp_local));
    body.extend(i32c(4 + (stack_args * 4) as i32));
    body.push(Op::I32_ADD);
    body.push(Op::GLOBAL_SET);
    body.push(abi::ESP);
    body.push(Op::RETURN);
}

/// Emit stdcall return sequence with `EAX` taken from `eax_local`.
fn emit_ret_local(body: &mut Vec<u8>, esp_local: u32, eax_local: u32, stack_args: u32) {
    body.extend(local_get(eax_local));
    body.push(Op::GLOBAL_SET);
    body.push(abi::EAX);
    load32(body, esp_local, 0, 2);
    body.push(Op::GLOBAL_SET);
    body.push(abi::ACTUAL_RETURN);
    body.extend(local_get(esp_local));
    body.extend(i32c(4 + (stack_args * 4) as i32));
    body.push(Op::I32_ADD);
    body.push(Op::GLOBAL_SET);
    body.push(abi::ESP);
    body.push(Op::RETURN);
}

/// Delegate unmodified guest frame to the original host trampoline table slot.
fn emit_fallback(body: &mut Vec<u8>, fallback_table_idx: i32) {
    body.push(Op::I32_CONST);
    body.extend(sleb(fallback_table_idx));
    body.push(Op::CALL_INDIRECT);
    body.push(0); // void_type
    body.push(0); // table 0
}

fn emit_max_s(body: &mut Vec<u8>, a: u32, b: u32) {
    body.extend(local_get(a));
    body.extend(local_get(b));
    body.extend(local_get(a));
    body.extend(local_get(b));
    body.push(Op::I32_GT_S);
    body.push(Op::SELECT);
}

fn emit_min_s(body: &mut Vec<u8>, a: u32, b: u32) {
    body.extend(local_get(a));
    body.extend(local_get(b));
    body.extend(local_get(a));
    body.extend(local_get(b));
    body.push(Op::I32_LT_S);
    body.push(Op::SELECT);
}

pub(super) fn emit_inline_shim(
    b: &mut WasmBuilder,
    void_type: u32,
    api: InlineApi,
    fallback_table_idx: i32,
) -> u32 {
    let (locals, body) = match api {
        InlineApi::OffsetRect => emit_offset_or_inflate_rect(false, fallback_table_idx),
        InlineApi::InflateRect => emit_offset_or_inflate_rect(true, fallback_table_idx),
        InlineApi::SetRect => emit_set_rect(fallback_table_idx),
        InlineApi::SetRectEmpty => emit_set_rect_empty(fallback_table_idx),
        InlineApi::CopyRect => emit_copy_rect(fallback_table_idx),
        InlineApi::IntersectRect => emit_intersect_rect(fallback_table_idx),
        InlineApi::UnionRect => emit_union_rect(fallback_table_idx),
        InlineApi::IsRectEmpty => emit_is_rect_empty(fallback_table_idx),
        InlineApi::PtInRect => emit_pt_in_rect(fallback_table_idx),
        InlineApi::InterlockedIncrement => emit_interlocked_inc_dec(true, fallback_table_idx),
        InlineApi::InterlockedDecrement => emit_interlocked_inc_dec(false, fallback_table_idx),
        InlineApi::InterlockedExchange => emit_interlocked_xchg(false, fallback_table_idx),
        InlineApi::InterlockedExchangeAdd => emit_interlocked_xchg(true, fallback_table_idx),
        InlineApi::InterlockedCompareExchange => emit_interlocked_cmpxchg(fallback_table_idx),
        InlineApi::EnterCriticalSection => emit_enter_cs(fallback_table_idx),
        InlineApi::LeaveCriticalSection => emit_leave_cs(fallback_table_idx),
    };
    b.add_func(FuncDef {
        type_idx: void_type,
        locals,
        body,
    })
}

/// `OffsetRect(lprc, dx, dy)` / `InflateRect(lprc, dx, dy)` (3 args, stdcall).
fn emit_offset_or_inflate_rect(inflate: bool, fallback: i32) -> (Vec<u8>, Vec<u8>) {
    // 0: esp, 1: p, 2: dx, 3: dy
    let locals = vec![I32; 4];
    let mut body = Vec::new();
    body.extend(reg(abi::ESP));
    body.extend(local_set(0));
    load32(&mut body, 0, 4, 2);
    body.extend(local_set(1));

    // NULL pointer returns 0.
    body.extend(local_get(1));
    body.push(Op::I32_EQZ);
    body.push(Op::IF);
    body.push(0x40);
    emit_ret_const(&mut body, 0, 0, 3);
    body.push(Op::END);

    emit_in_bounds(&mut body, 1, 16);
    body.push(Op::IF);
    body.push(0x40);
    load32(&mut body, 0, 8, 2);
    body.extend(local_set(2)); // dx
    load32(&mut body, 0, 12, 2);
    body.extend(local_set(3)); // dy

    let op_lt = if inflate { Op::I32_SUB } else { Op::I32_ADD };
    // left
    body.extend(local_get(1));
    load32(&mut body, 1, 0, 0);
    body.extend(local_get(2));
    body.push(op_lt);
    body.push(Op::I32_STORE);
    body.push(0);
    body.push(0);
    // top
    body.extend(local_get(1));
    load32(&mut body, 1, 4, 0);
    body.extend(local_get(3));
    body.push(op_lt);
    body.push(Op::I32_STORE);
    body.push(0);
    body.push(4);
    // right
    body.extend(local_get(1));
    load32(&mut body, 1, 8, 0);
    body.extend(local_get(2));
    body.push(Op::I32_ADD);
    body.push(Op::I32_STORE);
    body.push(0);
    body.push(8);
    // bottom
    body.extend(local_get(1));
    load32(&mut body, 1, 12, 0);
    body.extend(local_get(3));
    body.push(Op::I32_ADD);
    body.push(Op::I32_STORE);
    body.push(0);
    body.push(12);

    emit_ret_const(&mut body, 0, 1, 3);
    body.push(Op::END);

    emit_fallback(&mut body, fallback);
    (locals, body)
}

/// `SetRect(lprc, left, top, right, bottom)` (5 args, stdcall).
fn emit_set_rect(fallback: i32) -> (Vec<u8>, Vec<u8>) {
    // 0: esp, 1: p
    let locals = vec![I32; 2];
    let mut body = Vec::new();
    body.extend(reg(abi::ESP));
    body.extend(local_set(0));
    load32(&mut body, 0, 4, 2);
    body.extend(local_set(1));

    body.extend(local_get(1));
    body.push(Op::I32_EQZ);
    body.push(Op::IF);
    body.push(0x40);
    emit_ret_const(&mut body, 0, 0, 5);
    body.push(Op::END);

    emit_in_bounds(&mut body, 1, 16);
    body.push(Op::IF);
    body.push(0x40);
    for (i, stack_off) in [8u32, 12, 16, 20].iter().enumerate() {
        body.extend(local_get(1));
        load32(&mut body, 0, *stack_off, 2);
        body.push(Op::I32_STORE);
        body.push(0);
        body.push((i * 4) as u8);
    }
    emit_ret_const(&mut body, 0, 1, 5);
    body.push(Op::END);

    emit_fallback(&mut body, fallback);
    (locals, body)
}

/// `SetRectEmpty(lprc)` (1 arg, stdcall).
fn emit_set_rect_empty(fallback: i32) -> (Vec<u8>, Vec<u8>) {
    // 0: esp, 1: p
    let locals = vec![I32; 2];
    let mut body = Vec::new();
    body.extend(reg(abi::ESP));
    body.extend(local_set(0));
    load32(&mut body, 0, 4, 2);
    body.extend(local_set(1));

    body.extend(local_get(1));
    body.push(Op::I32_EQZ);
    body.push(Op::IF);
    body.push(0x40);
    emit_ret_const(&mut body, 0, 0, 1);
    body.push(Op::END);

    emit_in_bounds(&mut body, 1, 16);
    body.push(Op::IF);
    body.push(0x40);
    for off in [0u32, 4, 8, 12] {
        store32_const(&mut body, 1, off, 0, 0);
    }
    emit_ret_const(&mut body, 0, 1, 1);
    body.push(Op::END);

    emit_fallback(&mut body, fallback);
    (locals, body)
}

/// `CopyRect(lprcDst, lprcSrc)` (2 args, stdcall).
fn emit_copy_rect(fallback: i32) -> (Vec<u8>, Vec<u8>) {
    // 0: esp, 1: dst, 2: src, 3..6: l, t, r, b
    let locals = vec![I32; 7];
    let mut body = Vec::new();
    body.extend(reg(abi::ESP));
    body.extend(local_set(0));
    load32(&mut body, 0, 4, 2);
    body.extend(local_set(1));
    load32(&mut body, 0, 8, 2);
    body.extend(local_set(2));

    body.extend(local_get(1));
    body.push(Op::I32_EQZ);
    body.extend(local_get(2));
    body.push(Op::I32_EQZ);
    body.push(Op::I32_OR);
    body.push(Op::IF);
    body.push(0x40);
    emit_ret_const(&mut body, 0, 0, 2);
    body.push(Op::END);

    emit_in_bounds(&mut body, 1, 16);
    emit_in_bounds(&mut body, 2, 16);
    body.push(Op::I32_AND);
    body.push(Op::IF);
    body.push(0x40);
    for i in 0..4u32 {
        load32(&mut body, 2, i * 4, 0);
        body.extend(local_set(3 + i));
    }
    for i in 0..4u32 {
        store32_local(&mut body, 1, i * 4, 0, 3 + i);
    }
    emit_ret_const(&mut body, 0, 1, 2);
    body.push(Op::END);

    emit_fallback(&mut body, fallback);
    (locals, body)
}

/// `IntersectRect(lprcDst, lprcSrc1, lprcSrc2)` (3 args, stdcall).
fn emit_intersect_rect(fallback: i32) -> (Vec<u8>, Vec<u8>) {
    // 0: esp, 1: dst, 2: s1, 3: s2, 4: l, 5: t, 6: r, 7: b, 8: a, 9: b_tmp
    let locals = vec![I32; 10];
    let mut body = Vec::new();
    body.extend(reg(abi::ESP));
    body.extend(local_set(0));
    load32(&mut body, 0, 4, 2);
    body.extend(local_set(1));
    load32(&mut body, 0, 8, 2);
    body.extend(local_set(2));
    load32(&mut body, 0, 12, 2);
    body.extend(local_set(3));

    body.extend(local_get(1));
    body.push(Op::I32_EQZ);
    body.extend(local_get(2));
    body.push(Op::I32_EQZ);
    body.push(Op::I32_OR);
    body.extend(local_get(3));
    body.push(Op::I32_EQZ);
    body.push(Op::I32_OR);
    body.push(Op::IF);
    body.push(0x40);
    emit_ret_const(&mut body, 0, 0, 3);
    body.push(Op::END);

    emit_in_bounds(&mut body, 1, 16);
    emit_in_bounds(&mut body, 2, 16);
    body.push(Op::I32_AND);
    emit_in_bounds(&mut body, 3, 16);
    body.push(Op::I32_AND);
    body.push(Op::IF);
    body.push(0x40);
    // l = max_s(s1.l, s2.l)
    load32(&mut body, 2, 0, 0);
    body.extend(local_set(8));
    load32(&mut body, 3, 0, 0);
    body.extend(local_set(9));
    emit_max_s(&mut body, 8, 9);
    body.extend(local_set(4));
    // t = max_s(s1.t, s2.t)
    load32(&mut body, 2, 4, 0);
    body.extend(local_set(8));
    load32(&mut body, 3, 4, 0);
    body.extend(local_set(9));
    emit_max_s(&mut body, 8, 9);
    body.extend(local_set(5));
    // r = min_s(s1.r, s2.r)
    load32(&mut body, 2, 8, 0);
    body.extend(local_set(8));
    load32(&mut body, 3, 8, 0);
    body.extend(local_set(9));
    emit_min_s(&mut body, 8, 9);
    body.extend(local_set(6));
    // b = min_s(s1.b, s2.b)
    load32(&mut body, 2, 12, 0);
    body.extend(local_set(8));
    load32(&mut body, 3, 12, 0);
    body.extend(local_set(9));
    emit_min_s(&mut body, 8, 9);
    body.extend(local_set(7));

    // valid = (l <s r) && (t <s b)
    body.extend(local_get(4));
    body.extend(local_get(6));
    body.push(Op::I32_LT_S);
    body.extend(local_get(5));
    body.extend(local_get(7));
    body.push(Op::I32_LT_S);
    body.push(Op::I32_AND);
    body.push(Op::IF);
    body.push(0x40);
    store32_local(&mut body, 1, 0, 0, 4);
    store32_local(&mut body, 1, 4, 0, 5);
    store32_local(&mut body, 1, 8, 0, 6);
    store32_local(&mut body, 1, 12, 0, 7);
    emit_ret_const(&mut body, 0, 1, 3);
    body.push(Op::ELSE);
    for off in [0u32, 4, 8, 12] {
        store32_const(&mut body, 1, off, 0, 0);
    }
    emit_ret_const(&mut body, 0, 0, 3);
    body.push(Op::END);
    body.push(Op::END);

    emit_fallback(&mut body, fallback);
    (locals, body)
}

/// `UnionRect(lprcDst, lprcSrc1, lprcSrc2)` (3 args, stdcall).
fn emit_union_rect(fallback: i32) -> (Vec<u8>, Vec<u8>) {
    // 0: esp, 1: dst, 2: s1, 3: s2
    // 4..7: l1,t1,r1,b1, 8..11: l2,t2,r2,b2, 12: e1, 13: e2
    let locals = vec![I32; 14];
    let mut body = Vec::new();
    body.extend(reg(abi::ESP));
    body.extend(local_set(0));
    load32(&mut body, 0, 4, 2);
    body.extend(local_set(1));
    load32(&mut body, 0, 8, 2);
    body.extend(local_set(2));
    load32(&mut body, 0, 12, 2);
    body.extend(local_set(3));

    body.extend(local_get(1));
    body.push(Op::I32_EQZ);
    body.extend(local_get(2));
    body.push(Op::I32_EQZ);
    body.push(Op::I32_OR);
    body.extend(local_get(3));
    body.push(Op::I32_EQZ);
    body.push(Op::I32_OR);
    body.push(Op::IF);
    body.push(0x40);
    emit_ret_const(&mut body, 0, 0, 3);
    body.push(Op::END);

    emit_in_bounds(&mut body, 1, 16);
    emit_in_bounds(&mut body, 2, 16);
    body.push(Op::I32_AND);
    emit_in_bounds(&mut body, 3, 16);
    body.push(Op::I32_AND);
    body.push(Op::IF);
    body.push(0x40);
    for i in 0..4u32 {
        load32(&mut body, 2, i * 4, 0);
        body.extend(local_set(4 + i));
    }
    for i in 0..4u32 {
        load32(&mut body, 3, i * 4, 0);
        body.extend(local_set(8 + i));
    }
    // e1 = l1 >= r1 || t1 >= b1
    body.extend(local_get(4));
    body.extend(local_get(6));
    body.push(Op::I32_GE_S);
    body.extend(local_get(5));
    body.extend(local_get(7));
    body.push(Op::I32_GE_S);
    body.push(Op::I32_OR);
    body.extend(local_set(12));
    // e2 = l2 >= r2 || t2 >= b2
    body.extend(local_get(8));
    body.extend(local_get(10));
    body.push(Op::I32_GE_S);
    body.extend(local_get(9));
    body.extend(local_get(11));
    body.push(Op::I32_GE_S);
    body.push(Op::I32_OR);
    body.extend(local_set(13));

    body.extend(local_get(12));
    body.push(Op::IF);
    body.push(0x40);
    // e1 is true
    body.extend(local_get(13));
    body.push(Op::IF);
    body.push(0x40);
    // both empty
    for off in [0u32, 4, 8, 12] {
        store32_const(&mut body, 1, off, 0, 0);
    }
    emit_ret_const(&mut body, 0, 0, 3);
    body.push(Op::ELSE);
    // only s2 non-empty
    for i in 0..4u32 {
        store32_local(&mut body, 1, i * 4, 0, 8 + i);
    }
    emit_ret_const(&mut body, 0, 1, 3);
    body.push(Op::END);
    body.push(Op::ELSE);
    // e1 is false
    body.extend(local_get(13));
    body.push(Op::IF);
    body.push(0x40);
    // only s1 non-empty
    for i in 0..4u32 {
        store32_local(&mut body, 1, i * 4, 0, 4 + i);
    }
    emit_ret_const(&mut body, 0, 1, 3);
    body.push(Op::ELSE);
    // both non-empty: [min(l1,l2), min(t1,t2), max(r1,r2), max(b1,b2)]
    body.extend(local_get(1));
    emit_min_s(&mut body, 4, 8);
    body.push(Op::I32_STORE);
    body.push(0);
    body.push(0);
    body.extend(local_get(1));
    emit_min_s(&mut body, 5, 9);
    body.push(Op::I32_STORE);
    body.push(0);
    body.push(4);
    body.extend(local_get(1));
    emit_max_s(&mut body, 6, 10);
    body.push(Op::I32_STORE);
    body.push(0);
    body.push(8);
    body.extend(local_get(1));
    emit_max_s(&mut body, 7, 11);
    body.push(Op::I32_STORE);
    body.push(0);
    body.push(12);
    emit_ret_const(&mut body, 0, 1, 3);
    body.push(Op::END);
    body.push(Op::END);
    body.push(Op::END);

    emit_fallback(&mut body, fallback);
    (locals, body)
}

/// `IsRectEmpty(lprc)` (1 arg, stdcall).
fn emit_is_rect_empty(fallback: i32) -> (Vec<u8>, Vec<u8>) {
    // 0: esp, 1: p, 2: res
    let locals = vec![I32; 3];
    let mut body = Vec::new();
    body.extend(reg(abi::ESP));
    body.extend(local_set(0));
    load32(&mut body, 0, 4, 2);
    body.extend(local_set(1));

    // NULL rect is considered empty (returns 1, matching rectangles.rs:14).
    body.extend(local_get(1));
    body.push(Op::I32_EQZ);
    body.push(Op::IF);
    body.push(0x40);
    emit_ret_const(&mut body, 0, 1, 1);
    body.push(Op::END);

    emit_in_bounds(&mut body, 1, 16);
    body.push(Op::IF);
    body.push(0x40);
    load32(&mut body, 1, 0, 0);
    load32(&mut body, 1, 8, 0);
    body.push(Op::I32_GE_S);
    load32(&mut body, 1, 4, 0);
    load32(&mut body, 1, 12, 0);
    body.push(Op::I32_GE_S);
    body.push(Op::I32_OR);
    body.extend(local_set(2));
    emit_ret_local(&mut body, 0, 2, 1);
    body.push(Op::END);

    emit_fallback(&mut body, fallback);
    (locals, body)
}

/// `PtInRect(lprc, x, y)` (3 args, stdcall — POINT passed by value as x, y).
fn emit_pt_in_rect(fallback: i32) -> (Vec<u8>, Vec<u8>) {
    // 0: esp, 1: p, 2: x, 3: y, 4: res
    let locals = vec![I32; 5];
    let mut body = Vec::new();
    body.extend(reg(abi::ESP));
    body.extend(local_set(0));
    load32(&mut body, 0, 4, 2);
    body.extend(local_set(1));

    body.extend(local_get(1));
    body.push(Op::I32_EQZ);
    body.push(Op::IF);
    body.push(0x40);
    emit_ret_const(&mut body, 0, 0, 3);
    body.push(Op::END);

    emit_in_bounds(&mut body, 1, 16);
    body.push(Op::IF);
    body.push(0x40);
    load32(&mut body, 0, 8, 2);
    body.extend(local_set(2)); // x
    load32(&mut body, 0, 12, 2);
    body.extend(local_set(3)); // y

    // l <= x && x < r && t <= y && y < b
    load32(&mut body, 1, 0, 0);
    body.extend(local_get(2));
    body.push(Op::I32_LE_S);

    body.extend(local_get(2));
    load32(&mut body, 1, 8, 0);
    body.push(Op::I32_LT_S);
    body.push(Op::I32_AND);

    load32(&mut body, 1, 4, 0);
    body.extend(local_get(3));
    body.push(Op::I32_LE_S);
    body.push(Op::I32_AND);

    body.extend(local_get(3));
    load32(&mut body, 1, 12, 0);
    body.push(Op::I32_LT_S);
    body.push(Op::I32_AND);

    body.extend(local_set(4));
    emit_ret_local(&mut body, 0, 4, 3);
    body.push(Op::END);

    emit_fallback(&mut body, fallback);
    (locals, body)
}

/// `InterlockedIncrement(ptr)` / `InterlockedDecrement(ptr)` (1 arg, stdcall).
fn emit_interlocked_inc_dec(inc: bool, fallback: i32) -> (Vec<u8>, Vec<u8>) {
    // 0: esp, 1: ptr, 2: next
    let locals = vec![I32; 3];
    let mut body = Vec::new();
    body.extend(reg(abi::ESP));
    body.extend(local_set(0));
    load32(&mut body, 0, 4, 2);
    body.extend(local_set(1));

    emit_in_bounds_aligned4(&mut body, 1, 4);
    body.push(Op::IF);
    body.push(0x40);
    body.extend(local_get(1));
    load32(&mut body, 1, 0, 2);
    body.extend(i32c(1));
    body.push(if inc { Op::I32_ADD } else { Op::I32_SUB });
    body.push(Op::LOCAL_TEE);
    body.push(2);
    body.push(Op::I32_STORE);
    body.push(2);
    body.push(0);
    emit_ret_local(&mut body, 0, 2, 1);
    body.push(Op::END);

    emit_fallback(&mut body, fallback);
    (locals, body)
}

/// `InterlockedExchange(ptr, val)` / `InterlockedExchangeAdd(ptr, val)` (2 args, stdcall).
fn emit_interlocked_xchg(add: bool, fallback: i32) -> (Vec<u8>, Vec<u8>) {
    // 0: esp, 1: ptr, 2: prev
    let locals = vec![I32; 3];
    let mut body = Vec::new();
    body.extend(reg(abi::ESP));
    body.extend(local_set(0));
    load32(&mut body, 0, 4, 2);
    body.extend(local_set(1));

    emit_in_bounds_aligned4(&mut body, 1, 4);
    body.push(Op::IF);
    body.push(0x40);
    load32(&mut body, 1, 0, 2);
    body.extend(local_set(2)); // prev
    body.extend(local_get(1));
    if add {
        body.extend(local_get(2));
        load32(&mut body, 0, 8, 2);
        body.push(Op::I32_ADD);
    } else {
        load32(&mut body, 0, 8, 2);
    }
    body.push(Op::I32_STORE);
    body.push(2);
    body.push(0);
    emit_ret_local(&mut body, 0, 2, 2);
    body.push(Op::END);

    emit_fallback(&mut body, fallback);
    (locals, body)
}

/// `InterlockedCompareExchange(dst, exchange, comparand)` (3 args, stdcall).
fn emit_interlocked_cmpxchg(fallback: i32) -> (Vec<u8>, Vec<u8>) {
    // 0: esp, 1: ptr, 2: prev
    let locals = vec![I32; 3];
    let mut body = Vec::new();
    body.extend(reg(abi::ESP));
    body.extend(local_set(0));
    load32(&mut body, 0, 4, 2);
    body.extend(local_set(1));

    emit_in_bounds_aligned4(&mut body, 1, 4);
    body.push(Op::IF);
    body.push(0x40);
    load32(&mut body, 1, 0, 2);
    body.extend(local_set(2)); // prev
    body.extend(local_get(2));
    load32(&mut body, 0, 12, 2); // comparand
    body.push(Op::I32_EQ);
    body.push(Op::IF);
    body.push(0x40);
    body.extend(local_get(1));
    load32(&mut body, 0, 8, 2); // exchange
    body.push(Op::I32_STORE);
    body.push(2);
    body.push(0);
    body.push(Op::END);
    emit_ret_local(&mut body, 0, 2, 3);
    body.push(Op::END);

    emit_fallback(&mut body, fallback);
    (locals, body)
}

/// `EnterCriticalSection(lpCriticalSection)` (1 arg, stdcall).
/// Guest RAM mirror layout at `cs_ptr`:
/// - `+0`: `owner_tid` (`0` = unlocked, `tid >= 1` = owned)
/// - `+4`: `depth` (`0` = unlocked, `>= 1` = recursion depth)
/// - `+8`: `waiters` (maintained by host `Kernel::locks`)
/// - `+12`: `CS_MIRROR_MAGIC` (`0x4353_4d31` while initialized)
fn emit_enter_cs(fallback: i32) -> (Vec<u8>, Vec<u8>) {
    // 0: esp, 1: cs, 2: tid, 3: owner, 4: depth
    let locals = vec![I32; 5];
    let mut body = Vec::new();
    body.extend(reg(abi::ESP));
    body.extend(local_set(0));
    load32(&mut body, 0, 4, 2);
    body.extend(local_set(1));

    emit_in_bounds_aligned4(&mut body, 1, 24);
    body.push(Op::IF);
    body.push(0x40);
    // Verify initialized mirror magic.
    load32(&mut body, 1, 12, 2);
    body.extend(i32c(abi::CS_MIRROR_MAGIC as i32));
    body.push(Op::I32_EQ);
    body.push(Op::IF);
    body.push(0x40);
    // Load current thread id from `[TEB_BASE + 0x24]`.
    body.extend(reg(abi::TEB_BASE));
    body.push(Op::I32_LOAD);
    body.push(2);
    body.extend(uleb(0x24));
    body.extend(local_set(2)); // tid

    load32(&mut body, 1, 0, 2);
    body.extend(local_set(3)); // owner
    load32(&mut body, 1, 4, 2);
    body.extend(local_set(4)); // depth

    // Require valid current thread id (`tid != 0`).
    body.extend(local_get(2));
    body.push(Op::IF);
    body.push(0x40);
    // Uncontended acquire: strictly requires `owner == 0 && depth == 0 && waiters == 0`.
    body.extend(local_get(3));
    body.push(Op::I32_EQZ);
    body.push(Op::IF);
    body.push(0x40);
    body.extend(local_get(4));
    body.push(Op::I32_EQZ);
    load32(&mut body, 1, 8, 2); // waiters
    body.push(Op::I32_EQZ);
    body.push(Op::I32_AND);
    body.push(Op::IF);
    body.push(0x40);
    store32_local(&mut body, 1, 0, 2, 2); // owner = tid
    store32_const(&mut body, 1, 4, 2, 1); // depth = 1
    emit_ret_const(&mut body, 0, 0, 1);
    body.push(Op::END);
    body.push(Op::ELSE);
    // Recursive re-enter: strictly requires `owner == tid && depth != 0 && depth != u32::MAX`.
    body.extend(local_get(3));
    body.extend(local_get(2));
    body.push(Op::I32_EQ);
    body.extend(local_get(4));
    body.extend(i32c(0));
    body.push(Op::I32_NE);
    body.push(Op::I32_AND);
    body.extend(local_get(4));
    body.extend(i32c(-1));
    body.push(Op::I32_NE);
    body.push(Op::I32_AND);
    body.push(Op::IF);
    body.push(0x40);
    body.extend(local_get(1));
    body.extend(local_get(4));
    body.extend(i32c(1));
    body.push(Op::I32_ADD);
    body.push(Op::I32_STORE);
    body.push(2);
    body.push(4); // depth = depth + 1
    emit_ret_const(&mut body, 0, 0, 1);
    body.push(Op::END);
    body.push(Op::END);
    body.push(Op::END);
    body.push(Op::END);
    body.push(Op::END);

    emit_fallback(&mut body, fallback);
    (locals, body)
}

/// `LeaveCriticalSection(lpCriticalSection)` (1 arg, stdcall).
fn emit_leave_cs(fallback: i32) -> (Vec<u8>, Vec<u8>) {
    // 0: esp, 1: cs, 2: tid, 3: depth
    let locals = vec![I32; 4];
    let mut body = Vec::new();
    body.extend(reg(abi::ESP));
    body.extend(local_set(0));
    load32(&mut body, 0, 4, 2);
    body.extend(local_set(1));

    emit_in_bounds_aligned4(&mut body, 1, 24);
    body.push(Op::IF);
    body.push(0x40);
    load32(&mut body, 1, 12, 2);
    body.extend(i32c(abi::CS_MIRROR_MAGIC as i32));
    body.push(Op::I32_EQ);
    body.push(Op::IF);
    body.push(0x40);
    body.extend(reg(abi::TEB_BASE));
    body.push(Op::I32_LOAD);
    body.push(2);
    body.extend(uleb(0x24));
    body.extend(local_set(2)); // tid

    // Fast path requires `tid != 0 && owner == tid`.
    body.extend(local_get(2));
    body.extend(i32c(0));
    body.push(Op::I32_NE);
    load32(&mut body, 1, 0, 2);
    body.extend(local_get(2));
    body.push(Op::I32_EQ);
    body.push(Op::I32_AND);
    body.push(Op::IF);
    body.push(0x40);
    load32(&mut body, 1, 4, 2);
    body.extend(local_set(3)); // depth

    // Recursive release (`depth > 1`): decrement depth without touching waiters.
    body.extend(local_get(3));
    body.extend(i32c(1));
    body.push(Op::I32_GT_U);
    body.push(Op::IF);
    body.push(0x40);
    body.extend(local_get(1));
    body.extend(local_get(3));
    body.extend(i32c(1));
    body.push(Op::I32_SUB);
    body.push(Op::I32_STORE);
    body.push(2);
    body.push(4);
    emit_ret_const(&mut body, 0, 0, 1);
    body.push(Op::END);

    // Final release with 0 waiters (`depth == 1 && waiters == 0`): clear owner & depth.
    body.extend(local_get(3));
    body.extend(i32c(1));
    body.push(Op::I32_EQ);
    load32(&mut body, 1, 8, 2);
    body.push(Op::I32_EQZ);
    body.push(Op::I32_AND);
    body.push(Op::IF);
    body.push(0x40);
    store32_const(&mut body, 1, 0, 2, 0);
    store32_const(&mut body, 1, 4, 2, 0);
    emit_ret_const(&mut body, 0, 0, 1);
    body.push(Op::END);
    body.push(Op::END);
    body.push(Op::END);
    body.push(Op::END);

    emit_fallback(&mut body, fallback);
    (locals, body)
}
