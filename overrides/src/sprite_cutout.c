/*
 * Milestone 2A C + ARM64 NEON Override — `0x004b7808` (SPR2 Cutout Shaded Unclipped)
 *
 * Eliminates 100% of remaining `Spr2DecodeRow (op=32)` calls from `ret=0x004b78ba` (82.3%)
 * and `ret=0x004b78d3` (17.7%), plus all `rle_alpha` (`0x668970` / `0x668958`) virtual calls.
 * Uses two-phase zero-mutation dry-scan + ARM64 NEON 16-pixel `0xff` mask skip.
 */

#include "sims_shade_lut.h"
#include <math.h>

#define SIMS_SPR2_VT         0x00668958u
#define SIMS_RAW_VT          0x00668970u
#define SIMS_Z_MASK_SCRATCH  0x006c74ccu
#define SIMS_COLOR_SCRATCH   0x006f03d4u
#define SIMS_ALPHA_SCRATCH   0x006f034cu
#define SIMS_CONST_255_F64   0x006683b0u
#define SIMS_CONST_HALF_F64  0x00667270u
#define SIMS_CONST_ONE_F32   0x00666748u
#define CUTOUT_DRY_MAX_CMDS  65536u

typedef struct rle_state {
    uint32_t vt;
    /* SPR2 (0x668958) */
    uint32_t src;
    int32_t  rem;
    uint8_t  eof;
    /* Raw (0x668970) */
    uint32_t raw_ptr;
    int32_t  raw_pitch;
} rle_state_t;

static inline int rle_load(const sims_guest_ctx_t* ctx, uint32_t obj_va, rle_state_t* st) {
    if (obj_va == 0u || !sims_mem_within(ctx, obj_va, 4u)) {
        return 0;
    }
    uint32_t vt = MEM_U32(ctx, obj_va);
    st->vt = vt;
    if (vt == SIMS_SPR2_VT) {
        if (!sims_mem_within(ctx, obj_va, 0x18u)) {
            return 0;
        }
        st->src = MEM_U32(ctx, obj_va + 0x08u);
        st->rem = MEM_S32(ctx, obj_va + 0x0cu);
        st->eof = MEM_U8(ctx, obj_va + 0x14u);
        st->raw_ptr = 0u;
        st->raw_pitch = 0;
        return st->eof <= 1u && st->rem >= 0;
    }
    if (vt == SIMS_RAW_VT) {
        if (!sims_mem_within(ctx, obj_va, 0x10u)) {
            return 0;
        }
        st->raw_ptr = MEM_U32(ctx, obj_va + 0x08u);
        st->raw_pitch = MEM_S32(ctx, obj_va + 0x0cu);
        st->src = 0u;
        st->rem = 0;
        st->eof = 0u;
        return 1;
    }
    return 0;
}

static inline void rle_store(sims_guest_ctx_t* ctx, uint32_t obj_va, const rle_state_t* st) {
    if (st->vt == SIMS_SPR2_VT) {
        MEM_SET_U32(ctx, obj_va + 0x08u, st->src);
        MEM_SET_U32(ctx, obj_va + 0x0cu, (uint32_t)st->rem);
        MEM_U8(ctx, obj_va + 0x14u) = st->eof;
    } else {
        MEM_SET_U32(ctx, obj_va + 0x08u, st->raw_ptr);
    }
}

static inline int rle_skip_dry(
    const sims_guest_ctx_t* ctx,
    rle_state_t* st,
    int32_t rows,
    sims_byte_range_t* src_range,
    uint32_t* cmds
) {
    if (rows < 0) {
        return 0;
    }
    if (st->vt == SIMS_RAW_VT) {
        int64_t next = (int64_t)st->raw_ptr + (int64_t)st->raw_pitch * (int64_t)rows;
        if (next < 0 || next > (int64_t)UINT32_MAX) {
            return 0;
        }
        st->raw_ptr = (uint32_t)next;
        return 1;
    }
    if (rows == 0 || st->eof == 1u) {
        return 1;
    }
    if (st->rem >= rows) {
        st->rem -= rows;
        if (st->rem == 0) {
            if (st->src > UINT32_MAX - 2u) {
                return 0;
            }
            st->src += 2u;
        }
        return 1;
    }
    if (st->rem != 0) {
        rows -= st->rem;
        st->rem = 0;
        if (st->src > UINT32_MAX - 2u) {
            return 0;
        }
        st->src += 2u;
    }
    int32_t edi = rows;
    while (edi > 0) {
        if (*cmds >= CUTOUT_DRY_MAX_CMDS || !sims_mem_within(ctx, st->src, 2u)) {
            return 0;
        }
        (*cmds)++;
        sims_range_merge(src_range, st->src, 2u);
        uint8_t cmd = MEM_U8(ctx, st->src);
        uint32_t count = (uint32_t)MEM_U8(ctx, st->src + 1u);
        if (st->src > UINT32_MAX - 2u) {
            return 0;
        }
        st->src += 2u;
        if (cmd == 4u) {
            uint32_t step = count;
            if (step == 2u) {
                if (!sims_mem_within(ctx, st->src, 2u)) {
                    return 0;
                }
                sims_range_merge(src_range, st->src, 2u);
                if (MEM_U8(ctx, st->src) == 5u && MEM_U8(ctx, st->src + 1u) == 0xffu) {
                    if (!sims_mem_within(ctx, st->src, 4u)) {
                        return 0;
                    }
                    sims_range_merge(src_range, st->src, 4u);
                    step = ((uint32_t)MEM_U8(ctx, st->src + 2u) << 8)
                         | (uint32_t)MEM_U8(ctx, st->src + 3u);
                }
            }
            uint64_t next = (uint64_t)st->src + (uint64_t)step;
            if (next < 2u || next - 2u > (uint64_t)UINT32_MAX) {
                return 0;
            }
            st->src = (uint32_t)(next - 2u);
            edi--;
        } else if (cmd == 5u) {
            st->eof = 1u;
            return 1;
        } else if (cmd == 9u) {
            if (count == 0u) {
                edi -= 2;
            } else if (count <= (uint32_t)edi) {
                edi -= (int32_t)count;
            } else {
                st->src -= 2u;
                st->rem = (int32_t)count - edi;
                return 1;
            }
        } else {
            edi--;
        }
    }
    return 1;
}

static inline void rle_skip_exec(const sims_guest_ctx_t* ctx, rle_state_t* st, int32_t rows) {
    if (st->vt == SIMS_RAW_VT) {
        st->raw_ptr = (uint32_t)((int64_t)st->raw_ptr + (int64_t)st->raw_pitch * (int64_t)rows);
        return;
    }
    if (rows == 0 || st->eof == 1u) {
        return;
    }
    if (st->rem >= rows) {
        st->rem -= rows;
        if (st->rem == 0) {
            st->src += 2u;
        }
        return;
    }
    if (st->rem != 0) {
        rows -= st->rem;
        st->rem = 0;
        st->src += 2u;
    }
    const uint8_t* mem = ctx->mem_base;
    int32_t edi = rows;
    while (edi > 0) {
        uint8_t cmd = mem[st->src];
        uint32_t count = (uint32_t)mem[st->src + 1u];
        st->src += 2u;
        if (cmd == 4u) {
            uint32_t step = count;
            if (step == 2u && mem[st->src] == 5u && mem[st->src + 1u] == 0xffu) {
                step = ((uint32_t)mem[st->src + 2u] << 8) | (uint32_t)mem[st->src + 3u];
            }
            st->src = st->src + step - 2u;
            edi--;
        } else if (cmd == 5u) {
            st->eof = 1u;
            return;
        } else if (cmd == 9u) {
            if (count == 0u) {
                edi -= 2;
            } else if (count <= (uint32_t)edi) {
                edi -= (int32_t)count;
            } else {
                st->src -= 2u;
                st->rem = (int32_t)count - edi;
                return;
            }
        } else {
            edi--;
        }
    }
}

static inline int rle_decode_row_dry(
    const sims_guest_ctx_t* ctx,
    rle_state_t* st,
    uint32_t dst_init,
    uint32_t* out_ptr,
    sims_byte_range_t* src_range,
    sims_byte_range_t* write_range,
    uint32_t* cmds
) {
    if (st->vt == SIMS_RAW_VT) {
        *out_ptr = st->raw_ptr;
        int64_t next = (int64_t)st->raw_ptr + (int64_t)st->raw_pitch;
        if (next < 0 || next > (int64_t)UINT32_MAX) {
            return -1;
        }
        st->raw_ptr = (uint32_t)next;
        return 1;
    }
    *out_ptr = dst_init;
    if (st->eof != 0u) {
        return 0;
    }
    uint32_t src = st->src;
    uint32_t dst = dst_init;
    int seen_row = 0;
    int has_pixels = 0;

    for (;;) {
        if (*cmds >= CUTOUT_DRY_MAX_CMDS || !sims_mem_within(ctx, src, 2u)) {
            return -1;
        }
        (*cmds)++;
        sims_range_merge(src_range, src, 2u);
        uint8_t cmd = MEM_U8(ctx, src);
        uint32_t count = (uint32_t)MEM_U8(ctx, src + 1u);
        if (src > UINT32_MAX - 2u) {
            return -1;
        }
        src += 2u;
        if (cmd == 1u) {
            if (dst > UINT32_MAX - count) {
                return -1;
            }
            dst += count;
        } else if (cmd == 2u) {
            if (!sims_mem_within(ctx, src, 2u)) {
                return -1;
            }
            sims_range_merge(src_range, src, 2u);
            if (src > UINT32_MAX - 2u) {
                return -1;
            }
            src += 2u;
            if (count > 0u) {
                if (!sims_mem_within(ctx, dst, count) || dst > UINT32_MAX - count) {
                    return -1;
                }
                sims_range_merge(write_range, dst, count);
                dst += count;
            }
            has_pixels = 1;
        } else if (cmd == 3u) {
            if (count > 0u) {
                if (!sims_mem_within(ctx, src, count)
                    || !sims_mem_within(ctx, dst, count)
                    || dst > UINT32_MAX - count) {
                    return -1;
                }
                sims_range_merge(src_range, src, count);
                sims_range_merge(write_range, dst, count);
                dst += count;
            }
            uint64_t nsrc = (uint64_t)src + (uint64_t)count + 1u;
            if ((nsrc & ~(uint64_t)1u) > (uint64_t)UINT32_MAX) {
                return -1;
            }
            src = (uint32_t)(nsrc & ~(uint64_t)1u);
            has_pixels = 1;
        } else if (cmd == 4u) {
            if (seen_row) {
                src -= 2u;
                break;
            }
            if (count == 2u) {
                if (!sims_mem_within(ctx, src, 2u)) {
                    return -1;
                }
                sims_range_merge(src_range, src, 2u);
                if (MEM_U8(ctx, src) == 5u && MEM_U8(ctx, src + 1u) == 0xffu) {
                    if (!sims_mem_within(ctx, src, 4u) || src > UINT32_MAX - 4u) {
                        return -1;
                    }
                    sims_range_merge(src_range, src, 4u);
                    src += 4u;
                }
            }
            seen_row = 1;
        } else if (cmd == 5u) {
            st->eof = 1u;
            break;
        } else if (cmd == 9u) {
            int32_t rem = st->rem;
            if (rem == 0) {
                if (seen_row) {
                    src -= 2u;
                    st->rem = (int32_t)count;
                    break;
                }
                rem = (int32_t)count;
            }
            rem--;
            if (rem < 0) {
                rem = 0;
            }
            st->rem = rem;
            if (rem != 0) {
                src -= 2u;
            }
            break;
        } else {
            break;
        }
    }
    st->src = src;
    return has_pixels;
}

static inline uint8_t rle_decode_row_exec(
    sims_guest_ctx_t* ctx,
    rle_state_t* st,
    uint32_t dst_init,
    uint32_t* out_ptr
) {
    if (st->vt == SIMS_RAW_VT) {
        *out_ptr = st->raw_ptr;
        st->raw_ptr = (uint32_t)((int64_t)st->raw_ptr + (int64_t)st->raw_pitch);
        return 1u;
    }
    *out_ptr = dst_init;
    if (st->eof != 0u) {
        return 0u;
    }
    uint8_t* mem = ctx->mem_base;
    uint32_t src = st->src;
    uint32_t dst = dst_init;
    int seen_row = 0;
    uint8_t has_pixels = 0u;

    for (;;) {
        uint8_t cmd = mem[src];
        uint32_t count = (uint32_t)mem[src + 1u];
        src += 2u;
        if (cmd == 1u) {
            dst += count;
        } else if (cmd == 2u) {
            uint8_t fill = mem[src];
            src += 2u;
            if (count > 0u) {
                memset(mem + dst, fill, count);
                dst += count;
            }
            has_pixels = 1u;
        } else if (cmd == 3u) {
            if (count > 0u) {
                memcpy(mem + dst, mem + src, count);
                dst += count;
            }
            src = (src + count + 1u) & ~1u;
            has_pixels = 1u;
        } else if (cmd == 4u) {
            if (seen_row) {
                src -= 2u;
                break;
            }
            if (count == 2u && mem[src] == 5u && mem[src + 1u] == 0xffu) {
                src += 4u;
            }
            seen_row = 1;
        } else if (cmd == 5u) {
            st->eof = 1u;
            break;
        } else if (cmd == 9u) {
            int32_t rem = st->rem;
            if (rem == 0) {
                if (seen_row) {
                    src -= 2u;
                    st->rem = (int32_t)count;
                    break;
                }
                rem = (int32_t)count;
            }
            rem--;
            if (rem < 0) {
                rem = 0;
            }
            st->rem = rem;
            if (rem != 0) {
                src -= 2u;
            }
            break;
        } else {
            break;
        }
    }
    st->src = src;
    return has_pixels;
}

static inline int plane_bounds_signed(
    uint64_t base_va,
    int32_t stride_bytes,
    uint32_t span_bytes,
    uint32_t first_row,
    uint32_t last_row,
    size_t mem_len,
    sims_byte_range_t* out_range
) {
    if (span_bytes == 0u) {
        return 1;
    }
    if (base_va > (uint64_t)UINT32_MAX) {
        return 0;
    }
    int64_t r0 = (int64_t)base_va + (int64_t)first_row * (int64_t)stride_bytes;
    int64_t r1 = (int64_t)base_va + (int64_t)last_row * (int64_t)stride_bytes;
    int64_t lo = (r0 < r1) ? r0 : r1;
    int64_t hi = ((r0 > r1) ? r0 : r1) + (int64_t)span_bytes;
    if (lo < 0 || hi > (int64_t)mem_len) {
        return 0;
    }
    sims_range_merge_u64(out_range, (uint64_t)lo, (uint64_t)hi);
    return 1;
}

/* cdecl: 0x004b7808 (15 args) */
SIMS_OVERRIDE_FN(sims_override_spr2_shaded_unclipped) {
    uint32_t esp = REG_ESP(ctx);
    sims_shade_lut_t lut;

    if (SIMS_OV_FORCE_ORIG(SIMS_OV_SPR2_SHADED_UNCLIP)
        || REG_RESUME_NEXT(ctx) != 0u
        || !sims_mem_within(ctx, esp, 64u)
        || !sims_shade_lut_init(ctx, &lut)
        || !sims_mem_within(ctx, SIMS_CONST_255_F64, 8u)
        || !sims_mem_within(ctx, SIMS_CONST_HALF_F64, 8u)
        || !sims_mem_within(ctx, SIMS_CONST_ONE_F32, 4u)) {
        SIMS_OV_FALLBACK(SIMS_OV_SPR2_SHADED_UNCLIP);
        CALL_ORIG();
        return;
    }

    int32_t  y_init      = MEM_S32(ctx, esp + 0x08u);
    int32_t  width       = MEM_S32(ctx, esp + 0x0cu);
    int32_t  height      = MEM_S32(ctx, esp + 0x10u);
    uint32_t rle_color   = MEM_U32(ctx, esp + 0x14u);
    uint32_t pal_va      = MEM_U32(ctx, esp + 0x18u);
    uint32_t rle_z       = MEM_U32(ctx, esp + 0x1cu);
    uint32_t rle_alpha   = MEM_U32(ctx, esp + 0x20u);
    uint32_t dst_c_in    = MEM_U32(ctx, esp + 0x24u);
    int32_t  c_pitch_px  = MEM_S32(ctx, esp + 0x28u);
    uint32_t dst_z_in    = MEM_U32(ctx, esp + 0x2cu);
    int32_t  z_pitch_px  = MEM_S32(ctx, esp + 0x30u);
    uint32_t clip_va     = MEM_U32(ctx, esp + 0x34u);
    uint32_t z_lut_va    = MEM_U32(ctx, esp + 0x38u);
    uint32_t shade_ctx   = MEM_U32(ctx, esp + 0x3cu);

    if (clip_va == 0u || shade_ctx == 0u || rle_z == 0u || rle_color == 0u || rle_alpha == 0u
        || pal_va == 0u || !sims_mem_within(ctx, clip_va, 16u)
        || !sims_mem_within(ctx, shade_ctx, 0x4cu)
        || pal_va > UINT32_MAX - 0x20u
        || !sims_mem_within(ctx, pal_va + 0x20u, 1024u)) {
        SIMS_OV_FALLBACK(SIMS_OV_SPR2_SHADED_UNCLIP);
        CALL_ORIG();
        return;
    }

    rle_state_t rz_init, rc_init, ra_init;
    if (!rle_load(ctx, rle_z, &rz_init)
        || !rle_load(ctx, rle_color, &rc_init)
        || !rle_load(ctx, rle_alpha, &ra_init)) {
        SIMS_OV_FALLBACK(SIMS_OV_SPR2_SHADED_UNCLIP);
        CALL_ORIG();
        return;
    }

    uint32_t rz_sz = (rz_init.vt == SIMS_SPR2_VT) ? 0x18u : 0x10u;
    uint32_t rc_sz = (rc_init.vt == SIMS_SPR2_VT) ? 0x18u : 0x10u;
    uint32_t ra_sz = (ra_init.vt == SIMS_SPR2_VT) ? 0x18u : 0x10u;
    if (!sims_disjoint_fixed(rle_z, rz_sz, rle_color, rc_sz)
        || !sims_disjoint_fixed(rle_z, rz_sz, rle_alpha, ra_sz)
        || !sims_disjoint_fixed(rle_color, rc_sz, rle_alpha, ra_sz)
        || !sims_disjoint_fixed(clip_va, 16u, rle_z, rz_sz)
        || !sims_disjoint_fixed(clip_va, 16u, rle_color, rc_sz)
        || !sims_disjoint_fixed(clip_va, 16u, rle_alpha, ra_sz)) {
        SIMS_OV_FALLBACK(SIMS_OV_SPR2_SHADED_UNCLIP);
        CALL_ORIG();
        return;
    }

    int32_t clip_left   = MEM_S32(ctx, clip_va);
    int32_t clip_top    = MEM_S32(ctx, clip_va + 4u);
    int32_t clip_right  = MEM_S32(ctx, clip_va + 8u);
    int32_t clip_bottom = MEM_S32(ctx, clip_va + 12u);
    int32_t x_end = width - clip_right;
    int32_t y_end = height - clip_bottom;

    if (clip_left < 0 || clip_top < 0 || clip_right < 0 || clip_bottom < 0
        || x_end < 0 || x_end > 4096 || clip_left > 0x100000 || clip_right > 0x100000) {
        SIMS_OV_FALLBACK(SIMS_OV_SPR2_SHADED_UNCLIP);
        CALL_ORIG();
        return;
    }

    uint32_t z_obj = MEM_U32(ctx, shade_ctx + 0x44u);
    int32_t zoom = MEM_S32(ctx, shade_ctx + 0x20u);
    if (z_obj == 0u || !sims_mem_within(ctx, z_obj, 0x14u) || zoom < 0 || zoom > 3) {
        SIMS_OV_FALLBACK(SIMS_OV_SPR2_SHADED_UNCLIP);
        CALL_ORIG();
        return;
    }

    float f_shade = (MEM_U8(ctx, shade_ctx + 0x34u) != 0u)
        ? sims_mem_read_f32(ctx, SIMS_CONST_ONE_F32)
        : sims_mem_read_f32(ctx, shade_ctx + 0x48u);
    double d_255 = sims_mem_read_f64(ctx, SIMS_CONST_255_F64);
    double d_half = sims_mem_read_f64(ctx, SIMS_CONST_HALF_F64);
    double d_bias = (double)f_shade * d_255 + d_half;
    if (!isfinite(d_bias) || fabs(d_bias) > 1e6) {
        SIMS_OV_FALLBACK(SIMS_OV_SPR2_SHADED_UNCLIP);
        CALL_ORIG();
        return;
    }
    uint8_t row_shade_bias = (uint8_t)(int32_t)(int64_t)d_bias;

    rle_state_t rz_dry = rz_init;
    rle_state_t rc_dry = rc_init;
    rle_state_t ra_dry = ra_init;
    sims_byte_range_t src_range = {0, 0, 0};
    uint32_t cmds = 0u;

    if (clip_top > 0) {
        if (!rle_skip_dry(ctx, &rz_dry, clip_top, &src_range, &cmds)
            || !rle_skip_dry(ctx, &rc_dry, clip_top, &src_range, &cmds)
            || !rle_skip_dry(ctx, &ra_dry, clip_top, &src_range, &cmds)) {
            SIMS_OV_FALLBACK(SIMS_OV_SPR2_SHADED_UNCLIP);
            CALL_ORIG();
            return;
        }
    }

    if (clip_top >= y_end) {
        if (clip_top > 0) {
            if (!sims_range_disjoint_fixed(&src_range, rle_z, rz_sz)
                || !sims_range_disjoint_fixed(&src_range, rle_color, rc_sz)
                || !sims_range_disjoint_fixed(&src_range, rle_alpha, ra_sz)) {
                SIMS_OV_FALLBACK(SIMS_OV_SPR2_SHADED_UNCLIP);
                CALL_ORIG();
                return;
            }
            rle_store(ctx, rle_z, &rz_dry);
            rle_store(ctx, rle_color, &rc_dry);
            rle_store(ctx, rle_alpha, &ra_dry);
        }
        SIMS_OV_HIT(SIMS_OV_SPR2_SHADED_UNCLIP);
        sims_ret_cdecl_void(ctx);
        return;
    }

    int32_t rows = y_end - clip_top;
    if (rows <= 0 || rows > 2048 || c_pitch_px < -0x10000 || c_pitch_px > 0x10000
        || z_pitch_px < -0x10000 || z_pitch_px > 0x10000) {
        SIMS_OV_FALLBACK(SIMS_OV_SPR2_SHADED_UNCLIP);
        CALL_ORIG();
        return;
    }

    int64_t c_stride_b = (int64_t)c_pitch_px * 2;
    int64_t z_stride_b = (int64_t)z_pitch_px * 2;
    int64_t dst_c0_64 = (int64_t)dst_c_in + (int64_t)clip_top * c_stride_b;
    int64_t dst_z0_64 = (int64_t)dst_z_in + (int64_t)clip_top * z_stride_b;
    size_t mem_len = SIMS_MEM_LEN(ctx);
    if (dst_c0_64 < 0 || dst_c0_64 > (int64_t)mem_len || dst_z0_64 < 0 || dst_z0_64 > (int64_t)mem_len) {
        SIMS_OV_FALLBACK(SIMS_OV_SPR2_SHADED_UNCLIP);
        CALL_ORIG();
        return;
    }
    uint32_t dst_c0 = (uint32_t)dst_c0_64;
    uint32_t dst_z0 = (uint32_t)dst_z0_64;

    uint32_t row_tbl = MEM_U32(ctx, z_obj + (uint32_t)(3 - zoom) * 4u + 4u);
    int32_t base_z_idx = (int32_t)(MEM_U32(ctx, shade_ctx + 0x24u) + (uint32_t)(8u << (uint32_t)zoom));
    int32_t ctx_z_add = MEM_S32(ctx, shade_ctx + 0x28u);
    int32_t y_cur_init = (int32_t)((uint32_t)y_init + (uint32_t)clip_top);

    int has_span = clip_left < x_end;
    uint32_t span_px = has_span ? (uint32_t)(x_end - clip_left) : 0u;
    uint64_t z_lut_span_va64 = (uint64_t)z_lut_va + (uint64_t)(uint32_t)clip_left * 2u;
    if (has_span && (z_lut_va == 0u
        || z_lut_span_va64 > (uint64_t)UINT32_MAX
        || z_lut_span_va64 + (uint64_t)span_px * 2u > (uint64_t)mem_len)) {
        SIMS_OV_FALLBACK(SIMS_OV_SPR2_SHADED_UNCLIP);
        CALL_ORIG();
        return;
    }
    uint32_t z_lut_span_va = (uint32_t)z_lut_span_va64;

    sims_byte_range_t mask_w_range = {0, 0, 0};
    sims_byte_range_t color_w_range = {0, 0, 0};
    sims_byte_range_t alpha_w_range = {0, 0, 0};
    sims_byte_range_t c_read_range = {0, 0, 0};
    sims_byte_range_t a_read_range = {0, 0, 0};
    sims_byte_range_t z_tbl_range = {0, 0, 0};
    int any_active = 0;
    uint32_t first_active = 0u;
    uint32_t last_active = 0u;

    for (uint32_t r = 0u; r < (uint32_t)rows; ++r) {
        uint32_t z_mask_ptr = 0u;
        int al = rle_decode_row_dry(ctx, &rz_dry, SIMS_Z_MASK_SCRATCH, &z_mask_ptr, &src_range, &mask_w_range, &cmds);
        if (al < 0) {
            SIMS_OV_FALLBACK(SIMS_OV_SPR2_SHADED_UNCLIP);
            CALL_ORIG();
            return;
        }
        if (al != 1) {
            if (!rle_skip_dry(ctx, &rc_dry, 1, &src_range, &cmds)
                || !rle_skip_dry(ctx, &ra_dry, 1, &src_range, &cmds)) {
                SIMS_OV_FALLBACK(SIMS_OV_SPR2_SHADED_UNCLIP);
                CALL_ORIG();
                return;
            }
        } else {
            uint32_t c_src_ptr = 0u;
            uint32_t a_src_ptr = 0u;
            int ac = rle_decode_row_dry(ctx, &rc_dry, SIMS_COLOR_SCRATCH, &c_src_ptr, &src_range, &color_w_range, &cmds);
            int aa = rle_decode_row_dry(ctx, &ra_dry, SIMS_ALPHA_SCRATCH, &a_src_ptr, &src_range, &alpha_w_range, &cmds);
            if (ac < 0 || aa < 0) {
                SIMS_OV_FALLBACK(SIMS_OV_SPR2_SHADED_UNCLIP);
                CALL_ORIG();
                return;
            }
            if (rz_dry.vt == SIMS_RAW_VT && !sims_mem_within(ctx, z_mask_ptr, (uint32_t)x_end + (uint32_t)clip_right)) {
                SIMS_OV_FALLBACK(SIMS_OV_SPR2_SHADED_UNCLIP);
                CALL_ORIG();
                return;
            }
            uint64_t m_right_va64 = (uint64_t)z_mask_ptr + (uint64_t)(uint32_t)x_end;
            uint64_t m_span_va64 = (uint64_t)z_mask_ptr + (uint64_t)(uint32_t)clip_left;
            if (!sims_mem_within(ctx, z_mask_ptr, (uint32_t)clip_left)
                || m_right_va64 > (uint64_t)UINT32_MAX
                || !sims_mem_within(ctx, (uint32_t)m_right_va64, (uint32_t)clip_right)
                || (has_span && (m_span_va64 > (uint64_t)UINT32_MAX || !sims_mem_within(ctx, (uint32_t)m_span_va64, span_px)))) {
                SIMS_OV_FALLBACK(SIMS_OV_SPR2_SHADED_UNCLIP);
                CALL_ORIG();
                return;
            }
            sims_range_merge(&mask_w_range, z_mask_ptr, (uint32_t)clip_left);
            sims_range_merge(&mask_w_range, (uint32_t)m_right_va64, (uint32_t)clip_right);
            if (has_span) {
                sims_range_merge(&mask_w_range, (uint32_t)m_span_va64, span_px);
                uint64_t c_span_va64 = (uint64_t)c_src_ptr + (uint64_t)(uint32_t)clip_left;
                uint64_t a_span_va64 = (uint64_t)a_src_ptr + (uint64_t)(uint32_t)clip_left;
                if (c_span_va64 > (uint64_t)UINT32_MAX
                    || a_span_va64 > (uint64_t)UINT32_MAX
                    || !sims_mem_within(ctx, (uint32_t)c_span_va64, span_px)
                    || !sims_mem_within(ctx, (uint32_t)a_span_va64, span_px)) {
                    SIMS_OV_FALLBACK(SIMS_OV_SPR2_SHADED_UNCLIP);
                    CALL_ORIG();
                    return;
                }
                sims_range_merge(&c_read_range, (uint32_t)c_span_va64, span_px);
                sims_range_merge(&a_read_range, (uint32_t)a_span_va64, span_px);
            }
            int64_t z_idx64 = (int64_t)base_z_idx - ((int64_t)y_cur_init + (int64_t)r);
            int64_t z_slot64 = (int64_t)row_tbl + z_idx64 * 2;
            if (z_idx64 < (int64_t)INT32_MIN
                || z_idx64 > (int64_t)INT32_MAX
                || z_slot64 < 0
                || z_slot64 > (int64_t)UINT32_MAX
                || z_slot64 + 2 > (int64_t)mem_len) {
                SIMS_OV_FALLBACK(SIMS_OV_SPR2_SHADED_UNCLIP);
                CALL_ORIG();
                return;
            }
            sims_range_merge(&z_tbl_range, (uint32_t)z_slot64, 2u);
            if (!any_active) {
                first_active = r;
                any_active = 1;
            }
            last_active = r;
        }
    }

    sims_byte_range_t dst_c_range = {0, 0, 0};
    sims_byte_range_t dst_z_range = {0, 0, 0};
    if (any_active && has_span) {
        uint64_t off_b = (uint64_t)(uint32_t)clip_left * 2u;
        if (!plane_bounds_signed((uint64_t)dst_c0 + off_b, (int32_t)c_stride_b, span_px * 2u, first_active, last_active, mem_len, &dst_c_range)
            || !plane_bounds_signed((uint64_t)dst_z0 + off_b, (int32_t)z_stride_b, span_px * 2u, first_active, last_active, mem_len, &dst_z_range)) {
            SIMS_OV_FALLBACK(SIMS_OV_SPR2_SHADED_UNCLIP);
            CALL_ORIG();
            return;
        }
    }

    /* Check disjointness of all write ranges against all read/write ranges. */
    const sims_byte_range_t* writers[5] = { &dst_c_range, &dst_z_range, &mask_w_range, &color_w_range, &alpha_w_range };
    for (int i = 0; i < 5; ++i) {
        for (int j = i + 1; j < 5; ++j) {
            if (!sims_ranges_disjoint(writers[i], writers[j])) {
                SIMS_OV_FALLBACK(SIMS_OV_SPR2_SHADED_UNCLIP);
                CALL_ORIG();
                return;
            }
        }
        if (!sims_ranges_disjoint(writers[i], &src_range)
            || (i != 4 && !sims_ranges_disjoint(writers[i], &a_read_range))
            || (i != 3 && !sims_ranges_disjoint(writers[i], &c_read_range))
            || !sims_ranges_disjoint(writers[i], &z_tbl_range)
            || !sims_range_disjoint_fixed(writers[i], rle_z, rz_sz)
            || !sims_range_disjoint_fixed(writers[i], rle_color, rc_sz)
            || !sims_range_disjoint_fixed(writers[i], rle_alpha, ra_sz)
            || !sims_range_disjoint_fixed(writers[i], shade_ctx, 0x4cu)
            || !sims_range_disjoint_fixed(writers[i], z_obj, 0x14u)
            || !sims_range_disjoint_fixed(writers[i], clip_va, 16u)
            || !sims_range_disjoint_fixed(writers[i], pal_va + 0x20u, 1024u)
            || !sims_range_disjoint_fixed(writers[i], SIMS_G_SHIFT_ADDR, 1u)
            || !sims_range_disjoint_fixed(writers[i], SIMS_SHADE_LUT_BASE, SIMS_SHADE_LUT_SIZE)
            || (has_span && !sims_range_disjoint_fixed(writers[i], z_lut_span_va, span_px * 2u))) {
            SIMS_OV_FALLBACK(SIMS_OV_SPR2_SHADED_UNCLIP);
            CALL_ORIG();
            return;
        }
    }
    if (!sims_range_disjoint_fixed(&src_range, rle_z, rz_sz)
        || !sims_range_disjoint_fixed(&src_range, rle_color, rc_sz)
        || !sims_range_disjoint_fixed(&src_range, rle_alpha, ra_sz)) {
        SIMS_OV_FALLBACK(SIMS_OV_SPR2_SHADED_UNCLIP);
        CALL_ORIG();
        return;
    }

    /* Phase 2: Validated execution (zero FFI, zero bounds checks). */
    rle_state_t rz_st = rz_init;
    rle_state_t rc_st = rc_init;
    rle_state_t ra_st = ra_init;

    if (clip_top > 0) {
        rle_skip_exec(ctx, &rz_st, clip_top);
        rle_skip_exec(ctx, &rc_st, clip_top);
        rle_skip_exec(ctx, &ra_st, clip_top);
    }

    uint8_t* mem = ctx->mem_base;
    const uint8_t* pal_ptr = mem + pal_va + 0x20u;
    const uint8_t* z_lut_ptr = mem + z_lut_va;
    uint8_t* c_row_p = mem + dst_c0;
    uint8_t* z_row_p = mem + dst_z0;

    for (uint32_t r = 0u; r < (uint32_t)rows; ++r) {
        uint32_t z_mask_ptr = 0u;
        uint8_t al = rle_decode_row_exec(ctx, &rz_st, SIMS_Z_MASK_SCRATCH, &z_mask_ptr);
        if (al != 1u) {
            rle_skip_exec(ctx, &rc_st, 1);
            rle_skip_exec(ctx, &ra_st, 1);
        } else {
            uint32_t c_src_ptr = 0u;
            uint32_t a_src_ptr = 0u;
            rle_decode_row_exec(ctx, &rc_st, SIMS_COLOR_SCRATCH, &c_src_ptr);
            rle_decode_row_exec(ctx, &ra_st, SIMS_ALPHA_SCRATCH, &a_src_ptr);

            if (has_span) {
                int64_t z_idx64 = (int64_t)base_z_idx - ((int64_t)y_cur_init + (int64_t)r);
                int16_t tbl_val = (int16_t)sims_ptr_read_u16(mem + (size_t)((int64_t)row_tbl + z_idx64 * 2));
                int32_t row_z = (int32_t)((uint32_t)(int32_t)tbl_val + (uint32_t)ctx_z_add);

                uint8_t* m_p = mem + z_mask_ptr;
                const uint8_t* cs_p = mem + c_src_ptr;
                const uint8_t* as_p = mem + a_src_ptr;
                uint32_t x = (uint32_t)clip_left;
                const uint32_t x_hi = (uint32_t)x_end;

                while (x + 16u <= x_hi) {
                    if (sims_all_0xff_16(m_p + x)) {
                        x += 16u;
                        continue;
                    }
                    for (uint32_t j = 0u; j < 16u; ++j) {
                        uint32_t px = x + j;
                        if (m_p[px] != 0xffu) {
                            m_p[px] = 0xffu;
                            int32_t z_test = (int32_t)((uint32_t)sims_ptr_read_u16(z_lut_ptr + (size_t)px * 2u) + (uint32_t)row_z);
                            int32_t dz = (int32_t)sims_ptr_read_u16(z_row_p + (size_t)px * 2u);
                            if (z_test <= dz + 1) {
                                sims_ptr_write_u16(z_row_p + (size_t)px * 2u, (uint16_t)z_test);
                                int32_t sh = (int32_t)as_p[px] + (int32_t)row_shade_bias;
                                if (sh > 255) {
                                    sh = 255;
                                }
                                uint32_t rgb = sims_ptr_read_u32(pal_ptr + (size_t)cs_p[px] * 4u);
                                uint16_t out_c = sims_shade_rgb565(&lut, rgb, (uint8_t)sh);
                                sims_ptr_write_u16(c_row_p + (size_t)px * 2u, out_c);
                            }
                        }
                    }
                    x += 16u;
                }
                while (x < x_hi) {
                    if (m_p[x] != 0xffu) {
                        m_p[x] = 0xffu;
                        int32_t z_test = (int32_t)((uint32_t)sims_ptr_read_u16(z_lut_ptr + (size_t)x * 2u) + (uint32_t)row_z);
                        int32_t dz = (int32_t)sims_ptr_read_u16(z_row_p + (size_t)x * 2u);
                        if (z_test <= dz + 1) {
                            sims_ptr_write_u16(z_row_p + (size_t)x * 2u, (uint16_t)z_test);
                            int32_t sh = (int32_t)as_p[x] + (int32_t)row_shade_bias;
                            if (sh > 255) {
                                sh = 255;
                            }
                            uint32_t rgb = sims_ptr_read_u32(pal_ptr + (size_t)cs_p[x] * 4u);
                            uint16_t out_c = sims_shade_rgb565(&lut, rgb, (uint8_t)sh);
                            sims_ptr_write_u16(c_row_p + (size_t)x * 2u, out_c);
                        }
                    }
                    x++;
                }
            }
            if (clip_left > 0) {
                memset(mem + z_mask_ptr, 0xff, (size_t)clip_left);
            }
            if (clip_right > 0) {
                memset(mem + z_mask_ptr + (uint32_t)x_end, 0xff, (size_t)clip_right);
            }
        }
        c_row_p += (ptrdiff_t)c_stride_b;
        z_row_p += (ptrdiff_t)z_stride_b;
    }

    rle_store(ctx, rle_z, &rz_st);
    rle_store(ctx, rle_color, &rc_st);
    rle_store(ctx, rle_alpha, &ra_st);

    SIMS_OV_HIT(SIMS_OV_SPR2_SHADED_UNCLIP);
    sims_ret_cdecl_void(ctx);
}
