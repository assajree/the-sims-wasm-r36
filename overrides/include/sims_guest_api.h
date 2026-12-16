#ifndef SIMS_GUEST_API_H
#define SIMS_GUEST_API_H

#include "sims_types.h"
#include <string.h>

/* Current committed guest memory size in bytes (acquire-synchronized with Rust AtomicUsize). */
#define SIMS_MEM_LEN(ctx) ((size_t)__atomic_load_n((ctx)->mem_committed, __ATOMIC_ACQUIRE))

/* Bounds-check helper for safe unaligned access without triggering SIGSEGV. */
static inline int sims_mem_within(const sims_guest_ctx_t* ctx, uint32_t addr, uint32_t len) {
    uint64_t end = (uint64_t)addr + (uint64_t)len;
    return end <= (uint64_t)SIMS_MEM_LEN(ctx);
}

/* Raw host pointer to guest virtual address `addr`. */
#define MEM_PTR(ctx, addr) ((void*)((ctx)->mem_base + (uint32_t)(addr)))
#define MEM_U8(ctx, addr)  (*(uint8_t*)((ctx)->mem_base + (uint32_t)(addr)))
#define MEM_S8(ctx, addr)  (*(int8_t*)((ctx)->mem_base + (uint32_t)(addr)))

/* Unaligned-safe little-endian memory helpers (compiles to a single load/store on ARM64/x86_64). */
static inline uint16_t sims_mem_read_u16(const sims_guest_ctx_t* ctx, uint32_t addr) {
    uint16_t v;
    memcpy(&v, ctx->mem_base + addr, sizeof(v));
    return v;
}
static inline void sims_mem_write_u16(sims_guest_ctx_t* ctx, uint32_t addr, uint16_t v) {
    memcpy(ctx->mem_base + addr, &v, sizeof(v));
}
static inline uint32_t sims_mem_read_u32(const sims_guest_ctx_t* ctx, uint32_t addr) {
    uint32_t v;
    memcpy(&v, ctx->mem_base + addr, sizeof(v));
    return v;
}
static inline void sims_mem_write_u32(sims_guest_ctx_t* ctx, uint32_t addr, uint32_t v) {
    memcpy(ctx->mem_base + addr, &v, sizeof(v));
}

#define MEM_U16(ctx, addr)           sims_mem_read_u16((ctx), (uint32_t)(addr))
#define MEM_SET_U16(ctx, addr, val)  sims_mem_write_u16((ctx), (uint32_t)(addr), (uint16_t)(val))
#define MEM_U32(ctx, addr)           sims_mem_read_u32((ctx), (uint32_t)(addr))
#define MEM_SET_U32(ctx, addr, val)  sims_mem_write_u32((ctx), (uint32_t)(addr), (uint32_t)(val))
#define MEM_S16(ctx, addr)           ((int16_t)sims_mem_read_u16((ctx), (uint32_t)(addr)))
#define MEM_S32(ctx, addr)           ((int32_t)sims_mem_read_u32((ctx), (uint32_t)(addr)))

/* Direct lvalue register accessors (1-load/1-store into per-thread `w2c_sims_guest`). */
#define REG_EAX(ctx)           (*(ctx)->regs[SIMS_REG_EAX])
#define REG_ECX(ctx)           (*(ctx)->regs[SIMS_REG_ECX])
#define REG_EDX(ctx)           (*(ctx)->regs[SIMS_REG_EDX])
#define REG_EBX(ctx)           (*(ctx)->regs[SIMS_REG_EBX])
#define REG_ESP(ctx)           (*(ctx)->regs[SIMS_REG_ESP])
#define REG_EBP(ctx)           (*(ctx)->regs[SIMS_REG_EBP])
#define REG_ESI(ctx)           (*(ctx)->regs[SIMS_REG_ESI])
#define REG_EDI(ctx)           (*(ctx)->regs[SIMS_REG_EDI])
#define REG_FLAGS(ctx)         (*(ctx)->regs[SIMS_REG_FLAGS])
#define REG_FP_TOP(ctx)        (*(ctx)->regs[SIMS_REG_FP_TOP])
#define REG_FP_STATUS(ctx)     (*(ctx)->regs[SIMS_REG_FP_STATUS])
#define REG_TRAP_VA(ctx)       (*(ctx)->regs[SIMS_REG_TRAP_VA])
#define REG_CALL_TARGET(ctx)   (*(ctx)->regs[SIMS_REG_CALL_TARGET])
#define REG_RESUME_NEXT(ctx)   (*(ctx)->regs[SIMS_REG_RESUME_NEXT])
#define REG_ACTUAL_RETURN(ctx) (*(ctx)->regs[SIMS_REG_ACTUAL_RETURN])
#define REG_TEB_BASE(ctx)      (*(ctx)->regs[SIMS_REG_TEB_BASE])

/* Invoke the original translated guest function for the currently executing override.
 * Requires parameter names `(sims_guest_ctx_t* ctx, sims_orig_fn_t orig_fn)` (use SIMS_OVERRIDE_FN).
 */
#define CALL_ORIG() do { \
    orig_fn((ctx)->guest_instance); \
} while (0)

/* Invoke any translated guest function at virtual address `va` (`runAt(va)`).
 * Caller is responsible for setting up the x86 stack/registers according to the target's ABI.
 */
#define CALL_GUEST(va) do { \
    (ctx)->call_guest((ctx)->guest_instance, (uint32_t)(va)); \
} while (0)

/* Helper macro to declare/define an override with standard `(ctx, orig_fn)` parameter names. */
#define SIMS_OVERRIDE_FN(name) void name(sims_guest_ctx_t* ctx, sims_orig_fn_t orig_fn)

/* Standard x86 cdecl return epilogue: pop return address into ACTUAL_RETURN and set EAX. */
static inline void sims_ret_cdecl(sims_guest_ctx_t* ctx, uint32_t eax_val) {
    uint32_t esp = REG_ESP(ctx);
    REG_EAX(ctx) = eax_val;
    REG_ACTUAL_RETURN(ctx) = MEM_U32(ctx, esp);
    REG_ESP(ctx) = esp + 4u;
}

/* Void x86 cdecl return epilogue: pop return address into ACTUAL_RETURN without altering EAX. */
static inline void sims_ret_cdecl_void(sims_guest_ctx_t* ctx) {
    uint32_t esp = REG_ESP(ctx);
    REG_ACTUAL_RETURN(ctx) = MEM_U32(ctx, esp);
    REG_ESP(ctx) = esp + 4u;
}

/* Standard x86 stdcall/thiscall return epilogue: pop return address + `pop_bytes` stack args. */
static inline void sims_ret_stdcall(sims_guest_ctx_t* ctx, uint32_t eax_val, uint32_t pop_bytes) {
    uint32_t esp = REG_ESP(ctx);
    REG_EAX(ctx) = eax_val;
    REG_ACTUAL_RETURN(ctx) = MEM_U32(ctx, esp);
    REG_ESP(ctx) = esp + 4u + pop_bytes;
}

#endif /* SIMS_GUEST_API_H */
