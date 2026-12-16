/*
 * Milestone 1 Sample C Override — `0x005b8dba` (`StringHash`)
 *
 * Uses centralized counters in `overrides/src/registry.c` (`SIMS_OV_STRING_HASH`)
 * while preserving bit-exact Jenkins-like signed-byte hash semantics and `CALL_ORIG()` fallback.
 */

#include "sims_guest_api.h"
#include "sims_shade_lut.h"

/* cdecl: uint32_t StringHash(const char* s) at VA 0x005b8dba */
SIMS_OVERRIDE_FN(sims_override_string_hash) {
    uint32_t esp = REG_ESP(ctx);

    if (SIMS_OV_FORCE_ORIG(SIMS_OV_STRING_HASH)
        || REG_RESUME_NEXT(ctx) != 0u
        || !sims_mem_within(ctx, esp, 8u)) {
        SIMS_OV_FALLBACK(SIMS_OV_STRING_HASH);
        CALL_ORIG();
        return;
    }

    uint32_t str_va = MEM_U32(ctx, esp + 4u);
    if (!sims_mem_within(ctx, str_va, 256u)) {
        SIMS_OV_FALLBACK(SIMS_OV_STRING_HASH);
        CALL_ORIG();
        return;
    }

    const int8_t* p = (const int8_t*)MEM_PTR(ctx, str_va);
    uint32_t hash = 0;
    for (uint32_t i = 0; i < 255u; ++i) {
        int32_t ch = (int32_t)p[i];
        if (ch == 0) {
            uint32_t t1 = hash * 9u;
            uint32_t res = (t1 ^ (t1 >> 11)) * 0x8001u;
            SIMS_OV_HIT(SIMS_OV_STRING_HASH);
            sims_ret_cdecl(ctx, res);
            return;
        }
        hash = (hash + (uint32_t)ch) * 0x401u;
        hash ^= (hash >> 6);
    }

    /* String length >= 255 bytes: fall back cleanly to original translated function. */
    SIMS_OV_FALLBACK(SIMS_OV_STRING_HASH);
    CALL_ORIG();
}
