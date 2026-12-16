/*
 * Milestone 2.2 C + ARM64 NEON Override — `0x004bd1e9` (`IsoZSpanAlphaRev`, 7 args cdecl)
 *
 * Eliminates 8 hot VAs (`0x004bd24b`, `0x004bd231`, `0x004bd402`, `0x004bd293`,
 * `0x004bd2aa`, `0x004bd458`, `0x004bd440`, `0x004bd5af` = 8.88% Guest CPU).
 *
 * Reads `count` 3-byte `(z_idx, color_idx, alpha)` tuples walking `src_va` forward by 3,
 * while writing `dst_c` and `dst_z` backwards by `-2` per pixel in 16-pixel chunks.
 * Uses the 32x32x32 alpha-blend LUT at `0x006e5e5c` (`a5 = alpha & 0x1f` for `8..=247`)
 * and mirrors exact scratch writes to `0x006f090c..0x006f0a4c` for differential parity.
 */

#include "sims_shade_lut.h"

#define ISO_ZALPHA_SCRATCH_BASE 0x006f090cu
#define ISO_ZALPHA_SCRATCH_SIZE 0x00000140u /* 5 * 16 * 4 B: 0x6f090c..0x6f0a4c */
#define ISO_ZALPHA_NEWZ_OFF     0x0000u     /* 0x6f090c */
#define ISO_ZALPHA_OLDZ_OFF     0x0040u     /* 0x6f094c */
#define ISO_ZALPHA_OLDC_OFF     0x0080u     /* 0x6f098c */
#define ISO_ZALPHA_ALPHA_OFF    0x00c0u     /* 0x6f09cc */
#define ISO_ZALPHA_SRCC_OFF     0x0100u     /* 0x6f0a0c */

static inline void sims_ptr_write_u32(void* p, uint32_t v) {
    memcpy(p, &v, sizeof(v));
}

#if defined(__aarch64__)
static inline uint16x8_t sims_neon_rev8_u16(uint16x8_t v) {
    uint16x8_t r = vrev64q_u16(v);
    return vextq_u16(r, r, 4);
}
#endif

void sims_iso_zspan_alpha_rev_exec(
    uint8_t* mem,
    int32_t count,
    uint32_t src_va,
    uint32_t dst_c_in,
    uint32_t dst_z_in,
    uint32_t pal_va,
    int32_t z_off,
    uint32_t z_lut_va
) {
    const uint8_t* sp = mem + src_va;
    const uint8_t* pal = mem + pal_va;
    const uint8_t* z_lut = mem + z_lut_va;
    const uint8_t* alpha_lut = mem + SIMS_ALPHA_LUT_BASE;
    uint8_t* g_new_z  = mem + ISO_ZALPHA_SCRATCH_BASE + ISO_ZALPHA_NEWZ_OFF;
    uint8_t* g_old_z  = mem + ISO_ZALPHA_SCRATCH_BASE + ISO_ZALPHA_OLDZ_OFF;
    uint8_t* g_old_c  = mem + ISO_ZALPHA_SCRATCH_BASE + ISO_ZALPHA_OLDC_OFF;
    uint8_t* g_alpha  = mem + ISO_ZALPHA_SCRATCH_BASE + ISO_ZALPHA_ALPHA_OFF;
    uint8_t* g_src_c  = mem + ISO_ZALPHA_SCRATCH_BASE + ISO_ZALPHA_SRCC_OFF;

    int32_t offset = 0;
    while (offset < count) {
        int32_t rem = count - offset;
        int32_t n = (rem < 16) ? rem : 16;

        uint8_t* dz_cur = mem + (uint32_t)((int64_t)dst_z_in - (int64_t)offset * 2);
        uint8_t* dc_cur = mem + (uint32_t)((int64_t)dst_c_in - (int64_t)offset * 2);

        _Alignas(16) int32_t  old_z[16];
        _Alignas(16) int32_t  new_z[16];
        _Alignas(16) uint32_t alpha_buf[16];
        _Alignas(16) uint16_t src_c16[16];
        uint32_t z_mask = 0u;

#if defined(__aarch64__)
        if (n == 16) {
            uint16x8_t dz0 = sims_neon_rev8_u16(vreinterpretq_u16_u8(vld1q_u8(dz_cur - 14)));
            uint16x8_t dz1 = sims_neon_rev8_u16(vreinterpretq_u16_u8(vld1q_u8(dz_cur - 30)));
            uint32x4_t oz0 = vmovl_u16(vget_low_u16(dz0));
            uint32x4_t oz1 = vmovl_high_u16(dz0);
            uint32x4_t oz2 = vmovl_u16(vget_low_u16(dz1));
            uint32x4_t oz3 = vmovl_high_u16(dz1);
            vst1q_u8(g_old_z + 0,  vreinterpretq_u8_u32(oz0));
            vst1q_u8(g_old_z + 16, vreinterpretq_u8_u32(oz1));
            vst1q_u8(g_old_z + 32, vreinterpretq_u8_u32(oz2));
            vst1q_u8(g_old_z + 48, vreinterpretq_u8_u32(oz3));
            vst1q_s32(&old_z[0],  vreinterpretq_s32_u32(oz0));
            vst1q_s32(&old_z[4],  vreinterpretq_s32_u32(oz1));
            vst1q_s32(&old_z[8],  vreinterpretq_s32_u32(oz2));
            vst1q_s32(&old_z[12], vreinterpretq_s32_u32(oz3));
        } else
#endif
        {
            for (int32_t k = 0; k < n; ++k) {
                uint32_t oz = (uint32_t)sims_ptr_read_u16(dz_cur - (ptrdiff_t)k * 2);
                old_z[k] = (int32_t)oz;
                sims_ptr_write_u32(g_old_z + (size_t)k * 4u, oz);
            }
        }

        for (int32_t k = 0; k < n; ++k) {
            uint8_t zi = sp[(size_t)k * 3u];
            int16_t zv = (int16_t)sims_ptr_read_u16(z_lut + (size_t)zi * 2u);
            int32_t z32 = (int32_t)((uint32_t)(int32_t)zv + (uint32_t)z_off);
            if (z32 <= old_z[k]) {
                new_z[k] = z32;
                sims_ptr_write_u32(g_new_z + (size_t)k * 4u, (uint32_t)z32);
                z_mask |= (1u << (uint32_t)k);
            }
        }

        if (z_mask != 0u) {
            uint32_t blend_mask = 0u;
            uint32_t opaque_mask = 0u;

            for (int32_t k = 0; k < n; ++k) {
                uint32_t a = (uint32_t)sp[(size_t)k * 3u + 2u];
                alpha_buf[k] = a;
                sims_ptr_write_u32(g_alpha + (size_t)k * 4u, a);
                uint32_t bit = 1u << (uint32_t)k;
                if ((z_mask & bit) != 0u) {
                    if (a > 7u && a < 0xf8u) {
                        blend_mask |= bit;
                    } else if (a > 0xf7u) {
                        opaque_mask |= bit;
                    }
                }
            }

            if (blend_mask != 0u) {
                _Alignas(16) uint32_t old_c[16];
#if defined(__aarch64__)
                if (n == 16) {
                    uint16x8_t dc0 = sims_neon_rev8_u16(vreinterpretq_u16_u8(vld1q_u8(dc_cur - 14)));
                    uint16x8_t dc1 = sims_neon_rev8_u16(vreinterpretq_u16_u8(vld1q_u8(dc_cur - 30)));
                    uint32x4_t oc0 = vmovl_u16(vget_low_u16(dc0));
                    uint32x4_t oc1 = vmovl_high_u16(dc0);
                    uint32x4_t oc2 = vmovl_u16(vget_low_u16(dc1));
                    uint32x4_t oc3 = vmovl_high_u16(dc1);
                    vst1q_u8(g_old_c + 0,  vreinterpretq_u8_u32(oc0));
                    vst1q_u8(g_old_c + 16, vreinterpretq_u8_u32(oc1));
                    vst1q_u8(g_old_c + 32, vreinterpretq_u8_u32(oc2));
                    vst1q_u8(g_old_c + 48, vreinterpretq_u8_u32(oc3));
                    vst1q_u32(&old_c[0],  oc0);
                    vst1q_u32(&old_c[4],  oc1);
                    vst1q_u32(&old_c[8],  oc2);
                    vst1q_u32(&old_c[12], oc3);
                } else
#endif
                {
                    for (int32_t k = 0; k < n; ++k) {
                        uint32_t oc = (uint32_t)sims_ptr_read_u16(dc_cur - (ptrdiff_t)k * 2);
                        old_c[k] = oc;
                        sims_ptr_write_u32(g_old_c + (size_t)k * 4u, oc);
                    }
                }
                for (int32_t k = 0; k < n; ++k) {
                    uint8_t ci = sp[(size_t)k * 3u + 1u];
                    uint16_t sc = sims_ptr_read_u16(pal + (size_t)ci * 2u);
                    src_c16[k] = sc;
                    sims_ptr_write_u32(g_src_c + (size_t)k * 4u, (uint32_t)sc);
                }
                for (int32_t k = 0; k < n; ++k) {
                    if ((blend_mask & (1u << (uint32_t)k)) != 0u) {
                        sims_ptr_write_u16(dz_cur - (ptrdiff_t)k * 2, (uint16_t)new_z[k]);
                        uint16_t out_c = sims_alpha_blend_rgb565_a5(
                            alpha_lut,
                            (uint32_t)src_c16[k],
                            old_c[k],
                            alpha_buf[k] & 0x1fu
                        );
                        sims_ptr_write_u16(dc_cur - (ptrdiff_t)k * 2, out_c);
                    }
                }
            }

            if (opaque_mask != 0u) {
#if defined(__aarch64__)
                if (opaque_mask == 0xffffu) {
                    int32x4_t nz0 = vld1q_s32(&new_z[0]);
                    int32x4_t nz1 = vld1q_s32(&new_z[4]);
                    int32x4_t nz2 = vld1q_s32(&new_z[8]);
                    int32x4_t nz3 = vld1q_s32(&new_z[12]);
                    uint16x8_t z_lo = sims_neon_rev8_u16(vcombine_u16(
                        vmovn_u32(vreinterpretq_u32_s32(nz0)),
                        vmovn_u32(vreinterpretq_u32_s32(nz1))
                    ));
                    uint16x8_t z_hi = sims_neon_rev8_u16(vcombine_u16(
                        vmovn_u32(vreinterpretq_u32_s32(nz2)),
                        vmovn_u32(vreinterpretq_u32_s32(nz3))
                    ));
                    vst1q_u8(dz_cur - 14, vreinterpretq_u8_u16(z_lo));
                    vst1q_u8(dz_cur - 30, vreinterpretq_u8_u16(z_hi));

                    for (int32_t k = 0; k < 16; ++k) {
                        uint8_t ci = sp[(size_t)k * 3u + 1u];
                        src_c16[k] = sims_ptr_read_u16(pal + (size_t)ci * 2u);
                    }
                    uint16x8_t c_lo = sims_neon_rev8_u16(vld1q_u16(&src_c16[0]));
                    uint16x8_t c_hi = sims_neon_rev8_u16(vld1q_u16(&src_c16[8]));
                    vst1q_u8(dc_cur - 14, vreinterpretq_u8_u16(c_lo));
                    vst1q_u8(dc_cur - 30, vreinterpretq_u8_u16(c_hi));
                } else
#endif
                {
                    for (int32_t k = 0; k < n; ++k) {
                        if ((opaque_mask & (1u << (uint32_t)k)) != 0u) {
                            sims_ptr_write_u16(dz_cur - (ptrdiff_t)k * 2, (uint16_t)new_z[k]);
                            uint8_t ci = sp[(size_t)k * 3u + 1u];
                            uint16_t sc = sims_ptr_read_u16(pal + (size_t)ci * 2u);
                            sims_ptr_write_u16(dc_cur - (ptrdiff_t)k * 2, sc);
                        }
                    }
                }
            }
        }

        offset += n;
        sp += (size_t)n * 3u;
    }
}

/* cdecl: 0x004bd1e9 (count, src_3b, dst_c_right, dst_z_right, pal16, z_off, z_lut16) */
SIMS_OVERRIDE_FN(sims_override_iso_zspan_alpha_rev) {
    uint32_t esp = REG_ESP(ctx);

    if (SIMS_OV_FORCE_ORIG(SIMS_OV_ISO_ZSPAN_ALPHA_REV)
        || REG_RESUME_NEXT(ctx) != 0u
        || !sims_mem_within(ctx, esp, 32u)) {
        SIMS_OV_FALLBACK(SIMS_OV_ISO_ZSPAN_ALPHA_REV);
        CALL_ORIG();
        return;
    }

    int32_t  count    = MEM_S32(ctx, esp + 4u);
    uint32_t src_va   = MEM_U32(ctx, esp + 8u);
    uint32_t dst_c_in = MEM_U32(ctx, esp + 12u);
    uint32_t dst_z_in = MEM_U32(ctx, esp + 16u);
    uint32_t pal_va   = MEM_U32(ctx, esp + 20u);
    int32_t  z_off    = MEM_S32(ctx, esp + 24u);
    uint32_t z_lut_va = MEM_U32(ctx, esp + 28u);

    if (count <= 0) {
        SIMS_OV_HIT(SIMS_OV_ISO_ZSPAN_ALPHA_REV);
        sims_ret_cdecl_void(ctx);
        return;
    }

    if (count > 4096 || src_va == 0u || pal_va == 0u || z_lut_va == 0u) {
        SIMS_OV_FALLBACK(SIMS_OV_ISO_ZSPAN_ALPHA_REV);
        CALL_ORIG();
        return;
    }

    uint32_t cnt_u = (uint32_t)count;
    uint32_t span_bytes = cnt_u * 2u;
    uint32_t src_bytes = cnt_u * 3u;
    int64_t adj = 2 - (int64_t)span_bytes;
    int64_t dst_c_64 = (int64_t)dst_c_in + adj;
    int64_t dst_z_64 = (int64_t)dst_z_in + adj;
    size_t mem_len = SIMS_MEM_LEN(ctx);

    if (dst_c_64 < 0 || dst_z_64 < 0
        || dst_c_64 + (int64_t)span_bytes > (int64_t)mem_len
        || dst_z_64 + (int64_t)span_bytes > (int64_t)mem_len
        || !sims_mem_within(ctx, src_va, src_bytes)
        || !sims_mem_within(ctx, pal_va, 512u)
        || !sims_mem_within(ctx, z_lut_va, 512u)
        || !sims_mem_within(ctx, SIMS_ALPHA_LUT_BASE, SIMS_ALPHA_LUT_SIZE)
        || !sims_mem_within(ctx, ISO_ZALPHA_SCRATCH_BASE, ISO_ZALPHA_SCRATCH_SIZE)) {
        SIMS_OV_FALLBACK(SIMS_OV_ISO_ZSPAN_ALPHA_REV);
        CALL_ORIG();
        return;
    }

    uint32_t dst_c_lo = (uint32_t)dst_c_64;
    uint32_t dst_z_lo = (uint32_t)dst_z_64;

    if (!sims_disjoint_fixed(dst_c_lo, span_bytes, dst_z_lo, span_bytes)
        || !sims_disjoint_fixed(dst_c_lo, span_bytes, src_va, src_bytes)
        || !sims_disjoint_fixed(dst_z_lo, span_bytes, src_va, src_bytes)
        || !sims_disjoint_fixed(dst_c_lo, span_bytes, pal_va, 512u)
        || !sims_disjoint_fixed(dst_z_lo, span_bytes, pal_va, 512u)
        || !sims_disjoint_fixed(dst_c_lo, span_bytes, z_lut_va, 512u)
        || !sims_disjoint_fixed(dst_z_lo, span_bytes, z_lut_va, 512u)
        || !sims_disjoint_fixed(dst_c_lo, span_bytes, SIMS_ALPHA_LUT_BASE, SIMS_ALPHA_LUT_SIZE)
        || !sims_disjoint_fixed(dst_z_lo, span_bytes, SIMS_ALPHA_LUT_BASE, SIMS_ALPHA_LUT_SIZE)
        || !sims_disjoint_fixed(ISO_ZALPHA_SCRATCH_BASE, ISO_ZALPHA_SCRATCH_SIZE, dst_c_lo, span_bytes)
        || !sims_disjoint_fixed(ISO_ZALPHA_SCRATCH_BASE, ISO_ZALPHA_SCRATCH_SIZE, dst_z_lo, span_bytes)
        || !sims_disjoint_fixed(ISO_ZALPHA_SCRATCH_BASE, ISO_ZALPHA_SCRATCH_SIZE, src_va, src_bytes)
        || !sims_disjoint_fixed(ISO_ZALPHA_SCRATCH_BASE, ISO_ZALPHA_SCRATCH_SIZE, pal_va, 512u)
        || !sims_disjoint_fixed(ISO_ZALPHA_SCRATCH_BASE, ISO_ZALPHA_SCRATCH_SIZE, z_lut_va, 512u)
        || !sims_disjoint_fixed(ISO_ZALPHA_SCRATCH_BASE, ISO_ZALPHA_SCRATCH_SIZE, SIMS_ALPHA_LUT_BASE, SIMS_ALPHA_LUT_SIZE)) {
        SIMS_OV_FALLBACK(SIMS_OV_ISO_ZSPAN_ALPHA_REV);
        CALL_ORIG();
        return;
    }

    sims_iso_zspan_alpha_rev_exec(
        ctx->mem_base,
        count,
        src_va,
        dst_c_in,
        dst_z_in,
        pal_va,
        z_off,
        z_lut_va
    );

    SIMS_OV_HIT(SIMS_OV_ISO_ZSPAN_ALPHA_REV);
    sims_ret_cdecl_void(ctx);
}
