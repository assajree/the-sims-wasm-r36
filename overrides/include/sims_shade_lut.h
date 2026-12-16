#ifndef SIMS_SHADE_LUT_H
#define SIMS_SHADE_LUT_H

#include "sims_guest_api.h"
#include <stdatomic.h>

#if defined(__aarch64__)
#include <arm_neon.h>
#endif

/* Centralized override telemetry & force-orig flags (`overrides/src/registry.c`). */
extern _Atomic uint64_t g_sims_ov_fast_hits[SIMS_OV_COUNT];
extern _Atomic uint64_t g_sims_ov_orig_fallbacks[SIMS_OV_COUNT];
extern _Atomic int      g_sims_ov_force_orig[SIMS_OV_COUNT];

#define SIMS_OV_HIT(slot) \
    atomic_fetch_add_explicit(&g_sims_ov_fast_hits[(slot)], 1u, memory_order_relaxed)
#define SIMS_OV_FALLBACK(slot) \
    atomic_fetch_add_explicit(&g_sims_ov_orig_fallbacks[(slot)], 1u, memory_order_relaxed)
#define SIMS_OV_FORCE_ORIG(slot) \
    (atomic_load_explicit(&g_sims_ov_force_orig[(slot)], memory_order_relaxed) != 0)

/* Unaligned-safe pointer load/store helpers. */
static inline uint16_t sims_ptr_read_u16(const void* p) {
    uint16_t v;
    memcpy(&v, p, sizeof(v));
    return v;
}
static inline void sims_ptr_write_u16(void* p, uint16_t v) {
    memcpy(p, &v, sizeof(v));
}
static inline uint32_t sims_ptr_read_u32(const void* p) {
    uint32_t v;
    memcpy(&v, p, sizeof(v));
    return v;
}
static inline float sims_mem_read_f32(const sims_guest_ctx_t* ctx, uint32_t addr) {
    float v;
    memcpy(&v, ctx->mem_base + addr, sizeof(v));
    return v;
}
static inline double sims_mem_read_f64(const sims_guest_ctx_t* ctx, uint32_t addr) {
    double v;
    memcpy(&v, ctx->mem_base + addr, sizeof(v));
    return v;
}

/* Overflow-safe byte range tracker for two-phase dry-scan aliasing verification. */
typedef struct sims_byte_range {
    uint64_t lo;
    uint64_t hi;
    int      valid;
} sims_byte_range_t;

static inline void sims_range_merge(sims_byte_range_t* r, uint32_t addr, uint32_t len) {
    if (len == 0u) {
        return;
    }
    uint64_t s = (uint64_t)addr;
    uint64_t e = s + (uint64_t)len;
    if (!r->valid) {
        r->lo = s;
        r->hi = e;
        r->valid = 1;
    } else {
        if (s < r->lo) {
            r->lo = s;
        }
        if (e > r->hi) {
            r->hi = e;
        }
    }
}

static inline void sims_range_merge_u64(sims_byte_range_t* r, uint64_t lo, uint64_t hi) {
    if (hi <= lo) {
        return;
    }
    if (!r->valid) {
        r->lo = lo;
        r->hi = hi;
        r->valid = 1;
    } else {
        if (lo < r->lo) {
            r->lo = lo;
        }
        if (hi > r->hi) {
            r->hi = hi;
        }
    }
}

static inline int sims_ranges_disjoint(const sims_byte_range_t* a, const sims_byte_range_t* b) {
    if (!a->valid || !b->valid) {
        return 1;
    }
    return a->hi <= b->lo || b->hi <= a->lo;
}

static inline int sims_range_disjoint_fixed(const sims_byte_range_t* a, uint32_t addr, uint32_t len) {
    if (!a->valid || len == 0u) {
        return 1;
    }
    uint64_t b0 = (uint64_t)addr;
    uint64_t b1 = b0 + (uint64_t)len;
    return a->hi <= b0 || b1 <= a->lo;
}

static inline int sims_disjoint_fixed(uint32_t a, uint32_t alen, uint32_t b, uint32_t blen) {
    if (alen == 0u || blen == 0u) {
        return 1;
    }
    uint64_t a1 = (uint64_t)a + (uint64_t)alen;
    uint64_t b1 = (uint64_t)b + (uint64_t)blen;
    return a1 <= (uint64_t)b || b1 <= (uint64_t)a;
}

/* ============================================================================
 * Inlined `0x00438f12` RGB888 + 8-bit Shade -> RGB565 LUT Helper
 * ============================================================================ */

#define SIMS_G_SHIFT_ADDR   0x006c66ecu
#define SIMS_SHADE_LUT_BASE 0x006edef8u
#define SIMS_SHADE_LUT_SIZE 0x000012a0u

typedef struct sims_shade_lut {
    const uint8_t* b_tbl;
    const uint8_t* g_tbl;
    const uint8_t* r_tbl;
    const uint8_t* b_out;
    const uint8_t* g_out_bytes;
    const uint8_t* r_out_bytes;
    uint32_t       g_shift;
} sims_shade_lut_t;

static inline int sims_shade_lut_init(const sims_guest_ctx_t* ctx, sims_shade_lut_t* out) {
    if (!sims_mem_within(ctx, SIMS_G_SHIFT_ADDR, 1u) ||
        !sims_mem_within(ctx, SIMS_SHADE_LUT_BASE, SIMS_SHADE_LUT_SIZE)) {
        return 0;
    }
    uint32_t shift = (uint32_t)MEM_U8(ctx, SIMS_G_SHIFT_ADDR) & 31u;
    if (shift < 2u) {
        return 0;
    }
    const uint8_t* lut = (const uint8_t*)MEM_PTR(ctx, SIMS_SHADE_LUT_BASE);
    out->b_tbl = lut + 0x0000u;
    out->g_tbl = lut + 0x0400u;
    out->r_tbl = lut + 0x0c00u;
    out->b_out = lut + 0x1000u;
    out->g_out_bytes = lut + 0x1020u;
    out->r_out_bytes = lut + 0x10a0u;
    out->g_shift = shift;
    return 1;
}

static inline uint16_t sims_shade_rgb565(const sims_shade_lut_t* lut, uint32_t color, uint8_t shade) {
    uint32_t s = (uint32_t)shade >> 3;
    uint32_t g_idx = ((color >> 8) & 0xffu) >> lut->g_shift;
    uint32_t r_idx = (color >> 19) & 0x1fu;
    uint32_t b_idx = (color >> 3) & 0x1fu;
    uint32_t gl = (uint32_t)sims_ptr_read_u16(lut->g_out_bytes + (size_t)lut->g_tbl[(s << 6) + g_idx] * 2u);
    uint32_t rl = (uint32_t)sims_ptr_read_u16(lut->r_out_bytes + (size_t)lut->r_tbl[(s << 5) + r_idx] * 2u);
    uint32_t bl = (uint32_t)lut->b_out[lut->b_tbl[(s << 5) + b_idx]];
    return (uint16_t)(gl | rl | bl);
}

/* ============================================================================
 * Shared ARM64 NEON + Bit-Exact Scalar Kernels
 * ============================================================================ */

static inline void sims_fill_u16(uint8_t* dst, uint16_t val, uint32_t count) {
    uint32_t i = 0;
#if defined(__aarch64__)
    uint8x16_t v = vreinterpretq_u8_u16(vdupq_n_u16(val));
    while (i + 8u <= count) {
        vst1q_u8(dst + (size_t)i * 2u, v);
        i += 8u;
    }
#endif
    while (i < count) {
        sims_ptr_write_u16(dst + (size_t)i * 2u, val);
        i++;
    }
}

static inline int sims_all_0xff_16(const uint8_t* p) {
#if defined(__aarch64__)
    return vminvq_u8(vld1q_u8(p)) == 0xffu;
#else
    uint64_t a, b;
    memcpy(&a, p, 8);
    memcpy(&b, p + 8, 8);
    return (a & b) == UINT64_MAX;
#endif
}

static inline void sims_clamp_shade_16(const uint8_t* alpha, int32_t bias, uint8_t out_shade[16]) {
#if defined(__aarch64__)
    if (bias >= -32768 && bias <= 32767) {
        uint8x16_t a8 = vld1q_u8(alpha);
        int16x8_t lo = vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(a8)));
        int16x8_t hi = vreinterpretq_s16_u16(vmovl_high_u8(a8));
        int16x8_t vb = vdupq_n_s16((int16_t)bias);
        uint8x8_t r_lo = vqmovun_s16(vqaddq_s16(lo, vb));
        uint8x8_t r_hi = vqmovun_s16(vqaddq_s16(hi, vb));
        vst1q_u8(out_shade, vcombine_u8(r_lo, r_hi));
        return;
    }
#endif
    for (int i = 0; i < 16; ++i) {
        int32_t v = (int32_t)((uint32_t)alpha[i] + (uint32_t)bias);
        if (v > 255) {
            v = 255;
        } else if (v < 0) {
            v = 0;
        }
        out_shade[i] = (uint8_t)v;
    }
}

static inline void sims_zspan_commit_chunk8(
    uint8_t* dst_z_ptr,
    uint8_t* dst_c_ptr,
    const int32_t* src_z32,
    const uint16_t* src_c16
) {
#if defined(__aarch64__)
    uint16x8_t dz = vreinterpretq_u16_u8(vld1q_u8(dst_z_ptr));
    uint16x8_t dc = vreinterpretq_u16_u8(vld1q_u8(dst_c_ptr));
    int32x4_t dz_lo = vreinterpretq_s32_u32(vmovl_u16(vget_low_u16(dz)));
    int32x4_t dz_hi = vreinterpretq_s32_u32(vmovl_high_u16(dz));
    int32x4_t sz_lo = vld1q_s32(src_z32);
    int32x4_t sz_hi = vld1q_s32(src_z32 + 4);
    uint32x4_t cmp_lo = vcleq_s32(sz_lo, dz_lo);
    uint32x4_t cmp_hi = vcleq_s32(sz_hi, dz_hi);
    uint16x8_t mask = vcombine_u16(vmovn_u32(cmp_lo), vmovn_u32(cmp_hi));
    uint16x8_t sz16 = vcombine_u16(vmovn_u32(vreinterpretq_u32_s32(sz_lo)),
                                   vmovn_u32(vreinterpretq_u32_s32(sz_hi)));
    uint16x8_t sc16 = vld1q_u16(src_c16);
    vst1q_u8(dst_z_ptr, vreinterpretq_u8_u16(vbslq_u16(mask, sz16, dz)));
    vst1q_u8(dst_c_ptr, vreinterpretq_u8_u16(vbslq_u16(mask, sc16, dc)));
#else
    for (int i = 0; i < 8; ++i) {
        int32_t dz = (int32_t)sims_ptr_read_u16(dst_z_ptr + (size_t)i * 2u);
        if (src_z32[i] <= dz) {
            sims_ptr_write_u16(dst_z_ptr + (size_t)i * 2u, (uint16_t)src_z32[i]);
            sims_ptr_write_u16(dst_c_ptr + (size_t)i * 2u, src_c16[i]);
        }
    }
#endif
}

/* ============================================================================
 * 32x32x32 RGB565 Alpha-Blend LUT (`0x006e5e5c`, 32768 B) & Shared Exec Helpers
 * ============================================================================ */

#define SIMS_ALPHA_LUT_BASE 0x006e5e5cu
#define SIMS_ALPHA_LUT_SIZE 0x00008000u

static inline uint16_t sims_alpha_blend_rgb565_a5(
    const uint8_t* lut,
    uint32_t src_c,
    uint32_t dst_c,
    uint32_t a5
) {
    uint32_t a_off = (a5 & 0x1fu) << 5;
    uint32_t r = (uint32_t)lut[((a_off + ((src_c >> 11) & 0x1fu)) << 5) | ((dst_c >> 11) & 0x1fu)];
    uint32_t g = (uint32_t)lut[((a_off + ((src_c >> 6)  & 0x1fu)) << 5) | ((dst_c >> 6)  & 0x1fu)];
    uint32_t b = (uint32_t)lut[((a_off + ( src_c        & 0x1fu)) << 5) | ( dst_c        & 0x1fu)];
    return (uint16_t)((((r << 5) | g) << 6) | b);
}

/* Direct internal C entrypoints for RLE drivers (`0x004bd781`) after full dry-scan validation. */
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
);

void sims_iso_zspan_alpha_rev_exec(
    uint8_t* mem,
    int32_t count,
    uint32_t src_va,
    uint32_t dst_c_in,
    uint32_t dst_z_in,
    uint32_t pal_va,
    int32_t z_off,
    uint32_t z_lut_va
);

#endif /* SIMS_SHADE_LUT_H */
