# Dual-Backend Sharded `wasm2c` (`.so`) & Host-Side C Overrides Runbook

Reference notes from Milestone 1 (`885ac4d`) for building, linking, and maintaining a sharded `wasm2c` shared library alongside Wasmtime `.cwasm` on Linux x86_64 and R36H ARM64 (`Kernel 4.4.189`).

## 1. Debian 12 WABT Toolchain & Sharded `.so` Build
- **Debian 12 WABT version trap**: Bookworm `apt` ships `wabt 1.0.32-1` (no `--num-outputs` flag), and `wabt-1.0.36-ubuntu-20.04` requires `libcrypto.so.1.1` (absent on Debian 12, which ships OpenSSL 3). Install **`wabt-1.0.42-linux-x64.tar.gz`** in `docker/Dockerfile.aarch64` alongside `clang` and `python3`.
- **256-Shard compilation & L1I budget**: Split the guest module with `wasm2c --num-outputs=256 -n simsguest`, compile all shards in parallel with **`clang -O2 -fPIC -fvisibility=hidden`** (`--target=aarch64-linux-gnu -mcpu=cortex-a35` for ARM64 — **never `-O3`**, which bloats `.text` and causes L1I cache thrashing on Cortex-A35), and link with `ld.lld -shared` (`42 MiB` `.so` vs `79 MiB` `.cwasm`, max `GLIBC_2.34`, `0` ARMv8.1 LSE instructions).
- Cache all 256 `.o` files per arch under `build_cache/wasm2c_obj/<arch>/` so editing a hook takes `~8s` (2 objects + relink).

## 2. Guard-Page Signal Handler & Wasmtime Coexistence
- Enforce hardware bounds checks at compile time via `-DWASM_RT_USE_MMAP=1 -DWASM_RT_MEMCHECK_GUARD_PAGES=1 -DWASM_RT_USE_SEGUE=0 -DWASM_RT_STACK_EXHAUSTION_HANDLER=1` over Rust's `4 GiB + 64 MiB` `SharedGuestMemory` `mmap` (`initial` `mprotect` `PROT_READ | PROT_WRITE`, rest `PROT_NONE`).
- Load `sims_guest.<arch>.so` with `dlopen(..., RTLD_NOW | RTLD_LOCAL | RTLD_NODELETE)` so the installed signal handler can never be unmapped while the process (or unit test binary) stays alive.
- Install `SIGSEGV` and `SIGBUS` handlers with **`SA_SIGINFO | SA_NODEFER`** (required for zero-syscall `sigsetjmp(buf, 0)`) and **chain** to `g_prev_sigsegv` / `g_prev_sigbus` whenever `t_unwind_buf == NULL` or `fault` is outside `[t_mem_lo, t_mem_hi)` so Wasmtime guard-page faults in in-process differential tests work undisturbed.

## 3. Critical `wasm2c` Runtime Invariants (Bugs Never to Re-introduce)
1. **Nested re-entrant host-error isolation**: Never store a single shared `host_error_pending` flag on `w2c_env` across nested `run_at` calls — if an inner callback fails and returns `SIMS_EXEC_HOST_ERROR` (`-1`), and the outer callback recovers, a stale flag will overwrite an outer hardware `WASM_RT_TRAP_OOB` (`1`). Pass a dedicated **`SIMS_LONGJMP_HOST_ERROR` (`0x4000`)** code directly through `siglongjmp`.
2. **Suspend `t_unwind_buf` across Rust callbacks**: Always save and clear `t_unwind_buf = NULL` before invoking every Rust callback (`dispatch`, `blockTrace`, `nativeKernel`, `wasm_rt_grow_memory`) and restore it on return so `siglongjmp` can never unwind across active Rust `Drop` / `MutexGuard` stack frames. Return error codes normally from `catch_unwind`-guarded Rust callbacks and `siglongjmp` only on the C side.
3. **Multi-thread live `mem_committed` sync**: In `wasm_rt_grow_memory` and `SIMS_MEM_LEN(ctx)`, read `ctx->mem_committed` via `__atomic_load_n(..., __ATOMIC_ACQUIRE)` (matching Rust's `AtomicUsize`) rather than trusting stale per-thread `memory->pages`, and update `synced_committed` inside the Rust grow callback so a second thread growing memory never shrinks its view below the actual committed size.

## 4. Host-Side C Override Linkage (`overrides/`)
- **Linux-gated `build.rs`**: Compile `overrides/src/*.c` into `sims-r36h` using `cc::Build` only when `CARGO_CFG_TARGET_OS == "linux"` so Windows MSVC `compile_guest` (`sims-builder`) CI builds remain unaffected.
- **Zero-GOT dispatch & Resume Guard**: Declare `extern __attribute__((visibility("hidden"))) sims_override_fn_t g_sims_overrides[];` in patched shards (compiles to pure PC-relative `adrp + add` on ARM64 with zero GOT loads) and gate every override trampoline on **`instance->w2c_resume_next == 0u`** so mid-function Warm-Start Snapshot v6 restores enter `*__orig` and hit the Wasm resume jump table.
- **0-FFI `KernelHost`**: Abstract native kernels (`op = 1..=45`) behind a monomorphized `KernelHost` trait (`Caller<'_, T>` for Wasmtime, raw `[*mut u32; 16]` + `mem_base` pointers for `wasm2c`).

## 5. Incremental Build Cache Invalidation
- In `patch_wasm2c_overrides.py`, include the script's SHA256 and the exact list of patched shard filenames in `.patch.stamp`, and verify `(patched_dir / name).is_file()` for every listed shard before taking the cached fast-path.
- In `build_wasm2c_so.sh`, check `[ "$IS_PATCHED" -eq 1 ] && [ "$TYPES_H" -nt "$OBJ" ]` alongside `wasm2c_glue.o` so editing `overrides/include/sims_types.h` automatically recompiles affected patched shards as well as the glue.
