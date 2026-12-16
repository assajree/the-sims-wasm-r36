/*
 * Milestone 2.2 C + ARM64 NEON Override — `0x0049911a` (`RectAlphaBlend`, __fastcall + 7 stack args, ret 0x1c)
 *
 * Eliminates hot VA `0x004991b0` (1.52% Guest CPU).
 * 2D bottom-up RGB565 constant-alpha rectangle compositor:
 *   - `alpha <= 7`:   copy `src_bg` -> `dst` (NEON 8-pixel chunks)
 *   - `alpha >= 248`: copy `src_fg` -> `dst` (NEON 8-pixel chunks)
 *   - `8..=247`:      blend `src_fg` over `src_bg` via `0x006e5e5c` LUT (`a5 = alpha >> 3`)
 */

#include "sims_shade_lut.h"

static inline int sims_plane_2d_bounds(
    uint32_t base_va,
    int32_t stride_bytes,
    uint32_t width_px,
    uint32_t height,
    size_t mem_len,
    uint32_t* out_lo,
    uint32_t* out_len
) {
    if (height == 0u || width_px == 0u) {
        *out_lo = base_va;
        *out_len = 0u;
        return 1;
    }
    int64_t row_bytes = (int64_t)width_px * 2;
    int64_t last_off = (int64_t)(height - 1u) * (int64_t)stride_bytes;
    int64_t lo = (int64_t)base_va + ((last_off < 0) ? last_off : 0);
    int64_t hi = (int64_t)base_va + ((last_off > 0) ? last_off : 0) + row_bytes;
    if (lo < 0 || hi < lo || hi > (int64_t)mem_len || (hi - lo) > 0x7fffffffLL) {
        return 0;
    }
    *out_lo = (uint32_t)lo;
    *out_len = (uint32_t)(hi - lo);
    return 1;
}

static inline void sims_copy_row_u16(uint8_t* dst, const uint8_t* src, uint32_t width_px) {
    uint32_t i = 0u;
#if defined(__aarch64__)
    while (i + 8u <= width_px) {
        uint8x16_t v = vld1q_u8(src + (size_t)i * 2u);
        vst1q_u8(dst + (size_t)i * 2u, v);
        i += 8u;
    }
#endif
    while (i < width_px) {
        sims_ptr_write_u16(dst + (size_t)i * 2u, sims_ptr_read_u16(src + (size_t)i * 2u));
        i++;
    }
}

/* __fastcall: ECX=dst, EDX=src_bg, stack: (src_fg, dst_stride, bg_stride, fg_stride, width, height, alpha), ret 0x1c */
SIMS_OVERRIDE_FN(sims_override_rect_alpha_blend) {
    uint32_t esp = REG_ESP(ctx);

    if (SIMS_OV_FORCE_ORIG(SIMS_OV_RECT_ALPHA_BLEND)
        || REG_RESUME_NEXT(ctx) != 0u
        || !sims_mem_within(ctx, esp, 32u)) {
        SIMS_OV_FALLBACK(SIMS_OV_RECT_ALPHA_BLEND);
        CALL_ORIG();
        return;
    }

    uint32_t dst_va     = REG_ECX(ctx);
    uint32_t src_bg_va  = REG_EDX(ctx);
    uint32_t src_fg_va  = MEM_U32(ctx, esp + 4u);
    int32_t  dst_stride = MEM_S32(ctx, esp + 8u);
    int32_t  bg_stride  = MEM_S32(ctx, esp + 12u);
    int32_t  fg_stride  = MEM_S32(ctx, esp + 16u);
    uint32_t width      = MEM_U32(ctx, esp + 20u);
    uint32_t height     = MEM_U32(ctx, esp + 24u);
    uint8_t  alpha      = MEM_U8(ctx, esp + 28u);

    if (height == 0u || width == 0u) {
        SIMS_OV_HIT(SIMS_OV_RECT_ALPHA_BLEND);
        sims_ret_stdcall(ctx, REG_EAX(ctx), 28u);
        return;
    }

    if (width > 4096u || height > 4096u) {
        SIMS_OV_FALLBACK(SIMS_OV_RECT_ALPHA_BLEND);
        CALL_ORIG();
        return;
    }

    size_t mem_len = SIMS_MEM_LEN(ctx);
    uint32_t dst_lo = 0u, dst_len = 0u;
    if (!sims_plane_2d_bounds(dst_va, dst_stride, width, height, mem_len, &dst_lo, &dst_len)) {
        SIMS_OV_FALLBACK(SIMS_OV_RECT_ALPHA_BLEND);
        CALL_ORIG();
        return;
    }

    uint8_t* mem = ctx->mem_base;
    int64_t last_row = (int64_t)(height - 1u);

    if (alpha <= 7u) {
        uint32_t bg_lo = 0u, bg_len = 0u;
        if (!sims_plane_2d_bounds(src_bg_va, bg_stride, width, height, mem_len, &bg_lo, &bg_len)) {
            SIMS_OV_FALLBACK(SIMS_OV_RECT_ALPHA_BLEND);
            CALL_ORIG();
            return;
        }
        int same_inplace = (dst_va == src_bg_va && dst_stride == bg_stride);
        if (!same_inplace && !sims_disjoint_fixed(dst_lo, dst_len, bg_lo, bg_len)) {
            SIMS_OV_FALLBACK(SIMS_OV_RECT_ALPHA_BLEND);
            CALL_ORIG();
            return;
        }
        if (!same_inplace) {
            int64_t d_off = (int64_t)dst_va + last_row * (int64_t)dst_stride;
            int64_t b_off = (int64_t)src_bg_va + last_row * (int64_t)bg_stride;
            for (uint32_t r = 0u; r < height; ++r) {
                sims_copy_row_u16(mem + (size_t)d_off, mem + (size_t)b_off, width);
                d_off -= (int64_t)dst_stride;
                b_off -= (int64_t)bg_stride;
            }
        }
    } else if (alpha >= 0xf8u) {
        uint32_t fg_lo = 0u, fg_len = 0u;
        if (!sims_plane_2d_bounds(src_fg_va, fg_stride, width, height, mem_len, &fg_lo, &fg_len)) {
            SIMS_OV_FALLBACK(SIMS_OV_RECT_ALPHA_BLEND);
            CALL_ORIG();
            return;
        }
        int same_inplace = (dst_va == src_fg_va && dst_stride == fg_stride);
        if (!same_inplace && !sims_disjoint_fixed(dst_lo, dst_len, fg_lo, fg_len)) {
            SIMS_OV_FALLBACK(SIMS_OV_RECT_ALPHA_BLEND);
            CALL_ORIG();
            return;
        }
        if (!same_inplace) {
            int64_t d_off = (int64_t)dst_va + last_row * (int64_t)dst_stride;
            int64_t f_off = (int64_t)src_fg_va + last_row * (int64_t)fg_stride;
            for (uint32_t r = 0u; r < height; ++r) {
                sims_copy_row_u16(mem + (size_t)d_off, mem + (size_t)f_off, width);
                d_off -= (int64_t)dst_stride;
                f_off -= (int64_t)fg_stride;
            }
        }
    } else {
        uint32_t bg_lo = 0u, bg_len = 0u;
        uint32_t fg_lo = 0u, fg_len = 0u;
        if (!sims_plane_2d_bounds(src_bg_va, bg_stride, width, height, mem_len, &bg_lo, &bg_len)
            || !sims_plane_2d_bounds(src_fg_va, fg_stride, width, height, mem_len, &fg_lo, &fg_len)
            || !sims_mem_within(ctx, SIMS_ALPHA_LUT_BASE, SIMS_ALPHA_LUT_SIZE)) {
            SIMS_OV_FALLBACK(SIMS_OV_RECT_ALPHA_BLEND);
            CALL_ORIG();
            return;
        }
        int ok_bg = (dst_va == src_bg_va && dst_stride == bg_stride)
                    || sims_disjoint_fixed(dst_lo, dst_len, bg_lo, bg_len);
        int ok_fg = (dst_va == src_fg_va && dst_stride == fg_stride)
                    || sims_disjoint_fixed(dst_lo, dst_len, fg_lo, fg_len);
        if (!ok_bg || !ok_fg
            || !sims_disjoint_fixed(dst_lo, dst_len, SIMS_ALPHA_LUT_BASE, SIMS_ALPHA_LUT_SIZE)) {
            SIMS_OV_FALLBACK(SIMS_OV_RECT_ALPHA_BLEND);
            CALL_ORIG();
            return;
        }

        uint32_t a5 = (uint32_t)alpha >> 3;
        const uint8_t* lut_a = mem + SIMS_ALPHA_LUT_BASE + ((size_t)a5 << 10);
        int64_t d_off = (int64_t)dst_va + last_row * (int64_t)dst_stride;
        int64_t b_off = (int64_t)src_bg_va + last_row * (int64_t)bg_stride;
        int64_t f_off = (int64_t)src_fg_va + last_row * (int64_t)fg_stride;

        for (uint32_t r = 0u; r < height; ++r) {
            uint8_t* dp = mem + (size_t)d_off;
            const uint8_t* bp = mem + (size_t)b_off;
            const uint8_t* fp = mem + (size_t)f_off;

            for (uint32_t x = 0u; x < width; ++x) {
                uint32_t fg = (uint32_t)sims_ptr_read_u16(fp + (size_t)x * 2u);
                uint32_t bg = (uint32_t)sims_ptr_read_u16(bp + (size_t)x * 2u);
                uint32_t r_out = (uint32_t)lut_a[(((fg >> 11) & 0x1fu) << 5) | ((bg >> 11) & 0x1fu)];
                uint32_t g_out = (uint32_t)lut_a[(((fg >> 6)  & 0x1fu) << 5) | ((bg >> 6)  & 0x1fu)];
                uint32_t b_out = (uint32_t)lut_a[(( fg        & 0x1fu) << 5) | ( bg        & 0x1fu)];
                uint16_t out_c = (uint16_t)((((r_out << 5) | g_out) << 6) | b_out);
                sims_ptr_write_u16(dp + (size_t)x * 2u, out_c);
            }

            d_off -= (int64_t)dst_stride;
            b_off -= (int64_t)bg_stride;
            f_off -= (int64_t)fg_stride;
        }
    }

    SIMS_OV_HIT(SIMS_OV_RECT_ALPHA_BLEND);
    sims_ret_stdcall(ctx, REG_EAX(ctx), 28u);
}
