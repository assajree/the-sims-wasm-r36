/*
 * Milestone 1 Sample C Override — `0x005b8dba` (`StringHash`)
 *
 * Demonstrates host-side C override linkage:
 *  - Compiled & linked into `sims-r36h` (our open-source host binary), NOT into `sims_guest.so`.
 *  - Registered into `sims_guest.so`'s function pointer table on startup (bypassed if `--no-c-overrides`).
 *  - Implements both a direct C fast-path (matching `Sims.exe` `0x005b8dba` Jenkins-like signed-byte hash)
 *    AND a clean `CALL_ORIG()` fallback path (triggered for mid-function resume, strings >= 256 bytes,
 *    memory boundary cases, or when `sims_sample_override_set_force_orig(1)` is enabled in tests).
 */

#include "sims_guest_api.h"
#include <stdatomic.h>

static _Atomic uint64_t g_string_hash_fast_hits = 0;
static _Atomic uint64_t g_string_hash_orig_fallbacks = 0;
static _Atomic int      g_string_hash_force_orig = 0;

/* cdecl: uint32_t StringHash(const char* s) at VA 0x005b8dba */
SIMS_OVERRIDE_FN(sims_override_string_hash) {
    uint32_t esp = REG_ESP(ctx);

    if (atomic_load_explicit(&g_string_hash_force_orig, memory_order_relaxed) != 0
        || REG_RESUME_NEXT(ctx) != 0
        || !sims_mem_within(ctx, esp, 8u)) {
        atomic_fetch_add_explicit(&g_string_hash_orig_fallbacks, 1, memory_order_relaxed);
        CALL_ORIG();
        return;
    }

    uint32_t str_va = MEM_U32(ctx, esp + 4u);
    if (!sims_mem_within(ctx, str_va, 256u)) {
        atomic_fetch_add_explicit(&g_string_hash_orig_fallbacks, 1, memory_order_relaxed);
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
            atomic_fetch_add_explicit(&g_string_hash_fast_hits, 1, memory_order_relaxed);
            sims_ret_cdecl(ctx, res);
            return;
        }
        hash = (hash + (uint32_t)ch) * 0x401u;
        hash ^= (hash >> 6);
    }

    /* String length >= 255 bytes: fall back cleanly to original translated function. */
    atomic_fetch_add_explicit(&g_string_hash_orig_fallbacks, 1, memory_order_relaxed);
    CALL_ORIG();
}

static const sims_override_entry_t g_host_overrides[] = {
    { 0x005b8dbau, "sims_override_string_hash", sims_override_string_hash },
};

const sims_override_entry_t* sims_host_overrides_table(size_t* out_count) {
    if (out_count != NULL) {
        *out_count = sizeof(g_host_overrides) / sizeof(g_host_overrides[0]);
    }
    return g_host_overrides;
}

void sims_sample_override_set_force_orig(int force_orig) {
    atomic_store_explicit(&g_string_hash_force_orig, force_orig ? 1 : 0, memory_order_release);
}

void sims_sample_override_get_stats(sims_sample_override_stats_t* out) {
    if (out == NULL) {
        return;
    }
    out->fast_hits = atomic_load_explicit(&g_string_hash_fast_hits, memory_order_acquire);
    out->orig_fallbacks = atomic_load_explicit(&g_string_hash_orig_fallbacks, memory_order_acquire);
}

void sims_sample_override_reset_stats(void) {
    atomic_store_explicit(&g_string_hash_fast_hits, 0, memory_order_release);
    atomic_store_explicit(&g_string_hash_orig_fallbacks, 0, memory_order_release);
}
