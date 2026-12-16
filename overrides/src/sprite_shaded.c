/*
 * Milestone 2A C + ARM64 NEON Overrides — Shaded RLE Sprites:
 *  - `0x004b6f85`: Unclipped shaded sprite (8 args cdecl, hot VA `0x004b7010`)
 *  - `0x004b738d`: Clipped shaded sprite with Z-test (9 args cdecl, hot VAs `0x004b7495`, `0x004b73d6`)
 */

#include "sims_shade_lut.h"

#define SPR_SHADED_DRY_MAX_CMDS 65536u

/* cdecl: 0x004b6f85 (c_desc, z_desc, spr_hdr, a_desc, shade_bias, pal, z_off, row_z_arr) */
SIMS_OVERRIDE_FN(sims_override_sprite_shaded_unclipped) {
    uint32_t esp = REG_ESP(ctx);
    sims_shade_lut_t lut;

    if (SIMS_OV_FORCE_ORIG(SIMS_OV_SPRITE_SHADED_UNCLIP)
        || REG_RESUME_NEXT(ctx) != 0u
        || !sims_mem_within(ctx, esp, 36u)
        || !sims_shade_lut_init(ctx, &lut)) {
        SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_UNCLIP);
        CALL_ORIG();
        return;
    }

    uint32_t c_desc    = MEM_U32(ctx, esp + 4u);
    uint32_t z_desc    = MEM_U32(ctx, esp + 8u);
    uint32_t spr_hdr   = MEM_U32(ctx, esp + 12u);
    uint32_t a_desc    = MEM_U32(ctx, esp + 16u);
    int32_t  shade_bias = MEM_S32(ctx, esp + 20u);
    uint32_t pal_va    = MEM_U32(ctx, esp + 24u);
    int32_t  z_off     = MEM_S32(ctx, esp + 28u);
    uint32_t row_z_va  = MEM_U32(ctx, esp + 32u);

    if (c_desc == 0u || z_desc == 0u || spr_hdr == 0u || a_desc == 0u || pal_va == 0u || row_z_va == 0u
        || !sims_mem_within(ctx, c_desc, 8u)
        || !sims_mem_within(ctx, z_desc, 8u)
        || !sims_mem_within(ctx, a_desc, 8u)
        || !sims_mem_within(ctx, spr_hdr, 16u)
        || !sims_mem_within(ctx, pal_va, 1024u)) {
        SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_UNCLIP);
        CALL_ORIG();
        return;
    }

    uint32_t c_base  = MEM_U32(ctx, c_desc);
    int32_t  c_pitch = MEM_S32(ctx, c_desc + 4u);
    uint32_t z_base  = MEM_U32(ctx, z_desc);
    int32_t  z_pitch = MEM_S32(ctx, z_desc + 4u);
    uint32_t a_base  = MEM_U32(ctx, a_desc);
    int32_t  a_pitch = MEM_S32(ctx, a_desc + 4u);

    if (c_pitch < -0x10000 || c_pitch > 0x10000
        || z_pitch < -0x10000 || z_pitch > 0x10000
        || a_pitch < -0x10000 || a_pitch > 0x10000) {
        SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_UNCLIP);
        CALL_ORIG();
        return;
    }

    uint32_t rle_start = spr_hdr + 0x10u;
    if (rle_start < spr_hdr) {
        SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_UNCLIP);
        CALL_ORIG();
        return;
    }

    /* Phase 1: Zero-mutation dry-scan across RLE stream. */
    sims_byte_range_t rle_range = {0, 0, 0};
    sims_byte_range_t row_z_range = {0, 0, 0};
    sims_byte_range_t c_write_range = {0, 0, 0};
    sims_byte_range_t z_write_range = {0, 0, 0};
    sims_byte_range_t a_read_range = {0, 0, 0};

    int64_t c_row = (int64_t)c_base;
    int64_t z_row = (int64_t)z_base;
    int64_t a_row = (int64_t)a_base;
    int64_t c_cur = 0;
    int64_t z_cur = 0;
    int64_t a_cur = 0;
    uint32_t rle = rle_start;
    uint32_t rz = row_z_va;
    int seen_row = 0;
    uint32_t cmds = 0;

    for (;;) {
        if (cmds >= SPR_SHADED_DRY_MAX_CMDS || !sims_mem_within(ctx, rle, 2u)) {
            SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_UNCLIP);
            CALL_ORIG();
            return;
        }
        cmds++;
        uint16_t word = MEM_U16(ctx, rle);
        sims_range_merge(&rle_range, rle, 2u);
        if (rle > UINT32_MAX - 2u) {
            SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_UNCLIP);
            CALL_ORIG();
            return;
        }
        rle += 2u;
        uint32_t count = (uint32_t)(word & 0x1fffu);
        uint32_t cmd = (uint32_t)(word & 0xe000u);

        if (cmd == 0x0000u) {
            if (!sims_mem_within(ctx, rz, 4u)) {
                SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_UNCLIP);
                CALL_ORIG();
                return;
            }
            sims_range_merge(&row_z_range, rz, 4u);
            if (rz > UINT32_MAX - 4u) {
                SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_UNCLIP);
                CALL_ORIG();
                return;
            }
            rz += 4u;
            c_cur = c_row;
            z_cur = z_row;
            a_cur = a_row;
            c_row += (int64_t)c_pitch * 2;
            z_row += (int64_t)z_pitch * 2;
            a_row += (int64_t)a_pitch;
            seen_row = 1;
        } else if (cmd == 0x6000u) {
            if (!seen_row) {
                SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_UNCLIP);
                CALL_ORIG();
                return;
            }
            c_cur += (int64_t)count * 2;
            z_cur += (int64_t)count * 2;
            a_cur += (int64_t)count;
        } else if (cmd == 0x8000u) {
            if (!seen_row) {
                SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_UNCLIP);
                CALL_ORIG();
                return;
            }
            c_row += (int64_t)c_pitch * (int64_t)count * 2;
            z_row += (int64_t)z_pitch * (int64_t)count * 2;
            a_row += (int64_t)a_pitch * (int64_t)count;
            c_cur = c_row - (int64_t)c_pitch * 2;
            z_cur = z_row - (int64_t)z_pitch * 2;
            a_cur = a_row - (int64_t)a_pitch;
        } else if (cmd == 0xc000u) {
            if (!seen_row) {
                SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_UNCLIP);
                CALL_ORIG();
                return;
            }
            if (count > 0u) {
                if (c_cur < 0 || z_cur < 0 || a_cur < 0
                    || c_cur > (int64_t)UINT32_MAX || z_cur > (int64_t)UINT32_MAX || a_cur > (int64_t)UINT32_MAX
                    || !sims_mem_within(ctx, (uint32_t)c_cur, count * 2u)
                    || !sims_mem_within(ctx, (uint32_t)z_cur, count * 2u)
                    || !sims_mem_within(ctx, (uint32_t)a_cur, count)
                    || !sims_mem_within(ctx, rle, count)) {
                    SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_UNCLIP);
                    CALL_ORIG();
                    return;
                }
                sims_range_merge(&c_write_range, (uint32_t)c_cur, count * 2u);
                sims_range_merge(&z_write_range, (uint32_t)z_cur, count * 2u);
                sims_range_merge(&a_read_range, (uint32_t)a_cur, count);
                sims_range_merge(&rle_range, rle, count);
                c_cur += (int64_t)count * 2;
                z_cur += (int64_t)count * 2;
                a_cur += (int64_t)count;
                if (rle > UINT32_MAX - count) {
                    SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_UNCLIP);
                    CALL_ORIG();
                    return;
                }
                rle += count;
            }
            uint32_t pad = rle & 1u;
            if (rle > UINT32_MAX - pad) {
                SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_UNCLIP);
                CALL_ORIG();
                return;
            }
            rle += pad;
        } else {
            break;
        }
    }

    if (!sims_ranges_disjoint(&c_write_range, &z_write_range)
        || !sims_ranges_disjoint(&c_write_range, &rle_range)
        || !sims_ranges_disjoint(&z_write_range, &rle_range)
        || !sims_ranges_disjoint(&c_write_range, &a_read_range)
        || !sims_ranges_disjoint(&z_write_range, &a_read_range)
        || !sims_ranges_disjoint(&c_write_range, &row_z_range)
        || !sims_ranges_disjoint(&z_write_range, &row_z_range)
        || !sims_range_disjoint_fixed(&c_write_range, pal_va, 1024u)
        || !sims_range_disjoint_fixed(&z_write_range, pal_va, 1024u)
        || !sims_range_disjoint_fixed(&c_write_range, SIMS_G_SHIFT_ADDR, 1u)
        || !sims_range_disjoint_fixed(&z_write_range, SIMS_G_SHIFT_ADDR, 1u)
        || !sims_range_disjoint_fixed(&c_write_range, SIMS_SHADE_LUT_BASE, SIMS_SHADE_LUT_SIZE)
        || !sims_range_disjoint_fixed(&z_write_range, SIMS_SHADE_LUT_BASE, SIMS_SHADE_LUT_SIZE)) {
        SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_UNCLIP);
        CALL_ORIG();
        return;
    }

    /* Phase 2: Validated execution. */
    uint8_t* mem = ctx->mem_base;
    const uint8_t* pal_ptr = mem + pal_va;
    uint8_t* c_row_p = mem + c_base;
    uint8_t* z_row_p = mem + z_base;
    const uint8_t* a_row_p = mem + a_base;
    uint8_t* c_cur_p = NULL;
    uint8_t* z_cur_p = NULL;
    const uint8_t* a_cur_p = NULL;
    const uint8_t* rle_p = mem + rle_start;
    const uint8_t* rz_p = mem + row_z_va;
    uint16_t cur_z = 0;

    for (;;) {
        uint16_t word = sims_ptr_read_u16(rle_p);
        rle_p += 2;
        uint32_t count = (uint32_t)(word & 0x1fffu);
        uint32_t cmd = (uint32_t)(word & 0xe000u);

        if (cmd == 0x0000u) {
            c_cur_p = c_row_p;
            z_cur_p = z_row_p;
            a_cur_p = a_row_p;
            c_row_p += (ptrdiff_t)c_pitch * 2;
            z_row_p += (ptrdiff_t)z_pitch * 2;
            a_row_p += (ptrdiff_t)a_pitch;
            cur_z = (uint16_t)(sims_ptr_read_u32(rz_p) + (uint32_t)z_off);
            rz_p += 4;
        } else if (cmd == 0x6000u) {
            c_cur_p += (size_t)count * 2u;
            z_cur_p += (size_t)count * 2u;
            a_cur_p += (size_t)count;
        } else if (cmd == 0x8000u) {
            c_row_p += (ptrdiff_t)c_pitch * (ptrdiff_t)count * 2;
            z_row_p += (ptrdiff_t)z_pitch * (ptrdiff_t)count * 2;
            a_row_p += (ptrdiff_t)a_pitch * (ptrdiff_t)count;
            c_cur_p = c_row_p - (ptrdiff_t)c_pitch * 2;
            z_cur_p = z_row_p - (ptrdiff_t)z_pitch * 2;
            a_cur_p = a_row_p - (ptrdiff_t)a_pitch;
        } else if (cmd == 0xc000u) {
            if (count > 0u) {
                sims_fill_u16(z_cur_p, cur_z, count);
                uint32_t i = 0;
                while (i + 16u <= count) {
                    uint8_t shades[16];
                    sims_clamp_shade_16(a_cur_p + i, shade_bias, shades);
                    for (uint32_t j = 0; j < 16u; ++j) {
                        uint32_t rgb = sims_ptr_read_u32(pal_ptr + (size_t)rle_p[i + j] * 4u);
                        uint16_t px = sims_shade_rgb565(&lut, rgb, shades[j]);
                        sims_ptr_write_u16(c_cur_p + (size_t)(i + j) * 2u, px);
                    }
                    i += 16u;
                }
                while (i < count) {
                    int32_t sh = (int32_t)((uint32_t)a_cur_p[i] + (uint32_t)shade_bias);
                    if (sh > 255) {
                        sh = 255;
                    } else if (sh < 0) {
                        sh = 0;
                    }
                    uint32_t rgb = sims_ptr_read_u32(pal_ptr + (size_t)rle_p[i] * 4u);
                    uint16_t px = sims_shade_rgb565(&lut, rgb, (uint8_t)sh);
                    sims_ptr_write_u16(c_cur_p + (size_t)i * 2u, px);
                    i++;
                }
                c_cur_p += (size_t)count * 2u;
                z_cur_p += (size_t)count * 2u;
                a_cur_p += (size_t)count;
                rle_p += (size_t)count;
            }
            if (((uintptr_t)(rle_p - mem)) & 1u) {
                rle_p++;
            }
        } else {
            break;
        }
    }

    SIMS_OV_HIT(SIMS_OV_SPRITE_SHADED_UNCLIP);
    sims_ret_cdecl_void(ctx);
}

/* cdecl: 0x004b738d (c_desc, z_desc, spr_hdr, a_desc, shade_bias, pal, z_off, row_z_arr, clip_rect) */
SIMS_OVERRIDE_FN(sims_override_sprite_shaded_clipped) {
    uint32_t esp = REG_ESP(ctx);
    sims_shade_lut_t lut;

    if (SIMS_OV_FORCE_ORIG(SIMS_OV_SPRITE_SHADED_CLIP)
        || REG_RESUME_NEXT(ctx) != 0u
        || !sims_mem_within(ctx, esp, 40u)
        || !sims_shade_lut_init(ctx, &lut)) {
        SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_CLIP);
        CALL_ORIG();
        return;
    }

    uint32_t c_desc     = MEM_U32(ctx, esp + 4u);
    uint32_t z_desc     = MEM_U32(ctx, esp + 8u);
    uint32_t spr_hdr    = MEM_U32(ctx, esp + 12u);
    uint32_t a_desc     = MEM_U32(ctx, esp + 16u);
    int32_t  shade_bias = MEM_S32(ctx, esp + 20u);
    uint32_t pal_va     = MEM_U32(ctx, esp + 24u);
    int32_t  z_off      = MEM_S32(ctx, esp + 28u);
    uint32_t row_z_va   = MEM_U32(ctx, esp + 32u);
    uint32_t clip_va    = MEM_U32(ctx, esp + 36u);

    if (c_desc == 0u || z_desc == 0u || spr_hdr == 0u || a_desc == 0u
        || pal_va == 0u || row_z_va == 0u || clip_va == 0u
        || !sims_mem_within(ctx, c_desc, 8u)
        || !sims_mem_within(ctx, z_desc, 8u)
        || !sims_mem_within(ctx, a_desc, 8u)
        || !sims_mem_within(ctx, spr_hdr, 16u)
        || !sims_mem_within(ctx, pal_va, 1024u)
        || !sims_mem_within(ctx, clip_va, 16u)) {
        SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_CLIP);
        CALL_ORIG();
        return;
    }

    uint32_t c_base  = MEM_U32(ctx, c_desc);
    int32_t  c_pitch = MEM_S32(ctx, c_desc + 4u);
    uint32_t z_base  = MEM_U32(ctx, z_desc);
    int32_t  z_pitch = MEM_S32(ctx, z_desc + 4u);
    uint32_t a_base  = MEM_U32(ctx, a_desc);
    int32_t  a_pitch = MEM_S32(ctx, a_desc + 4u);

    uint32_t spr_w = (uint32_t)MEM_U16(ctx, spr_hdr);
    uint32_t spr_h = (uint32_t)MEM_U16(ctx, spr_hdr + 2u);
    int32_t clip_left   = MEM_S32(ctx, clip_va);
    int32_t clip_top    = MEM_S32(ctx, clip_va + 4u);
    int32_t clip_right  = MEM_S32(ctx, clip_va + 8u);
    int32_t clip_bottom = MEM_S32(ctx, clip_va + 12u);

    if (c_pitch <= 0 || c_pitch > 0x10000
        || z_pitch <= 0 || z_pitch > 0x10000
        || a_pitch <= 0 || a_pitch > 0x10000
        || clip_left < 0 || clip_top < 0 || clip_right < 0 || clip_bottom < 0
        || (uint32_t)clip_bottom > spr_h
        || (uint64_t)(uint32_t)clip_left + (uint64_t)(uint32_t)clip_right > (uint64_t)spr_w) {
        SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_CLIP);
        CALL_ORIG();
        return;
    }

    uint32_t rows_bot = spr_h - (uint32_t)clip_bottom;
    uint64_t c_top_u64 = (uint64_t)c_base + (uint64_t)(uint32_t)clip_top * (uint64_t)(uint32_t)c_pitch * 2u;
    uint64_t c_bot_u64 = (uint64_t)c_base + (uint64_t)rows_bot * (uint64_t)(uint32_t)c_pitch * 2u;
    if (c_top_u64 > (uint64_t)UINT32_MAX || c_bot_u64 > (uint64_t)UINT32_MAX) {
        SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_CLIP);
        CALL_ORIG();
        return;
    }
    uint32_t c_clip_top_ptr = (uint32_t)c_top_u64;
    uint32_t c_clip_bot_ptr = (uint32_t)c_bot_u64;
    uint32_t rle_start = spr_hdr + 0x10u;
    if (rle_start < spr_hdr) {
        SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_CLIP);
        CALL_ORIG();
        return;
    }

    /* Phase 1: Zero-mutation dry-scan across RLE stream. */
    sims_byte_range_t rle_range = {0, 0, 0};
    sims_byte_range_t row_z_range = {0, 0, 0};
    sims_byte_range_t c_write_range = {0, 0, 0};
    sims_byte_range_t z_write_range = {0, 0, 0};
    sims_byte_range_t a_read_range = {0, 0, 0};

    uint64_t c_row = (uint64_t)c_base;
    uint64_t z_row = (uint64_t)z_base;
    uint64_t a_row = (uint64_t)a_base;
    uint64_t c_cur_row = 0;
    uint64_t c_cur_px = 0;
    uint64_t z_cur = 0;
    uint64_t a_cur = 0;
    uint64_t clip_left_ptr = 0;
    uint64_t clip_right_ptr = 0;
    uint32_t rle = rle_start;
    uint32_t rz = row_z_va;
    int seen_row = 0;
    int row_visible = 0;
    uint32_t cmds = 0;

    for (;;) {
        if (cmds >= SPR_SHADED_DRY_MAX_CMDS || !sims_mem_within(ctx, rle, 2u)) {
            SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_CLIP);
            CALL_ORIG();
            return;
        }
        cmds++;
        uint16_t word = MEM_U16(ctx, rle);
        sims_range_merge(&rle_range, rle, 2u);
        if (rle > UINT32_MAX - 2u) {
            SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_CLIP);
            CALL_ORIG();
            return;
        }
        rle += 2u;
        uint32_t count = (uint32_t)(word & 0x1fffu);
        uint32_t cmd = (uint32_t)(word & 0xe000u);

        if (cmd == 0x0000u) {
            c_cur_row = c_row;
            z_cur = z_row;
            a_cur = a_row;
            c_row += (uint64_t)(uint32_t)c_pitch * 2u;
            z_row += (uint64_t)(uint32_t)z_pitch * 2u;
            a_row += (uint64_t)(uint32_t)a_pitch;
            if (c_row > (uint64_t)UINT32_MAX || z_row > (uint64_t)UINT32_MAX || a_row > (uint64_t)UINT32_MAX) {
                SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_CLIP);
                CALL_ORIG();
                return;
            }
            seen_row = 1;
            if (c_cur_row < (uint64_t)c_clip_top_ptr) {
                if (count < 2u || count - 2u > UINT32_MAX - rle) {
                    SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_CLIP);
                    CALL_ORIG();
                    return;
                }
                rle += count - 2u;
                row_visible = 0;
            } else if (c_cur_row >= (uint64_t)c_clip_bot_ptr) {
                break;
            } else {
                clip_left_ptr  = c_cur_row + (uint64_t)(uint32_t)clip_left * 2u;
                clip_right_ptr = c_cur_row + (uint64_t)(spr_w - (uint32_t)clip_right) * 2u;
                if (clip_right_ptr > (uint64_t)UINT32_MAX) {
                    SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_CLIP);
                    CALL_ORIG();
                    return;
                }
                c_cur_px = c_cur_row;
                row_visible = 1;
            }
            if (!sims_mem_within(ctx, rz, 4u)) {
                SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_CLIP);
                CALL_ORIG();
                return;
            }
            sims_range_merge(&row_z_range, rz, 4u);
            if (rz > UINT32_MAX - 4u) {
                SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_CLIP);
                CALL_ORIG();
                return;
            }
            rz += 4u;
        } else if (cmd == 0x6000u) {
            if (!seen_row) {
                SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_CLIP);
                CALL_ORIG();
                return;
            }
            c_cur_px += (uint64_t)count * 2u;
            z_cur    += (uint64_t)count * 2u;
            a_cur    += (uint64_t)count;
        } else if (cmd == 0x8000u) {
            if (!seen_row) {
                SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_CLIP);
                CALL_ORIG();
                return;
            }
            c_row += (uint64_t)count * (uint64_t)(uint32_t)c_pitch * 2u;
            z_row += (uint64_t)count * (uint64_t)(uint32_t)z_pitch * 2u;
            a_row += (uint64_t)count * (uint64_t)(uint32_t)a_pitch;
            if (c_row > (uint64_t)UINT32_MAX || z_row > (uint64_t)UINT32_MAX || a_row > (uint64_t)UINT32_MAX) {
                SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_CLIP);
                CALL_ORIG();
                return;
            }
            c_cur_row = c_row - (uint64_t)(uint32_t)c_pitch * 2u;
            z_cur     = z_row - (uint64_t)(uint32_t)z_pitch * 2u;
            a_cur     = a_row - (uint64_t)(uint32_t)a_pitch;
            row_visible = 0;
        } else if (cmd == 0xa000u) {
            break;
        } else if (cmd == 0xc000u) {
            if (!row_visible) {
                SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_CLIP);
                CALL_ORIG();
                return;
            }
            uint64_t run_end = c_cur_px + (uint64_t)count * 2u;
            if (run_end > (uint64_t)UINT32_MAX) {
                SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_CLIP);
                CALL_ORIG();
                return;
            }
            uint32_t left_trim = 0u;
            uint32_t vis_cnt = count;
            if (!(c_cur_px >= clip_left_ptr && run_end < clip_right_ptr)) {
                if (run_end <= clip_left_ptr || c_cur_px >= clip_right_ptr) {
                    vis_cnt = 0u;
                } else {
                    if (run_end > clip_right_ptr) {
                        uint32_t right_trim = (uint32_t)((run_end - clip_right_ptr) >> 1);
                        if (right_trim >= vis_cnt) {
                            vis_cnt = 0u;
                        } else {
                            vis_cnt -= right_trim;
                        }
                    }
                    if (vis_cnt > 0u && c_cur_px < clip_left_ptr) {
                        left_trim = (uint32_t)((clip_left_ptr - c_cur_px) >> 1);
                        if (left_trim >= vis_cnt) {
                            vis_cnt = 0u;
                        } else {
                            vis_cnt -= left_trim;
                        }
                    }
                }
            }
            if (vis_cnt > 0u) {
                uint64_t vc = c_cur_px + (uint64_t)left_trim * 2u;
                uint64_t vz = z_cur + (uint64_t)left_trim * 2u;
                uint64_t va = a_cur + (uint64_t)left_trim;
                uint64_t vr = (uint64_t)rle + (uint64_t)left_trim;
                if (vc > (uint64_t)UINT32_MAX || vz > (uint64_t)UINT32_MAX
                    || va > (uint64_t)UINT32_MAX || vr > (uint64_t)UINT32_MAX
                    || !sims_mem_within(ctx, (uint32_t)vc, vis_cnt * 2u)
                    || !sims_mem_within(ctx, (uint32_t)vz, vis_cnt * 2u)
                    || !sims_mem_within(ctx, (uint32_t)va, vis_cnt)
                    || !sims_mem_within(ctx, (uint32_t)vr, vis_cnt)) {
                    SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_CLIP);
                    CALL_ORIG();
                    return;
                }
                sims_range_merge(&c_write_range, (uint32_t)vc, vis_cnt * 2u);
                sims_range_merge(&z_write_range, (uint32_t)vz, vis_cnt * 2u);
                sims_range_merge(&a_read_range, (uint32_t)va, vis_cnt);
                sims_range_merge(&rle_range, (uint32_t)vr, vis_cnt);
            }
            c_cur_px = run_end;
            z_cur += (uint64_t)count * 2u;
            a_cur += (uint64_t)count;
            if (rle > UINT32_MAX - count) {
                SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_CLIP);
                CALL_ORIG();
                return;
            }
            rle += count;
            uint32_t pad = rle & 1u;
            if (rle > UINT32_MAX - pad) {
                SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_CLIP);
                CALL_ORIG();
                return;
            }
            rle += pad;
        } else {
            SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_CLIP);
            CALL_ORIG();
            return;
        }
    }

    if (!sims_ranges_disjoint(&c_write_range, &z_write_range)
        || !sims_ranges_disjoint(&c_write_range, &rle_range)
        || !sims_ranges_disjoint(&z_write_range, &rle_range)
        || !sims_ranges_disjoint(&c_write_range, &a_read_range)
        || !sims_ranges_disjoint(&z_write_range, &a_read_range)
        || !sims_ranges_disjoint(&c_write_range, &row_z_range)
        || !sims_ranges_disjoint(&z_write_range, &row_z_range)
        || !sims_range_disjoint_fixed(&c_write_range, pal_va, 1024u)
        || !sims_range_disjoint_fixed(&z_write_range, pal_va, 1024u)
        || !sims_range_disjoint_fixed(&c_write_range, SIMS_G_SHIFT_ADDR, 1u)
        || !sims_range_disjoint_fixed(&z_write_range, SIMS_G_SHIFT_ADDR, 1u)
        || !sims_range_disjoint_fixed(&c_write_range, SIMS_SHADE_LUT_BASE, SIMS_SHADE_LUT_SIZE)
        || !sims_range_disjoint_fixed(&z_write_range, SIMS_SHADE_LUT_BASE, SIMS_SHADE_LUT_SIZE)) {
        SIMS_OV_FALLBACK(SIMS_OV_SPRITE_SHADED_CLIP);
        CALL_ORIG();
        return;
    }

    /* Phase 2: Validated execution. */
    uint8_t* mem = ctx->mem_base;
    const uint8_t* pal_ptr = mem + pal_va;
    uint8_t* c_row_p = mem + c_base;
    uint8_t* z_row_p = mem + z_base;
    const uint8_t* a_row_p = mem + a_base;
    uint8_t* c_top_p = mem + c_clip_top_ptr;
    uint8_t* c_bot_p = mem + c_clip_bot_ptr;
    uint8_t* c_cur_row_p = NULL;
    uint8_t* c_px_p = NULL;
    uint8_t* z_cur_p = NULL;
    const uint8_t* a_cur_p = NULL;
    uint8_t* clip_l_p = NULL;
    uint8_t* clip_r_p = NULL;
    const uint8_t* rle_p = mem + rle_start;
    const uint8_t* rz_p = mem + row_z_va;
    int32_t cur_z = 0;
    const size_t c_stride_b = (size_t)(uint32_t)c_pitch * 2u;
    const size_t z_stride_b = (size_t)(uint32_t)z_pitch * 2u;
    const size_t a_stride_b = (size_t)(uint32_t)a_pitch;

    for (;;) {
        uint16_t word = sims_ptr_read_u16(rle_p);
        rle_p += 2;
        uint32_t count = (uint32_t)(word & 0x1fffu);
        uint32_t cmd = (uint32_t)(word & 0xe000u);

        if (cmd == 0x0000u) {
            c_cur_row_p = c_row_p;
            z_cur_p = z_row_p;
            a_cur_p = a_row_p;
            c_row_p += c_stride_b;
            z_row_p += z_stride_b;
            a_row_p += a_stride_b;
            if (c_cur_row_p < c_top_p) {
                rle_p += (size_t)(count - 2u);
            } else if (c_cur_row_p >= c_bot_p) {
                break;
            } else {
                clip_l_p = c_cur_row_p + (size_t)(uint32_t)clip_left * 2u;
                clip_r_p = c_cur_row_p + (size_t)(spr_w - (uint32_t)clip_right) * 2u;
                c_px_p = c_cur_row_p;
            }
            cur_z = (int32_t)(sims_ptr_read_u32(rz_p) + (uint32_t)z_off);
            rz_p += 4;
        } else if (cmd == 0x6000u) {
            c_px_p += (size_t)count * 2u;
            z_cur_p += (size_t)count * 2u;
            a_cur_p += (size_t)count;
        } else if (cmd == 0x8000u) {
            c_row_p += (size_t)count * c_stride_b;
            z_row_p += (size_t)count * z_stride_b;
            a_row_p += (size_t)count * a_stride_b;
            c_cur_row_p = c_row_p - c_stride_b;
            z_cur_p = z_row_p - z_stride_b;
            a_cur_p = a_row_p - a_stride_b;
        } else if (cmd == 0xa000u) {
            break;
        } else {
            uint8_t* run_end = c_px_p + (size_t)count * 2u;
            uint32_t left_trim = 0u;
            uint32_t vis_cnt = count;
            if (!(c_px_p >= clip_l_p && run_end < clip_r_p)) {
                if (run_end <= clip_l_p || c_px_p >= clip_r_p) {
                    vis_cnt = 0u;
                } else {
                    if (run_end > clip_r_p) {
                        uint32_t right_trim = (uint32_t)((size_t)(run_end - clip_r_p) >> 1);
                        vis_cnt = (right_trim >= vis_cnt) ? 0u : (vis_cnt - right_trim);
                    }
                    if (vis_cnt > 0u && c_px_p < clip_l_p) {
                        left_trim = (uint32_t)((size_t)(clip_l_p - c_px_p) >> 1);
                        vis_cnt = (left_trim >= vis_cnt) ? 0u : (vis_cnt - left_trim);
                    }
                }
            }
            if (vis_cnt > 0u) {
                uint8_t* vc = c_px_p + (size_t)left_trim * 2u;
                uint8_t* vz = z_cur_p + (size_t)left_trim * 2u;
                const uint8_t* va = a_cur_p + (size_t)left_trim;
                const uint8_t* vr = rle_p + (size_t)left_trim;
                const uint16_t cur_z16 = (uint16_t)cur_z;
                sims_fill_u16(vz, cur_z16, vis_cnt);
                uint32_t i = 0u;
                while (i + 16u <= vis_cnt) {
                    uint8_t shades[16];
                    sims_clamp_shade_16(va + i, shade_bias, shades);
                    for (uint32_t j = 0u; j < 16u; ++j) {
                        uint32_t rgb = sims_ptr_read_u32(pal_ptr + (size_t)vr[i + j] * 4u);
                        uint16_t px = sims_shade_rgb565(&lut, rgb, shades[j]);
                        sims_ptr_write_u16(vc + (size_t)(i + j) * 2u, px);
                    }
                    i += 16u;
                }
                while (i < vis_cnt) {
                    int32_t sh = (int32_t)((uint32_t)va[i] + (uint32_t)shade_bias);
                    if (sh > 255) {
                        sh = 255;
                    } else if (sh < 0) {
                        sh = 0;
                    }
                    uint32_t rgb = sims_ptr_read_u32(pal_ptr + (size_t)vr[i] * 4u);
                    uint16_t px = sims_shade_rgb565(&lut, rgb, (uint8_t)sh);
                    sims_ptr_write_u16(vc + (size_t)i * 2u, px);
                    i++;
                }
            }
            c_px_p = run_end;
            z_cur_p += (size_t)count * 2u;
            a_cur_p += (size_t)count;
            rle_p += (size_t)count;
            if (((uintptr_t)(rle_p - mem)) & 1u) {
                rle_p++;
            }
        }
    }

    SIMS_OV_HIT(SIMS_OV_SPRITE_SHADED_CLIP);
    sims_ret_cdecl_void(ctx);
}
