#ifndef SIMS_TYPES_H
#define SIMS_TYPES_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* x86 / WASM guest register global indices (matches crates/native-host/src/linker.rs REGISTER_NAMES). */
enum SimsRegIndex {
    SIMS_REG_EAX           = 0,
    SIMS_REG_ECX           = 1,
    SIMS_REG_EDX           = 2,
    SIMS_REG_EBX           = 3,
    SIMS_REG_ESP           = 4,
    SIMS_REG_EBP           = 5,
    SIMS_REG_ESI           = 6,
    SIMS_REG_EDI           = 7,
    SIMS_REG_FLAGS         = 8,
    SIMS_REG_FP_TOP        = 9,
    SIMS_REG_FP_STATUS     = 10,
    SIMS_REG_TRAP_VA       = 11,
    SIMS_REG_CALL_TARGET   = 12,
    SIMS_REG_RESUME_NEXT   = 13,
    SIMS_REG_ACTUAL_RETURN = 14,
    SIMS_REG_TEB_BASE      = 15,
    SIMS_REG_COUNT         = 16
};

/* EFLAGS bitmasks (x86 layout). */
#define SIMS_FLAG_CF 0x00000001u
#define SIMS_FLAG_PF 0x00000004u
#define SIMS_FLAG_ZF 0x00000040u
#define SIMS_FLAG_SF 0x00000080u
#define SIMS_FLAG_DF 0x00000400u
#define SIMS_FLAG_OF 0x00000800u

/* Opaque handle to the per-thread wasm2c guest module instance (`w2c_sims_guest*`). */
typedef void* sims_guest_instance_t;

/* Direct pointer to the original translated guest function (`w2c_sims_guest_f<N>__orig`). */
typedef void (*sims_orig_fn_t)(sims_guest_instance_t instance);

/* Callback into the guest module to invoke any translated guest function VA (`runAt(va)`). */
typedef void (*sims_call_guest_fn_t)(sims_guest_instance_t instance, uint32_t guest_va);

/* Per-thread execution context passed to every host-side C override function.
 * All pointers refer directly to the active thread's `w2c_sims_guest` instance and
 * the process-wide `SharedGuestMemory` `mmap` backing (0-FFI, zero copies).
 */
typedef struct sims_guest_ctx {
    uint8_t*               mem_base;              /* Base pointer of SharedGuestMemory (4 GiB mmap) */
    const volatile size_t* mem_committed;         /* Pointer to live committed byte length */
    uint32_t*              regs[SIMS_REG_COUNT];  /* Direct pointers to thread's 16 register globals */
    uint32_t*              fpu_control;           /* Direct pointer to thread's fpuControl global (may be NULL) */
    sims_guest_instance_t  guest_instance;        /* Opaque `w2c_sims_guest*` for CALL_ORIG / CALL_GUEST */
    sims_call_guest_fn_t   call_guest;            /* Invokes `w2c_sims_guest_runAt(guest_instance, va)` */
    uint32_t               thread_id;             /* Win32 guest thread ID */
} sims_guest_ctx_t;

/* Signature of every host-side C override function. */
typedef void (*sims_override_fn_t)(sims_guest_ctx_t* ctx, sims_orig_fn_t orig_fn);

/* Host-side registry table entry compiled into `sims-r36h` and pushed into `sims_guest.so` at load time. */
typedef struct sims_override_entry {
    uint32_t           va;
    const char*        name;
    sims_override_fn_t fn;
} sims_override_entry_t;

/* Diagnostics for the Milestone 1 sample override (`0x005b8dba` StringHash). */
typedef struct sims_sample_override_stats {
    uint64_t fast_hits;
    uint64_t orig_fallbacks;
} sims_sample_override_stats_t;

/* Slot indices into centralized override counters (`overrides/src/registry.c`). */
enum SimsOverrideSlotId {
    SIMS_OV_STRING_HASH            = 0,
    SIMS_OV_SPRITE_SHADED_UNCLIP   = 1,
    SIMS_OV_SPRITE_SHADED_CLIP     = 2,
    SIMS_OV_SPR2_SHADED_UNCLIP     = 3,
    SIMS_OV_SPRITE_PAL16_UNCLIP    = 4,
    SIMS_OV_SPRITE_PAL16_CLIP      = 5,
    SIMS_OV_ISO_ZSPAN              = 6,
    SIMS_OV_ISO_ZSPAN_ALPHA_REV    = 7,
    SIMS_OV_RECT_ALPHA_BLEND       = 8,
    SIMS_OV_DIRTY_RECT_ADD         = 9,
    SIMS_OV_ISO_ZSPRITE_FLIP_CLIP  = 10,
    SIMS_OV_COUNT                  = 11
};

/* Per-override runtime diagnostics. */
typedef struct sims_override_stat_entry {
    uint32_t    va;
    const char* name;
    uint64_t    fast_hits;
    uint64_t    orig_fallbacks;
} sims_override_stat_entry_t;

/* Exported by host-side `overrides/src/` (linked into `sims-r36h`). */
const sims_override_entry_t* sims_host_overrides_table(size_t* out_count);
void sims_sample_override_set_force_orig(int force_orig);
void sims_sample_override_get_stats(sims_sample_override_stats_t* out);
void sims_sample_override_reset_stats(void);

size_t sims_overrides_count(void);
int    sims_overrides_get_stat(size_t idx, sims_override_stat_entry_t* out);
void   sims_overrides_reset_stats(void);
void   sims_overrides_set_force_orig(int force_orig);
void   sims_overrides_set_force_orig_va(uint32_t va, int force_orig);

#ifdef __cplusplus
}
#endif

#endif /* SIMS_TYPES_H */
