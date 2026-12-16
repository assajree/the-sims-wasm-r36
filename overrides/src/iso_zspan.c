/*
 * Milestone 2B C + ARM64 NEON Override — `0x004bcef1` (`IsoZSpan`, 8 args cdecl)
 *
 * Eliminates hot VAs `0x004bcfc8` (3.01%) and `0x004bcf54` (1.91%).
 * Reads `count` (1..=160) `(z_idx, color_idx)` pairs walking `src_pairs` by `src_stride`,
 * mapping indices `[count-1 .. 0]` into `dst_z` / `dst_c` (whose passed-in pointers point
 * to pixel `count - 1`), and commits Z-passing pixels using ARM64 NEON 8-pixel `vbslq_u16`.
 */

#include "sims_shade_lut.h"

#define ISO_ZSPAN_MAX_PX       160u
#define ISO_ZSPAN_SCRATCH_BASE 0x006f0678u
#define ISO_ZSPAN_SCRATCH_SIZE 0x00000294u
#define ISO_ZSPAN_ZBUF_OFF     0x0014u
#define ISO_ZSPAN_CBUF_OFF     0x0154u

/* cdecl: 0x004bcef1 (count, src_pairs, dst_c_right, dst_z_right, pal16, z_off, z_lut16, src_stride) */
SIMS_OVERRIDE_FN(sims_override_iso_zspan) {
    uint32_t esp = REG_ESP(ctx);

    if (SIMS_OV_FORCE_ORIG(SIMS_OV_ISO_ZSPAN)
        || REG_RESUME_NEXT(ctx) != 0u
        || (REG_FLAGS(ctx) & SIMS_FLAG_DF) != 0u
        || !sims_mem_within(ctx, esp, 36u)) {
        SIMS_OV_FALLBACK(SIMS_OV_ISO_ZSPAN);
        CALL_ORIG();
        return;
    }

    int32_t  count      = MEM_S32(ctx, esp + 4u);
    uint32_t src_va     = MEM_U32(ctx, esp + 8u);
    uint32_t dst_c_in   = MEM_U32(ctx, esp + 12u);
    uint32_t dst_z_in   = MEM_U32(ctx, esp + 16u);
    uint32_t pal_va     = MEM_U32(ctx, esp + 20u);
    int32_t  z_off      = MEM_S32(ctx, esp + 24u);
    uint32_t z_lut_va   = MEM_U32(ctx, esp + 28u);
    int32_t  src_stride = MEM_S32(ctx, esp + 32u);

    if (count <= 0 || count > (int32_t)ISO_ZSPAN_MAX_PX
        || src_va == 0u || pal_va == 0u || z_lut_va == 0u) {
        SIMS_OV_FALLBACK(SIMS_OV_ISO_ZSPAN);
        CALL_ORIG();
        return;
    }

    uint32_t cnt_u = (uint32_t)count;
    uint32_t span_bytes = cnt_u * 2u;
    int64_t adj = 2 - (int64_t)span_bytes;
    int64_t dst_c_64 = (int64_t)dst_c_in + adj;
    int64_t dst_z_64 = (int64_t)dst_z_in + adj;
    size_t mem_len = SIMS_MEM_LEN(ctx);
    if (dst_c_64 < 0 || dst_z_64 < 0
        || dst_c_64 + (int64_t)span_bytes > (int64_t)mem_len
        || dst_z_64 + (int64_t)span_bytes > (int64_t)mem_len) {
        SIMS_OV_FALLBACK(SIMS_OV_ISO_ZSPAN);
        CALL_ORIG();
        return;
    }
    uint32_t dst_c_start = (uint32_t)dst_c_64;
    uint32_t dst_z_start = (uint32_t)dst_z_64;

    int64_t s0 = (int64_t)src_va;
    int64_t s_last = s0 + (int64_t)(count - 1) * (int64_t)src_stride;
    int64_t src_lo_64 = (s0 < s_last) ? s0 : s_last;
    int64_t src_hi_64 = ((s0 > s_last) ? s0 : s_last) + 2;
    if (src_lo_64 < 0 || src_hi_64 > (int64_t)mem_len
        || !sims_mem_within(ctx, pal_va, 512u)
        || !sims_mem_within(ctx, z_lut_va, 512u)
        || !sims_mem_within(ctx, ISO_ZSPAN_SCRATCH_BASE, ISO_ZSPAN_SCRATCH_SIZE)) {
        SIMS_OV_FALLBACK(SIMS_OV_ISO_ZSPAN);
        CALL_ORIG();
        return;
    }
    uint32_t src_lo = (uint32_t)src_lo_64;
    uint32_t src_len = (uint32_t)(src_hi_64 - src_lo_64);

    if (!sims_disjoint_fixed(dst_c_start, span_bytes, dst_z_start, span_bytes)
        || !sims_disjoint_fixed(dst_c_start, span_bytes, src_lo, src_len)
        || !sims_disjoint_fixed(dst_z_start, span_bytes, src_lo, src_len)
        || !sims_disjoint_fixed(dst_c_start, span_bytes, pal_va, 512u)
        || !sims_disjoint_fixed(dst_z_start, span_bytes, pal_va, 512u)
        || !sims_disjoint_fixed(dst_c_start, span_bytes, z_lut_va, 512u)
        || !sims_disjoint_fixed(dst_z_start, span_bytes, z_lut_va, 512u)
        || !sims_disjoint_fixed(ISO_ZSPAN_SCRATCH_BASE, ISO_ZSPAN_SCRATCH_SIZE, dst_c_start, span_bytes)
        || !sims_disjoint_fixed(ISO_ZSPAN_SCRATCH_BASE, ISO_ZSPAN_SCRATCH_SIZE, dst_z_start, span_bytes)
        || !sims_disjoint_fixed(ISO_ZSPAN_SCRATCH_BASE, ISO_ZSPAN_SCRATCH_SIZE, src_lo, src_len)
        || !sims_disjoint_fixed(ISO_ZSPAN_SCRATCH_BASE, ISO_ZSPAN_SCRATCH_SIZE, pal_va, 512u)
        || !sims_disjoint_fixed(ISO_ZSPAN_SCRATCH_BASE, ISO_ZSPAN_SCRATCH_SIZE, z_lut_va, 512u)) {
        SIMS_OV_FALLBACK(SIMS_OV_ISO_ZSPAN);
        CALL_ORIG();
        return;
    }

    sims_iso_zspan_exec(
        ctx->mem_base,
        count,
        src_va,
        dst_c_start,
        dst_z_start,
        pal_va,
        z_off,
        z_lut_va,
        src_stride
    );

    SIMS_OV_HIT(SIMS_OV_ISO_ZSPAN);
    sims_ret_cdecl_void(ctx);
}

void sims_iso_zspan_exec(
    uint8_t* mem,
    int32_t count,
    uint32_t src_va,
    uint32_t dst_c_start,
    uint32_t dst_z_start,
    uint32_t pal_va,
    int32_t z_off,
    uint32_t z_lut_va,
    int32_t src_stride
) {
    uint32_t cnt_u = (uint32_t)count;
    const uint8_t* sp = mem + src_va;
    const uint8_t* pal = mem + pal_va;
    const uint8_t* z_lut = mem + z_lut_va;
    uint8_t* dst_c = mem + dst_c_start;
    uint8_t* dst_z = mem + dst_z_start;
    uint8_t* g_mask = mem + ISO_ZSPAN_SCRATCH_BASE;
    uint8_t* g_z_buf = g_mask + ISO_ZSPAN_ZBUF_OFF;
    uint8_t* g_c_buf = g_mask + ISO_ZSPAN_CBUF_OFF;

    _Alignas(16) int32_t  tmp_z32[ISO_ZSPAN_MAX_PX];
    _Alignas(16) uint16_t tmp_c16[ISO_ZSPAN_MAX_PX];
    uint32_t mask_words[5] = {0u, 0u, 0u, 0u, 0u};

    uint32_t dword_cnt = cnt_u >> 5;
    uint32_t rem = cnt_u - (dword_cnt << 5);
    int32_t idx = count - 1;

    if (rem > 0u) {
        uint32_t m = 0u;
        uint32_t bit_mask = 1u << (rem - 1u);
        for (uint32_t k = 0u; k < rem; ++k) {
            uint8_t zi = sp[0];
            uint8_t ci = sp[1];
            sp += (ptrdiff_t)src_stride;
            int16_t zv = (int16_t)sims_ptr_read_u16(z_lut + (size_t)zi * 2u);
            int32_t z32 = (int32_t)((uint32_t)(int32_t)zv + (uint32_t)z_off);
            uint16_t c16 = sims_ptr_read_u16(pal + (size_t)ci * 2u);
            tmp_z32[idx] = z32;
            tmp_c16[idx] = c16;
            sims_ptr_write_u16(g_z_buf + (size_t)idx * 2u, (uint16_t)z32);
            sims_ptr_write_u16(g_c_buf + (size_t)idx * 2u, c16);
            int32_t dz = (int32_t)sims_ptr_read_u16(dst_z + (size_t)idx * 2u);
            if (z32 <= dz) {
                m |= bit_mask;
            }
            bit_mask >>= 1;
            --idx;
        }
        mask_words[dword_cnt] = m;
    }

    for (int32_t d = (int32_t)dword_cnt - 1; d >= 0; --d) {
        uint32_t m = 0u;
        uint32_t bit_mask = 0x80000000u;
        for (uint32_t bit = 0u; bit < 32u; ++bit) {
            uint8_t zi = sp[0];
            uint8_t ci = sp[1];
            sp += (ptrdiff_t)src_stride;
            int16_t zv = (int16_t)sims_ptr_read_u16(z_lut + (size_t)zi * 2u);
            int32_t z32 = (int32_t)((uint32_t)(int32_t)zv + (uint32_t)z_off);
            uint16_t c16 = sims_ptr_read_u16(pal + (size_t)ci * 2u);
            tmp_z32[idx] = z32;
            tmp_c16[idx] = c16;
            sims_ptr_write_u16(g_z_buf + (size_t)idx * 2u, (uint16_t)z32);
            sims_ptr_write_u16(g_c_buf + (size_t)idx * 2u, c16);
            int32_t dz = (int32_t)sims_ptr_read_u16(dst_z + (size_t)idx * 2u);
            if (z32 <= dz) {
                m |= bit_mask;
            }
            bit_mask >>= 1;
            --idx;
        }
        mask_words[d] = m;
    }

    memcpy(g_mask, mask_words, sizeof(mask_words));

    uint32_t i = 0u;
    while (i + 8u <= cnt_u) {
        sims_zspan_commit_chunk8(
            dst_z + (size_t)i * 2u,
            dst_c + (size_t)i * 2u,
            &tmp_z32[i],
            &tmp_c16[i]
        );
        i += 8u;
    }
    while (i < cnt_u) {
        int32_t dz = (int32_t)sims_ptr_read_u16(dst_z + (size_t)i * 2u);
        if (tmp_z32[i] <= dz) {
            sims_ptr_write_u16(dst_z + (size_t)i * 2u, (uint16_t)tmp_z32[i]);
            sims_ptr_write_u16(dst_c + (size_t)i * 2u, tmp_c16[i]);
        }
        i++;
    }
}
