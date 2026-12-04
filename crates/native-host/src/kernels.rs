//! Native ARM64/host fast-path implementations for `env.nativeKernel(op, a0, a1, a2) -> i32`.
//!
//! Each kernel mirrors the exact architectural side-effects (memory + x86 registers + flags)
//! of the recognized Complete Collection routines in `crates/compiler/src/translate/kernels/`.
//! If any guard fails (aliasing, out-of-bounds, unexpected alpha, insufficient budget),
//! the kernel returns `0` without mutating any guest state so Wasm falls back safely.

use crate::scheduler::ThreadStoreData;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use symphonia::core::codecs::audio::{
    well_known::CODEC_ID_MP3, AudioCodecParameters, AudioDecoder,
};
use symphonia::core::packet::Packet;
use wasmtime::{AsContextMut, Caller, Global, Val};

static RLE8_OK: AtomicU64 = AtomicU64::new(0);
static RLE8_FALLBACK: [AtomicU64; 10] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];
static MP3_OK: AtomicU64 = AtomicU64::new(0);
static MP3_FALLBACK: AtomicU64 = AtomicU64::new(0);
static MP3_RESETS: AtomicU64 = AtomicU64::new(0);
static MP3_NONZERO: AtomicU64 = AtomicU64::new(0);
static ISO_WALL_OK: AtomicU64 = AtomicU64::new(0);
static ISO_WALL_FB: AtomicU64 = AtomicU64::new(0);
static ISO_MASKED_OK: AtomicU64 = AtomicU64::new(0);
static ISO_MASKED_FB: AtomicU64 = AtomicU64::new(0);
static GC_SWEEP_OK: AtomicU64 = AtomicU64::new(0);
static GC_SWEEP_YIELD: AtomicU64 = AtomicU64::new(0);
static SPR_ZBLIT_OK: AtomicU64 = AtomicU64::new(0);
static SPR_ZBLIT_FB: AtomicU64 = AtomicU64::new(0);
static MP3_REINT_OK: AtomicU64 = AtomicU64::new(0);
static PACODE_MAT_OK: AtomicU64 = AtomicU64::new(0);

#[inline(always)]
fn rle8_fb(reason: usize) -> i32 {
    if reason < RLE8_FALLBACK.len() {
        RLE8_FALLBACK[reason].fetch_add(1, Ordering::Relaxed);
    }
    0
}

pub fn dump_kernel_stats() {
    let rle_ok = RLE8_OK.load(Ordering::Relaxed);
    let rle_fb: Vec<(usize, u64)> = RLE8_FALLBACK
        .iter()
        .enumerate()
        .map(|(i, c)| (i, c.load(Ordering::Relaxed)))
        .filter(|(_, v)| *v > 0)
        .collect();
    let mp3_ok = MP3_OK.load(Ordering::Relaxed);
    let mp3_fb = MP3_FALLBACK.load(Ordering::Relaxed);
    let mp3_rst = MP3_RESETS.load(Ordering::Relaxed);
    let mp3_nz = MP3_NONZERO.load(Ordering::Relaxed);
    let wall_ok = ISO_WALL_OK.load(Ordering::Relaxed);
    let wall_fb = ISO_WALL_FB.load(Ordering::Relaxed);
    let mask_ok = ISO_MASKED_OK.load(Ordering::Relaxed);
    let mask_fb = ISO_MASKED_FB.load(Ordering::Relaxed);
    let gc_ok = GC_SWEEP_OK.load(Ordering::Relaxed);
    let gc_yd = GC_SWEEP_YIELD.load(Ordering::Relaxed);
    let sz_ok = SPR_ZBLIT_OK.load(Ordering::Relaxed);
    let sz_fb = SPR_ZBLIT_FB.load(Ordering::Relaxed);
    let reint_ok = MP3_REINT_OK.load(Ordering::Relaxed);
    let mat_ok = PACODE_MAT_OK.load(Ordering::Relaxed);
    if rle_ok > 0
        || !rle_fb.is_empty()
        || mp3_ok > 0
        || mp3_fb > 0
        || wall_ok > 0
        || mask_ok > 0
        || gc_ok > 0
        || sz_ok > 0
        || reint_ok > 0
        || mat_ok > 0
    {
        println!("\n--- Native Kernel Diagnostics ---");
        println!("  RLE8 (op=8): ok={rle_ok}, fallbacks={rle_fb:?}");
        println!("  MP3 (op=10): ok={mp3_ok}, nonzero={mp3_nz}, fallback={mp3_fb}, resets={mp3_rst}");
        println!("  IsoWallCols (op=14): ok={wall_ok}, fallback={wall_fb}");
        println!("  IsoMaskedSpan (op=15): ok={mask_ok}, fallback={mask_fb}");
        println!("  CacheGcSweep (op=16): done={gc_ok}, yield={gc_yd}");
        println!("  IsoSpriteZBlit (op=17): ok={sz_ok}, fallback={sz_fb}");
        println!("  Mp3Reinterleave (op=18): ok={reint_ok}");
        println!("  PacodeMat3x3 (op=19): ok={mat_ok}");
    }
}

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
        8 => rle8_blit_rgb565(caller),
        9 => bitmap_font_glyph_blit(caller),
        10 => mp3_decode_frame(caller),
        11 => mp3_deinterleave_pcm(caller),
        12 => iso_floor_span(caller),
        13 => hash_iter_next(caller),
        14 => iso_wall_cols(caller),
        15 => iso_masked_span(caller),
        16 => cache_gc_sweep(caller),
        17 => iso_sprite_z_blit(caller),
        18 => mp3_reinterleave(caller),
        19 => pacode_mat3x3(caller),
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

/// Fill `count` 16-bit RGB565 pixels at `dst` with `color` using 64-bit stores.
#[inline(always)]
unsafe fn fill_u16_span(mut dst: *mut u8, mut count: usize, color: u16) {
    let pair = u32::from(color) | (u32::from(color) << 16);
    let quad = u64::from(pair) | (u64::from(pair) << 32);
    let q_bytes = quad.to_le_bytes();
    while count >= 4 {
        std::ptr::copy_nonoverlapping(q_bytes.as_ptr(), dst, 8);
        dst = dst.add(8);
        count -= 4;
    }
    let c_bytes = color.to_le_bytes();
    while count > 0 {
        *dst = c_bytes[0];
        *dst.add(1) = c_bytes[1];
        dst = dst.add(2);
        count -= 1;
    }
}

/// `op = 8`: `0x6064b8 -> 0x6068ff` inside `0x00606395` (RLE8 8-bit palettized -> 16-bit RGB565 blitter).
/// Replaces the 4 scalar pixel loops (`0x606501`, `0x60666f`, `0x6066a6`, `0x606784`, `0x6067e7`, `0x6068cd`)
/// with span-clipped native Rust + 64-bit run fills and stack-cached L1 RGB565 palette.
fn rle8_blit_rgb565(caller: &mut Caller<'_, ThreadStoreData>) -> i32 {
    let regs = caller.data().regs();
    let ebp = get_reg(&regs, caller, EBP);
    let ebx = get_reg(&regs, caller, EBX);
    let edi = get_reg(&regs, caller, EDI);

    let mem = caller.data().memory();
    let data = mem.data_mut(caller.as_context_mut());
    let mem_len = data.len();

    if ebp < 0x28 || !within(ebp - 0x28, 0x28, mem_len) || !within(edi, 0x24, mem_len) {
        return rle8_fb(0);
    }

    let base = data.as_mut_ptr();
    let compression = unsafe { read_u32_le(base, edi.wrapping_add(0x1e)) };
    if compression != 1 {
        // Matches `cmp [edi+0x1e], 1; jne 0x6068ff` -> skip blit and jump straight to Unlock.
        RLE8_OK.fetch_add(1, Ordering::Relaxed);
        return 1;
    }

    let (clipped, mut row_ptr, stride_px, this_ptr, dst_origin, clip_l, clip_t, clip_r, clip_b) =
        unsafe {
            (
                *base.add((ebp - 0x01) as usize),
                read_u32_le(base, ebp - 0x08),
                read_u32_le(base, ebp - 0x10) as i32,
                read_u32_le(base, ebp - 0x14),
                read_u32_le(base, ebp - 0x28),
                read_u32_le(base, ebp - 0x0c) as i32,
                read_u32_le(base, ebp - 0x18) as i32,
                read_u32_le(base, ebp - 0x20) as i32,
                read_u32_le(base, ebp - 0x1c) as i32,
            )
        };

    if !within(this_ptr, 0x2c, mem_len) {
        return rle8_fb(1);
    }
    let (pal_ptr, bmp_height, transp_idx) = unsafe {
        (
            read_u32_le(base, this_ptr.wrapping_add(0x08)),
            read_u32_le(base, this_ptr.wrapping_add(0x24)) as i32,
            read_u32_le(base, this_ptr.wrapping_add(0x28)),
        )
    };
    if !within(pal_ptr, 256 * 4, mem_len) {
        return rle8_fb(2);
    }

    // Cache 256-entry RGB565 palette on stack (512 bytes in L1).
    let mut pal = [0u16; 256];
    unsafe {
        let p = base.add(pal_ptr as usize);
        for (i, slot) in pal.iter_mut().enumerate() {
            let off = i * 4;
            *slot = u16::from_le_bytes([*p.add(off), *p.add(off + 1)]);
        }
    }

    let mut src = ebx;
    let stride_bytes = stride_px.wrapping_mul(2) as u32;
    let has_transp = transp_idx != 0xffff_ffff;
    let transp_u8 = transp_idx as u8;
    let mut ops = 0u32;

    if clipped == 0 {
        let mut cur_dst = row_ptr;
        loop {
            ops += 1;
            if ops > 1_000_000 || !within(src, 2, mem_len) {
                return rle8_fb(3);
            }
            let (b0, b1) = unsafe { (*base.add(src as usize), *base.add((src + 1) as usize)) };
            src = src.wrapping_add(2);

            if b0 != 0 {
                // Encoded run: `b0` pixels of palette index `b1`.
                let n = usize::from(b0);
                let byte_len = (n * 2) as u32;
                if !has_transp || b1 != transp_u8 {
                    if !within(cur_dst, byte_len, mem_len) {
                        return rle8_fb(4);
                    }
                    unsafe {
                        fill_u16_span(base.add(cur_dst as usize), n, pal[usize::from(b1)]);
                    }
                }
                cur_dst = cur_dst.wrapping_add(byte_len);
            } else {
                match b1 {
                    0 => {
                        // End of line
                        row_ptr = row_ptr.wrapping_add(stride_bytes);
                        cur_dst = row_ptr;
                    }
                    1 => {
                        // End of bitmap
                        RLE8_OK.fetch_add(1, Ordering::Relaxed);
                        return 1;
                    }
                    2 => {
                        // Delta (dx, dy)
                        if !within(src, 2, mem_len) {
                            return rle8_fb(5);
                        }
                        let (dx, dy) = unsafe {
                            (
                                i32::from(*base.add(src as usize)),
                                i32::from(*base.add((src + 1) as usize)),
                            )
                        };
                        src = src.wrapping_add(2);
                        let dy_px = dy.wrapping_mul(stride_px);
                        cur_dst = cur_dst.wrapping_add(dx.wrapping_add(dy_px).wrapping_mul(2) as u32);
                        row_ptr = row_ptr.wrapping_add(dy_px.wrapping_mul(2) as u32);
                    }
                    n_u8 => {
                        // Absolute mode: `n_u8` literal indices (+ pad byte if odd)
                        let n = usize::from(n_u8);
                        let pad = n & 1;
                        if !within(src, (n + pad) as u32, mem_len)
                            || !within(cur_dst, (n * 2) as u32, mem_len)
                        {
                            return rle8_fb(6);
                        }
                        unsafe {
                            let sp = base.add(src as usize);
                            let mut dp = base.add(cur_dst as usize);
                            if !has_transp {
                                for i in 0..n {
                                    let c = pal[usize::from(*sp.add(i))].to_le_bytes();
                                    *dp = c[0];
                                    *dp.add(1) = c[1];
                                    dp = dp.add(2);
                                }
                            } else {
                                for i in 0..n {
                                    let idx = *sp.add(i);
                                    if idx != transp_u8 {
                                        let c = pal[usize::from(idx)].to_le_bytes();
                                        *dp = c[0];
                                        *dp.add(1) = c[1];
                                    }
                                    dp = dp.add(2);
                                }
                            }
                        }
                        src = src.wrapping_add((n + pad) as u32);
                        cur_dst = cur_dst.wrapping_add((n * 2) as u32);
                    }
                }
            }
        }
    } else {
        // Clipped path (`0x606649..0x6068fa`)
        let mut x: i32 = 0;
        let mut y: i32 = bmp_height.wrapping_sub(1);
        let mut cur_dst = row_ptr;

        loop {
            ops += 1;
            if ops > 1_000_000 || !within(src, 2, mem_len) {
                return rle8_fb(7);
            }
            let (b0, b1) = unsafe { (*base.add(src as usize), *base.add((src + 1) as usize)) };
            src = src.wrapping_add(2);

            if b0 != 0 {
                let n = i32::from(b0);
                if y >= clip_t && y < clip_b {
                    let lo = x.max(clip_l);
                    let hi = x.wrapping_add(n).min(clip_r);
                    if lo < hi {
                        let vis = (hi - lo) as usize;
                        let byte_len = (vis * 2) as u32;
                        if !has_transp || b1 != transp_u8 {
                            if !within(cur_dst, byte_len, mem_len) {
                                return rle8_fb(8);
                            }
                            unsafe {
                                fill_u16_span(base.add(cur_dst as usize), vis, pal[usize::from(b1)]);
                            }
                        }
                        cur_dst = cur_dst.wrapping_add(byte_len);
                    }
                }
                x = x.wrapping_add(n);
            } else {
                match b1 {
                    0 => {
                        // End of line
                        if y >= clip_t && y < clip_b {
                            row_ptr = row_ptr.wrapping_add(stride_bytes);
                            cur_dst = row_ptr;
                        }
                        y = y.wrapping_sub(1);
                        x = 0;
                    }
                    1 => {
                        // End of bitmap
                        RLE8_OK.fetch_add(1, Ordering::Relaxed);
                        return 1;
                    }
                    2 => {
                        // Delta (dx, dy)
                        if !within(src, 2, mem_len) {
                            return rle8_fb(7);
                        }
                        let (dx, dy) = unsafe {
                            (
                                i32::from(*base.add(src as usize)),
                                i32::from(*base.add((src + 1) as usize)),
                            )
                        };
                        src = src.wrapping_add(2);
                        x = x.wrapping_add(dx);
                        y = y.wrapping_sub(dy);
                        if y >= clip_t && y < clip_b {
                            let row_off = y.wrapping_mul(stride_px).wrapping_add(clip_l).wrapping_mul(2);
                            row_ptr = dst_origin.wrapping_add(row_off as u32);
                            if x >= clip_l && x < clip_r {
                                cur_dst = row_ptr.wrapping_add(x.wrapping_sub(clip_l).wrapping_mul(2) as u32);
                            }
                        }
                    }
                    n_u8 => {
                        // Absolute mode
                        let n = i32::from(n_u8);
                        let n_u = n as usize;
                        let pad = n_u & 1;
                        if !within(src, (n_u + pad) as u32, mem_len) {
                            return rle8_fb(9);
                        }
                        if y >= clip_t && y < clip_b {
                            let lo = x.max(clip_l);
                            let hi = x.wrapping_add(n).min(clip_r);
                            if lo < hi {
                                let start_i = (lo - x) as usize;
                                let vis = (hi - lo) as usize;
                                let byte_len = (vis * 2) as u32;
                                if !within(cur_dst, byte_len, mem_len) {
                                    return rle8_fb(9);
                                }
                                unsafe {
                                    let sp = base.add((src as usize) + start_i);
                                    let mut dp = base.add(cur_dst as usize);
                                    if !has_transp {
                                        for i in 0..vis {
                                            let c = pal[usize::from(*sp.add(i))].to_le_bytes();
                                            *dp = c[0];
                                            *dp.add(1) = c[1];
                                            dp = dp.add(2);
                                        }
                                    } else {
                                        for i in 0..vis {
                                            let idx = *sp.add(i);
                                            if idx != transp_u8 {
                                                let c = pal[usize::from(idx)].to_le_bytes();
                                                *dp = c[0];
                                                *dp.add(1) = c[1];
                                            }
                                            dp = dp.add(2);
                                        }
                                    }
                                }
                                cur_dst = cur_dst.wrapping_add(byte_len);
                            }
                        }
                        x = x.wrapping_add(n);
                        src = src.wrapping_add((n_u + pad) as u32);
                    }
                }
            }
        }
    }
}

/// `op = 9`: `0x60aad3 -> 0x60ab6c` inside `0x0060a98a` (1bpp Bitmap Font Glyph -> RGB565 blitter).
/// Eliminates per-pixel calls to `0x6094eb` (`GetGlyphPixel`), `0x609342` (`GetGlyphBitmapPtr`),
/// and `0x609589` (`IsDBCS`) — previously ~9% of in-lot guest CPU.
fn bitmap_font_glyph_blit(caller: &mut Caller<'_, ThreadStoreData>) -> i32 {
    const G_LANGUAGE: u32 = 0x6ff420;
    let regs = caller.data().regs();
    let ebp = get_reg(&regs, caller, EBP);
    let ebx = get_reg(&regs, caller, EBX);
    let esi = get_reg(&regs, caller, ESI);
    let edi = get_reg(&regs, caller, EDI);

    let mem = caller.data().memory();
    let data = mem.data_mut(caller.as_context_mut());
    let mem_len = data.len();

    if ebp < 0x2c
        || !within(ebp - 0x2c, 0x48, mem_len)
        || !within(G_LANGUAGE, 4, mem_len)
        || !within(esi, 0x20, mem_len)
        || !within(edi, 0x3c, mem_len)
    {
        return 0;
    }

    let base = data.as_mut_ptr();
    let lang = unsafe { read_u32_le(base, G_LANGUAGE) };
    // Fall back on CJK DBCS languages (JP=15, SC=17, TC=18, KR=20); Thai (19) and English are single-byte.
    if matches!(lang, 15 | 17 | 18 | 20) {
        return 0;
    }

    let (cluster_idx, glyph_w, glyph_h, surf_w, surf_h, base_x, base_y, has_bg, bg_color) = unsafe {
        (
            read_u32_le(base, ebp - 0x04),
            read_u32_le(base, ebp - 0x18) as i32,
            read_u32_le(base, ebp - 0x14) as i32,
            read_u32_le(base, ebp - 0x24) as i32,
            read_u32_le(base, ebp - 0x28) as i32,
            read_u32_le(base, ebp + 0x0c) as i32,
            read_u32_le(base, ebp + 0x10) as i32,
            *base.add((ebp + 0x18) as usize),
            read_u16_le(base, ebp - 0x2c) as u16,
        )
    };

    if glyph_w <= 0 || glyph_h <= 0 {
        return 1;
    }

    let entry_addr = ebx.wrapping_add(cluster_idx);
    if !within(entry_addr, 0x10, mem_len) {
        return 0;
    }
    let (ch, dx, dy) = unsafe {
        (
            u32::from(*base.add((entry_addr + 0x08) as usize)),
            i32::from(*base.add((entry_addr + 0x0b) as usize) as i8),
            i32::from(*base.add((entry_addr + 0x0e) as usize) as i8),
        )
    };

    let (fg_color, font_holder, dst_bits, dst_stride_px) = unsafe {
        (
            read_u16_le(base, esi.wrapping_add(0x14)) as u16,
            read_u32_le(base, esi.wrapping_add(0x1c)),
            read_u32_le(base, edi.wrapping_add(0x34)),
            read_u32_le(base, edi.wrapping_add(0x38)) as i32,
        )
    };
    if !within(font_holder, 4, mem_len) {
        return 0;
    }
    let font = unsafe { read_u32_le(base, font_holder) };
    if !within(font, 0x34, mem_len) {
        return 0;
    }

    let (font_valid, glyph_table, font_w, font_h, glyph_stride, top_pad) = unsafe {
        (
            read_u32_le(base, font),
            read_u32_le(base, font.wrapping_add(0x04)),
            read_u32_le(base, font.wrapping_add(0x08)) as i32,
            read_u32_le(base, font.wrapping_add(0x0c)) as i32,
            read_u32_le(base, font.wrapping_add(0x20)),
            read_u32_le(base, font.wrapping_add(0x2c)) as i32,
        )
    };
    if font_valid == 0 || font_w <= 0 || font_h <= 0 {
        return 1;
    }

    let ox = dx.wrapping_add(base_x);
    let oy = dy.wrapping_add(base_y);
    let gx0 = 0.max(-ox);
    let gx1 = glyph_w.min(font_w).min(surf_w.wrapping_sub(ox));
    let gy0 = 0.max(top_pad).max(-oy);
    let gy1 = glyph_h.min(top_pad.wrapping_add(font_h)).min(surf_h.wrapping_sub(oy));
    if gx0 >= gx1 || gy0 >= gy1 {
        return 1;
    }

    let row_bytes = (font_w + 7) / 8;
    let glyph_base = glyph_table.wrapping_add(glyph_stride.wrapping_mul(ch));
    let glyph_needed = ((gy1 - top_pad) as u32).saturating_mul(row_bytes as u32);
    if !within(glyph_base, glyph_needed, mem_len) {
        return 0;
    }

    // Verify destination span bounds across all visible rows before writing.
    let first_py = oy + gy0;
    let last_py = oy + gy1 - 1;
    let min_px = ox + gx0;
    let max_px_end = ox + gx1;
    let idx_a = i64::from(first_py) * i64::from(dst_stride_px);
    let idx_b = i64::from(last_py) * i64::from(dst_stride_px);
    let min_off = i64::from(dst_bits) + (idx_a.min(idx_b) + i64::from(min_px)) * 2;
    let max_end = i64::from(dst_bits) + (idx_a.max(idx_b) + i64::from(max_px_end)) * 2;
    if min_off < 0 || max_end < min_off || (max_end as u64) > (mem_len as u64) {
        return 0;
    }

    let color_bytes = (if has_bg != 0 { bg_color } else { fg_color }).to_le_bytes();
    unsafe {
        for gy in gy0..gy1 {
            let ry = gy - top_pad;
            let src_row = base.add(glyph_base.wrapping_add((ry * row_bytes) as u32) as usize);
            let py = oy + gy;
            let dst_row = base.add(
                dst_bits.wrapping_add(((py * dst_stride_px + ox) * 2) as u32) as usize,
            );
            for gx in gx0..gx1 {
                let byte = *src_row.add((gx >> 3) as usize);
                if (byte & (0x80u8 >> (gx & 7))) != 0 {
                    let dp = dst_row.add((gx as usize) * 2);
                    *dp = color_bytes[0];
                    *dp.add(1) = color_bytes[1];
                }
            }
        }
    }
    1
}

struct NativeMp3State {
    decoder: Box<dyn AudioDecoder>,
    just_reset: bool,
    last_used: u64,
}

struct Mp3DecoderPool {
    entries: HashMap<u32, NativeMp3State>,
    tick: u64,
}

impl Mp3DecoderPool {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            tick: 0,
        }
    }

    fn get_or_create(&mut self, this_ptr: u32) -> Option<&mut NativeMp3State> {
        self.tick = self.tick.wrapping_add(1);
        let now = self.tick;
        if !self.entries.contains_key(&this_ptr) {
            if self.entries.len() >= 16 {
                if let Some(&oldest) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, v)| v.last_used)
                    .map(|(k, _)| k)
                {
                    self.entries.remove(&oldest);
                }
            }
            let mut params = AudioCodecParameters::new();
            params.for_codec(CODEC_ID_MP3);
            let decoder = symphonia::default::get_codecs()
                .make_audio_decoder(&params, &Default::default())
                .ok()?;
            self.entries.insert(
                this_ptr,
                NativeMp3State {
                    decoder,
                    just_reset: true,
                    last_used: now,
                },
            );
        }
        let st = self.entries.get_mut(&this_ptr)?;
        st.last_used = now;
        Some(st)
    }
}

static MP3_POOL: OnceLock<Mutex<Mp3DecoderPool>> = OnceLock::new();

/// `op = 10`: Whole-function replacement for `0x0062f56b` (`CMpegLayer3::DecodeFrame(out_pcm_buf)`).
/// Offloads the entire guest `LBMPEG` software MP3 decoder (`0x62cxxx..0x631xxx`, ~30% of panning CPU)
/// to native Rust `symphonia` (`MpaDecoder`) while preserving per-instance MP3 bit reservoir state.
fn mp3_decode_frame(caller: &mut Caller<'_, ThreadStoreData>) -> i32 {
    let regs = caller.data().regs();
    let this_ptr = get_reg(&regs, caller, ECX);
    let esp = get_reg(&regs, caller, ESP);

    let mem = caller.data().memory();
    let data = mem.data_mut(caller.as_context_mut());
    let mem_len = data.len();

    if !within(esp, 8, mem_len) || !within(this_ptr, 0x4a60, mem_len) {
        MP3_FALLBACK.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let base = data.as_mut_ptr();
    let (ret_addr, out_pcm_buf, pcm_frame_bytes, frame_payload_bytes, frame_start, skip_samples) =
        unsafe {
            (
                read_u32_le(base, esp),
                read_u32_le(base, esp.wrapping_add(4)),
                read_u32_le(base, this_ptr.wrapping_add(0x248c)),
                read_u32_le(base, this_ptr.wrapping_add(0x2498)),
                read_u32_le(base, this_ptr.wrapping_add(0x24a4)),
                read_u32_le(base, this_ptr.wrapping_add(0x4a58)) as i32,
            )
        };

    let Some(frame_len) = frame_payload_bytes.checked_add(4) else {
        MP3_FALLBACK.fetch_add(1, Ordering::Relaxed);
        return 0;
    };
    if !(4..=4096).contains(&frame_len)
        || pcm_frame_bytes == 0
        || pcm_frame_bytes > 4608
        || (pcm_frame_bytes & 1) != 0
        || !within(frame_start, frame_len, mem_len)
        || !within(out_pcm_buf, pcm_frame_bytes, mem_len)
    {
        MP3_FALLBACK.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let frame_slice =
        unsafe { std::slice::from_raw_parts(base.add(frame_start as usize), frame_len as usize) };
    if frame_slice[0] != 0xff || (frame_slice[1] & 0xe0) != 0xe0 {
        MP3_FALLBACK.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let pool = MP3_POOL.get_or_init(|| Mutex::new(Mp3DecoderPool::new()));
    let mut guard = pool.lock().unwrap();
    let Some(state) = guard.get_or_create(this_ptr) else {
        MP3_FALLBACK.fetch_add(1, Ordering::Relaxed);
        return 0;
    };

    // Only reset Symphonia's bit reservoir & synthesis filterbank when `CMpegBase::Open`
    // starts/seeks a new stream (`skip_samples > 0` on the first frame after Open).
    if skip_samples > 0 {
        if !state.just_reset {
            state.decoder.reset();
            state.just_reset = true;
            MP3_RESETS.fetch_add(1, Ordering::Relaxed);
        }
    } else {
        state.just_reset = false;
    }

    let packet = Packet::new(0, Default::default(), Default::default(), frame_slice);
    let audio = match state.decoder.decode(&packet) {
        Ok(audio) => audio,
        Err(_) => {
            MP3_FALLBACK.fetch_add(1, Ordering::Relaxed);
            return 0;
        }
    };

    let n_samples = audio.samples_interleaved();
    if n_samples * 2 != pcm_frame_bytes as usize || n_samples > 2304 {
        MP3_FALLBACK.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let mut pcm = [0i16; 2304];
    audio.copy_to_slice_interleaved(&mut pcm[..n_samples]);
    drop(guard);

    if pcm[..n_samples].iter().any(|&s| s != 0) {
        MP3_NONZERO.fetch_add(1, Ordering::Relaxed);
    }

    unsafe {
        let dst = base.add(out_pcm_buf as usize);
        #[cfg(target_endian = "little")]
        {
            std::ptr::copy_nonoverlapping(
                pcm.as_ptr() as *const u8,
                dst,
                pcm_frame_bytes as usize,
            );
        }
        #[cfg(not(target_endian = "little"))]
        {
            for (i, &s) in pcm[..n_samples].iter().enumerate() {
                let b = s.to_le_bytes();
                *dst.add(i * 2) = b[0];
                *dst.add(i * 2 + 1) = b[1];
            }
        }
    }

    MP3_OK.fetch_add(1, Ordering::Relaxed);
    set_reg(&regs, caller, EAX, 0);
    set_reg(&regs, caller, ACTUAL_RETURN, ret_addr);
    set_reg(&regs, caller, ESP, esp.wrapping_add(8));
    1
}

/// `op = 11`: `0x5f7cc6 -> 0x5f7d20` inside `0x005f7b85` (`cHitMp3DecoderDataSource::Read`).
/// De-interleaves `edi` `i16` PCM samples across `eax` channels from `[esi+0x1244]` into
/// `out_ch_ptrs[0..eax]` in native Rust (eliminating `0x5f7cff` 2.65%).
fn mp3_deinterleave_pcm(caller: &mut Caller<'_, ThreadStoreData>) -> i32 {
    let regs = caller.data().regs();
    let esi = get_reg(&regs, caller, ESI);
    let channels = get_reg(&regs, caller, EAX) as i32;
    let count = get_reg(&regs, caller, EDI) as i32;
    let ebp = get_reg(&regs, caller, EBP);

    if !matches!(channels, 1 | 2) || count <= 0 || ebp < 0x10 {
        return 0;
    }

    let mem = caller.data().memory();
    let data = mem.data_mut(caller.as_context_mut());
    let mem_len = data.len();

    if !within(ebp - 0x10, 0x1c, mem_len) || !within(esi, 0x4a58, mem_len) {
        return 0;
    }

    let base = data.as_mut_ptr();
    let (out_ch_ptrs, dst_off, src_off) = unsafe {
        (
            read_u32_le(base, ebp.wrapping_add(0x08)),
            read_u32_le(base, ebp.wrapping_sub(0x08)) as i32,
            read_u32_le(base, esi.wrapping_add(0x4a54)) as i32,
        )
    };
    if dst_off < 0 || src_off < 0 || !within(out_ch_ptrs, (channels as u32) * 4, mem_len) {
        return 0;
    }

    let ch_u = channels as u32;
    let cnt_u = count as u32;
    let src_start = esi
        .wrapping_add(0x1244)
        .wrapping_add((src_off as u32).wrapping_mul(ch_u).wrapping_mul(2));
    let src_bytes = cnt_u.wrapping_mul(ch_u).wrapping_mul(2);
    if !within(src_start, src_bytes, mem_len) {
        return 0;
    }

    let dst_bytes = cnt_u.wrapping_mul(2);
    let dst_byte_off = (dst_off as u32).wrapping_mul(2);

    if channels == 1 {
        let ch0 = unsafe { read_u32_le(base, out_ch_ptrs) };
        if ch0 != 0 {
            let dst0 = ch0.wrapping_add(dst_byte_off);
            if !within(dst0, dst_bytes, mem_len) || !disjoint(src_start, src_bytes, dst0, dst_bytes)
            {
                return 0;
            }
            unsafe {
                std::ptr::copy_nonoverlapping(
                    base.add(src_start as usize),
                    base.add(dst0 as usize),
                    dst_bytes as usize,
                );
            }
        }
    } else {
        let (ch0, ch1) = unsafe {
            (
                read_u32_le(base, out_ch_ptrs),
                read_u32_le(base, out_ch_ptrs.wrapping_add(4)),
            )
        };
        let d0 = if ch0 != 0 {
            let addr = ch0.wrapping_add(dst_byte_off);
            if !within(addr, dst_bytes, mem_len) || !disjoint(src_start, src_bytes, addr, dst_bytes)
            {
                return 0;
            }
            Some(addr)
        } else {
            None
        };
        let d1 = if ch1 != 0 {
            let addr = ch1.wrapping_add(dst_byte_off);
            if !within(addr, dst_bytes, mem_len) || !disjoint(src_start, src_bytes, addr, dst_bytes)
            {
                return 0;
            }
            Some(addr)
        } else {
            None
        };

        unsafe {
            let sp = base.add(src_start as usize);
            let n = cnt_u as usize;
            match (d0, d1) {
                (Some(a0), Some(a1)) => {
                    let p0 = base.add(a0 as usize);
                    let p1 = base.add(a1 as usize);
                    for i in 0..n {
                        let s = sp.add(i * 4);
                        *p0.add(i * 2) = *s;
                        *p0.add(i * 2 + 1) = *s.add(1);
                        *p1.add(i * 2) = *s.add(2);
                        *p1.add(i * 2 + 1) = *s.add(3);
                    }
                }
                (Some(a0), None) => {
                    let p0 = base.add(a0 as usize);
                    for i in 0..n {
                        let s = sp.add(i * 4);
                        *p0.add(i * 2) = *s;
                        *p0.add(i * 2 + 1) = *s.add(1);
                    }
                }
                (None, Some(a1)) => {
                    let p1 = base.add(a1 as usize);
                    for i in 0..n {
                        let s = sp.add(i * 4 + 2);
                        *p1.add(i * 2) = *s;
                        *p1.add(i * 2 + 1) = *s.add(1);
                    }
                }
                (None, None) => {}
            }
        }
    }

    set_reg(&regs, caller, EBX, 0);
    1
}

/// `op = 12`: Whole-function replacement for `0x0049db98` (172 bytes, `__fastcall`, `ret 0x14`).
/// Isometric floor-tile textured span blitter (`0x49dbe0` loop): steps two 8.8 fixed-point DDA
/// iterators and copies 8 bytes of RGB565 color + 8 bytes of Z-buffer per step.
fn iso_floor_span(caller: &mut Caller<'_, ThreadStoreData>) -> i32 {
    const G_COLOR_PITCH: u32 = 0x6f0bbc;
    const G_COLOR_BASE: u32 = 0x6f0bcc;
    const G_Z_BASE: u32 = 0x6f0bd0;
    const G_Z_PITCH: u32 = 0x6f0bd4;

    let regs = caller.data().regs();
    let x = get_reg(&regs, caller, ECX) as i32;
    let y = get_reg(&regs, caller, EDX) as i32;
    let esp = get_reg(&regs, caller, ESP);

    let mem = caller.data().memory();
    let data = mem.data_mut(caller.as_context_mut());
    let mem_len = data.len();

    if !within(esp, 0x18, mem_len) || !within(G_COLOR_PITCH, 0x20, mem_len) {
        return 0;
    }

    let base = data.as_mut_ptr();
    let (ret_addr, count, tex_rows, dda_u_ptr, dda_v_ptr, z_src_ptr) = unsafe {
        (
            read_u32_le(base, esp),
            read_u32_le(base, esp.wrapping_add(0x04)) as i32,
            read_u32_le(base, esp.wrapping_add(0x08)),
            read_u32_le(base, esp.wrapping_add(0x0c)),
            read_u32_le(base, esp.wrapping_add(0x10)),
            read_u32_le(base, esp.wrapping_add(0x14)),
        )
    };

    if count <= 0 {
        set_reg(&regs, caller, ACTUAL_RETURN, ret_addr);
        set_reg(&regs, caller, ESP, esp.wrapping_add(0x18));
        return 1;
    }

    if !within(dda_u_ptr, 8, mem_len)
        || !within(dda_v_ptr, 8, mem_len)
        || !within(z_src_ptr, 8, mem_len)
    {
        return 0;
    }

    let (color_pitch, color_base, z_base, z_pitch, u0, u_step, v0, v_step) = unsafe {
        (
            read_u32_le(base, G_COLOR_PITCH) as i32,
            read_u32_le(base, G_COLOR_BASE),
            read_u32_le(base, G_Z_BASE),
            read_u32_le(base, G_Z_PITCH) as i32,
            read_u32_le(base, dda_u_ptr) as i32,
            read_u32_le(base, dda_u_ptr.wrapping_add(4)) as i32,
            read_u32_le(base, dda_v_ptr) as i32,
            read_u32_le(base, dda_v_ptr.wrapping_add(4)) as i32,
        )
    };

    let dst_color_start = color_base
        .wrapping_add(y.wrapping_mul(color_pitch) as u32)
        .wrapping_add(x.wrapping_mul(2) as u32);
    let dst_z_start = z_base
        .wrapping_add(y.wrapping_mul(z_pitch) as u32)
        .wrapping_add(x.wrapping_mul(2) as u32);

    let count_u = count as u32;
    let Some((dc_min, dc_len)) =
        plane_bounds(dst_color_start, color_pitch, 8, count_u, mem_len)
    else {
        return 0;
    };
    let Some((dz_min, dz_len)) = plane_bounds(dst_z_start, z_pitch, 8, count_u, mem_len) else {
        return 0;
    };
    if !disjoint(dc_min, dc_len, dda_u_ptr, 8)
        || !disjoint(dc_min, dc_len, dda_v_ptr, 8)
        || !disjoint(dz_min, dz_len, dda_u_ptr, 8)
        || !disjoint(dz_min, dz_len, dda_v_ptr, 8)
    {
        return 0;
    }

    // Pre-validate texture row pointers and source spans before mutating guest memory.
    let mut u_chk = u0;
    let mut v_chk = v0;
    let mut par_chk = (y.wrapping_add(count)) & 1;
    for _ in 0..count_u {
        let ui = u_chk >> 8;
        let vi = v_chk >> 8;
        u_chk = u_chk.wrapping_add(u_step);
        v_chk = v_chk.wrapping_add(v_step);
        let rp_addr = tex_rows.wrapping_add((vi as u32).wrapping_mul(4));
        if !within(rp_addr, 4, mem_len) {
            return 0;
        }
        let row = unsafe { read_u32_le(base, rp_addr) };
        let tex_addr = row.wrapping_add(((par_chk + ui * 2) as u32).wrapping_mul(8));
        if !within(tex_addr, 8, mem_len) {
            return 0;
        }
        par_chk ^= 1;
    }

    unsafe {
        let z0 = read_u32_le(base, z_src_ptr);
        let z1 = read_u32_le(base, z_src_ptr.wrapping_add(4));
        let mut u_cur = u0;
        let mut v_cur = v0;
        let mut parity = (y.wrapping_add(count)) & 1;
        let mut dc = dst_color_start;
        let mut dz = dst_z_start;

        for _ in 0..count_u {
            let ui = u_cur >> 8;
            let vi = v_cur >> 8;
            u_cur = u_cur.wrapping_add(u_step);
            v_cur = v_cur.wrapping_add(v_step);
            let row = read_u32_le(base, tex_rows.wrapping_add((vi as u32).wrapping_mul(4)));
            let tex_addr = row.wrapping_add(((parity + ui * 2) as u32).wrapping_mul(8));
            std::ptr::copy_nonoverlapping(base.add(tex_addr as usize), base.add(dc as usize), 8);
            write_u32_le(base, dz, z0);
            write_u32_le(base, dz.wrapping_add(4), z1);
            parity ^= 1;
            dc = dc.wrapping_add(color_pitch as u32);
            dz = dz.wrapping_add(z_pitch as u32);
        }

        write_u32_le(base, dda_u_ptr, u_cur as u32);
        write_u32_le(base, dda_v_ptr, v_cur as u32);
    }

    set_reg(&regs, caller, ACTUAL_RETURN, ret_addr);
    set_reg(&regs, caller, ESP, esp.wrapping_add(0x18));
    1
}

/// `op = 13`: Whole-function replacement for `0x0058757c` (63 bytes, `__thiscall`, `ret`).
/// `hashtable_iterator::operator++()`: advances linked-list node `[ecx]`, or re-hashes the
/// current node's key string (`[node+8]`) and scans `[table+4]..[table+8]` for the next
/// non-null bucket. Eliminates ~15.2% of panning Guest CPU (`0x58757c`/`0x58759d`/`0x5875bb`/`0x4096c2`/`0x5b8dba`).
fn hash_iter_next(caller: &mut Caller<'_, ThreadStoreData>) -> i32 {
    let regs = caller.data().regs();
    let iter = get_reg(&regs, caller, ECX);
    let esp = get_reg(&regs, caller, ESP);

    let mem = caller.data().memory();
    let data = mem.data_mut(caller.as_context_mut());
    let mem_len = data.len();

    if !within(esp, 4, mem_len) || !within(iter, 8, mem_len) {
        return 0;
    }

    let base = data.as_mut_ptr();
    let (ret_addr, node) = unsafe { (read_u32_le(base, esp), read_u32_le(base, iter)) };
    if !within(node, 12, mem_len) {
        return 0;
    }

    let next = unsafe { read_u32_le(base, node) };
    if next != 0 {
        unsafe { write_u32_le(base, iter, next) };
        set_reg(&regs, caller, EAX, iter);
        set_reg(&regs, caller, ACTUAL_RETURN, ret_addr);
        set_reg(&regs, caller, ESP, esp.wrapping_add(4));
        return 1;
    }

    // Current bucket chain ended: compute current bucket index via 0x5b8dba string hash on [node+8].
    let table = unsafe { read_u32_le(base, iter.wrapping_add(4)) };
    if !within(table, 12, mem_len) {
        return 0;
    }
    let (begin, end, str_ptr) = unsafe {
        (
            read_u32_le(base, table.wrapping_add(4)),
            read_u32_le(base, table.wrapping_add(8)),
            read_u32_le(base, node.wrapping_add(8)),
        )
    };
    if end < begin || ((end - begin) & 3) != 0 {
        return 0;
    }
    let count = (end - begin) >> 2;
    if count == 0 || !within(begin, end - begin, mem_len) || !within(str_ptr, 1, mem_len) {
        return 0;
    }

    // Compute exact `0x5b8dba` signed-byte hash (capped at 4096 bytes for safety).
    let max_scan = (mem_len - (str_ptr as usize)).min(4096);
    let mut hash = 0u32;
    let mut terminated = false;
    unsafe {
        let sp = base.add(str_ptr as usize);
        for i in 0..max_scan {
            let b = *sp.add(i);
            if b == 0 {
                terminated = true;
                break;
            }
            let sx = (b as i8) as i32 as u32;
            hash = hash.wrapping_add(sx).wrapping_mul(0x401);
            hash ^= hash >> 6;
        }
    }
    if !terminated {
        return 0;
    }
    let t1 = hash.wrapping_mul(9);
    let final_hash = (t1 ^ (t1 >> 11)).wrapping_mul(0x8001);
    let mut idx = (final_hash % count).wrapping_add(1);

    let mut found = 0u32;
    unsafe {
        while idx < count {
            let b = read_u32_le(base, begin.wrapping_add(idx.wrapping_mul(4)));
            if b != 0 {
                found = b;
                break;
            }
            idx += 1;
        }
        write_u32_le(base, iter, found);
    }

    set_reg(&regs, caller, EAX, iter);
    set_reg(&regs, caller, ACTUAL_RETURN, ret_addr);
    set_reg(&regs, caller, ESP, esp.wrapping_add(4));
    1
}

/// `op = 14`: Whole-function replacement for `0x0049da72` (294 bytes, `__thiscall`, `ret 8`).
/// Draws isometric wall vertical color + Z-buffer columns (both clipped and unclipped paths),
/// eliminating `0x49da9e` + `0x49db12` (`~3.31%` of house-panning Guest CPU).
fn iso_wall_cols(caller: &mut Caller<'_, ThreadStoreData>) -> i32 {
    let regs = caller.data().regs();
    let this_ptr = get_reg(&regs, caller, ECX);
    let esp = get_reg(&regs, caller, ESP);

    let mem = caller.data().memory();
    let data = mem.data_mut(caller.as_context_mut());
    let mem_len = data.len();

    if !within(esp, 12, mem_len)
        || !within(this_ptr, 0x380, mem_len)
        || !within(0x6f0bbc, 0x1c, mem_len)
    {
        ISO_WALL_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let base = data.as_mut_ptr();
    let ret_addr = unsafe { read_u32_le(base, esp) };

    // Early-out if [this + 0x37c] != 0.
    let guard = unsafe { read_u32_le(base, this_ptr.wrapping_add(0x37c)) };
    if guard != 0 {
        ISO_WALL_OK.fetch_add(1, Ordering::Relaxed);
        set_reg(&regs, caller, ACTUAL_RETURN, ret_addr);
        set_reg(&regs, caller, ESP, esp.wrapping_add(12));
        return 1;
    }

    let list_ptr = unsafe { read_u32_le(base, esp.wrapping_add(4)) };
    let clipped = (unsafe { read_u32_le(base, esp.wrapping_add(8)) } & 0xff) != 0;
    if !within(list_ptr, 0x14, mem_len) {
        ISO_WALL_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let z_val = unsafe { read_u16_le(base, this_ptr.wrapping_add(0x18)) as u16 };
    let cur_start = unsafe { read_u32_le(base, list_ptr.wrapping_add(0x0c)) };
    let cur_end = unsafe { read_u32_le(base, list_ptr.wrapping_add(0x10)) };
    if cur_start == cur_end {
        ISO_WALL_OK.fetch_add(1, Ordering::Relaxed);
        set_reg(&regs, caller, ACTUAL_RETURN, ret_addr);
        set_reg(&regs, caller, ESP, esp.wrapping_add(12));
        return 1;
    }
    if cur_end < cur_start
        || ((cur_end - cur_start) % 0x28) != 0
        || !within(cur_start, cur_end - cur_start, mem_len)
    {
        ISO_WALL_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let color_stride = unsafe { read_u32_le(base, 0x6f0bbc) };
    let color_base = unsafe { read_u32_le(base, 0x6f0bcc) };
    let z_base = unsafe { read_u32_le(base, 0x6f0bd0) };
    let z_stride = unsafe { read_u32_le(base, 0x6f0bd4) };
    let clip_top = unsafe { read_u16_le(base, 0x6f0bc0) as i16 as i32 };
    let clip_bottom = unsafe { read_u16_le(base, 0x6f0bc4) as i16 as i32 };
    let clip_width = unsafe { read_u16_le(base, 0x6f0bc6) as i16 as i32 };

    // Pre-validate all column writes before mutating memory so fallback is clean.
    let mut cur = cur_start;
    while cur < cur_end {
        let y_bot = unsafe { read_u32_le(base, cur.wrapping_add(0x18)) as i32 };
        let x = unsafe { read_u32_le(base, cur.wrapping_add(0x1c)) as i32 };
        let h = unsafe { read_u32_le(base, cur.wrapping_add(0x24)) as i32 };
        let (y_start, count) = if clipped {
            let y_top = y_bot.wrapping_sub(h).wrapping_add(1);
            if x < 0 || x >= clip_width || y_bot < clip_top || y_top >= clip_bottom {
                cur += 0x28;
                continue;
            }
            let y0 = y_top.max(clip_top);
            let y1 = y_bot.min(clip_bottom - 1);
            if y1 < y0 {
                cur += 0x28;
                continue;
            }
            (y1, (y1 - y0 + 1) as u32)
        } else {
            if h <= 0 {
                cur += 0x28;
                continue;
            }
            (y_bot, h as u32)
        };
        let c_hi = color_base
            .wrapping_add((y_start as u32).wrapping_mul(color_stride))
            .wrapping_add((x as u32).wrapping_shl(1));
        let z_hi = z_base
            .wrapping_add((y_start as u32).wrapping_mul(z_stride))
            .wrapping_add((x as u32).wrapping_shl(1));
        let c_span = (count - 1).checked_mul(color_stride);
        let z_span = (count - 1).checked_mul(z_stride);
        let (Some(cs), Some(zs)) = (c_span, z_span) else {
            ISO_WALL_FB.fetch_add(1, Ordering::Relaxed);
            return 0;
        };
        if c_hi < cs
            || z_hi < zs
            || !within(c_hi, 2, mem_len)
            || !within(z_hi, 2, mem_len)
        {
            ISO_WALL_FB.fetch_add(1, Ordering::Relaxed);
            return 0;
        }
        cur += 0x28;
    }

    let z_bytes = z_val.to_le_bytes();
    let c_step = color_stride as usize;
    let z_step = z_stride as usize;
    let mut cur = cur_start;
    unsafe {
        while cur < cur_end {
            let y_bot = read_u32_le(base, cur.wrapping_add(0x18)) as i32;
            let x = read_u32_le(base, cur.wrapping_add(0x1c)) as i32;
            let color = (read_u16_le(base, cur.wrapping_add(0x20)) as u16).to_le_bytes();
            let h = read_u32_le(base, cur.wrapping_add(0x24)) as i32;
            let (y_start, mut count) = if clipped {
                let y_top = y_bot.wrapping_sub(h).wrapping_add(1);
                if x < 0 || x >= clip_width || y_bot < clip_top || y_top >= clip_bottom {
                    cur += 0x28;
                    continue;
                }
                let y0 = y_top.max(clip_top);
                let y1 = y_bot.min(clip_bottom - 1);
                if y1 < y0 {
                    cur += 0x28;
                    continue;
                }
                (y1, (y1 - y0 + 1) as u32)
            } else {
                if h <= 0 {
                    cur += 0x28;
                    continue;
                }
                (y_bot, h as u32)
            };
            let mut cp = base.add(
                color_base
                    .wrapping_add((y_start as u32).wrapping_mul(color_stride))
                    .wrapping_add((x as u32).wrapping_shl(1)) as usize,
            );
            let mut zp = base.add(
                z_base
                    .wrapping_add((y_start as u32).wrapping_mul(z_stride))
                    .wrapping_add((x as u32).wrapping_shl(1)) as usize,
            );
            while count > 0 {
                *cp = color[0];
                *cp.add(1) = color[1];
                *zp = z_bytes[0];
                *zp.add(1) = z_bytes[1];
                count -= 1;
                if count > 0 {
                    cp = cp.sub(c_step);
                    zp = zp.sub(z_step);
                }
            }
            cur += 0x28;
        }
    }

    ISO_WALL_OK.fetch_add(1, Ordering::Relaxed);
    set_reg(&regs, caller, ACTUAL_RETURN, ret_addr);
    set_reg(&regs, caller, ESP, esp.wrapping_add(12));
    1
}

/// `op = 15`: Mid-function block-jump kernel `0x49ef5f -> 0x49efb3` inside `0x0049ee29`.
/// Performs masked Z-tested 8->16bpp isometric floor/wall span drawing, eliminating `0x49ef5f` (`~1.97%`).
fn iso_masked_span(caller: &mut Caller<'_, ThreadStoreData>) -> i32 {
    let regs = caller.data().regs();
    let ebp = get_reg(&regs, caller, EBP);
    let edx_i = get_reg(&regs, caller, EDX) as i32;
    let ebx_i = get_reg(&regs, caller, EBX) as i32;
    let edi = get_reg(&regs, caller, EDI);

    if edx_i < 0 || ebx_i <= edx_i {
        ISO_MASKED_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let mem = caller.data().memory();
    let data = mem.data_mut(caller.as_context_mut());
    let mem_len = data.len();

    if ebp < 0x48
        || !within(ebp - 0x48, 0x80, mem_len)
        || !within(0x668440, 256, mem_len)
    {
        ISO_MASKED_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let base = data.as_mut_ptr();
    let (mask_row, z_bias, src_row, palette, color_delta) = unsafe {
        (
            read_u32_le(base, ebp.wrapping_add(0x34)),
            read_u32_le(base, ebp.wrapping_add(0x14)) as i32,
            read_u32_le(base, ebp.wrapping_add(0x0c)),
            read_u32_le(base, ebp.wrapping_add(0x1c)),
            read_u32_le(base, ebp.wrapping_sub(0x08)),
        )
    };

    let start_x = edx_i as u32;
    let end_x = ebx_i as u32;
    let span = end_x - start_x;
    let color_start = edi.wrapping_add(color_delta);

    if !within(mask_row.wrapping_add(start_x), span, mem_len)
        || !within(src_row.wrapping_add(start_x), span, mem_len)
        || !within(edi, span.saturating_mul(2), mem_len)
        || !within(color_start, span.saturating_mul(2), mem_len)
        || !within(palette, 512, mem_len)
    {
        ISO_MASKED_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    // Load the 8 possible Z-table pointers & biases from [ebp-0x48..ebp-0x28] and [ebp-0x28..ebp-0x08].
    let mut z_ptrs = [0u32; 8];
    let mut z_offs = [0i32; 8];
    unsafe {
        for k in 0..8usize {
            z_ptrs[k] = read_u32_le(base, ebp - 0x48 + (k as u32) * 4);
            z_offs[k] = read_u32_le(base, ebp - 0x28 + (k as u32) * 4) as i32;
        }
    }

    // Pre-scan active mask bytes to verify every referenced k < 8 and z_ptrs[k] is in bounds.
    unsafe {
        let lut = base.add(0x668440);
        let mask_p = base.add(mask_row as usize);
        let mut x = start_x;
        while x < end_x {
            let m = *mask_p.add(x as usize);
            if m != 0xff {
                let k = *lut.add(m as usize) as usize;
                if k >= 8 || !within(z_ptrs[k].wrapping_add(x.wrapping_mul(2)), 2, mem_len) {
                    ISO_MASKED_FB.fetch_add(1, Ordering::Relaxed);
                    return 0;
                }
            }
            x += 1;
        }
    }

    unsafe {
        let lut = base.add(0x668440);
        let mask_p = base.add(mask_row as usize);
        let src_p = base.add(src_row as usize);
        let pal_p = base.add(palette as usize);
        let mut z_dst = base.add(edi as usize);
        let mut c_dst = base.add(color_start as usize);
        let mut x = start_x;
        while x < end_x {
            let mp = mask_p.add(x as usize);
            let m = *mp;
            if m != 0xff {
                *mp = 0xff;
                let k = *lut.add(m as usize) as usize;
                let zp = base.add(z_ptrs[k].wrapping_add(x.wrapping_mul(2)) as usize);
                let z_new = i32::from(u16::from_le_bytes([*zp, *zp.add(1)]))
                    .wrapping_add(z_offs[k])
                    .wrapping_add(z_bias);
                let z_cur = i32::from(u16::from_le_bytes([*z_dst, *z_dst.add(1)])).wrapping_add(1);
                if z_new <= z_cur {
                    let zb = (z_new as u16).to_le_bytes();
                    *z_dst = zb[0];
                    *z_dst.add(1) = zb[1];
                    let idx = usize::from(*src_p.add(x as usize));
                    let pp = pal_p.add(idx * 2);
                    *c_dst = *pp;
                    *c_dst.add(1) = *pp.add(1);
                }
            }
            x += 1;
            z_dst = z_dst.add(2);
            c_dst = c_dst.add(2);
        }
    }

    ISO_MASKED_OK.fetch_add(1, Ordering::Relaxed);
    set_reg(&regs, caller, EDX, end_x);
    set_reg(&regs, caller, EDI, edi.wrapping_add(span.wrapping_mul(2)));
    1
}

/// `op = 16`: Mid-function block-jump kernel `0x5a0457 -> 0x5a0479` inside `0x005a042b`.
/// Fast-scans the hashtable iterator `[ebp-8]` skipping entries that fail `0x5a38fd`'s
/// three null/zero guards (`[node+0x2c] != 0 && byte[node+0x30] != 0 && [node+0x34] != 0`),
/// eliminating `0x5a0457` + `0x5a38fd` (`~24.25%` of Guest CPU).
fn cache_gc_sweep(caller: &mut Caller<'_, ThreadStoreData>) -> i32 {
    let regs = caller.data().regs();
    let ebp = get_reg(&regs, caller, EBP);

    let mem = caller.data().memory();
    let data = mem.data_mut(caller.as_context_mut());
    let mem_len = data.len();

    if ebp < 8 || !within(ebp - 8, 8, mem_len) {
        return 0;
    }

    let base = data.as_mut_ptr();
    let mut node = unsafe { read_u32_le(base, ebp - 8) };
    if node == 0 {
        GC_SWEEP_OK.fetch_add(1, Ordering::Relaxed);
        return 1;
    }
    let table = unsafe { read_u32_le(base, ebp - 4) };
    if !within(table, 12, mem_len) {
        return 0;
    }
    let (begin, end) = unsafe {
        (
            read_u32_le(base, table.wrapping_add(4)),
            read_u32_le(base, table.wrapping_add(8)),
        )
    };
    if end < begin || ((end - begin) & 3) != 0 {
        return 0;
    }
    let count = (end - begin) >> 2;
    if count == 0 || !within(begin, end - begin, mem_len) {
        return 0;
    }

    let mut bucket_idx: Option<u32> = None;
    let mut visited = 0u32;
    const MAX_VISITED: u32 = 1_000_000;

    while node != 0 {
        if visited >= MAX_VISITED || !within(node, 0x38, mem_len) {
            unsafe { write_u32_le(base, ebp - 8, node) };
            return 0;
        }
        visited += 1;

        // Check `0x5a0460` + `0x5a38fd` entry guards (note: ecx = node + 4):
        //   [node + 0x2c] != 0  ([ecx + 0x28])
        //   byte[node + 0x30] != 0  (byte[ecx + 0x2c])
        //   [node + 0x34] != 0  ([ecx + 0x30])
        let needs_call = unsafe {
            let v2c = read_u32_le(base, node.wrapping_add(0x2c));
            if v2c == 0 {
                false
            } else {
                let b30 = *base.add(node.wrapping_add(0x30) as usize);
                if b30 == 0 {
                    false
                } else {
                    read_u32_le(base, node.wrapping_add(0x34)) != 0
                }
            }
        };
        if needs_call {
            unsafe { write_u32_le(base, ebp - 8, node) };
            GC_SWEEP_YIELD.fetch_add(1, Ordering::Relaxed);
            return 0;
        }

        // Advance to next node in chain or next non-empty bucket.
        let next = unsafe { read_u32_le(base, node) };
        if next != 0 {
            node = next;
            continue;
        }

        // Chain ended: compute initial bucket index once via 0x5b8dba string hash if needed.
        let mut idx = if let Some(b) = bucket_idx {
            b.wrapping_add(1)
        } else {
            let str_ptr = unsafe { read_u32_le(base, node.wrapping_add(8)) };
            if !within(str_ptr, 1, mem_len) {
                unsafe { write_u32_le(base, ebp - 8, node) };
                return 0;
            }
            let max_scan = (mem_len - (str_ptr as usize)).min(4096);
            let mut hash = 0u32;
            let mut terminated = false;
            unsafe {
                let sp = base.add(str_ptr as usize);
                for i in 0..max_scan {
                    let b = *sp.add(i);
                    if b == 0 {
                        terminated = true;
                        break;
                    }
                    let sx = (b as i8) as i32 as u32;
                    hash = hash.wrapping_add(sx).wrapping_mul(0x401);
                    hash ^= hash >> 6;
                }
            }
            if !terminated {
                unsafe { write_u32_le(base, ebp - 8, node) };
                return 0;
            }
            let t1 = hash.wrapping_mul(9);
            let final_hash = (t1 ^ (t1 >> 11)).wrapping_mul(0x8001);
            (final_hash % count).wrapping_add(1)
        };

        let mut found = 0u32;
        unsafe {
            while idx < count {
                let b = read_u32_le(base, begin.wrapping_add(idx.wrapping_mul(4)));
                if b != 0 {
                    found = b;
                    bucket_idx = Some(idx);
                    break;
                }
                idx += 1;
            }
        }
        node = found;
    }

    unsafe { write_u32_le(base, ebp - 8, 0) };
    GC_SWEEP_OK.fetch_add(1, Ordering::Relaxed);
    1
}

/// `op = 17`: Whole-function replacement for `0x004bbf78` (761 bytes, `cdecl`, `ret`).
/// Single-pass Z-tested 8->16bpp isometric sprite span blitter, eliminating
/// `0x4bbfcc` + `0x4bc03a` + `0x4bc1d9` + `0x4bc241` (`~9.27%` of Guest CPU).
fn iso_sprite_z_blit(caller: &mut Caller<'_, ThreadStoreData>) -> i32 {
    let regs = caller.data().regs();
    let esp = get_reg(&regs, caller, ESP);

    let mem = caller.data().memory();
    let data = mem.data_mut(caller.as_context_mut());
    let mem_len = data.len();

    if !within(esp, 0x24, mem_len) {
        SPR_ZBLIT_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    let base = data.as_mut_ptr();
    let (ret_addr, count_i, src, dst_color, dst_z, pal, z_bias, z_lut, step_i) = unsafe {
        (
            read_u32_le(base, esp),
            read_u32_le(base, esp.wrapping_add(0x04)) as i32,
            read_u32_le(base, esp.wrapping_add(0x08)),
            read_u32_le(base, esp.wrapping_add(0x0c)),
            read_u32_le(base, esp.wrapping_add(0x10)),
            read_u32_le(base, esp.wrapping_add(0x14)),
            read_u32_le(base, esp.wrapping_add(0x18)) as i32,
            read_u32_le(base, esp.wrapping_add(0x1c)),
            read_u32_le(base, esp.wrapping_add(0x20)) as i32,
        )
    };

    if count_i <= 0 {
        SPR_ZBLIT_OK.fetch_add(1, Ordering::Relaxed);
        set_reg(&regs, caller, ACTUAL_RETURN, ret_addr);
        set_reg(&regs, caller, ESP, esp.wrapping_add(4));
        return 1;
    }
    if count_i > 160 {
        SPR_ZBLIT_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }
    let count = count_i as u32;
    let dst_bytes = count * 2;
    let Some((src_min, src_len)) = plane_bounds(src, step_i, 2, count, mem_len) else {
        SPR_ZBLIT_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    };

    if !within(dst_color, dst_bytes, mem_len)
        || !within(dst_z, dst_bytes, mem_len)
        || !within(pal, 512, mem_len)
        || !within(z_lut, 512, mem_len)
        || !disjoint(dst_color, dst_bytes, src_min, src_len)
        || !disjoint(dst_z, dst_bytes, src_min, src_len)
        || !disjoint(dst_color, dst_bytes, pal, 512)
        || !disjoint(dst_z, dst_bytes, pal, 512)
        || !disjoint(dst_color, dst_bytes, z_lut, 512)
        || !disjoint(dst_z, dst_bytes, z_lut, 512)
        || !disjoint(dst_color, dst_bytes, dst_z, dst_bytes)
    {
        SPR_ZBLIT_FB.fetch_add(1, Ordering::Relaxed);
        return 0;
    }

    unsafe {
        let mut sp = base.add(src as usize);
        let mut dc = base.add(dst_color as usize);
        let mut dz = base.add(dst_z as usize);
        let pal_p = base.add(pal as usize);
        let zlut_p = base.add(z_lut as usize);
        let step = step_i as isize;
        let mut rem = count;
        while rem > 0 {
            let z_idx = usize::from(*sp);
            let p_idx = usize::from(*sp.add(1));
            let zl = zlut_p.add(z_idx * 2);
            let z_new = i32::from(i16::from_le_bytes([*zl, *zl.add(1)])).wrapping_add(z_bias);
            let z_cur = i32::from(u16::from_le_bytes([*dz, *dz.add(1)]));
            if z_new <= z_cur {
                let zb = (z_new as u16).to_le_bytes();
                *dz = zb[0];
                *dz.add(1) = zb[1];
                let pp = pal_p.add(p_idx * 2);
                *dc = *pp;
                *dc.add(1) = *pp.add(1);
            }
            rem -= 1;
            if rem > 0 {
                sp = sp.offset(step);
                dc = dc.add(2);
                dz = dz.add(2);
            }
        }
    }

    SPR_ZBLIT_OK.fetch_add(1, Ordering::Relaxed);
    set_reg(&regs, caller, ACTUAL_RETURN, ret_addr);
    set_reg(&regs, caller, ESP, esp.wrapping_add(4));
    1
}

/// `op = 18`: Mid-function block-jump kernel `0x5f8ff7 -> 0x5f904e` inside `0x005f8eaa`.
/// Interleaves decoded MP3 PCM channels (`[esi+0x1060]` / `[esi+0x1064]`) into output
/// buffer `ebx`, eliminating `0x5f8ff7` (`~3.60%` of Guest CPU).
fn mp3_reinterleave(caller: &mut Caller<'_, ThreadStoreData>) -> i32 {
    let regs = caller.data().regs();
    let esi = get_reg(&regs, caller, ESI);
    let ebp = get_reg(&regs, caller, EBP);
    let ebx = get_reg(&regs, caller, EBX);
    let ecx = get_reg(&regs, caller, ECX);
    let eax = get_reg(&regs, caller, EAX);

    let mem = caller.data().memory();
    let data = mem.data_mut(caller.as_context_mut());
    let mem_len = data.len();

    if !within(esi, 0x1080, mem_len) || !within(ebp.wrapping_add(0x0c), 4, mem_len) {
        return 0;
    }

    let base = data.as_mut_ptr();
    let (written, limit, channels, right_ptr) = unsafe {
        (
            read_u32_le(base, esi.wrapping_add(0x1058)),
            read_u32_le(base, ebp.wrapping_add(0x0c)),
            read_u16_le(base, esi.wrapping_add(0x107c)) as u16,
            read_u32_le(base, esi.wrapping_add(0x1064)),
        )
    };

    if ecx >= eax || written >= limit {
        MP3_REINT_OK.fetch_add(1, Ordering::Relaxed);
        return 1;
    }
    if channels != 1 && channels != 2 {
        return 0;
    }
    let left_bytes = eax - ecx;
    if (left_bytes & 1) != 0 {
        return 0;
    }
    let avail_src = left_bytes >> 1;
    let avail_dst = limit - written;
    let n = avail_src.min(avail_dst);
    let src_bytes = n * 2;
    let dst_bytes = n * u32::from(channels) * 2;

    if !within(ecx, src_bytes, mem_len)
        || !within(ebx, dst_bytes, mem_len)
        || (channels == 2 && !within(right_ptr, src_bytes, mem_len))
        || !disjoint(ebx, dst_bytes, ecx, src_bytes)
        || (channels == 2 && !disjoint(ebx, dst_bytes, right_ptr, src_bytes))
    {
        return 0;
    }

    unsafe {
        let lp = base.add(ecx as usize);
        let dp = base.add(ebx as usize);
        if channels == 2 {
            let rp = base.add(right_ptr as usize);
            let mut i = 0usize;
            let count = n as usize;
            while i < count {
                let si = i * 2;
                let di = i * 4;
                *dp.add(di) = *lp.add(si);
                *dp.add(di + 1) = *lp.add(si + 1);
                *dp.add(di + 2) = *rp.add(si);
                *dp.add(di + 3) = *rp.add(si + 1);
                i += 1;
            }
            write_u32_le(base, esi.wrapping_add(0x1064), right_ptr.wrapping_add(src_bytes));
        } else {
            std::ptr::copy_nonoverlapping(lp, dp, src_bytes as usize);
        }
        let new_left = ecx.wrapping_add(src_bytes);
        write_u32_le(base, esi.wrapping_add(0x1060), new_left);
        write_u32_le(base, esi.wrapping_add(0x1058), written.wrapping_add(n));
        set_reg(&regs, caller, ECX, new_left);
        set_reg(&regs, caller, EBX, ebx.wrapping_add(dst_bytes));
    }

    MP3_REINT_OK.fetch_add(1, Ordering::Relaxed);
    1
}

/// `op = 19`: Mid-function block-jump kernel `0x665540 -> 0x6655a9` inside `0x00665413` (`PACODE`).
/// Transforms `esi` 3D vertices by 3x3 matrix `edx` + translation `ecx` in native f64->f32 math,
/// eliminating `0x665540` (`~4.55%` of Guest CPU).
fn pacode_mat3x3(caller: &mut Caller<'_, ThreadStoreData>) -> i32 {
    let regs = caller.data().regs();
    let ebx = get_reg(&regs, caller, EBX);
    let eax = get_reg(&regs, caller, EAX);
    let edx = get_reg(&regs, caller, EDX);
    let ecx = get_reg(&regs, caller, ECX);
    let esi = get_reg(&regs, caller, ESI);

    if esi == 0 {
        return 0;
    }

    let mem = caller.data().memory();
    let data = mem.data_mut(caller.as_context_mut());
    let mem_len = data.len();

    if !within(0x6d200c, 8, mem_len) || !within(edx, 36, mem_len) || !within(ecx, 12, mem_len) {
        return 0;
    }

    let base = data.as_mut_ptr();
    let (src_stride, dst_stride) = unsafe {
        (
            read_u32_le(base, 0x6d200c) as i32,
            read_u32_le(base, 0x6d2010) as i32,
        )
    };

    let Some((src_min, src_len)) = plane_bounds(ebx, src_stride, 12, esi, mem_len) else {
        return 0;
    };
    let Some((dst_min, dst_len)) = plane_bounds(eax, dst_stride, 12, esi, mem_len) else {
        return 0;
    };
    if !disjoint(dst_min, dst_len, edx, 36)
        || !disjoint(dst_min, dst_len, ecx, 12)
        || (ebx != eax && !disjoint(dst_min, dst_len, src_min, src_len))
    {
        return 0;
    }

    #[inline(always)]
    unsafe fn read_f32_le(p: *const u8) -> f64 {
        f64::from(f32::from_le_bytes([*p, *p.add(1), *p.add(2), *p.add(3)]))
    }
    #[inline(always)]
    unsafe fn write_f32_le(p: *mut u8, v: f64) {
        let b = (v as f32).to_le_bytes();
        *p = b[0];
        *p.add(1) = b[1];
        *p.add(2) = b[2];
        *p.add(3) = b[3];
    }

    unsafe {
        let mp = base.add(edx as usize);
        let m00 = read_f32_le(mp);
        let m01 = read_f32_le(mp.add(4));
        let m02 = read_f32_le(mp.add(8));
        let m10 = read_f32_le(mp.add(12));
        let m11 = read_f32_le(mp.add(16));
        let m12 = read_f32_le(mp.add(20));
        let m20 = read_f32_le(mp.add(24));
        let m21 = read_f32_le(mp.add(28));
        let m22 = read_f32_le(mp.add(32));

        let bp = base.add(ecx as usize);
        let bx = read_f32_le(bp);
        let by = read_f32_le(bp.add(4));
        let bz = read_f32_le(bp.add(8));

        let mut sp = base.add(ebx as usize);
        let mut dp = base.add(eax as usize);
        let ss = src_stride as isize;
        let ds = dst_stride as isize;
        let mut rem = esi;
        while rem > 0 {
            let x = read_f32_le(sp);
            let y = read_f32_le(sp.add(4));
            let z = read_f32_le(sp.add(8));
            let ox = x * m00 + y * m10 + z * m20 + bx;
            let oy = x * m01 + y * m11 + z * m21 + by;
            let oz = x * m02 + y * m12 + z * m22 + bz;
            write_f32_le(dp, ox);
            write_f32_le(dp.add(4), oy);
            write_f32_le(dp.add(8), oz);
            rem -= 1;
            if rem > 0 {
                sp = sp.offset(ss);
                dp = dp.offset(ds);
            }
        }
    }

    let new_ebx = ebx.wrapping_add(esi.wrapping_mul(src_stride as u32));
    let last_edi = eax.wrapping_add((esi - 1).wrapping_mul(dst_stride as u32));
    let new_eax = eax.wrapping_add(esi.wrapping_mul(dst_stride as u32));
    set_reg(&regs, caller, EBX, new_ebx);
    set_reg(&regs, caller, EDI, last_edi);
    set_reg(&regs, caller, EAX, new_eax);
    set_reg(&regs, caller, ESI, 0);

    PACODE_MAT_OK.fetch_add(1, Ordering::Relaxed);
    1
}
