/*
 * Zero-Software-Bounds-Check & Multi-Thread Shared-Memory Runtime Glue for `sims_guest.{x86_64,aarch64}.so`.
 *
 * Key design properties:
 *  - Guard-page hardware bounds checking (`WASM_RT_USE_MMAP=1`, `WASM_RT_MEMCHECK_GUARD_PAGES=1`)
 *    backed directly by Rust's process-wide 4 GiB+64 MiB `SharedGuestMemory` `mmap` region.
 *  - Chaining `SIGSEGV`/`SIGBUS` signal handler (`SA_SIGINFO | SA_NODEFER`) that ONLY catches
 *    faults inside the active wasm2c thread's `[mem_lo, mem_hi)` guard range, forwarding all
 *    other faults cleanly to Wasmtime or the previous signal handler (safe for in-process
 *    differential tests).
 *  - Multi-thread safe: each guest thread owns its own `w2c_simsguest` (16 register globals +
 *    `fpuControl` + private `funcref` table), while every thread's `wasm_rt_memory_t.data`
 *    aliases the single `SharedGuestMemory` base without allocating or freeing guest RAM.
 *  - Host-side C override linkage: `sims_guest.so` exports `sims_guest_register_override()` so
 *    `sims-r36h` can push compiled C override function pointers (`overrides/src/` C files) at load time.
 */

#define _GNU_SOURCE
#include "sims_types.h"
#include "sims_guest.h"
#include "sims_override_slots.h"

#include <pthread.h>
#include <setjmp.h>
#include <signal.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define SIMS_EXPORT __attribute__((visibility("default")))
#define SIMS_HIDDEN __attribute__((visibility("hidden")))

#define SIMS_GUEST_ABI_VERSION  1u
#define SIMS_EXEC_OK            0
#define SIMS_EXEC_HOST_ERROR    (-1)
#define SIMS_LONGJMP_HOST_ERROR 0x4000
#define SIMS_WASM_PAGE_SIZE     65536u
#define SIMS_MAX_PAGES          32768u

/* Host callback table registered per guest thread by `crates/native-host/src/wasm2c_backend.rs`. */
typedef struct sims_host_callbacks {
    int32_t  (*dispatch)(void* thread_user_data, uint32_t slot);
    int32_t  (*block_trace)(void* thread_user_data, uint32_t guest_va);
    uint32_t (*native_kernel)(void* thread_user_data, uint32_t op, uint32_t a0, uint32_t a1, uint32_t a2);
    int32_t  (*grow_memory)(void* thread_user_data, uint64_t new_bytes);
} sims_host_callbacks_t;

/* Per-thread `env` instance passed to `wasm2c_simsguest_instantiate`.
 * `ctx` MUST remain the first field so patched guest functions can cast
 * `(sims_guest_ctx_t*)instance->w2c_env_instance` with zero pointer arithmetic.
 */
struct w2c_env {
    sims_guest_ctx_t        ctx;
    wasm_rt_memory_t        mem;
    wasm_rt_funcref_table_t table;
    sims_host_callbacks_t   callbacks;
    void*                   thread_user_data;
};

typedef struct sims_guest_thread {
    struct w2c_env env;
    w2c_simsguest  inst;
} sims_guest_thread_t;

/* ============================================================================
 * Host-Side C Override Function Pointer Table (0-FFI Direct Dispatch)
 * ============================================================================ */

SIMS_HIDDEN sims_override_fn_t g_sims_overrides[
    SIMS_OVERRIDE_SLOT_COUNT > 0 ? SIMS_OVERRIDE_SLOT_COUNT : 1
] = { NULL };

SIMS_EXPORT uint32_t sims_guest_abi_version(void) {
    return SIMS_GUEST_ABI_VERSION;
}

SIMS_EXPORT uint32_t sims_guest_override_slot_count(void) {
    return SIMS_OVERRIDE_SLOT_COUNT;
}

SIMS_EXPORT uint32_t sims_guest_override_slot_va(uint32_t slot_idx) {
#if SIMS_OVERRIDE_SLOT_COUNT > 0
    if (slot_idx < SIMS_OVERRIDE_SLOT_COUNT) {
        return g_sims_override_vas[slot_idx];
    }
#else
    (void)slot_idx;
#endif
    return 0u;
}

SIMS_EXPORT int32_t sims_guest_register_override(uint32_t guest_va, sims_override_fn_t fn) {
#if SIMS_OVERRIDE_SLOT_COUNT > 0
    for (uint32_t i = 0; i < SIMS_OVERRIDE_SLOT_COUNT; ++i) {
        if (g_sims_override_vas[i] == guest_va) {
            __atomic_store_n(&g_sims_overrides[i], fn, __ATOMIC_RELEASE);
            return 1;
        }
    }
#else
    (void)guest_va;
    (void)fn;
#endif
    return 0;
}

SIMS_EXPORT void sims_guest_clear_overrides(void) {
#if SIMS_OVERRIDE_SLOT_COUNT > 0
    for (uint32_t i = 0; i < SIMS_OVERRIDE_SLOT_COUNT; ++i) {
        __atomic_store_n(&g_sims_overrides[i], NULL, __ATOMIC_RELEASE);
    }
#endif
}

/* ============================================================================
 * Chaining Guard-Page Signal Handler & Nested Per-Thread Unwind (`sigsetjmp`)
 * ============================================================================ */

static pthread_once_t   g_init_once = PTHREAD_ONCE_INIT;
static bool             g_runtime_initialized = false;
static struct sigaction g_prev_sigsegv;
static struct sigaction g_prev_sigbus;

static _Thread_local sigjmp_buf* t_unwind_buf = NULL;
static _Thread_local uintptr_t   t_mem_lo = 0;
static _Thread_local uintptr_t   t_mem_hi = 0;

static void sims_trap_signal_handler(int sig, siginfo_t* si, void* uctx) {
    uintptr_t fault = (uintptr_t)(si != NULL ? si->si_addr : NULL);
    if (t_unwind_buf != NULL && fault >= t_mem_lo && fault < t_mem_hi) {
        siglongjmp(*t_unwind_buf, (int)WASM_RT_TRAP_OOB);
    }

    struct sigaction* prev = (sig == SIGBUS) ? &g_prev_sigbus : &g_prev_sigsegv;
    if ((prev->sa_flags & SA_SIGINFO) != 0) {
        if (prev->sa_sigaction != NULL) {
            prev->sa_sigaction(sig, si, uctx);
            return;
        }
    } else if (prev->sa_handler != SIG_DFL && prev->sa_handler != SIG_IGN && prev->sa_handler != NULL) {
        prev->sa_handler(sig);
        return;
    }

    signal(sig, SIG_DFL);
    raise(sig);
}

static void sims_install_signals_once(void) {
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    /* SA_NODEFER lets us use zero-syscall `sigsetjmp(buf, 0)` without leaving SIGSEGV blocked. */
    sa.sa_flags = SA_SIGINFO | SA_NODEFER;
    sigemptyset(&sa.sa_mask);
    sa.sa_sigaction = sims_trap_signal_handler;

    if (sigaction(SIGSEGV, &sa, &g_prev_sigsegv) != 0) {
        perror("[wasm2c] sigaction(SIGSEGV) failed");
        abort();
    }
    if (sigaction(SIGBUS, &sa, &g_prev_sigbus) != 0) {
        perror("[wasm2c] sigaction(SIGBUS) failed");
        abort();
    }
    g_runtime_initialized = true;
}

SIMS_EXPORT int32_t sims_guest_global_init(uint8_t* shared_mem_base, size_t reserved_total) {
    (void)shared_mem_base;
    (void)reserved_total;
    pthread_once(&g_init_once, sims_install_signals_once);
    return g_runtime_initialized ? 0 : -1;
}

/* ============================================================================
 * Minimal `wasm-rt` Implementation (Shared-Memory + Funcref Table + Traps)
 * ============================================================================ */

SIMS_HIDDEN bool wasm_rt_is_initialized(void) {
    return g_runtime_initialized;
}

SIMS_HIDDEN void wasm_rt_init(void) {
    pthread_once(&g_init_once, sims_install_signals_once);
}

SIMS_HIDDEN void wasm_rt_free(void) {}
SIMS_HIDDEN void wasm_rt_init_thread(void) {}
SIMS_HIDDEN void wasm_rt_free_thread(void) {}

SIMS_HIDDEN void wasm_rt_trap(wasm_rt_trap_t code) {
    int c = (code == WASM_RT_TRAP_NONE) ? (int)WASM_RT_TRAP_UNREACHABLE : (int)code;
    if (t_unwind_buf != NULL) {
        siglongjmp(*t_unwind_buf, c);
    }
    fprintf(stderr, "[wasm2c] fatal trap outside active execution frame: code=%d\n", c);
    abort();
}

static void sims_unwind_host_error(void) {
    if (t_unwind_buf != NULL) {
        siglongjmp(*t_unwind_buf, SIMS_LONGJMP_HOST_ERROR);
    }
    fprintf(stderr, "[wasm2c] fatal host error outside active execution frame\n");
    abort();
}

/* Memory operations: Rust's `SharedGuestMemory` owns the single 4 GiB `mmap`. */
SIMS_HIDDEN void wasm_rt_allocate_memory(
    wasm_rt_memory_t* memory,
    uint64_t initial_pages,
    uint64_t max_pages,
    bool is64,
    uint32_t page_size
) {
    (void)memory;
    (void)initial_pages;
    (void)max_pages;
    (void)is64;
    (void)page_size;
    fprintf(stderr, "[wasm2c] unexpected wasm_rt_allocate_memory (memory must be imported)\n");
    abort();
}

SIMS_HIDDEN uint64_t wasm_rt_grow_memory(wasm_rt_memory_t* memory, uint64_t delta_pages) {
    /* Recover enclosing `struct w2c_env` and read live shared committed bytes so
     * another thread's growth can never cause a stale-page shrink here.
     */
    struct w2c_env* env = (struct w2c_env*)((uint8_t*)memory - offsetof(struct w2c_env, mem));
    uint64_t page_size = (uint64_t)memory->page_size;
    size_t cur_committed = (env->ctx.mem_committed != NULL)
        ? __atomic_load_n(env->ctx.mem_committed, __ATOMIC_ACQUIRE)
        : (size_t)memory->size;
    uint64_t old_pages = (uint64_t)cur_committed / page_size;
    memory->size = (uint64_t)cur_committed;
    memory->pages = old_pages;

    if (delta_pages == 0) {
        return old_pages;
    }
    if (delta_pages > memory->max_pages || old_pages > memory->max_pages - delta_pages) {
        return UINT64_MAX;
    }
    uint64_t new_pages = old_pages + delta_pages;
    uint64_t new_bytes = new_pages * page_size;

    if (env->callbacks.grow_memory == NULL) {
        return UINT64_MAX;
    }
    sigjmp_buf* saved_buf = t_unwind_buf;
    t_unwind_buf = NULL;
    int32_t grow_rc = env->callbacks.grow_memory(env->thread_user_data, new_bytes);
    t_unwind_buf = saved_buf;
    if (grow_rc != 0) {
        return UINT64_MAX;
    }

    size_t actual_committed = (env->ctx.mem_committed != NULL)
        ? __atomic_load_n(env->ctx.mem_committed, __ATOMIC_ACQUIRE)
        : (size_t)new_bytes;
    if ((uint64_t)actual_committed < new_bytes) {
        actual_committed = (size_t)new_bytes;
    }
    memory->size = (uint64_t)actual_committed;
    memory->pages = (uint64_t)actual_committed / page_size;
    return old_pages;
}

SIMS_HIDDEN void wasm_rt_free_memory(wasm_rt_memory_t* memory) {
    /* Never munmap Rust's SharedGuestMemory here. */
    (void)memory;
}

/* Funcref table ops from WABT's `wasm-rt-impl-tableops.inc`. */
#define WASM_RT_TABLE_OPS_FUNCREF
#include "wasm-rt-impl-tableops.inc"
#undef WASM_RT_TABLE_OPS_FUNCREF

/* ============================================================================
 * Imported `env.*` Bindings Called Directly by Generated `wasm2c` Shards
 * ============================================================================ */

SIMS_HIDDEN wasm_rt_memory_t* w2c_env_memory(struct w2c_env* env) {
    return &env->mem;
}

SIMS_HIDDEN wasm_rt_funcref_table_t* w2c_env_table(struct w2c_env* env) {
    return &env->table;
}

SIMS_HIDDEN void w2c_env_dispatch(struct w2c_env* env, u32 slot) {
    /* Suspend guard-page longjmp while Rust host frames are active on the C stack. */
    sigjmp_buf* saved_buf = t_unwind_buf;
    t_unwind_buf = NULL;
    int32_t rc = env->callbacks.dispatch(env->thread_user_data, slot);
    t_unwind_buf = saved_buf;
    if (__builtin_expect(rc != 0, 0)) {
        sims_unwind_host_error();
    }
}

SIMS_HIDDEN void w2c_env_blockTrace(struct w2c_env* env, u32 guest_va) {
    sigjmp_buf* saved_buf = t_unwind_buf;
    t_unwind_buf = NULL;
    int32_t rc = env->callbacks.block_trace(env->thread_user_data, guest_va);
    t_unwind_buf = saved_buf;
    if (__builtin_expect(rc != 0, 0)) {
        sims_unwind_host_error();
    }
}

SIMS_HIDDEN u32 w2c_env_nativeKernel(struct w2c_env* env, u32 op, u32 a0, u32 a1, u32 a2) {
    sigjmp_buf* saved_buf = t_unwind_buf;
    t_unwind_buf = NULL;
    u32 ret = env->callbacks.native_kernel(env->thread_user_data, op, a0, a1, a2);
    t_unwind_buf = saved_buf;
    return ret;
}

/* ============================================================================
 * Per-Thread Lifecycle & Execution API
 * ============================================================================ */

static void sims_call_guest_trampoline(sims_guest_instance_t instance, uint32_t guest_va) {
    w2c_simsguest_runAt((w2c_simsguest*)instance, guest_va);
}

SIMS_EXPORT sims_guest_thread_t* sims_guest_thread_create(
    uint8_t* shared_mem_base,
    size_t reserved_total,
    const volatile size_t* committed_ptr,
    uint32_t table_len,
    uint32_t trap_slot,
    const uint32_t* alias_pairs,
    uint32_t alias_count,
    const int32_t init_regs[16],
    uint32_t thread_id,
    void* thread_user_data,
    const sims_host_callbacks_t* callbacks
) {
    pthread_once(&g_init_once, sims_install_signals_once);
    if (shared_mem_base == NULL || committed_ptr == NULL || callbacks == NULL) {
        return NULL;
    }

    sims_guest_thread_t* t = (sims_guest_thread_t*)calloc(1, sizeof(sims_guest_thread_t));
    if (t == NULL) {
        return NULL;
    }

    size_t committed = __atomic_load_n(committed_ptr, __ATOMIC_ACQUIRE);
    t->env.mem.data = shared_mem_base;
    t->env.mem.data_end = shared_mem_base + reserved_total;
    t->env.mem.page_size = SIMS_WASM_PAGE_SIZE;
    t->env.mem.pages = (uint64_t)(committed / SIMS_WASM_PAGE_SIZE);
    t->env.mem.max_pages = SIMS_MAX_PAGES;
    t->env.mem.size = (uint64_t)committed;
    t->env.mem.is64 = false;

    t->env.callbacks = *callbacks;
    t->env.thread_user_data = thread_user_data;

    wasm_rt_allocate_funcref_table(&t->env.table, table_len, UINT32_MAX);
    if (t->env.table.data == NULL) {
        free(t);
        return NULL;
    }

    wasm2c_simsguest_instantiate(&t->inst, &t->env);

    /* Wire trap slot 0 and IAT/API import aliases matching `linker.rs::attach_imports`. */
    if (trap_slot < t->env.table.size) {
        t->env.table.data[0] = t->env.table.data[trap_slot];
    }
    if (alias_pairs != NULL) {
        for (uint32_t i = 0; i < alias_count; ++i) {
            uint32_t dest = alias_pairs[i * 2u];
            uint32_t src = alias_pairs[i * 2u + 1u];
            if (dest < t->env.table.size && src < t->env.table.size) {
                t->env.table.data[dest] = t->env.table.data[src];
            }
        }
    }

    /* Bind direct pointers to the 16 register globals + fpuControl. */
    sims_guest_ctx_t* ctx = &t->env.ctx;
    ctx->mem_base = shared_mem_base;
    ctx->mem_committed = committed_ptr;
    ctx->regs[SIMS_REG_EAX]           = w2c_simsguest_eax(&t->inst);
    ctx->regs[SIMS_REG_ECX]           = w2c_simsguest_ecx(&t->inst);
    ctx->regs[SIMS_REG_EDX]           = w2c_simsguest_edx(&t->inst);
    ctx->regs[SIMS_REG_EBX]           = w2c_simsguest_ebx(&t->inst);
    ctx->regs[SIMS_REG_ESP]           = w2c_simsguest_esp(&t->inst);
    ctx->regs[SIMS_REG_EBP]           = w2c_simsguest_ebp(&t->inst);
    ctx->regs[SIMS_REG_ESI]           = w2c_simsguest_esi(&t->inst);
    ctx->regs[SIMS_REG_EDI]           = w2c_simsguest_edi(&t->inst);
    ctx->regs[SIMS_REG_FLAGS]         = w2c_simsguest_flags(&t->inst);
    ctx->regs[SIMS_REG_FP_TOP]        = w2c_simsguest_fp_top(&t->inst);
    ctx->regs[SIMS_REG_FP_STATUS]     = w2c_simsguest_fp_status(&t->inst);
    ctx->regs[SIMS_REG_TRAP_VA]       = w2c_simsguest_trap_va(&t->inst);
    ctx->regs[SIMS_REG_CALL_TARGET]   = w2c_simsguest_call_target(&t->inst);
    ctx->regs[SIMS_REG_RESUME_NEXT]   = w2c_simsguest_resume_next(&t->inst);
    ctx->regs[SIMS_REG_ACTUAL_RETURN] = w2c_simsguest_actual_return(&t->inst);
    ctx->regs[SIMS_REG_TEB_BASE]      = w2c_simsguest_teb_base(&t->inst);
    ctx->fpu_control                  = w2c_simsguest_fpuControl(&t->inst);
    ctx->guest_instance               = (sims_guest_instance_t)&t->inst;
    ctx->call_guest                   = sims_call_guest_trampoline;
    ctx->thread_id                    = thread_id;

    if (init_regs != NULL) {
        for (int i = 0; i < SIMS_REG_COUNT; ++i) {
            *ctx->regs[i] = (uint32_t)init_regs[i];
        }
    }

    return t;
}

SIMS_EXPORT void sims_guest_thread_destroy(sims_guest_thread_t* t) {
    if (t == NULL) {
        return;
    }
    wasm2c_simsguest_free(&t->inst);
    wasm_rt_free_funcref_table(&t->env.table);
    free(t);
}

SIMS_EXPORT void sims_guest_thread_sync_memory(sims_guest_thread_t* t, size_t committed_bytes) {
    if (t == NULL) {
        return;
    }
    t->env.mem.size = (uint64_t)committed_bytes;
    t->env.mem.pages = (uint64_t)(committed_bytes / SIMS_WASM_PAGE_SIZE);
}

SIMS_EXPORT sims_guest_ctx_t* sims_guest_thread_get_ctx(sims_guest_thread_t* t) {
    return (t != NULL) ? &t->env.ctx : NULL;
}

SIMS_EXPORT int32_t sims_guest_run(sims_guest_thread_t* t, uint32_t entry_va) {
    sigjmp_buf* prev_buf = t_unwind_buf;
    uintptr_t   prev_lo = t_mem_lo;
    uintptr_t   prev_hi = t_mem_hi;
    sigjmp_buf  local_buf;

    t_unwind_buf = &local_buf;
    t_mem_lo = (uintptr_t)t->env.mem.data;
    t_mem_hi = (uintptr_t)t->env.mem.data_end;

    int trap = sigsetjmp(local_buf, 0);
    int32_t rc = SIMS_EXEC_OK;
    if (trap == 0) {
        w2c_simsguest_run(&t->inst, entry_va);
    } else if (trap == SIMS_LONGJMP_HOST_ERROR) {
        rc = SIMS_EXEC_HOST_ERROR;
    } else {
        rc = (int32_t)trap;
    }

    t_unwind_buf = prev_buf;
    t_mem_lo = prev_lo;
    t_mem_hi = prev_hi;
    return rc;
}

SIMS_EXPORT int32_t sims_guest_run_at(sims_guest_thread_t* t, uint32_t func_va) {
    sigjmp_buf* prev_buf = t_unwind_buf;
    uintptr_t   prev_lo = t_mem_lo;
    uintptr_t   prev_hi = t_mem_hi;
    sigjmp_buf  local_buf;

    t_unwind_buf = &local_buf;
    t_mem_lo = (uintptr_t)t->env.mem.data;
    t_mem_hi = (uintptr_t)t->env.mem.data_end;

    int trap = sigsetjmp(local_buf, 0);
    int32_t rc = SIMS_EXEC_OK;
    if (trap == 0) {
        w2c_simsguest_runAt(&t->inst, func_va);
    } else if (trap == SIMS_LONGJMP_HOST_ERROR) {
        rc = SIMS_EXEC_HOST_ERROR;
    } else {
        rc = (int32_t)trap;
    }

    t_unwind_buf = prev_buf;
    t_mem_lo = prev_lo;
    t_mem_hi = prev_hi;
    return rc;
}

SIMS_EXPORT const char* sims_guest_trap_str(int32_t code) {
    if (code == SIMS_EXEC_OK) {
        return "ok";
    }
    if (code == SIMS_EXEC_HOST_ERROR) {
        return "host error";
    }
    switch ((wasm_rt_trap_t)code) {
        case WASM_RT_TRAP_OOB:                return "out-of-bounds memory or table access";
        case WASM_RT_TRAP_INT_OVERFLOW:       return "integer overflow";
        case WASM_RT_TRAP_DIV_BY_ZERO:        return "integer divide by zero";
        case WASM_RT_TRAP_INVALID_CONVERSION: return "invalid float-to-int conversion";
        case WASM_RT_TRAP_UNREACHABLE:        return "unreachable executed";
        case WASM_RT_TRAP_CALL_INDIRECT:      return "invalid call_indirect";
        case WASM_RT_TRAP_UNCAUGHT_EXCEPTION: return "uncaught exception";
        case WASM_RT_TRAP_UNALIGNED:          return "unaligned atomic access";
        case WASM_RT_TRAP_NULL_REF:           return "null reference";
        default:                              return "unknown wasm2c trap";
    }
}
