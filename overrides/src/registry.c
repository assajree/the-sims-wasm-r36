/*
 * Centralized host-side C override registry, atomic hit/fallback telemetry,
 * and test `force_orig` controls (`overrides/src/registry.c`).
 */

#include "sims_guest_api.h"
#include "sims_shade_lut.h"

_Atomic uint64_t g_sims_ov_fast_hits[SIMS_OV_COUNT]      = { 0 };
_Atomic uint64_t g_sims_ov_orig_fallbacks[SIMS_OV_COUNT] = { 0 };
_Atomic int      g_sims_ov_force_orig[SIMS_OV_COUNT]     = { 0 };

SIMS_OVERRIDE_FN(sims_override_string_hash);
SIMS_OVERRIDE_FN(sims_override_sprite_shaded_unclipped);
SIMS_OVERRIDE_FN(sims_override_sprite_shaded_clipped);
SIMS_OVERRIDE_FN(sims_override_spr2_shaded_unclipped);
SIMS_OVERRIDE_FN(sims_override_sprite_pal16_unclipped);
SIMS_OVERRIDE_FN(sims_override_sprite_pal16_clipped);
SIMS_OVERRIDE_FN(sims_override_iso_zspan);
SIMS_OVERRIDE_FN(sims_override_iso_zspan_alpha_rev);
SIMS_OVERRIDE_FN(sims_override_rect_alpha_blend);
SIMS_OVERRIDE_FN(sims_override_dirty_rect_add);
SIMS_OVERRIDE_FN(sims_override_iso_zsprite_flipped_clipped);

static const sims_override_entry_t g_host_overrides[SIMS_OV_COUNT] = {
    { 0x005b8dbau, "sims_override_string_hash",            sims_override_string_hash },
    { 0x004b6f85u, "sims_override_sprite_shaded_unclipped", sims_override_sprite_shaded_unclipped },
    { 0x004b738du, "sims_override_sprite_shaded_clipped",   sims_override_sprite_shaded_clipped },
    { 0x004b7808u, "sims_override_spr2_shaded_unclipped",   sims_override_spr2_shaded_unclipped },
    { 0x0049f7a1u, "sims_override_sprite_pal16_unclipped",  sims_override_sprite_pal16_unclipped },
    { 0x0049fac2u, "sims_override_sprite_pal16_clipped",    sims_override_sprite_pal16_clipped },
    { 0x004bcef1u, "sims_override_iso_zspan",               sims_override_iso_zspan },
    { 0x004bd1e9u, "sims_override_iso_zspan_alpha_rev",     sims_override_iso_zspan_alpha_rev },
    { 0x0049911au, "sims_override_rect_alpha_blend",        sims_override_rect_alpha_blend },
    { 0x005cddcfu, "sims_override_dirty_rect_add",          sims_override_dirty_rect_add },
    { 0x004bd781u, "sims_override_iso_zsprite_flipped_clipped", sims_override_iso_zsprite_flipped_clipped },
};

const sims_override_entry_t* sims_host_overrides_table(size_t* out_count) {
    if (out_count != NULL) {
        *out_count = SIMS_OV_COUNT;
    }
    return g_host_overrides;
}

/* Backward-compatible M1 sample override accessors (`0x005b8dba`). */
void sims_sample_override_set_force_orig(int force_orig) {
    atomic_store_explicit(
        &g_sims_ov_force_orig[SIMS_OV_STRING_HASH],
        force_orig ? 1 : 0,
        memory_order_release
    );
}

void sims_sample_override_get_stats(sims_sample_override_stats_t* out) {
    if (out == NULL) {
        return;
    }
    out->fast_hits = atomic_load_explicit(
        &g_sims_ov_fast_hits[SIMS_OV_STRING_HASH],
        memory_order_acquire
    );
    out->orig_fallbacks = atomic_load_explicit(
        &g_sims_ov_orig_fallbacks[SIMS_OV_STRING_HASH],
        memory_order_acquire
    );
}

void sims_sample_override_reset_stats(void) {
    atomic_store_explicit(&g_sims_ov_fast_hits[SIMS_OV_STRING_HASH], 0u, memory_order_release);
    atomic_store_explicit(&g_sims_ov_orig_fallbacks[SIMS_OV_STRING_HASH], 0u, memory_order_release);
}

size_t sims_overrides_count(void) {
    return SIMS_OV_COUNT;
}

int sims_overrides_get_stat(size_t idx, sims_override_stat_entry_t* out) {
    if (idx >= SIMS_OV_COUNT || out == NULL) {
        return 0;
    }
    out->va = g_host_overrides[idx].va;
    out->name = g_host_overrides[idx].name;
    out->fast_hits = atomic_load_explicit(&g_sims_ov_fast_hits[idx], memory_order_acquire);
    out->orig_fallbacks = atomic_load_explicit(&g_sims_ov_orig_fallbacks[idx], memory_order_acquire);
    return 1;
}

void sims_overrides_reset_stats(void) {
    for (size_t i = 0; i < SIMS_OV_COUNT; ++i) {
        atomic_store_explicit(&g_sims_ov_fast_hits[i], 0u, memory_order_release);
        atomic_store_explicit(&g_sims_ov_orig_fallbacks[i], 0u, memory_order_release);
    }
}

void sims_overrides_set_force_orig(int force_orig) {
    int v = force_orig ? 1 : 0;
    for (size_t i = 0; i < SIMS_OV_COUNT; ++i) {
        atomic_store_explicit(&g_sims_ov_force_orig[i], v, memory_order_release);
    }
}

void sims_overrides_set_force_orig_va(uint32_t va, int force_orig) {
    int v = force_orig ? 1 : 0;
    for (size_t i = 0; i < SIMS_OV_COUNT; ++i) {
        if (g_host_overrides[i].va == va) {
            atomic_store_explicit(&g_sims_ov_force_orig[i], v, memory_order_release);
        }
    }
}
