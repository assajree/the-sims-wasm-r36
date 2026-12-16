/*
 * Milestone 2.2 C + ARM64 NEON Override — `0x004bd781` (`IsoZSpriteFlippedClipped`, 7 args cdecl)
 *
 * Eliminates hot VA `0x004bd7d2` (1.08% Guest CPU) and directly dispatches `0x004bd1e9`
 * (`sims_iso_zspan_alpha_rev_exec`) and `0x004bcef1` (`sims_iso_zspan_exec`) in native C
 * with zero Wasm/wasm2c dispatch overhead.
 */

#include "sims_shade_lut.h"

#define ISO_ZSPAN_SCRATCH_BASE  0x006f0678u
#define ISO_ZSPAN_SCRATCH_SIZE  0x00000294u
#define ISO_ZALPHA_SCRATCH_BASE 0x006f090cu
#define ISO_ZALPHA_SCRATCH_SIZE 0x00000140u
#define ISO_ZALPHA_OLDC_OFF     0x0080u /* 0x6f098c */
#define ISO_ZALPHA_SRCC_OFF     0x0100u /* 0x6f0a0c */
#define ISO_RLE_MAX_CMDS        65536u

static inline void sims_ptr_write_u32_fl(void* p, uint32_t v) {
    memcpy(p, &v, sizeof(v));
}

/* cdecl: 0x004bd781 (dst_c_surf, dst_z_surf, spr_hdr, pal16, z_off, z_lut16, clip_rect) */
SIMS_OVERRIDE_FN(sims_override_iso_zsprite_flipped_clipped) {
    uint32_t esp = REG_ESP(ctx);

    if (SIMS_OV_FORCE_ORIG(SIMS_OV_ISO_ZSPRITE_FLIP_CLIP)
        || REG_RESUME_NEXT(ctx) != 0u
        || (REG_FLAGS(ctx) & SIMS_FLAG_DF) != 0u
        || !sims_mem_within(ctx, esp, 32u)) {
        SIMS_OV_FALLBACK(SIMS_OV_ISO_ZSPRITE_FLIP_CLIP);
        CALL_ORIG();
        return;
    }

    uint32_t dst_c_surf = MEM_U32(ctx, esp + 4u);
    uint32_t dst_z_surf = MEM_U32(ctx, esp + 8u);
    uint32_t spr_hdr    = MEM_U32(ctx, esp + 12u);
    uint32_t pal_va     = MEM_U32(ctx, esp + 16u);
    int32_t  z_off      = MEM_S32(ctx, esp + 20u);
    uint32_t z_lut_va   = MEM_U32(ctx, esp + 24u);
    uint32_t clip_rect  = MEM_U32(ctx, esp + 28u);

    if (dst_c_surf == 0u || dst_z_surf == 0u || spr_hdr == 0u
        || pal_va == 0u || z_lut_va == 0u || clip_rect == 0u
        || !sims_mem_within(ctx, dst_c_surf, 8u)
        || !sims_mem_within(ctx, dst_z_surf, 8u)
        || !sims_mem_within(ctx, spr_hdr, 0x10u)
        || !sims_mem_within(ctx, pal_va, 512u)
        || !sims_mem_within(ctx, z_lut_va, 512u)
        || !sims_mem_within(ctx, clip_rect, 16u)) {
        SIMS_OV_FALLBACK(SIMS_OV_ISO_ZSPRITE_FLIP_CLIP);
        CALL_ORIG();
        return;
    }

    uint32_t c_base   = MEM_U32(ctx, dst_c_surf + 0u);
    int32_t  c_stride = MEM_S32(ctx, dst_c_surf + 4u);
    uint32_t z_base   = MEM_U32(ctx, dst_z_surf + 0u);
    int32_t  z_stride = MEM_S32(ctx, dst_z_surf + 4u);
    uint32_t spr_w    = (uint32_t)MEM_U16(ctx, spr_hdr + 0u);
    uint32_t spr_h    = (uint32_t)MEM_U16(ctx, spr_hdr + 2u);
    int32_t  clip_l   = MEM_S32(ctx, clip_rect + 0u);
    int32_t  clip_t   = MEM_S32(ctx, clip_rect + 4u);
    int32_t  clip_r   = MEM_S32(ctx, clip_rect + 8u);
    int32_t  clip_b   = MEM_S32(ctx, clip_rect + 12u);

    uint32_t row_c0 = (uint32_t)((int64_t)c_base + (int64_t)spr_w * 2 - 2);
    uint32_t row_z0 = (uint32_t)((int64_t)z_base + (int64_t)spr_w * 2 - 2);
    uint32_t clip_top_ptr = row_c0 + (((uint32_t)clip_t * (uint32_t)c_stride) << 1);
    uint32_t clip_bot_ptr = row_c0 + (((uint32_t)((int32_t)spr_h - clip_b) * (uint32_t)c_stride) << 1);

    size_t mem_len = SIMS_MEM_LEN(ctx);
    uint8_t* mem = ctx->mem_base;

    /* Phase 1: zero-mutation dry-scan over RLE stream to validate all bounds and aliasing. */
    sims_byte_range_t rle_range   = { 0, 0, 0 };
    sims_byte_range_t dst_c_range = { 0, 0, 0 };
    sims_byte_range_t dst_z_range = { 0, 0, 0 };
    int used_zspan = 0;
    int used_alpha_rev = 0;
    int used_alpha_small = 0;
    int seen_row = 0;

    uint32_t cur_row_c = row_c0;
    uint32_t cur_row_z = row_z0;
    uint32_t cur_c = 0u;
    uint32_t cur_z = 0u;
    uint32_t clip_l_ptr = 0u;
    uint32_t clip_r_ptr = 0u;
    uint32_t edi = spr_hdr + 0x10u;
    uint32_t cmds = 0u;

    for (;;) {
        if (cmds >= ISO_RLE_MAX_CMDS || !sims_mem_within(ctx, edi, 2u)) {
            SIMS_OV_FALLBACK(SIMS_OV_ISO_ZSPRITE_FLIP_CLIP);
            CALL_ORIG();
            return;
        }
        cmds++;
        sims_range_merge(&rle_range, edi, 2u);
        uint16_t raw = sims_ptr_read_u16(mem + edi);
        uint32_t op = (uint32_t)(raw & 0xe000u);
        int32_t esi = (int32_t)(raw & 0x1fffu);
        edi += 2u;

        if (op == 0xa000u) {
            break;
        } else if (op == 0x0000u) {
            cur_c = cur_row_c;
            cur_z = cur_row_z;
            cur_row_c += ((uint32_t)c_stride << 1);
            cur_row_z += ((uint32_t)z_stride << 1);
            if (cur_c < clip_top_ptr) {
                int64_t next_edi = (int64_t)edi + (int64_t)esi - 2;
                if (next_edi < 0 || next_edi > (int64_t)mem_len) {
                    SIMS_OV_FALLBACK(SIMS_OV_ISO_ZSPRITE_FLIP_CLIP);
                    CALL_ORIG();
                    return;
                }
                edi = (uint32_t)next_edi;
                continue;
            }
            if (cur_c >= clip_bot_ptr) {
                break;
            }
            clip_r_ptr = cur_c - ((uint32_t)clip_r << 1);
            clip_l_ptr = cur_c + ((uint32_t)((uint32_t)clip_l - spr_w) << 1);
            seen_row = 1;
        } else if (op == 0x8000u) {
            if (!seen_row) {
                SIMS_OV_FALLBACK(SIMS_OV_ISO_ZSPRITE_FLIP_CLIP);
                CALL_ORIG();
                return;
            }
            uint32_t skip_rows = (uint32_t)(esi - 1);
            cur_c += ((skip_rows * (uint32_t)c_stride) << 1);
            cur_row_c += (((skip_rows + 1u) * (uint32_t)c_stride) << 1);
            cur_z += ((skip_rows * (uint32_t)z_stride) << 1);
            cur_row_z += (((skip_rows + 1u) * (uint32_t)z_stride) << 1);
        } else if (op == 0x6000u) {
            if (!seen_row) {
                SIMS_OV_FALLBACK(SIMS_OV_ISO_ZSPRITE_FLIP_CLIP);
                CALL_ORIG();
                return;
            }
            uint32_t bytes = (uint32_t)esi * 2u;
            cur_c -= bytes;
            cur_z -= bytes;
        } else if (op == 0x2000u) {
            if (!seen_row) {
                SIMS_OV_FALLBACK(SIMS_OV_ISO_ZSPRITE_FLIP_CLIP);
                CALL_ORIG();
                return;
            }
            uint32_t total_b = (uint32_t)esi * 2u;
            uint32_t end_c = cur_c - total_b;
            if (cur_c <= clip_r_ptr && end_c > clip_l_ptr) {
                /* Fully visible */
                if (esi >= 16) {
                    if (esi > 160) {
                        SIMS_OV_FALLBACK(SIMS_OV_ISO_ZSPRITE_FLIP_CLIP);
                        CALL_ORIG();
                        return;
                    }
                    used_zspan = 1;
                }
                if (esi > 0) {
                    int64_t c_lo = (int64_t)cur_c - (int64_t)(esi - 1) * 2;
                    int64_t z_lo = (int64_t)cur_z - (int64_t)(esi - 1) * 2;
                    if (c_lo < 0 || z_lo < 0
                        || c_lo + (int64_t)total_b > (int64_t)mem_len
                        || z_lo + (int64_t)total_b > (int64_t)mem_len
                        || !sims_mem_within(ctx, edi, total_b)) {
                        SIMS_OV_FALLBACK(SIMS_OV_ISO_ZSPRITE_FLIP_CLIP);
                        CALL_ORIG();
                        return;
                    }
                    sims_range_merge(&rle_range, edi, total_b);
                    sims_range_merge(&dst_c_range, (uint32_t)c_lo, total_b);
                    sims_range_merge(&dst_z_range, (uint32_t)z_lo, total_b);
                }
                edi += total_b;
                cur_c -= total_b;
                cur_z -= total_b;
            } else if (end_c >= clip_r_ptr || cur_c <= clip_l_ptr) {
                /* Fully clipped */
                edi += total_b;
                cur_c = end_c;
                cur_z -= total_b;
            } else {
                int32_t vis = esi;
                int32_t tail_skip = 0;
                if (end_c < clip_l_ptr) {
                    tail_skip = (int32_t)(total_b - cur_c + clip_l_ptr) >> 1;
                    if (tail_skip < 0) {
                        SIMS_OV_FALLBACK(SIMS_OV_ISO_ZSPRITE_FLIP_CLIP);
                        CALL_ORIG();
                        return;
                    }
                    vis -= tail_skip;
                }
                if (cur_c > clip_r_ptr) {
                    int32_t head_skip = (int32_t)(cur_c - clip_r_ptr) >> 1;
                    if (head_skip < 0) {
                        SIMS_OV_FALLBACK(SIMS_OV_ISO_ZSPRITE_FLIP_CLIP);
                        CALL_ORIG();
                        return;
                    }
                    vis -= head_skip;
                    uint32_t hb = (uint32_t)head_skip * 2u;
                    cur_c -= hb;
                    cur_z -= hb;
                    edi += hb;
                }
                if (vis < 0) {
                    SIMS_OV_FALLBACK(SIMS_OV_ISO_ZSPRITE_FLIP_CLIP);
                    CALL_ORIG();
                    return;
                }
                if (vis >= 16) {
                    if (vis > 160) {
                        SIMS_OV_FALLBACK(SIMS_OV_ISO_ZSPRITE_FLIP_CLIP);
                        CALL_ORIG();
                        return;
                    }
                    used_zspan = 1;
                }
                if (vis > 0) {
                    uint32_t vb = (uint32_t)vis * 2u;
                    int64_t c_lo = (int64_t)cur_c - (int64_t)(vis - 1) * 2;
                    int64_t z_lo = (int64_t)cur_z - (int64_t)(vis - 1) * 2;
                    if (c_lo < 0 || z_lo < 0
                        || c_lo + (int64_t)vb > (int64_t)mem_len
                        || z_lo + (int64_t)vb > (int64_t)mem_len
                        || !sims_mem_within(ctx, edi, vb)) {
                        SIMS_OV_FALLBACK(SIMS_OV_ISO_ZSPRITE_FLIP_CLIP);
                        CALL_ORIG();
                        return;
                    }
                    sims_range_merge(&rle_range, edi, vb);
                    sims_range_merge(&dst_c_range, (uint32_t)c_lo, vb);
                    sims_range_merge(&dst_z_range, (uint32_t)z_lo, vb);
                }
                uint32_t adv = (uint32_t)(vis + tail_skip) * 2u;
                edi += adv;
                cur_c -= adv;
                cur_z -= adv;
            }
        } else if (op == 0x4000u) {
            if (!seen_row) {
                SIMS_OV_FALLBACK(SIMS_OV_ISO_ZSPRITE_FLIP_CLIP);
                CALL_ORIG();
                return;
            }
            uint32_t total_px_b = (uint32_t)esi * 2u;
            uint32_t end_c = cur_c - total_px_b;
            if (cur_c <= clip_r_ptr && end_c > clip_l_ptr) {
                if (esi >= 16) {
                    if (esi > 4096) {
                        SIMS_OV_FALLBACK(SIMS_OV_ISO_ZSPRITE_FLIP_CLIP);
                        CALL_ORIG();
                        return;
                    }
                    used_alpha_rev = 1;
                } else if (esi > 0) {
                    used_alpha_small = 1;
                }
                if (esi > 0) {
                    uint32_t sb = (uint32_t)esi * 3u;
                    int64_t c_lo = (int64_t)cur_c - (int64_t)(esi - 1) * 2;
                    int64_t z_lo = (int64_t)cur_z - (int64_t)(esi - 1) * 2;
                    if (c_lo < 0 || z_lo < 0
                        || c_lo + (int64_t)total_px_b > (int64_t)mem_len
                        || z_lo + (int64_t)total_px_b > (int64_t)mem_len
                        || !sims_mem_within(ctx, edi, sb)) {
                        SIMS_OV_FALLBACK(SIMS_OV_ISO_ZSPRITE_FLIP_CLIP);
                        CALL_ORIG();
                        return;
                    }
                    sims_range_merge(&rle_range, edi, sb);
                    sims_range_merge(&dst_c_range, (uint32_t)c_lo, total_px_b);
                    sims_range_merge(&dst_z_range, (uint32_t)z_lo, total_px_b);
                }
                edi += (uint32_t)esi * 3u;
                edi += (edi & 1u);
                cur_c -= total_px_b;
                cur_z -= total_px_b;
            } else if (end_c >= clip_r_ptr || cur_c <= clip_l_ptr) {
                edi += (uint32_t)esi * 3u + ((uint32_t)esi & 1u);
                cur_c = end_c;
                cur_z -= total_px_b;
            } else {
                int32_t vis = esi;
                int32_t tail_skip = 0;
                if (end_c < clip_l_ptr) {
                    tail_skip = (int32_t)(total_px_b - cur_c + clip_l_ptr) >> 1;
                    if (tail_skip < 0) {
                        SIMS_OV_FALLBACK(SIMS_OV_ISO_ZSPRITE_FLIP_CLIP);
                        CALL_ORIG();
                        return;
                    }
                    vis -= tail_skip;
                }
                if (cur_c > clip_r_ptr) {
                    int32_t head_skip = (int32_t)(cur_c - clip_r_ptr) >> 1;
                    if (head_skip < 0) {
                        SIMS_OV_FALLBACK(SIMS_OV_ISO_ZSPRITE_FLIP_CLIP);
                        CALL_ORIG();
                        return;
                    }
                    vis -= head_skip;
                    uint32_t hb = (uint32_t)head_skip * 2u;
                    cur_c -= hb;
                    cur_z -= hb;
                    edi += (uint32_t)head_skip * 3u;
                }
                if (vis < 0) {
                    SIMS_OV_FALLBACK(SIMS_OV_ISO_ZSPRITE_FLIP_CLIP);
                    CALL_ORIG();
                    return;
                }
                if (vis >= 16) {
                    if (vis > 4096) {
                        SIMS_OV_FALLBACK(SIMS_OV_ISO_ZSPRITE_FLIP_CLIP);
                        CALL_ORIG();
                        return;
                    }
                    used_alpha_rev = 1;
                } else if (vis > 0) {
                    used_alpha_small = 1;
                }
                if (vis > 0) {
                    uint32_t vb = (uint32_t)vis * 2u;
                    uint32_t sb = (uint32_t)vis * 3u;
                    int64_t c_lo = (int64_t)cur_c - (int64_t)(vis - 1) * 2;
                    int64_t z_lo = (int64_t)cur_z - (int64_t)(vis - 1) * 2;
                    if (c_lo < 0 || z_lo < 0
                        || c_lo + (int64_t)vb > (int64_t)mem_len
                        || z_lo + (int64_t)vb > (int64_t)mem_len
                        || !sims_mem_within(ctx, edi, sb)) {
                        SIMS_OV_FALLBACK(SIMS_OV_ISO_ZSPRITE_FLIP_CLIP);
                        CALL_ORIG();
                        return;
                    }
                    sims_range_merge(&rle_range, edi, sb);
                    sims_range_merge(&dst_c_range, (uint32_t)c_lo, vb);
                    sims_range_merge(&dst_z_range, (uint32_t)z_lo, vb);
                }
                edi += (uint32_t)(vis + tail_skip) * 3u;
                edi += (edi & 1u);
                uint32_t adv = (uint32_t)(vis + tail_skip) * 2u;
                cur_c -= adv;
                cur_z -= adv;
            }
        }
    }

    int uses_alpha = used_alpha_rev || used_alpha_small;
    if (uses_alpha && (!sims_mem_within(ctx, SIMS_ALPHA_LUT_BASE, SIMS_ALPHA_LUT_SIZE)
                       || !sims_mem_within(ctx, ISO_ZALPHA_SCRATCH_BASE, ISO_ZALPHA_SCRATCH_SIZE))) {
        SIMS_OV_FALLBACK(SIMS_OV_ISO_ZSPRITE_FLIP_CLIP);
        CALL_ORIG();
        return;
    }
    if (used_zspan && !sims_mem_within(ctx, ISO_ZSPAN_SCRATCH_BASE, ISO_ZSPAN_SCRATCH_SIZE)) {
        SIMS_OV_FALLBACK(SIMS_OV_ISO_ZSPRITE_FLIP_CLIP);
        CALL_ORIG();
        return;
    }

    /* Aliasing verification: dst_c, dst_z, and any active scratch must be pairwise disjoint
     * and disjoint from all read-only inputs.
     */
    if (!sims_ranges_disjoint(&dst_c_range, &dst_z_range)
        || !sims_ranges_disjoint(&dst_c_range, &rle_range)
        || !sims_ranges_disjoint(&dst_z_range, &rle_range)
        || !sims_range_disjoint_fixed(&dst_c_range, pal_va, 512u)
        || !sims_range_disjoint_fixed(&dst_z_range, pal_va, 512u)
        || !sims_range_disjoint_fixed(&dst_c_range, z_lut_va, 512u)
        || !sims_range_disjoint_fixed(&dst_z_range, z_lut_va, 512u)
        || !sims_range_disjoint_fixed(&dst_c_range, clip_rect, 16u)
        || !sims_range_disjoint_fixed(&dst_z_range, clip_rect, 16u)
        || !sims_range_disjoint_fixed(&dst_c_range, spr_hdr, 0x10u)
        || !sims_range_disjoint_fixed(&dst_z_range, spr_hdr, 0x10u)
        || !sims_range_disjoint_fixed(&dst_c_range, dst_c_surf, 8u)
        || !sims_range_disjoint_fixed(&dst_z_range, dst_c_surf, 8u)
        || !sims_range_disjoint_fixed(&dst_c_range, dst_z_surf, 8u)
        || !sims_range_disjoint_fixed(&dst_z_range, dst_z_surf, 8u)) {
        SIMS_OV_FALLBACK(SIMS_OV_ISO_ZSPRITE_FLIP_CLIP);
        CALL_ORIG();
        return;
    }
    if (uses_alpha) {
        if (!sims_range_disjoint_fixed(&dst_c_range, SIMS_ALPHA_LUT_BASE, SIMS_ALPHA_LUT_SIZE)
            || !sims_range_disjoint_fixed(&dst_z_range, SIMS_ALPHA_LUT_BASE, SIMS_ALPHA_LUT_SIZE)
            || !sims_range_disjoint_fixed(&dst_c_range, ISO_ZALPHA_SCRATCH_BASE, ISO_ZALPHA_SCRATCH_SIZE)
            || !sims_range_disjoint_fixed(&dst_z_range, ISO_ZALPHA_SCRATCH_BASE, ISO_ZALPHA_SCRATCH_SIZE)
            || !sims_range_disjoint_fixed(&rle_range, ISO_ZALPHA_SCRATCH_BASE, ISO_ZALPHA_SCRATCH_SIZE)
            || !sims_disjoint_fixed(ISO_ZALPHA_SCRATCH_BASE, ISO_ZALPHA_SCRATCH_SIZE, pal_va, 512u)
            || !sims_disjoint_fixed(ISO_ZALPHA_SCRATCH_BASE, ISO_ZALPHA_SCRATCH_SIZE, z_lut_va, 512u)
            || !sims_disjoint_fixed(ISO_ZALPHA_SCRATCH_BASE, ISO_ZALPHA_SCRATCH_SIZE, clip_rect, 16u)
            || !sims_disjoint_fixed(ISO_ZALPHA_SCRATCH_BASE, ISO_ZALPHA_SCRATCH_SIZE, spr_hdr, 0x10u)
            || !sims_disjoint_fixed(ISO_ZALPHA_SCRATCH_BASE, ISO_ZALPHA_SCRATCH_SIZE, dst_c_surf, 8u)
            || !sims_disjoint_fixed(ISO_ZALPHA_SCRATCH_BASE, ISO_ZALPHA_SCRATCH_SIZE, dst_z_surf, 8u)
            || !sims_disjoint_fixed(ISO_ZALPHA_SCRATCH_BASE, ISO_ZALPHA_SCRATCH_SIZE, SIMS_ALPHA_LUT_BASE, SIMS_ALPHA_LUT_SIZE)) {
            SIMS_OV_FALLBACK(SIMS_OV_ISO_ZSPRITE_FLIP_CLIP);
            CALL_ORIG();
            return;
        }
    }
    if (used_zspan) {
        if (!sims_range_disjoint_fixed(&dst_c_range, ISO_ZSPAN_SCRATCH_BASE, ISO_ZSPAN_SCRATCH_SIZE)
            || !sims_range_disjoint_fixed(&dst_z_range, ISO_ZSPAN_SCRATCH_BASE, ISO_ZSPAN_SCRATCH_SIZE)
            || !sims_range_disjoint_fixed(&rle_range, ISO_ZSPAN_SCRATCH_BASE, ISO_ZSPAN_SCRATCH_SIZE)
            || !sims_disjoint_fixed(ISO_ZSPAN_SCRATCH_BASE, ISO_ZSPAN_SCRATCH_SIZE, pal_va, 512u)
            || !sims_disjoint_fixed(ISO_ZSPAN_SCRATCH_BASE, ISO_ZSPAN_SCRATCH_SIZE, z_lut_va, 512u)
            || !sims_disjoint_fixed(ISO_ZSPAN_SCRATCH_BASE, ISO_ZSPAN_SCRATCH_SIZE, clip_rect, 16u)
            || !sims_disjoint_fixed(ISO_ZSPAN_SCRATCH_BASE, ISO_ZSPAN_SCRATCH_SIZE, spr_hdr, 0x10u)
            || !sims_disjoint_fixed(ISO_ZSPAN_SCRATCH_BASE, ISO_ZSPAN_SCRATCH_SIZE, dst_c_surf, 8u)
            || !sims_disjoint_fixed(ISO_ZSPAN_SCRATCH_BASE, ISO_ZSPAN_SCRATCH_SIZE, dst_z_surf, 8u)) {
            SIMS_OV_FALLBACK(SIMS_OV_ISO_ZSPRITE_FLIP_CLIP);
            CALL_ORIG();
            return;
        }
    }

    /* Phase 2: execute validated sprite RLE atomically. */
    const uint8_t* pal = mem + pal_va;
    const uint8_t* z_lut = mem + z_lut_va;
    const uint8_t* alpha_lut = mem + SIMS_ALPHA_LUT_BASE;
    uint8_t* g_old_c = mem + ISO_ZALPHA_SCRATCH_BASE + ISO_ZALPHA_OLDC_OFF;
    uint8_t* g_src_c = mem + ISO_ZALPHA_SCRATCH_BASE + ISO_ZALPHA_SRCC_OFF;

    cur_row_c = row_c0;
    cur_row_z = row_z0;
    cur_c = 0u;
    cur_z = 0u;
    clip_l_ptr = 0u;
    clip_r_ptr = 0u;
    edi = spr_hdr + 0x10u;

    for (;;) {
        uint16_t raw = sims_ptr_read_u16(mem + edi);
        uint32_t op = (uint32_t)(raw & 0xe000u);
        int32_t esi = (int32_t)(raw & 0x1fffu);
        edi += 2u;

        if (op == 0xa000u) {
            break;
        } else if (op == 0x0000u) {
            cur_c = cur_row_c;
            cur_z = cur_row_z;
            cur_row_c += ((uint32_t)c_stride << 1);
            cur_row_z += ((uint32_t)z_stride << 1);
            if (cur_c < clip_top_ptr) {
                edi = (uint32_t)((int64_t)edi + (int64_t)esi - 2);
                continue;
            }
            if (cur_c >= clip_bot_ptr) {
                break;
            }
            clip_r_ptr = cur_c - ((uint32_t)clip_r << 1);
            clip_l_ptr = cur_c + ((uint32_t)((uint32_t)clip_l - spr_w) << 1);
        } else if (op == 0x8000u) {
            uint32_t skip_rows = (uint32_t)(esi - 1);
            cur_c += ((skip_rows * (uint32_t)c_stride) << 1);
            cur_row_c += (((skip_rows + 1u) * (uint32_t)c_stride) << 1);
            cur_z += ((skip_rows * (uint32_t)z_stride) << 1);
            cur_row_z += (((skip_rows + 1u) * (uint32_t)z_stride) << 1);
        } else if (op == 0x6000u) {
            uint32_t bytes = (uint32_t)esi * 2u;
            cur_c -= bytes;
            cur_z -= bytes;
        } else if (op == 0x2000u) {
            uint32_t total_b = (uint32_t)esi * 2u;
            uint32_t end_c = cur_c - total_b;
            int32_t vis = esi;
            int32_t tail_skip = 0;

            if (cur_c > clip_r_ptr || end_c <= clip_l_ptr) {
                if (end_c >= clip_r_ptr || cur_c <= clip_l_ptr) {
                    edi += total_b;
                    cur_c = end_c;
                    cur_z -= total_b;
                    continue;
                }
                if (end_c < clip_l_ptr) {
                    tail_skip = (int32_t)(total_b - cur_c + clip_l_ptr) >> 1;
                    vis -= tail_skip;
                }
                if (cur_c > clip_r_ptr) {
                    int32_t head_skip = (int32_t)(cur_c - clip_r_ptr) >> 1;
                    vis -= head_skip;
                    uint32_t hb = (uint32_t)head_skip * 2u;
                    cur_c -= hb;
                    cur_z -= hb;
                    edi += hb;
                }
            }

            if (vis >= 16) {
                uint32_t adj = (uint32_t)(vis - 1) * 2u;
                sims_iso_zspan_exec(
                    mem,
                    vis,
                    edi,
                    cur_c - adj,
                    cur_z - adj,
                    pal_va,
                    z_off,
                    z_lut_va,
                    2
                );
            } else if (vis > 0) {
                const uint8_t* sp = mem + edi;
                uint8_t* dc = mem + cur_c;
                uint8_t* dz = mem + cur_z;
                for (int32_t k = 0; k < vis; ++k) {
                    uint8_t zi = sp[0];
                    uint8_t ci = sp[1];
                    sp += 2;
                    int16_t zv = (int16_t)sims_ptr_read_u16(z_lut + (size_t)zi * 2u);
                    int32_t z32 = (int32_t)((uint32_t)(int32_t)zv + (uint32_t)z_off);
                    int32_t oz = (int32_t)sims_ptr_read_u16(dz);
                    if (z32 <= oz) {
                        sims_ptr_write_u16(dz, (uint16_t)z32);
                        sims_ptr_write_u16(dc, sims_ptr_read_u16(pal + (size_t)ci * 2u));
                    }
                    dc -= 2;
                    dz -= 2;
                }
            }

            uint32_t adv = (uint32_t)(vis + tail_skip) * 2u;
            edi += adv;
            cur_c -= adv;
            cur_z -= adv;
        } else if (op == 0x4000u) {
            uint32_t total_px_b = (uint32_t)esi * 2u;
            uint32_t end_c = cur_c - total_px_b;
            int32_t vis = esi;
            int32_t tail_skip = 0;

            if (cur_c > clip_r_ptr || end_c <= clip_l_ptr) {
                if (end_c >= clip_r_ptr || cur_c <= clip_l_ptr) {
                    edi += (uint32_t)esi * 3u + ((uint32_t)esi & 1u);
                    cur_c = end_c;
                    cur_z -= total_px_b;
                    continue;
                }
                if (end_c < clip_l_ptr) {
                    tail_skip = (int32_t)(total_px_b - cur_c + clip_l_ptr) >> 1;
                    vis -= tail_skip;
                }
                if (cur_c > clip_r_ptr) {
                    int32_t head_skip = (int32_t)(cur_c - clip_r_ptr) >> 1;
                    vis -= head_skip;
                    uint32_t hb = (uint32_t)head_skip * 2u;
                    cur_c -= hb;
                    cur_z -= hb;
                    edi += (uint32_t)head_skip * 3u;
                }
            }

            if (vis >= 16) {
                sims_iso_zspan_alpha_rev_exec(
                    mem,
                    vis,
                    edi,
                    cur_c,
                    cur_z,
                    pal_va,
                    z_off,
                    z_lut_va
                );
                edi += (uint32_t)vis * 3u;
            } else if (vis > 0) {
                uint32_t old_c[16];
                uint32_t src_c[16];
                const uint8_t* sp = mem + edi;
                uint8_t* dc = mem + cur_c;
                uint8_t* dz = mem + cur_z;
                for (int32_t k = 0; k < vis; ++k) {
                    uint32_t oc = (uint32_t)sims_ptr_read_u16(dc - (ptrdiff_t)k * 2);
                    old_c[k] = oc;
                    sims_ptr_write_u32_fl(g_old_c + (size_t)k * 4u, oc);
                    uint8_t ci = sp[(size_t)k * 3u + 1u];
                    uint32_t sc = (uint32_t)sims_ptr_read_u16(pal + (size_t)ci * 2u);
                    src_c[k] = sc;
                    sims_ptr_write_u32_fl(g_src_c + (size_t)k * 4u, sc);
                }
                for (int32_t k = 0; k < vis; ++k) {
                    uint8_t zi = sp[0];
                    uint8_t a  = sp[2];
                    int16_t zv = (int16_t)sims_ptr_read_u16(z_lut + (size_t)zi * 2u);
                    int32_t z32 = (int32_t)((uint32_t)(int32_t)zv + (uint32_t)z_off);
                    int32_t oz = (int32_t)sims_ptr_read_u16(dz);
                    if (z32 <= oz) {
                        if (a > 7u && a < 0xf8u) {
                            sims_ptr_write_u16(dz, (uint16_t)z32);
                            uint16_t out_c = sims_alpha_blend_rgb565_a5(
                                alpha_lut,
                                src_c[k],
                                old_c[k],
                                (uint32_t)a & 0x1fu
                            );
                            sims_ptr_write_u16(dc, out_c);
                        } else if (a > 0xf7u) {
                            sims_ptr_write_u16(dz, (uint16_t)z32);
                            sims_ptr_write_u16(dc, (uint16_t)src_c[k]);
                        }
                    }
                    sp += 3;
                    dc -= 2;
                    dz -= 2;
                }
                edi += (uint32_t)vis * 3u;
            }

            if (tail_skip > 0) {
                edi += (uint32_t)tail_skip * 3u;
            }
            edi += (edi & 1u);
            uint32_t adv = (uint32_t)(vis + tail_skip) * 2u;
            cur_c -= adv;
            cur_z -= adv;
        }
    }

    SIMS_OV_HIT(SIMS_OV_ISO_ZSPRITE_FLIP_CLIP);
    sims_ret_cdecl_void(ctx);
}
