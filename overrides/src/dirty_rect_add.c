/*
 * Milestone 2.2 C Override — `0x005cddcf` (`cGZDirtyRectList::AddRect`, __thiscall 1 arg, ret 4)
 *
 * Eliminates hot VA `0x005cde2c` (1.18% Guest CPU).
 * Performs a read-only dry-scan of the 16-byte RECT vector `[this+0..this+4)`:
 *   - Immediately returns 0 if rect is empty, global `0x006d6184 == 0`, or contained by an
 *     existing rect (compacting any earlier dominated rects to match x86 side-effects).
 *   - If vector has capacity (`new_end < cap`) and `min(new_count, pending) + 1 <= 8`,
 *     compacts in-place and appends the 4-pixel-aligned rect without calling `HeapAlloc`
 *     or `0x005cce97` (`Optimize`).
 *   - Otherwise falls back cleanly via `CALL_ORIG()` with zero prior mutations.
 */

#include "sims_shade_lut.h"

#define DIRTY_RECT_ENABLE_ADDR 0x006d6184u
#define DIRTY_RECT_MAX_SCAN    4096u

static inline int32_t sims_ptr_read_s32(const void* p) {
    int32_t v;
    memcpy(&v, p, sizeof(v));
    return v;
}

static inline void sims_ptr_write_s32(void* p, int32_t v) {
    memcpy(p, &v, sizeof(v));
}

/* __thiscall: ECX=this, [esp+4]=const RECT* rect, ret 4, returns bool in AL */
SIMS_OVERRIDE_FN(sims_override_dirty_rect_add) {
    uint32_t esp = REG_ESP(ctx);

    if (SIMS_OV_FORCE_ORIG(SIMS_OV_DIRTY_RECT_ADD)
        || REG_RESUME_NEXT(ctx) != 0u
        || (REG_FLAGS(ctx) & SIMS_FLAG_DF) != 0u
        || !sims_mem_within(ctx, esp, 8u)
        || !sims_mem_within(ctx, DIRTY_RECT_ENABLE_ADDR, 4u)) {
        SIMS_OV_FALLBACK(SIMS_OV_DIRTY_RECT_ADD);
        CALL_ORIG();
        return;
    }

    uint32_t this_va = REG_ECX(ctx);
    uint32_t rect_va = MEM_U32(ctx, esp + 4u);

    if (this_va == 0u || rect_va == 0u
        || !sims_mem_within(ctx, this_va, 0x14u)
        || !sims_mem_within(ctx, rect_va, 0x10u)) {
        SIMS_OV_FALLBACK(SIMS_OV_DIRTY_RECT_ADD);
        CALL_ORIG();
        return;
    }

    int32_t rl = MEM_S32(ctx, rect_va + 0u);
    int32_t rt = MEM_S32(ctx, rect_va + 4u);
    int32_t rr = MEM_S32(ctx, rect_va + 8u);
    int32_t rb = MEM_S32(ctx, rect_va + 12u);

    if (rl >= rr || rt >= rb || MEM_U32(ctx, DIRTY_RECT_ENABLE_ADDR) == 0u) {
        SIMS_OV_HIT(SIMS_OV_DIRTY_RECT_ADD);
        uint32_t eax_out = REG_EAX(ctx) & 0xffffff00u;
        sims_ret_stdcall(ctx, eax_out, 4u);
        return;
    }

    /* 4-pixel X alignment: left &= ~3, right = (right + 3) & ~3 */
    rl = (int32_t)((uint32_t)rl & 0xfffffffcu);
    rr = (int32_t)(((uint32_t)rr + 3u) & 0xfffffffcu);

    uint32_t vec_begin = MEM_U32(ctx, this_va + 0u);
    uint32_t vec_end   = MEM_U32(ctx, this_va + 4u);
    uint32_t vec_cap   = MEM_U32(ctx, this_va + 8u);
    int32_t  pending   = MEM_S32(ctx, this_va + 0x10u);

    if (vec_end < vec_begin || ((vec_end - vec_begin) & 0xfu) != 0u) {
        SIMS_OV_FALLBACK(SIMS_OV_DIRTY_RECT_ADD);
        CALL_ORIG();
        return;
    }

    uint32_t byte_len = vec_end - vec_begin;
    uint32_t count = byte_len >> 4;
    if (count > DIRTY_RECT_MAX_SCAN) {
        SIMS_OV_FALLBACK(SIMS_OV_DIRTY_RECT_ADD);
        CALL_ORIG();
        return;
    }
    if (byte_len > 0u) {
        if (!sims_mem_within(ctx, vec_begin, byte_len)
            || !sims_disjoint_fixed(vec_begin, byte_len, this_va, 0x14u)
            || !sims_disjoint_fixed(vec_begin, byte_len, rect_va, 0x10u)) {
            SIMS_OV_FALLBACK(SIMS_OV_DIRTY_RECT_ADD);
            CALL_ORIG();
            return;
        }
    }

    uint8_t* mem = ctx->mem_base;
    uint8_t* vec = mem + vec_begin;

    /* Read-only dry scan: check containment and count surviving entries. */
    uint32_t erased_count = 0u;
    int contained = 0;
    uint32_t contained_at = count;

    for (uint32_t i = 0u; i < count; ++i) {
        const uint8_t* ep = vec + (size_t)i * 16u;
        int32_t el = sims_ptr_read_s32(ep + 0u);
        int32_t et = sims_ptr_read_s32(ep + 4u);
        int32_t er = sims_ptr_read_s32(ep + 8u);
        int32_t eb = sims_ptr_read_s32(ep + 12u);

        /* Existing rect `e` contains `r`? */
        if (rl >= el && er >= rr && et <= rt && eb >= rb) {
            contained = 1;
            contained_at = i;
            break;
        }
        /* New rect `r` contains existing rect `e`? */
        if (rl <= el && rr >= er && rt <= et && rb >= eb) {
            erased_count++;
        }
    }

    if (contained) {
        if (erased_count > 0u) {
            /* Compact elements before `contained_at` and shift `[contained_at..count)` left. */
            uint32_t dst_i = 0u;
            for (uint32_t i = 0u; i < contained_at; ++i) {
                const uint8_t* ep = vec + (size_t)i * 16u;
                int32_t el = sims_ptr_read_s32(ep + 0u);
                int32_t et = sims_ptr_read_s32(ep + 4u);
                int32_t er = sims_ptr_read_s32(ep + 8u);
                int32_t eb = sims_ptr_read_s32(ep + 12u);
                if (!(rl <= el && rr >= er && rt <= et && rb >= eb)) {
                    if (dst_i != i) {
                        memcpy(vec + (size_t)dst_i * 16u, ep, 16u);
                    }
                    dst_i++;
                }
            }
            uint32_t tail = count - contained_at;
            if (tail > 0u && dst_i != contained_at) {
                memmove(vec + (size_t)dst_i * 16u, vec + (size_t)contained_at * 16u, (size_t)tail * 16u);
            }
            uint32_t new_end = vec_begin + (dst_i + tail) * 16u;
            MEM_SET_U32(ctx, this_va + 4u, new_end);
        }
        SIMS_OV_HIT(SIMS_OV_DIRTY_RECT_ADD);
        uint32_t eax_out = REG_EAX(ctx) & 0xffffff00u;
        sims_ret_stdcall(ctx, eax_out, 4u);
        return;
    }

    uint32_t new_count = count - erased_count;
    int32_t new_pending = ((int32_t)new_count < pending) ? (int32_t)new_count : pending;
    /* Wrapping increment matching `inc DWORD PTR [edi]` */
    int32_t next_pending = (int32_t)((uint32_t)new_pending + 1u);
    uint64_t new_end_64 = (uint64_t)vec_begin + (uint64_t)new_count * 16u;

    /* Must have room in vector without reallocating AND must not trigger `0x005cce97` Optimize. */
    if (vec_begin == 0u
        || new_end_64 >= (uint64_t)vec_cap
        || next_pending > 8
        || new_end_64 + 16u > (uint64_t)SIMS_MEM_LEN(ctx)
        || !sims_disjoint_fixed((uint32_t)new_end_64, 16u, this_va, 0x14u)) {
        SIMS_OV_FALLBACK(SIMS_OV_DIRTY_RECT_ADD);
        CALL_ORIG();
        return;
    }

    if (erased_count > 0u) {
        uint32_t dst_i = 0u;
        for (uint32_t i = 0u; i < count; ++i) {
            const uint8_t* ep = vec + (size_t)i * 16u;
            int32_t el = sims_ptr_read_s32(ep + 0u);
            int32_t et = sims_ptr_read_s32(ep + 4u);
            int32_t er = sims_ptr_read_s32(ep + 8u);
            int32_t eb = sims_ptr_read_s32(ep + 12u);
            if (!(rl <= el && rr >= er && rt <= et && rb >= eb)) {
                if (dst_i != i) {
                    memcpy(vec + (size_t)dst_i * 16u, ep, 16u);
                }
                dst_i++;
            }
        }
    }

    uint32_t new_end = (uint32_t)new_end_64;
    uint8_t* dst_rect = mem + new_end;
    sims_ptr_write_s32(dst_rect + 0u, rl);
    sims_ptr_write_s32(dst_rect + 4u, rt);
    sims_ptr_write_s32(dst_rect + 8u, rr);
    sims_ptr_write_s32(dst_rect + 12u, rb);

    MEM_SET_U32(ctx, this_va + 4u, new_end + 16u);
    MEM_U8(ctx, this_va + 0x0cu) = 0u;
    MEM_SET_U32(ctx, this_va + 0x10u, (uint32_t)next_pending);

    SIMS_OV_HIT(SIMS_OV_DIRTY_RECT_ADD);
    uint32_t eax_out = (REG_EAX(ctx) & 0xffffff00u) | 1u;
    sims_ret_stdcall(ctx, eax_out, 4u);
}
