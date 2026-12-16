/*
 * Milestone 2B C + ARM64 NEON Overrides — 16-bit Palette Sprites (Unconditional Z Write):
 *  - `0x0049f7a1`: Unclipped 16-bit palette sprite (6 args cdecl, hot VA `0x0049f7c0`)
 *  - `0x0049fac2`: Clipped 16-bit palette sprite (7 args cdecl, hot VA `0x0049fb09`)
 */

#include "sims_shade_lut.h"

#define SPR_PAL16_DRY_MAX_CMDS 65536u

/* cdecl: 0x0049f7a1 (c_desc, z_desc, spr_hdr, pal16, z_off, row_z_arr) */
SIMS_OVERRIDE_FN(sims_override_sprite_pal16_unclipped) {
    uint32_t esp = REG_ESP(ctx);

    if (SIMS_OV_FORCE_ORIG(SIMS_OV_SPRITE_PAL16_UNCLIP)
        || REG_RESUME_NEXT(ctx) != 0u
        || !sims_mem_within(ctx, esp, 28u)) {
        SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_UNCLIP);
        CALL_ORIG();
        return;
    }

    uint32_t c_desc   = MEM_U32(ctx, esp + 4u);
    uint32_t z_desc   = MEM_U32(ctx, esp + 8u);
    uint32_t spr_hdr  = MEM_U32(ctx, esp + 12u);
    uint32_t pal_va   = MEM_U32(ctx, esp + 16u);
    int32_t  z_off    = MEM_S32(ctx, esp + 20u);
    uint32_t row_z_va = MEM_U32(ctx, esp + 24u);

    if (c_desc == 0u || z_desc == 0u || spr_hdr == 0u || pal_va == 0u || row_z_va == 0u
        || !sims_mem_within(ctx, c_desc, 8u)
        || !sims_mem_within(ctx, z_desc, 8u)
        || !sims_mem_within(ctx, spr_hdr, 16u)
        || !sims_mem_within(ctx, pal_va, 512u)) {
        SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_UNCLIP);
        CALL_ORIG();
        return;
    }

    uint32_t c_base  = MEM_U32(ctx, c_desc);
    int32_t  c_pitch = MEM_S32(ctx, c_desc + 4u);
    uint32_t z_base  = MEM_U32(ctx, z_desc);
    int32_t  z_pitch = MEM_S32(ctx, z_desc + 4u);
    if (c_pitch < -0x10000 || c_pitch > 0x10000 || z_pitch < -0x10000 || z_pitch > 0x10000) {
        SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_UNCLIP);
        CALL_ORIG();
        return;
    }

    uint32_t rle_start = spr_hdr + 0x10u;
    if (rle_start < spr_hdr) {
        SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_UNCLIP);
        CALL_ORIG();
        return;
    }

    /* Phase 1: Zero-mutation dry-scan. */
    sims_byte_range_t rle_range = {0, 0, 0};
    sims_byte_range_t row_z_range = {0, 0, 0};
    sims_byte_range_t c_write_range = {0, 0, 0};
    sims_byte_range_t z_write_range = {0, 0, 0};

    int64_t c_row = (int64_t)c_base;
    int64_t z_row = (int64_t)z_base;
    int64_t c_cur = 0;
    int64_t z_cur = 0;
    uint32_t rle = rle_start;
    uint32_t rz = row_z_va;
    int seen_row = 0;
    uint32_t cmds = 0;

    for (;;) {
        if (cmds >= SPR_PAL16_DRY_MAX_CMDS || !sims_mem_within(ctx, rle, 2u)) {
            SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_UNCLIP);
            CALL_ORIG();
            return;
        }
        cmds++;
        uint16_t word = MEM_U16(ctx, rle);
        sims_range_merge(&rle_range, rle, 2u);
        if (rle > UINT32_MAX - 2u) {
            SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_UNCLIP);
            CALL_ORIG();
            return;
        }
        rle += 2u;
        uint32_t count = (uint32_t)(word & 0x1fffu);
        uint32_t cmd = (uint32_t)(word & 0xe000u);

        if (cmd == 0x0000u) {
            if (!sims_mem_within(ctx, rz, 4u)) {
                SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_UNCLIP);
                CALL_ORIG();
                return;
            }
            sims_range_merge(&row_z_range, rz, 4u);
            if (rz > UINT32_MAX - 4u) {
                SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_UNCLIP);
                CALL_ORIG();
                return;
            }
            rz += 4u;
            c_cur = c_row;
            z_cur = z_row;
            c_row += (int64_t)c_pitch * 2;
            z_row += (int64_t)z_pitch * 2;
            seen_row = 1;
        } else if (cmd == 0x6000u) {
            if (!seen_row) {
                SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_UNCLIP);
                CALL_ORIG();
                return;
            }
            c_cur += (int64_t)count * 2;
            z_cur += (int64_t)count * 2;
        } else if (cmd == 0x8000u) {
            if (!seen_row) {
                SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_UNCLIP);
                CALL_ORIG();
                return;
            }
            c_row += (int64_t)c_pitch * (int64_t)count * 2;
            z_row += (int64_t)z_pitch * (int64_t)count * 2;
            c_cur = c_row - (int64_t)c_pitch * 2;
            z_cur = z_row - (int64_t)z_pitch * 2;
        } else if (cmd == 0xc000u) {
            if (!seen_row) {
                SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_UNCLIP);
                CALL_ORIG();
                return;
            }
            if (count > 0u) {
                if (c_cur < 0 || z_cur < 0
                    || c_cur > (int64_t)UINT32_MAX || z_cur > (int64_t)UINT32_MAX
                    || !sims_mem_within(ctx, (uint32_t)c_cur, count * 2u)
                    || !sims_mem_within(ctx, (uint32_t)z_cur, count * 2u)
                    || !sims_mem_within(ctx, rle, count)) {
                    SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_UNCLIP);
                    CALL_ORIG();
                    return;
                }
                sims_range_merge(&c_write_range, (uint32_t)c_cur, count * 2u);
                sims_range_merge(&z_write_range, (uint32_t)z_cur, count * 2u);
                sims_range_merge(&rle_range, rle, count);
                c_cur += (int64_t)count * 2;
                z_cur += (int64_t)count * 2;
                if (rle > UINT32_MAX - count) {
                    SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_UNCLIP);
                    CALL_ORIG();
                    return;
                }
                rle += count;
            }
            uint32_t pad = rle & 1u;
            if (rle > UINT32_MAX - pad) {
                SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_UNCLIP);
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
        || !sims_ranges_disjoint(&c_write_range, &row_z_range)
        || !sims_ranges_disjoint(&z_write_range, &row_z_range)
        || !sims_range_disjoint_fixed(&c_write_range, pal_va, 512u)
        || !sims_range_disjoint_fixed(&z_write_range, pal_va, 512u)) {
        SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_UNCLIP);
        CALL_ORIG();
        return;
    }

    /* Phase 2: Validated execution. */
    uint8_t* mem = ctx->mem_base;
    const uint8_t* pal_ptr = mem + pal_va;
    uint8_t* c_row_p = mem + c_base;
    uint8_t* z_row_p = mem + z_base;
    uint8_t* c_cur_p = NULL;
    uint8_t* z_cur_p = NULL;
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
            c_row_p += (ptrdiff_t)c_pitch * 2;
            z_row_p += (ptrdiff_t)z_pitch * 2;
            cur_z = (uint16_t)(sims_ptr_read_u32(rz_p) + (uint32_t)z_off);
            rz_p += 4;
        } else if (cmd == 0x6000u) {
            c_cur_p += (size_t)count * 2u;
            z_cur_p += (size_t)count * 2u;
        } else if (cmd == 0x8000u) {
            c_row_p += (ptrdiff_t)c_pitch * (ptrdiff_t)count * 2;
            z_row_p += (ptrdiff_t)z_pitch * (ptrdiff_t)count * 2;
            c_cur_p = c_row_p - (ptrdiff_t)c_pitch * 2;
            z_cur_p = z_row_p - (ptrdiff_t)z_pitch * 2;
        } else if (cmd == 0xc000u) {
            if (count > 0u) {
                sims_fill_u16(z_cur_p, cur_z, count);
                uint32_t i = 0;
                while (i + 8u <= count) {
                    for (uint32_t j = 0; j < 8u; ++j) {
                        uint16_t px = sims_ptr_read_u16(pal_ptr + (size_t)rle_p[i + j] * 2u);
                        sims_ptr_write_u16(c_cur_p + (size_t)(i + j) * 2u, px);
                    }
                    i += 8u;
                }
                while (i < count) {
                    uint16_t px = sims_ptr_read_u16(pal_ptr + (size_t)rle_p[i] * 2u);
                    sims_ptr_write_u16(c_cur_p + (size_t)i * 2u, px);
                    i++;
                }
                c_cur_p += (size_t)count * 2u;
                z_cur_p += (size_t)count * 2u;
                rle_p += (size_t)count;
            }
            if (((uintptr_t)(rle_p - mem)) & 1u) {
                rle_p++;
            }
        } else {
            break;
        }
    }

    SIMS_OV_HIT(SIMS_OV_SPRITE_PAL16_UNCLIP);
    sims_ret_cdecl_void(ctx);
}

/* cdecl: 0x0049fac2 (c_desc, z_desc, spr_hdr, pal16, z_off, row_z_arr, clip_rect) */
SIMS_OVERRIDE_FN(sims_override_sprite_pal16_clipped) {
    uint32_t esp = REG_ESP(ctx);

    if (SIMS_OV_FORCE_ORIG(SIMS_OV_SPRITE_PAL16_CLIP)
        || REG_RESUME_NEXT(ctx) != 0u
        || !sims_mem_within(ctx, esp, 32u)) {
        SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_CLIP);
        CALL_ORIG();
        return;
    }

    uint32_t c_desc   = MEM_U32(ctx, esp + 4u);
    uint32_t z_desc   = MEM_U32(ctx, esp + 8u);
    uint32_t spr_hdr  = MEM_U32(ctx, esp + 12u);
    uint32_t pal_va   = MEM_U32(ctx, esp + 16u);
    int32_t  z_off    = MEM_S32(ctx, esp + 20u);
    uint32_t row_z_va = MEM_U32(ctx, esp + 24u);
    uint32_t clip_va  = MEM_U32(ctx, esp + 28u);

    if (c_desc == 0u || z_desc == 0u || spr_hdr == 0u || pal_va == 0u || row_z_va == 0u || clip_va == 0u
        || !sims_mem_within(ctx, c_desc, 8u)
        || !sims_mem_within(ctx, z_desc, 8u)
        || !sims_mem_within(ctx, spr_hdr, 16u)
        || !sims_mem_within(ctx, pal_va, 512u)
        || !sims_mem_within(ctx, clip_va, 16u)) {
        SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_CLIP);
        CALL_ORIG();
        return;
    }

    uint32_t c_base  = MEM_U32(ctx, c_desc);
    int32_t  c_pitch = MEM_S32(ctx, c_desc + 4u);
    uint32_t z_base  = MEM_U32(ctx, z_desc);
    int32_t  z_pitch = MEM_S32(ctx, z_desc + 4u);

    uint32_t spr_w = (uint32_t)MEM_U16(ctx, spr_hdr);
    uint32_t spr_h = (uint32_t)MEM_U16(ctx, spr_hdr + 2u);
    int32_t clip_left   = MEM_S32(ctx, clip_va);
    int32_t clip_top    = MEM_S32(ctx, clip_va + 4u);
    int32_t clip_right  = MEM_S32(ctx, clip_va + 8u);
    int32_t clip_bottom = MEM_S32(ctx, clip_va + 12u);

    if (c_pitch <= 0 || c_pitch > 0x10000
        || z_pitch <= 0 || z_pitch > 0x10000
        || clip_left < 0 || clip_top < 0 || clip_right < 0 || clip_bottom < 0
        || (uint32_t)clip_bottom > spr_h
        || (uint64_t)(uint32_t)clip_left + (uint64_t)(uint32_t)clip_right > (uint64_t)spr_w) {
        SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_CLIP);
        CALL_ORIG();
        return;
    }

    uint32_t rows_bot = spr_h - (uint32_t)clip_bottom;
    uint64_t c_top_u64 = (uint64_t)c_base + (uint64_t)(uint32_t)clip_top * (uint64_t)(uint32_t)c_pitch * 2u;
    uint64_t c_bot_u64 = (uint64_t)c_base + (uint64_t)rows_bot * (uint64_t)(uint32_t)c_pitch * 2u;
    if (c_top_u64 > (uint64_t)UINT32_MAX || c_bot_u64 > (uint64_t)UINT32_MAX) {
        SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_CLIP);
        CALL_ORIG();
        return;
    }
    uint32_t c_clip_top_ptr = (uint32_t)c_top_u64;
    uint32_t c_clip_bot_ptr = (uint32_t)c_bot_u64;
    uint32_t rle_start = spr_hdr + 0x10u;
    if (rle_start < spr_hdr) {
        SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_CLIP);
        CALL_ORIG();
        return;
    }

    /* Phase 1: Zero-mutation dry-scan. */
    sims_byte_range_t rle_range = {0, 0, 0};
    sims_byte_range_t row_z_range = {0, 0, 0};
    sims_byte_range_t c_write_range = {0, 0, 0};
    sims_byte_range_t z_write_range = {0, 0, 0};

    uint64_t c_row = (uint64_t)c_base;
    uint64_t z_row = (uint64_t)z_base;
    uint64_t c_cur_row = 0;
    uint64_t c_cur_px = 0;
    uint64_t z_cur = 0;
    uint64_t clip_left_ptr = 0;
    uint64_t clip_right_ptr = 0;
    uint32_t rle = rle_start;
    uint32_t rz = row_z_va;
    int seen_row = 0;
    int row_visible = 0;
    uint32_t cmds = 0;

    for (;;) {
        if (cmds >= SPR_PAL16_DRY_MAX_CMDS || !sims_mem_within(ctx, rle, 2u)) {
            SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_CLIP);
            CALL_ORIG();
            return;
        }
        cmds++;
        uint16_t word = MEM_U16(ctx, rle);
        sims_range_merge(&rle_range, rle, 2u);
        if (rle > UINT32_MAX - 2u) {
            SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_CLIP);
            CALL_ORIG();
            return;
        }
        rle += 2u;
        uint32_t count = (uint32_t)(word & 0x1fffu);
        uint32_t cmd = (uint32_t)(word & 0xe000u);

        if (cmd == 0x0000u) {
            c_cur_row = c_row;
            z_cur = z_row;
            c_row += (uint64_t)(uint32_t)c_pitch * 2u;
            z_row += (uint64_t)(uint32_t)z_pitch * 2u;
            if (c_row > (uint64_t)UINT32_MAX || z_row > (uint64_t)UINT32_MAX) {
                SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_CLIP);
                CALL_ORIG();
                return;
            }
            seen_row = 1;
            if (c_cur_row < (uint64_t)c_clip_top_ptr) {
                if (count < 2u || count - 2u > UINT32_MAX - rle) {
                    SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_CLIP);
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
                    SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_CLIP);
                    CALL_ORIG();
                    return;
                }
                c_cur_px = c_cur_row;
                row_visible = 1;
            }
            if (!sims_mem_within(ctx, rz, 4u)) {
                SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_CLIP);
                CALL_ORIG();
                return;
            }
            sims_range_merge(&row_z_range, rz, 4u);
            if (rz > UINT32_MAX - 4u) {
                SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_CLIP);
                CALL_ORIG();
                return;
            }
            rz += 4u;
        } else if (cmd == 0x6000u) {
            if (!seen_row) {
                SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_CLIP);
                CALL_ORIG();
                return;
            }
            c_cur_px += (uint64_t)count * 2u;
            z_cur    += (uint64_t)count * 2u;
        } else if (cmd == 0x8000u) {
            if (!seen_row) {
                SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_CLIP);
                CALL_ORIG();
                return;
            }
            c_row += (uint64_t)count * (uint64_t)(uint32_t)c_pitch * 2u;
            z_row += (uint64_t)count * (uint64_t)(uint32_t)z_pitch * 2u;
            if (c_row > (uint64_t)UINT32_MAX || z_row > (uint64_t)UINT32_MAX) {
                SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_CLIP);
                CALL_ORIG();
                return;
            }
            c_cur_row = c_row - (uint64_t)(uint32_t)c_pitch * 2u;
            z_cur     = z_row - (uint64_t)(uint32_t)z_pitch * 2u;
            row_visible = 0;
        } else if (cmd == 0xa000u) {
            break;
        } else if (cmd == 0xc000u) {
            if (!row_visible) {
                SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_CLIP);
                CALL_ORIG();
                return;
            }
            uint64_t run_end = c_cur_px + (uint64_t)count * 2u;
            if (run_end > (uint64_t)UINT32_MAX) {
                SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_CLIP);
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
                        vis_cnt = (right_trim >= vis_cnt) ? 0u : (vis_cnt - right_trim);
                    }
                    if (vis_cnt > 0u && c_cur_px < clip_left_ptr) {
                        left_trim = (uint32_t)((clip_left_ptr - c_cur_px) >> 1);
                        vis_cnt = (left_trim >= vis_cnt) ? 0u : (vis_cnt - left_trim);
                    }
                }
            }
            if (vis_cnt > 0u) {
                uint64_t vc = c_cur_px + (uint64_t)left_trim * 2u;
                uint64_t vz = z_cur + (uint64_t)left_trim * 2u;
                uint64_t vr = (uint64_t)rle + (uint64_t)left_trim;
                if (vc > (uint64_t)UINT32_MAX || vz > (uint64_t)UINT32_MAX || vr > (uint64_t)UINT32_MAX
                    || !sims_mem_within(ctx, (uint32_t)vc, vis_cnt * 2u)
                    || !sims_mem_within(ctx, (uint32_t)vz, vis_cnt * 2u)
                    || !sims_mem_within(ctx, (uint32_t)vr, vis_cnt)) {
                    SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_CLIP);
                    CALL_ORIG();
                    return;
                }
                sims_range_merge(&c_write_range, (uint32_t)vc, vis_cnt * 2u);
                sims_range_merge(&z_write_range, (uint32_t)vz, vis_cnt * 2u);
                sims_range_merge(&rle_range, (uint32_t)vr, vis_cnt);
            }
            c_cur_px = run_end;
            z_cur += (uint64_t)count * 2u;
            if (rle > UINT32_MAX - count) {
                SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_CLIP);
                CALL_ORIG();
                return;
            }
            rle += count;
            uint32_t pad = rle & 1u;
            if (rle > UINT32_MAX - pad) {
                SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_CLIP);
                CALL_ORIG();
                return;
            }
            rle += pad;
        } else {
            SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_CLIP);
            CALL_ORIG();
            return;
        }
    }

    if (!sims_ranges_disjoint(&c_write_range, &z_write_range)
        || !sims_ranges_disjoint(&c_write_range, &rle_range)
        || !sims_ranges_disjoint(&z_write_range, &rle_range)
        || !sims_ranges_disjoint(&c_write_range, &row_z_range)
        || !sims_ranges_disjoint(&z_write_range, &row_z_range)
        || !sims_range_disjoint_fixed(&c_write_range, pal_va, 512u)
        || !sims_range_disjoint_fixed(&z_write_range, pal_va, 512u)) {
        SIMS_OV_FALLBACK(SIMS_OV_SPRITE_PAL16_CLIP);
        CALL_ORIG();
        return;
    }

    /* Phase 2: Validated execution. */
    uint8_t* mem = ctx->mem_base;
    const uint8_t* pal_ptr = mem + pal_va;
    uint8_t* c_row_p = mem + c_base;
    uint8_t* z_row_p = mem + z_base;
    uint8_t* c_top_p = mem + c_clip_top_ptr;
    uint8_t* c_bot_p = mem + c_clip_bot_ptr;
    uint8_t* c_cur_row_p = NULL;
    uint8_t* c_px_p = NULL;
    uint8_t* z_cur_p = NULL;
    uint8_t* clip_l_p = NULL;
    uint8_t* clip_r_p = NULL;
    const uint8_t* rle_p = mem + rle_start;
    const uint8_t* rz_p = mem + row_z_va;
    uint16_t cur_z = 0;
    const size_t c_stride_b = (size_t)(uint32_t)c_pitch * 2u;
    const size_t z_stride_b = (size_t)(uint32_t)z_pitch * 2u;

    for (;;) {
        uint16_t word = sims_ptr_read_u16(rle_p);
        rle_p += 2;
        uint32_t count = (uint32_t)(word & 0x1fffu);
        uint32_t cmd = (uint32_t)(word & 0xe000u);

        if (cmd == 0x0000u) {
            c_cur_row_p = c_row_p;
            z_cur_p = z_row_p;
            c_row_p += c_stride_b;
            z_row_p += z_stride_b;
            if (c_cur_row_p < c_top_p) {
                rle_p += (size_t)(count - 2u);
            } else if (c_cur_row_p >= c_bot_p) {
                break;
            } else {
                clip_l_p = c_cur_row_p + (size_t)(uint32_t)clip_left * 2u;
                clip_r_p = c_cur_row_p + (size_t)(spr_w - (uint32_t)clip_right) * 2u;
                c_px_p = c_cur_row_p;
            }
            cur_z = (uint16_t)(sims_ptr_read_u32(rz_p) + (uint32_t)z_off);
            rz_p += 4;
        } else if (cmd == 0x6000u) {
            c_px_p += (size_t)count * 2u;
            z_cur_p += (size_t)count * 2u;
        } else if (cmd == 0x8000u) {
            c_row_p += (size_t)count * c_stride_b;
            z_row_p += (size_t)count * z_stride_b;
            c_cur_row_p = c_row_p - c_stride_b;
            z_cur_p = z_row_p - z_stride_b;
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
                const uint8_t* vr = rle_p + (size_t)left_trim;
                sims_fill_u16(vz, cur_z, vis_cnt);
                uint32_t i = 0u;
                while (i + 8u <= vis_cnt) {
                    for (uint32_t j = 0u; j < 8u; ++j) {
                        uint16_t px = sims_ptr_read_u16(pal_ptr + (size_t)vr[i + j] * 2u);
                        sims_ptr_write_u16(vc + (size_t)(i + j) * 2u, px);
                    }
                    i += 8u;
                }
                while (i < vis_cnt) {
                    uint16_t px = sims_ptr_read_u16(pal_ptr + (size_t)vr[i] * 2u);
                    sims_ptr_write_u16(vc + (size_t)i * 2u, px);
                    i++;
                }
            }
            c_px_p = run_end;
            z_cur_p += (size_t)count * 2u;
            rle_p += (size_t)count;
            if (((uintptr_t)(rle_p - mem)) & 1u) {
                rle_p++;
            }
        }
    }

    SIMS_OV_HIT(SIMS_OV_SPRITE_PAL16_CLIP);
    sims_ret_cdecl_void(ctx);
}
