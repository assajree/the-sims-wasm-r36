//! Native ARM64/host fast-path implementations for `env.nativeKernel(op, a0, a1, a2) -> i32`.
//!
//! Each kernel mirrors the exact architectural side-effects (memory + x86 registers + flags)
//! of the recognized Complete Collection routines in `crates/compiler/src/translate/kernels/`.
//! If any guard fails (aliasing, out-of-bounds, unexpected alpha, insufficient budget),
//! the kernel returns `0` without mutating any guest state so Wasm falls back safely.

use crate::scheduler::ThreadStoreData;
use wasmtime::{AsContextMut, Caller, Global, Val};

const EAX: usize = 0;
const ECX: usize = 1;
const EDX: usize = 2;
const EBX: usize = 3;
const ESP: usize = 4;
const EBP: usize = 5;
const ESI: usize = 6;
const EDI: usize = 7;
const FLAGS: usize = 8;
const TRAP_VA: usize = 11;
const ACTUAL_RETURN: usize = 14;

const ZF: u32 = 0x40;
const PF: u32 = 0x04;
const SF: u32 = 0x80;

const ALPHA: u32 = 0x6e5c0c;
const SOURCE: u32 = 0x6e5c4c;
const PREVIOUS: u32 = 0x6e5d0c;
const BLEND: u32 = 0x6e5e5c;
const DATA_BYTES: u32 = BLEND + 32768 - ALPHA;

#[inline(always)]
fn get_reg(regs: &[Global; 16], caller: &mut Caller<'_, ThreadStoreData>, idx: usize) -> u32 {
    regs[idx].get(caller.as_context_mut()).unwrap_i32() as u32
}

#[inline(always)]
fn set_reg(regs: &[Global; 16], caller: &mut Caller<'_, ThreadStoreData>, idx: usize, val: u32) {
    let _ = regs[idx].set(caller.as_context_mut(), Val::I32(val as i32));
}

#[inline(always)]
fn disjoint(a: u32, alen: u32, b: u32, blen: u32) -> bool {
    let a_end = u64::from(a) + u64::from(alen);
    let b_end = u64::from(b) + u64::from(blen);
    a_end <= u64::from(b) || b_end <= u64::from(a)
}

#[inline(always)]
fn within(addr: u32, len: u32, mem_len: usize) -> bool {
    (u64::from(addr) + u64::from(len)) <= (mem_len as u64)
}

#[inline(always)]
unsafe fn read_u16_le(base: *const u8, addr: u32) -> u32 {
    let p = base.add(addr as usize);
    u32::from(u16::from_le_bytes([*p, *p.add(1)]))
}

#[inline(always)]
unsafe fn write_u16_le(base: *mut u8, addr: u32, val: u32) {
    let b = (val as u16).to_le_bytes();
    let p = base.add(addr as usize);
    *p = b[0];
    *p.add(1) = b[1];
}

#[inline(always)]
unsafe fn read_u32_le(base: *const u8, addr: u32) -> u32 {
    let p = base.add(addr as usize);
    u32::from_le_bytes([*p, *p.add(1), *p.add(2), *p.add(3)])
}

#[inline(always)]
unsafe fn write_u32_le(base: *mut u8, addr: u32, val: u32) {
    let b = val.to_le_bytes();
    let p = base.add(addr as usize);
    *p = b[0];
    *p.add(1) = b[1];
    *p.add(2) = b[2];
    *p.add(3) = b[3];
}

/// Bit-exact RGB565 channel blend matching `compositor.rs::channels()`.
/// Returns `(res, out_a, out_b, out_t2)`.
#[inline(always)]
unsafe fn blend_channels(blend_ptr: *const u8, a: u32, b: u32, t1: u32) -> (u32, u32, u32, u32) {
    let t2 = (((a >> 11) & 31) + t1) << 5;
    let r = u32::from(*blend_ptr.add((t2 + ((b >> 11) & 31)) as usize));
    let g_row = (((a >> 6) & 31) + t1) << 5;
    let g = u32::from(*blend_ptr.add((g_row + ((b >> 6) & 31)) as usize));
    let b_row = ((a & 31) + t1) << 5;
    let out_b = b & 31;
    let out_a = u32::from(*blend_ptr.add((b_row + out_b) as usize));
    let res = (((r << 5) | g) << 6) | out_a;
    (res, out_a, out_b, t2)
}

/// Dispatch `env.nativeKernel(op, budget, arg1, arg2) -> consumed_ticks (0 = fallback)`.
pub fn handle_native_kernel(
    caller: &mut Caller<'_, ThreadStoreData>,
    op: i32,
    budget: i32,
    _arg1: i32,
    _arg2: i32,
) -> i32 {
    let budget_u = budget as u32;
    match op {
        1 => compositor_565_full(caller, budget_u),
        2 => compositor_alpha_full(caller, budget_u),
        3 => compositor_alpha_masked(caller, budget_u),
        4 => string_hash(caller, budget_u),
        5 => rect_scan_index(caller),
        6 => rect_scan_last_or_max(caller),
        7 => compositor_alpha_whole(caller),
        _ => 0,
    }
}

/// `op = 1`: `0x499c44` (`0x499b54` all-blended 32-pixel RGB565 span).
fn compositor_565_full(caller: &mut Caller<'_, ThreadStoreData>, budget: u32) -> i32 {
    let regs = caller.data().regs();
    let edi = get_reg(&regs, caller, EDI);
    if edi != 31 {
        return 0;
    }
    let edx = get_reg(&regs, caller, EDX);
    if edx >= 64 || (edx & 1) != 0 {
        return 0;
    }
    let count = (64 - edx) >> 1;
    if count == 0 || count > budget {
        return 0;
    }
    let ebp = get_reg(&regs, caller, EBP);
    let esp = get_reg(&regs, caller, ESP);
    if ebp < 24 || esp < 4 {
        return 0;
    }
    let frame = ebp - 24;
    let pushed = esp - 4;

    let mem = caller.data().memory();
    let data = mem.data_mut(caller.as_context_mut());
    let mem_len = data.len();

    if !within(ALPHA, DATA_BYTES, mem_len)
        || !within(frame, 52, mem_len)
        || !disjoint(frame, 52, ALPHA, DATA_BYTES)
        || !within(pushed, 4, mem_len)
        || !disjoint(pushed, 4, ALPHA, DATA_BYTES)
        || !disjoint(pushed, 4, frame, 52)
    {
        return 0;
    }

    let base = data.as_mut_ptr();
    let dst_slot = ebp + 24;
    let mut dst = unsafe { read_u32_le(base, dst_slot) };
    let bytes = count * 2;
    if !within(dst, bytes, mem_len)
        || !disjoint(dst, bytes, ALPHA, DATA_BYTES)
        || !disjoint(dst, bytes, frame, 52)
        || !disjoint(dst, bytes, pushed, 4)
    {
        return 0;
    }

    // Validate all alpha values <= 255 before mutating guest state.
    unsafe {
        let mut idx = edx;
        while idx < 64 {
            if read_u16_le(base, ALPHA + idx) > 255 {
                return 0;
            }
            idx += 2;
        }

        let blend_ptr = base.add(BLEND as usize);
        let mut idx = edx;
        let mut last_t1 = 0u32;
        let mut last_b = 0u32;
        let mut last_t2 = 0u32;
        let mut last_res = 0u32;
        while idx < 64 {
            let alpha = read_u16_le(base, ALPHA + idx);
            let t1 = (alpha >> 3) << 5;
            if idx + 2 < 64 && t1 == 0 {
                // alpha < 8: quantized weight 0 -> previous pixel directly (0 BLEND table misses)
                let b = read_u16_le(base, PREVIOUS + idx);
                write_u16_le(base, dst, b & 0xf7df);
            } else {
                let a = read_u16_le(base, SOURCE + idx);
                let b = read_u16_le(base, PREVIOUS + idx);
                let (res, _out_a, out_b, out_t2) = blend_channels(blend_ptr, a, b, t1);
                write_u16_le(base, dst, res);
                last_t1 = t1;
                last_b = out_b;
                last_t2 = out_t2;
                last_res = res;
            }
            idx += 2;
            dst = dst.wrapping_add(2);
        }

        write_u32_le(base, pushed, 31);
        write_u32_le(base, frame, last_t1);
        write_u32_le(base, dst_slot, dst);

        set_reg(&regs, caller, EAX, dst.wrapping_sub(2));
        set_reg(&regs, caller, ECX, last_b);
        set_reg(&regs, caller, EBX, last_t2);
        set_reg(&regs, caller, ESI, last_res);
        set_reg(&regs, caller, EDX, 64);
        set_reg(&regs, caller, FLAGS, ZF | PF);
    }

    count as i32
}

/// `op = 2`: `0x49892f` (`0x498830` all-blended 32-pixel span, 8-bit alpha).
fn compositor_alpha_full(caller: &mut Caller<'_, ThreadStoreData>, budget: u32) -> i32 {
    let regs = caller.data().regs();
    let esi = get_reg(&regs, caller, ESI);
    if esi >= 64 || (esi & 1) != 0 {
        return 0;
    }
    let count = (64 - esi) >> 1;
    if count == 0 || count > budget {
        return 0;
    }
    let ebp = get_reg(&regs, caller, EBP);
    if ebp < 12 {
        return 0;
    }
    let frame = ebp - 12;

    let mem = caller.data().memory();
    let data = mem.data_mut(caller.as_context_mut());
    let mem_len = data.len();

    if !within(ALPHA, DATA_BYTES, mem_len)
        || !within(frame, 44, mem_len)
        || !disjoint(frame, 44, ALPHA, DATA_BYTES)
    {
        return 0;
    }

    let base = data.as_mut_ptr();
    let src_slot = ebp + 28;
    let mut src = unsafe { read_u32_le(base, src_slot) };
    let dst_off = unsafe { read_u32_le(base, ebp + 8) };
    let mut dst = src.wrapping_add(dst_off);
    let bytes = count * 2;

    if !within(src, bytes, mem_len)
        || !within(dst, bytes, mem_len)
        || !disjoint(src, bytes, frame, 44)
        || !disjoint(dst, bytes, frame, 44)
        || !disjoint(dst, bytes, ALPHA, DATA_BYTES)
        || !disjoint(dst, bytes, src, bytes)
    {
        return 0;
    }

    unsafe {
        let blend_ptr = base.add(BLEND as usize);
        let mut idx = esi;
        let mut last_t1 = 0u32;
        let mut last_b = 0u32;
        let mut last_t2 = 0u32;
        let mut last_res = 0u32;
        while idx < 64 {
            let alpha = u32::from(*base.add((ALPHA + idx) as usize));
            let t1 = (alpha >> 3) << 5;
            let a = read_u16_le(base, src);
            let b = read_u16_le(base, PREVIOUS + idx);
            let (res, _out_a, out_b, out_t2) = blend_channels(blend_ptr, a, b, t1);
            write_u16_le(base, dst, res);
            last_t1 = t1;
            last_b = out_b;
            last_t2 = out_t2;
            last_res = res;
            idx += 2;
            src = src.wrapping_add(2);
            dst = dst.wrapping_add(2);
        }

        write_u32_le(base, frame, last_t1);
        write_u32_le(base, src_slot, src);

        set_reg(&regs, caller, EAX, dst_off);
        set_reg(&regs, caller, ECX, src.wrapping_sub(2));
        set_reg(&regs, caller, EDX, last_b);
        set_reg(&regs, caller, EBX, last_t2);
        set_reg(&regs, caller, EDI, last_res);
        set_reg(&regs, caller, ESI, 64);
        set_reg(&regs, caller, FLAGS, ZF | PF);
    }

    count as i32
}

/// `op = 3`: `0x4989ff` (`0x498830` masked 32-pixel span, bit-skipping via `trailing_zeros`).
fn compositor_alpha_masked(caller: &mut Caller<'_, ThreadStoreData>, budget: u32) -> i32 {
    let regs = caller.data().regs();
    let esi = get_reg(&regs, caller, ESI);
    if esi >= 64 || (esi & 1) != 0 {
        return 0;
    }
    let pixels = (64 - esi) >> 1;
    let ticks = pixels * 2;
    if ticks == 0 || ticks > budget {
        return 0;
    }
    let ebp = get_reg(&regs, caller, EBP);
    if ebp < 40 {
        return 0;
    }
    let frame = ebp - 40;

    let mem = caller.data().memory();
    let data = mem.data_mut(caller.as_context_mut());
    let mem_len = data.len();

    if !within(ALPHA, DATA_BYTES, mem_len)
        || !within(frame, 72, mem_len)
        || !disjoint(frame, 72, ALPHA, DATA_BYTES)
    {
        return 0;
    }

    let base = data.as_mut_ptr();
    let bit_slot = ebp - 12;
    let start_bit = esi >> 1;
    let cur_bit = unsafe { read_u32_le(base, bit_slot) };
    if cur_bit != (1u32 << start_bit) {
        return 0;
    }

    let mask = unsafe { read_u32_le(base, ebp + 28) };
    let src_slot = ebp - 8;
    let src_start = unsafe { read_u32_le(base, src_slot) };
    let dst_off = unsafe { read_u32_le(base, ebp + 8) };
    let dst_start = src_start.wrapping_add(dst_off);
    let bytes = pixels * 2;

    if !within(src_start, bytes, mem_len)
        || !within(dst_start, bytes, mem_len)
        || !disjoint(src_start, bytes, frame, 72)
        || !disjoint(dst_start, bytes, frame, 72)
        || !disjoint(dst_start, bytes, ALPHA, DATA_BYTES)
        || !disjoint(dst_start, bytes, src_start, bytes)
    {
        return 0;
    }

    let active_mask = mask >> start_bit;

    unsafe {
        // Validate alpha <= 255 for all selected pixels before mutating state.
        let mut check_m = active_mask;
        while check_m != 0 {
            let rel = check_m.trailing_zeros();
            let idx = esi + (rel << 1);
            if read_u16_le(base, ALPHA + idx) > 255 {
                return 0;
            }
            check_m &= check_m - 1;
        }

        if active_mask != 0 {
            let blend_ptr = base.add(BLEND as usize);
            let mut m = active_mask;
            let mut last_t1 = 0u32;
            let mut last_b = 0u32;
            let mut last_t2 = 0u32;
            let mut last_res = 0u32;
            let mut last_src = 0u32;
            while m != 0 {
                let rel = m.trailing_zeros();
                let off = rel << 1;
                let idx = esi + off;
                let alpha = read_u16_le(base, ALPHA + idx);
                let t1 = (alpha >> 3) << 5;
                let s_ptr = src_start.wrapping_add(off);
                let a = read_u16_le(base, s_ptr);
                let b = read_u16_le(base, PREVIOUS + idx);
                let (res, _out_a, out_b, out_t2) = blend_channels(blend_ptr, a, b, t1);
                write_u16_le(base, dst_start.wrapping_add(off), res);
                last_t1 = t1;
                last_b = out_b;
                last_t2 = out_t2;
                last_res = res;
                last_src = s_ptr;
                m &= m - 1;
            }
            write_u32_le(base, frame, last_t1);
            set_reg(&regs, caller, ECX, last_src);
            set_reg(&regs, caller, EDX, last_b);
            set_reg(&regs, caller, EBX, last_t2);
            set_reg(&regs, caller, EDI, last_res);
        }

        let high_bit_set = (mask & 0x8000_0000) != 0;
        let last_eax = if high_bit_set { dst_off } else { mask };
        let last_trap = if high_bit_set { 0x498a0b } else { 0x498a91 };
        write_u32_le(base, src_slot, src_start.wrapping_add(bytes));
        write_u32_le(base, bit_slot, 0);

        set_reg(&regs, caller, EAX, last_eax);
        set_reg(&regs, caller, ESI, 64);
        set_reg(&regs, caller, FLAGS, ZF | PF);
        set_reg(&regs, caller, TRAP_VA, last_trap);
    }

    ticks as i32
}

/// `op = 4`: `0x5b8dc7` (`0x5b8dba` signed-byte string hash — ~12% CPU in Neighborhood).
fn string_hash(caller: &mut Caller<'_, ThreadStoreData>, budget: u32) -> i32 {
    let regs = caller.data().regs();
    let max_len = budget.min(4096);
    if max_len < 2 {
        return 0;
    }

    let mut ptr = get_reg(&regs, caller, EDX);
    let mut hash = get_reg(&regs, caller, EAX);
    let mut ch = get_reg(&regs, caller, ECX);

    let mem = caller.data().memory();
    let data = mem.data(caller.as_context_mut());
    let mem_len = data.len();

    // Clamp max_len to safe readable memory (need ptr + count + 1 <= mem_len).
    if (ptr as usize) + 2 > mem_len {
        return 0;
    }
    let avail = ((mem_len - 1) - (ptr as usize)).min(max_len as usize) as u32;
    if avail < 2 {
        return 0;
    }

    let base = data.as_ptr();
    let mut shifted;
    let mut next_byte;
    let mut count = 0u32;

    unsafe {
        loop {
            let sx = (ch as u8) as i8 as i32 as u32;
            hash = hash.wrapping_add(sx).wrapping_mul(0x401);
            next_byte = u32::from(*base.add((ptr as usize) + 1));
            shifted = hash >> 6;
            hash ^= shifted;
            ptr = ptr.wrapping_add(1);
            ch = (sx & !0xff) | next_byte;
            count += 1;
            if count >= avail || next_byte == 0 {
                break;
            }
        }
    }

    // Match `flag_logic()` on `sign_byte(next_byte)`.
    let nb = next_byte as u8;
    let mut flags = 0u32;
    if nb == 0 {
        flags |= ZF;
    }
    if (nb & 0x80) != 0 {
        flags |= SF;
    }
    if (nb.count_ones() & 1) == 0 {
        flags |= PF;
    }

    set_reg(&regs, caller, EAX, hash);
    set_reg(&regs, caller, ECX, ch);
    set_reg(&regs, caller, EDX, ptr);
    set_reg(&regs, caller, ESI, shifted);
    set_reg(&regs, caller, FLAGS, flags);

    count as i32
}

/// `op = 5`: `0x00469792` (`thiscall(ecx, [esp+4])`, `ret 4`).
/// Scans 20-byte rect entries `[l, t, r, b, prio]` from `[ecx+0xc]..[ecx+0x10]`
/// and returns the first intersecting index `(p - begin) / 20`, or `-1`.
fn rect_scan_index(caller: &mut Caller<'_, ThreadStoreData>) -> i32 {
    let regs = caller.data().regs();
    let ecx = get_reg(&regs, caller, ECX);
    let esp = get_reg(&regs, caller, ESP);

    let mem = caller.data().memory();
    let data = mem.data(caller.as_context_mut());
    let mem_len = data.len();

    if !within(esp, 8, mem_len) || !within(ecx, 20, mem_len) {
        return 0;
    }
    let base = data.as_ptr();
    let (ret_addr, rect_ptr, begin, end) = unsafe {
        (
            read_u32_le(base, esp),
            read_u32_le(base, esp.wrapping_add(4)),
            read_u32_le(base, ecx.wrapping_add(0x0c)),
            read_u32_le(base, ecx.wrapping_add(0x10)),
        )
    };
    if begin == end {
        set_reg(&regs, caller, EAX, u32::MAX);
        set_reg(&regs, caller, ACTUAL_RETURN, ret_addr);
        set_reg(&regs, caller, ESP, esp.wrapping_add(8));
        return 1;
    }
    if end < begin || (end - begin) % 20 != 0 || !within(begin, end - begin, mem_len) || !within(rect_ptr, 16, mem_len) {
        return 0;
    }

    let result: u32 = unsafe {
        let rl = read_u32_le(base, rect_ptr) as i32;
        let rt = read_u32_le(base, rect_ptr + 4) as i32;
        let rr = read_u32_le(base, rect_ptr + 8) as i32;
        let rb = read_u32_le(base, rect_ptr + 12) as i32;

        let mut p = begin;
        let mut found = u32::MAX;
        while p < end {
            let pb = read_u32_le(base, p + 12) as i32;
            if rt < pb {
                let pt = read_u32_le(base, p + 4) as i32;
                if rb > pt {
                    let pr = read_u32_le(base, p + 8) as i32;
                    if rl < pr {
                        let pl = read_u32_le(base, p) as i32;
                        if rr > pl {
                            found = (p - begin) / 20;
                            break;
                        }
                    }
                }
            }
            p += 20;
        }
        found
    };

    set_reg(&regs, caller, EAX, result);
    set_reg(&regs, caller, ACTUAL_RETURN, ret_addr);
    set_reg(&regs, caller, ESP, esp.wrapping_add(8));
    1
}

/// `op = 6`: `0x004697dd` (`thiscall(ecx, [esp+4])`, `ret 4`).
/// Top in-lot hotspot (~12-16% guest CPU): scans two 20-byte dirty/sprite rect
/// vectors (`[ecx+4]` and optional `[ecx+8]`), returning the first entry with
/// `prio == 0x7fffffff` or the last intersecting entry pointer (`0` if none).
fn rect_scan_last_or_max(caller: &mut Caller<'_, ThreadStoreData>) -> i32 {
    let regs = caller.data().regs();
    let ecx = get_reg(&regs, caller, ECX);
    let esp = get_reg(&regs, caller, ESP);

    let mem = caller.data().memory();
    let data = mem.data(caller.as_context_mut());
    let mem_len = data.len();

    if !within(esp, 8, mem_len) || !within(ecx, 12, mem_len) {
        return 0;
    }
    let base = data.as_ptr();
    let (ret_addr, rect_ptr, vec1, vec2) = unsafe {
        (
            read_u32_le(base, esp),
            read_u32_le(base, esp.wrapping_add(4)),
            read_u32_le(base, ecx.wrapping_add(4)),
            read_u32_le(base, ecx.wrapping_add(8)),
        )
    };
    if !within(vec1, 8, mem_len) || !within(rect_ptr, 16, mem_len) {
        return 0;
    }
    let (b1, e1) = unsafe { (read_u32_le(base, vec1), read_u32_le(base, vec1 + 4)) };
    if b1 != e1 && (e1 < b1 || (e1 - b1) % 20 != 0 || !within(b1, e1 - b1, mem_len)) {
        return 0;
    }
    let (b2, e2) = if vec2 != 0 {
        if !within(vec2, 8, mem_len) {
            return 0;
        }
        let pair = unsafe { (read_u32_le(base, vec2), read_u32_le(base, vec2 + 4)) };
        if pair.0 != pair.1 && (pair.1 < pair.0 || (pair.1 - pair.0) % 20 != 0 || !within(pair.0, pair.1 - pair.0, mem_len)) {
            return 0;
        }
        pair
    } else {
        (0, 0)
    };

    let result: u32 = unsafe {
        let rl = read_u32_le(base, rect_ptr) as i32;
        let rt = read_u32_le(base, rect_ptr + 4) as i32;
        let rr = read_u32_le(base, rect_ptr + 8) as i32;
        let rb = read_u32_le(base, rect_ptr + 12) as i32;

        let mut last = 0u32;
        let mut early = false;

        let mut p = b1;
        while p < e1 {
            if rt < read_u32_le(base, p + 12) as i32
                && rb > read_u32_le(base, p + 4) as i32
                && rl < read_u32_le(base, p + 8) as i32
                && rr > read_u32_le(base, p) as i32
            {
                last = p;
                if read_u32_le(base, p + 16) == 0x7fff_ffff {
                    early = true;
                    break;
                }
            }
            p += 20;
        }

        if !early && b2 < e2 {
            let mut p = b2;
            while p < e2 {
                if rt < read_u32_le(base, p + 12) as i32
                    && rb > read_u32_le(base, p + 4) as i32
                    && rl < read_u32_le(base, p + 8) as i32
                    && rr > read_u32_le(base, p) as i32
                {
                    last = p;
                    if read_u32_le(base, p + 16) == 0x7fff_ffff {
                        break;
                    }
                }
                p += 20;
            }
        }
        last
    };

    set_reg(&regs, caller, EAX, result);
    set_reg(&regs, caller, ACTUAL_RETURN, ret_addr);
    set_reg(&regs, caller, ESP, esp.wrapping_add(8));
    1
}

/// Compute tight `[min_addr, span_len)` bounds for a 2D strided plane (supports negative pitch).
#[inline(always)]
fn plane_bounds(
    base: u32,
    pitch: i32,
    row_bytes: u32,
    height: u32,
    mem_len: usize,
) -> Option<(u32, u32)> {
    if height == 0 || row_bytes == 0 {
        return Some((base, 0));
    }
    let first = i64::from(base);
    let last = first.checked_add(i64::from(height - 1).checked_mul(i64::from(pitch))?)?;
    let min_addr = first.min(last);
    let max_end = first.max(last).checked_add(i64::from(row_bytes))?;
    if min_addr < 0 || max_end < min_addr || (max_end as u64) > (mem_len as u64) {
        return None;
    }
    Some((min_addr as u32, (max_end - min_addr) as u32))
}

/// `op = 7`: Whole-function replacement for `0x00498830` (`__fastcall`, `ret 0x1c`).
/// Signature:
///   ecx = dst_base (RGB565), edx = src_base (RGB565)
///   [esp+0x00] = ret_addr
///   [esp+0x04] = alpha_base (u8), [esp+0x08] = dst_pitch, [esp+0x0c] = src_pitch,
///   [esp+0x10] = alpha_pitch, [esp+0x14] = width, [esp+0x18] = height, [esp+0x1c] = alpha_bias.
/// Eliminates ~25% of in-lot / camera-pan guest CPU (`0x498ab6`, `0x4988c6`, `0x4989dc`, etc.)
/// using ARM64 NEON 16-pixel transparent-skip & opaque 32-byte memcpy fast-paths.
fn compositor_alpha_whole(caller: &mut Caller<'_, ThreadStoreData>) -> i32 {
    let regs = caller.data().regs();
    let dst_base = get_reg(&regs, caller, ECX);
    let src_base = get_reg(&regs, caller, EDX);
    let esp = get_reg(&regs, caller, ESP);

    let mem = caller.data().memory();
    let data = mem.data_mut(caller.as_context_mut());
    let mem_len = data.len();

    if !within(esp, 0x20, mem_len) || !within(BLEND, 32768, mem_len) {
        return 0;
    }

    let base = data.as_mut_ptr();
    let (ret_addr, alpha_base, dst_pitch, src_pitch, alpha_pitch, width_i, height, alpha_bias) = unsafe {
        (
            read_u32_le(base, esp),
            read_u32_le(base, esp.wrapping_add(0x04)),
            read_u32_le(base, esp.wrapping_add(0x08)) as i32,
            read_u32_le(base, esp.wrapping_add(0x0c)) as i32,
            read_u32_le(base, esp.wrapping_add(0x10)) as i32,
            read_u32_le(base, esp.wrapping_add(0x14)) as i32,
            read_u32_le(base, esp.wrapping_add(0x18)),
            read_u32_le(base, esp.wrapping_add(0x1c)) as i32,
        )
    };

    if height == 0 {
        set_reg(&regs, caller, ACTUAL_RETURN, ret_addr);
        set_reg(&regs, caller, ESP, esp.wrapping_add(0x20));
        return 1;
    }
    if width_i <= 0 {
        return 0;
    }
    let width = width_i as u32;
    let Some(row_bytes_16) = width.checked_mul(2) else {
        return 0;
    };

    let Some((dst_min, dst_len)) = plane_bounds(dst_base, dst_pitch, row_bytes_16, height, mem_len)
    else {
        return 0;
    };
    let Some((src_min, src_len)) = plane_bounds(src_base, src_pitch, row_bytes_16, height, mem_len)
    else {
        return 0;
    };
    let Some((alpha_min, alpha_len)) =
        plane_bounds(alpha_base, alpha_pitch, width, height, mem_len)
    else {
        return 0;
    };

    if !disjoint(dst_min, dst_len, src_min, src_len)
        || !disjoint(dst_min, dst_len, alpha_min, alpha_len)
        || !disjoint(dst_min, dst_len, BLEND, 32768)
    {
        return 0;
    }

    unsafe {
        let blend_ptr = base.add(BLEND as usize);
        let w = width as usize;
        // Iterate bottom-up (y = height - 1 down to 0) to match 0x498830 exact row order.
        let mut y = height;
        while y > 0 {
            y -= 1;
            let yi = y as i64;
            let dst_off = (i64::from(dst_base) + yi * i64::from(dst_pitch)) as usize;
            let src_off = (i64::from(src_base) + yi * i64::from(src_pitch)) as usize;
            let alp_off = (i64::from(alpha_base) + yi * i64::from(alpha_pitch)) as usize;

            let dst_row = base.add(dst_off);
            let src_row = base.add(src_off);
            let alp_row = base.add(alp_off);

            let mut x = 0usize;
            #[cfg(target_arch = "aarch64")]
            if alpha_bias == 0 {
                use std::arch::aarch64::{vld1q_u8, vmaxvq_u8, vminvq_u8, vst1q_u8};
                while x + 16 <= w {
                    let va = vld1q_u8(alp_row.add(x));
                    if vmaxvq_u8(va) <= 7 {
                        // All 16 pixels transparent -> skip immediately.
                        x += 16;
                        continue;
                    }
                    if vminvq_u8(va) >= 248 {
                        // All 16 pixels opaque -> 32-byte NEON copy.
                        let sp = src_row.add(x * 2);
                        let dp = dst_row.add(x * 2);
                        vst1q_u8(dp, vld1q_u8(sp));
                        vst1q_u8(dp.add(16), vld1q_u8(sp.add(16)));
                        x += 16;
                        continue;
                    }
                    // Mixed span: handle 16 pixels scalar.
                    let end = x + 16;
                    while x < end {
                        let a = *alp_row.add(x);
                        if a >= 248 {
                            let sp = src_row.add(x * 2);
                            let dp = dst_row.add(x * 2);
                            *dp = *sp;
                            *dp.add(1) = *sp.add(1);
                        } else if a > 7 {
                            let sp = src_row.add(x * 2);
                            let dp = dst_row.add(x * 2);
                            let sv = u32::from(u16::from_le_bytes([*sp, *sp.add(1)]));
                            let dv = u32::from(u16::from_le_bytes([*dp, *dp.add(1)]));
                            let t1 = (u32::from(a) >> 3) << 5;
                            let (res, _, _, _) = blend_channels(blend_ptr, sv, dv, t1);
                            let b = (res as u16).to_le_bytes();
                            *dp = b[0];
                            *dp.add(1) = b[1];
                        }
                        x += 1;
                    }
                }
            }

            while x < w {
                let a = i32::from(*alp_row.add(x)) + alpha_bias;
                if a >= 248 {
                    let sp = src_row.add(x * 2);
                    let dp = dst_row.add(x * 2);
                    *dp = *sp;
                    *dp.add(1) = *sp.add(1);
                } else if a > 7 {
                    let sp = src_row.add(x * 2);
                    let dp = dst_row.add(x * 2);
                    let sv = u32::from(u16::from_le_bytes([*sp, *sp.add(1)]));
                    let dv = u32::from(u16::from_le_bytes([*dp, *dp.add(1)]));
                    let t1 = ((a as u32) >> 3) << 5;
                    let (res, _, _, _) = blend_channels(blend_ptr, sv, dv, t1);
                    let b = (res as u16).to_le_bytes();
                    *dp = b[0];
                    *dp.add(1) = b[1];
                }
                x += 1;
            }
        }
    }

    set_reg(&regs, caller, ACTUAL_RETURN, ret_addr);
    set_reg(&regs, caller, ESP, esp.wrapping_add(0x20));
    1
}
