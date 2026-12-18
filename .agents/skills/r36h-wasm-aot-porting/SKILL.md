---
name: r36h-wasm-aot-porting
description: >-
  Build, cross-compile, and deploy Rust x86-to-WASM projects as native ARM64 AOT
  binaries, sharded wasm2c .so dual-backends, and host-side C override layers for R36H/R36S (RK3326, 1 GB RAM, playOS Kernel 4.4.189) using Docker
  (`rust:*-slim`) and Wasmtime 51. Use when compiling Rust in Docker, matching
  Wasmtime AOT runtime-only features without Cranelift, configuring zero-sysroot
  SDL2/GLES2 KMSDRM + ALSA launchers, sharing linear memory across guest threads,
  implementing multi-core LZ4 warm-start snapshots, Win32 modal-guarded auto-refresh,
  stall-safe DirectSound streaming audio,
  adding zero-sysroot pure-Rust Win32 GDI Thai/Unicode text rendering (CP874 +
  DrawTextA), building GLES2 gamepad overlays/on-screen keyboards (OSK), running
  read-only Docker headless tests, or smoke-testing builds on R36H over SSH.
---

# R36H WASM-to-ARM64 AOT Porting Runbook

## 1. Docker `rust:*-slim` Invocation & Persistent Cache
- **Never** use `bash -lc` inside `rust:*-slim` (resets `PATH`, causing `cargo: command not found`). Always use `bash -c` with `export PATH="/usr/local/cargo/bin:$PATH"`.
- **Prefer env-var cache redirection** via a Docker volume (`-v <vol>:/cargo-cache`) instead of `rm -rf` + symlinking `/usr/local/cargo` (avoids circular symlink / `os error 17` accidents):
  ```bash
  # Pass as docker -e flags (keep /usr/local/cargo/bin in PATH):
  -e CARGO_HOME=/cargo-cache/cargo -e RUSTUP_HOME=/cargo-cache/rustup -e CARGO_TARGET_DIR=/cargo-cache/target
  ```
  **Always include `-e RUSTUP_HOME=/cargo-cache/rustup`** whenever the repo contains `rust-toolchain.toml` (e.g., pinning `stable` + `wasm32-unknown-unknown` on a `rust:1.88-slim` image); omitting it causes `rustup` to re-download the entire toolchain inside every ephemeral `--rm` container.
  Never mount `<vol>` directly onto `/usr/local/cargo/registry` when using `/cargo-cache` symlinks (creates circular `git`/`registry` symlinks); if `Too many levels of symbolic links` occurs, clear them with `docker run --rm -v <vol>:/cargo-cache alpine rm -f /cargo-cache/git /cargo-cache/registry`.
- Base ARM64 cross-compile Docker images on Debian 12 Bookworm (`rust:1.88-slim`, glibc 2.36 <= playOS Debian 13 Trixie glibc 2.41) with `gcc-aarch64-linux-gnu` + `libc6-dev-arm64-cross` + `binutils-aarch64-linux-gnu` + `lld`.
- **Cross-GCC `lld` Symlink & Env-Only `RUSTFLAGS` Trap**: Debian's `lld` package installs only `/usr/bin/ld.lld`, so `aarch64-linux-gnu-gcc -fuse-ld=lld` fails with `collect2: fatal error: cannot find 'ld'` unless you symlink both `/usr/bin/aarch64-linux-gnu-ld.lld` and `/usr/aarch64-linux-gnu/bin/ld.lld` -> `/usr/bin/ld.lld` in the Dockerfile. Pass `-C link-arg=-fuse-ld=lld` strictly via Docker `ENV` (`CARGO_TARGET_{AARCH64,X86_64}_UNKNOWN_LINUX_GNU_RUSTFLAGS`) — **never** hardcode it in `.cargo/config.toml` (breaks Windows MSVC / CI runners without `lld`), and verify via `aarch64-linux-gnu-readelf -p .comment <bin>` (`Linker: Debian LLD`).
- **Avoid ThinLTO Churn on `--features jit` Host Tools/Tests (`[profile.release-fast]`)**: When `[profile.release]` enables `lto = "thin"`, running `cargo test --release --features jit` or `cargo build --release --features jit --bin compile_guest` spends `4–9 min` running ThinLTO across Cranelift + `all-arch`. Define a separate `[profile.release-fast]` (`inherits = "release"`, `lto = false`, `codegen-units = 16`) for x86_64 `compile_guest`, `--features jit` tests, and optional `--fast` dev/debug ARM64 builds (keeps `target/release/` cache intact — **never** pass `--config profile.release.lto=false`), omit `--features jit` when building x86_64 headless `sims-native-host` for `.cwasm` runs, and keep default `--release` (`lto = "thin"`) for R36H FPS benchmarks and releases.
- **Binary-Only Host Tests & Shared `wasm32` Verification**: Host crates without `src/lib.rs` fail `cargo test --lib` — prefer `./docker/test-native-host.sh` (mounts `sims1-cargo-cache:/cargo-cache` with `RUSTUP_HOME=/cargo-cache/rustup` and `CARGO_TARGET_DIR=/cargo-cache/target` so `rust-toolchain.toml` never re-downloads `stable` on every `--rm` run) or `cargo test --profile release-fast --features jit --bin <host>`. Whenever editing shared runtime crates (e.g., adding `std::thread` worker pools), gate OS threads behind `#[cfg(not(target_arch = "wasm32"))]` and verify `cargo check -p <runtime-crate> --target wasm32-unknown-unknown`.

## 2. Large Game WASM -> ARM64 AOT (Wasmtime 51 Feature Parity)
- **Unsharded vs Sharded `wasm2c`**: Never run single-file `wasm2c` on `>10 MiB` translated PC games (explodes into `>675 MiB` of C in 1 TU). Use WABT `>= 1.0.34` (`1.0.42` on Debian 12) with `--num-outputs=256` + parallel `clang -O2 -fPIC -fvisibility=hidden` + `ld.lld -shared` (see §13).
- **Cross-compile via Wasmtime AOT**:
  1. Validate: `wasm-validate guest.wasm`.
  2. Compile: `wasmtime compile --target aarch64-unknown-linux-gnu -O opt-level=2 guest.wasm -o guest.aarch64.cwasm` (or in-process via `Config::cranelift_opt_level(OptLevel::Speed)` + `generate_address_map(false)` to shed ~23.5 MiB of `.wasmtime.addrmap`, e.g. `137 MiB -> 113.5 MiB`). **Never use `OptLevel::SpeedAndSize` (`-Os`)** — empirical benchmarks show translated x86→WASM runs **~1.5× slower** under `-Os`.
  3. Verify ARMv8.0-A Cortex-A35 safety via `readelf -x .wasmtime.engine guest.aarch64.cwasm` (`has_lse=0`, `use_bti=0`, `has_pauth=0`).
  4. **Critical `Cargo.toml` feature parity (no Cranelift + Parallel Host AOT!)**: Default `wasmtime 51 compile` CLI embeds GC (`gc-copying`), `threads`, `component-model-async` (`concurrency_support`), and `stack-switching` in `.wasmtime.engine`. Using only `["runtime", "std"]` fails `Module::deserialize_file`. Pin the exact major version with all runtime-side features while excluding `cranelift`, and add `wasmtime/all-arch` + `wasmtime/parallel-compilation` to the host-only `jit` feature (with `config.parallel_compilation(true)`; override threads via `RAYON_NUM_THREADS`) — omitting `parallel-compilation` under `default-features = false` silently forces 1-core AOT, whereas enabling it cuts AOT time multi-fold with bit-exact `.cwasm` output and zero impact on `--no-default-features` R36H builds:
     ```toml
     [features]
     default = []
     jit = ["wasmtime/cranelift", "wasmtime/all-arch", "wasmtime/parallel-compilation"]

     [dependencies]
     wasmtime = { version = "51", default-features = false, features = [
         "runtime", "std", "gc", "gc-copying", "gc-drc", "gc-null",
         "threads", "async", "component-model", "component-model-async",
         "stack-switching",
     ] }
     ```
  5. Audit the stripped ARM64 output (`--no-default-features --target aarch64-unknown-linux-gnu`): verify `ELF64 AArch64`, max `GLIBC <= 2.36`, and `0` `cranelift` symbols (`strings bin | grep -ic cranelift_codegen`).

## 3. Standalone Host Crate Inside an Upstream Cargo Workspace
- Never edit upstream root `Cargo.toml` / `Cargo.lock` / `.gitignore`.
- Put an empty `[workspace]` table at the top of `crates/<host>/Cargo.toml` and reference upstream crates via relative paths (`../runtime`, `../compiler`).

## 4. Zero-Sysroot SDL2/GLES2 KMSDRM + playOS Launcher
- Dynamically load `libSDL2-2.0.so.0` via `libc::dlopen` and GLES 2.0 entry points via `SDL_GL_GetProcAddress`. This removes all `libsdl2-dev:arm64` cross-sysroot dependencies (`NEEDED` stays `[libgcc_s.so.1, libm.so.6, libc.so.6]`) and lets one binary run both headless PNG tests and live KMSDRM.
- Required `playOS` RK3326 / Mali-G31 launcher env vars:
  ```bash
  export SDL_VIDEODRIVER=kmsdrm
  export SDL_AUDIODRIVER=alsa
  export SDL_VIDEO_GL_DRIVER=libGLESv2.so
  export SDL_VIDEO_EGL_DRIVER=libEGL.so
  export SDL_VIDEO_KMSDRM_REQUIRE_DRM_MASTER=0
  ```
- Boost RK3326 CPU/Mali/DMC governors to `performance` with a `trap restore_clocks EXIT` cleanup handler, and drop caches (`echo 3 | sudo tee /proc/sys/vm/drop_caches`) before `mmap`-loading `.cwasm`.

## 5. Multi-Thread Guest Memory & Background Loader Pacing
- To run multi-threaded translated x86 guests without JSPI or ARM64 weak-memory races, back every thread `Store`'s `Memory` with ONE shared `mmap(PROT_NONE, 4 GiB + 64 MiB)` + page-granular `mprotect` via `wasmtime::MemoryCreator` / `LinearMemory` (fits cleanly in Kernel 4.4.189 39-bit VA = 512 GiB), serialized by a cooperative turn lock.
- Throttle framebuffer clones/publishes to `60 Hz` (`16ms`) and give background worker threads longer cooperative slices (`16ms` vs `2ms` main thread) so loading-screen animations do not starve asset-loading worker threads.
- **Avoid True Parallel Cold-Boot on RK3326 Unless Lock/Bandwidth/Atomics Are Solved**: Running the UI/blit thread (`tid=1`) and `.far` loader (`tid>1`) concurrently at 60 FPS under a shared host `Mutex` contends heavily on both the host lock and DDR3L bandwidth (`~1.85×` slower total load on RK3326) and exposes non-atomic inline `Interlocked*` shims on ARM64. Prefer cooperative time-slice tuning (`fast`/`balanced`/`smooth`) over true parallel guest execution unless `ddraw` locks are split, UI pacing is `>= 50 ms`, and inline shims are atomicized.
- **Eliminate Page-Cache Bias in A/B Cold-Boot Benchmarks**: Never compare sequential `[A]` (cold Linux page cache) vs `[B]` (warm page cache) runs — warm cache can invert the winner (e.g., making a 25% slower build look 8% faster on x86_64). Always run a warmup pass (or drop caches identically before every run) and confirm on physical R36H hardware.

## 6. R36H 2-Stage Deployment & Non-Interactive SSH
- **2-stage deploy**: Push only the native binary + `.cwasm` + compact metadata + PE executables first and run a 5s headless smoke test on R36H (`Module::deserialize_file` + entry) *before* transferring multi-GB game data. For 10,000+ small files, prefer SD card reader or uncompressed `tar` over raw LAN TCP instead of `rsync` over SSH.
- **Check running process before deploy**: Before `scp`-ing binaries or `.cwasm` to R36H, check whether the target executable is still running using **`pidof <binary_basename>`** (e.g. `pidof sims-r36h.aarch64`). **Never** use `pgrep -f <bin>` (matches the SSH `bash -c` command line itself) or `pgrep -x` on binary names `> 15` chars (Linux `/proc/<pid>/comm` truncates at 15 chars and silently returns 0 matches). If running, ask the user to exit the game first instead of overwriting files in-flight.
- **Without `sshpass`**: Try `ssh -o BatchMode=yes` first (host has SSH key auth configured); only if key auth fails, use a temporary `0700` `SSH_ASKPASS` script with `SSH_ASKPASS_REQUIRE=force` and **`setsid -w`** (`-w` is mandatory so `setsid` waits for exit and captures stdout).
- **Fail-fast multi-step SSH/SCP scripts**: Always start multi-step deploy commands (`ssh` pre-check/backup -> `scp` -> `ssh` verify) with `set -euo pipefail` in the outer shell so transient Wi-Fi drops (`No route to host`) abort immediately instead of skipping backup/config steps.
- **Stale Static-IP `~/.ssh/config` Fallback**: If `ssh r36h` fails with `No route to host` after a router DHCP change, bypass the stale config entry via `ssh -F /dev/null -o ConnectTimeout=5 -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -i ~/.ssh/id_ed25519 ark@playos.local`.
- **Transient mDNS Miss (`playos.local`)**: If `ssh ark@playos.local` fails with `Name or service not known`, resolve via `getent hosts playos.local` (or fallback `svvv.local`) and connect by resolved LAN IP before retrying.

## 7. Hardware-Composited Win32 `.cur` Overlay on KMSDRM
- Intercept `user32.dll!LoadCursorFromFileA` / `SetCursor` / `ShowCursor` in the native host and composite the active `.cur` sprite at **Screen-Pixel 1:1** (`GL_NEAREST`, `GL_SRC_ALPHA / GL_ONE_MINUS_SRC_ALPHA`) in the 60 FPS VSync loop using non-blocking `try_take_frame()`. See [references/ui-thai-and-packaging.md](./references/ui-thai-and-packaging.md) §1.

## 8. Boot I/O, Multi-Core LZ4 Warm-Start Snapshots & Stall-Safe DirectSound Audio
- **Read-only `mmap` I/O & Zero-Alloc Dispatch**: Avoid read amplification on `.far`/`.iff` random seeks by using read-only `libc::mmap` (`MMAP_POOL_CAPACITY = 96..128`), stack-buffered `ReadFile`, persistent `vfs_index_v1.json`, and stack `[u32; 16]` Win32 dispatch.
- **Multi-Core LZ4 Warm-Start (`SNAP_VERSION = 6`)**: Compress `Process`/`Kernel` (`postcard`) and `<= 2 MiB` non-zero 4 KiB RAM chunks in parallel via `lz4_flex` + `std::thread::scope`, keeping `SnapshotHeader` uncompressed; mark runtime-only fields `#[serde(skip)]` so positional `postcard` snapshots stay compatible without Cold Boot. Only invalidate `warmboot.snap` on true startup-only state (`lang`); for runtime-mutable `sims.cfg` options (`SIMS_GFX_*` / `LivePiP`), keep `warmboot.snap` valid and patch guest RAM directly after restore (`write_to_guest_memory`) so in-game or `Sims_Config.sh` edits never trigger unwanted cold boots, and sync in-game edits back to `sims.cfg` eagerly on `flush_files`, before `save_warm_snapshot`, and after `guest_thread.join()`.
- **Vtable Modal Guard & Stall-Safe Audio**: Never guard auto-refresh with `gWinMgr + 0x24 != 0` alone (top-level neighborhoods also run inside `DoModal`) — inspect vtables against `BLOCKED_MODAL_VTABLES` and continuously reset the `1.2s` settle timer while a modal is open. Anchor looping DirectSound `GetCurrentPosition()` to `mixer::mix()`'s `buffer.read` (`<= 120 ms` clamp) and pause the host virtual clock across snapshot saves to prevent post-stall audio stutter.
- **Full Warm-Start & Audio Reference**: See [references/warmboot-and-audio.md](./references/warmboot-and-audio.md) for the complete runbook (SMS1 net no-op validation, `Select + L2` quiet KMSDRM pause & minimalist `SAVING...` OSD, `poll_while_saving`, and `[audio-track]` diagnostics).

## 9. Copyright-Safe GitHub Releases, `sims-builder` & `playfe` Packaging
- Ship only open-source port files + standalone PC `compile_guest` builders (never `.wasm`/`.cwasm`/`.so` from EA binaries), keep `crates/native-host` free of `src/lib.rs` so Windows MSVC CI skips Unix `main.rs`, and keep `<Stem>.sh`, `images/<Stem>-thumb.png`, and `<Stem>/` aligned. See [references/ui-thai-and-packaging.md](./references/ui-thai-and-packaging.md) §2.

## 10. Zero-Sysroot Pure-Rust Win32 GDI Thai (`CP874`) & Docker `:ro` Testing
- Support `CP874` / `0x41e`, per-kind `SelectObject` slots, and a `#[serde(skip)]` `TextRenderer` trait (`rustybuzz` + `ab_glyph_rasterizer` + Thai-only `NotoLoopedThai-{Regular,Bold}.ttf` — never mix Latin ASCII into Thai strings); mount game data `:ro` in Docker headless runs. See [references/ui-thai-and-packaging.md](./references/ui-thai-and-packaging.md) §3.

## 11. OS-Aware Gamepad, GPU FPS OSD, Companion TUI & GLES2 OSK
- Mirror `playfe.cfg` `swap_ab`, guard `Select`/`Start` combos on release, emit `20 Hz` `WM_KEYDOWN` repeats for analog pan + staggered `80–140 ms` key holds (`VK_F1` prefix on `PlayPause`), and keep OSK + FPS OSD + `<Stem>_Config.sh` 3-site defaults in `native-host`. See [references/ui-thai-and-packaging.md](./references/ui-thai-and-packaging.md) §4.
- **Modal / Creation-Screen Auto-Mouse (`dialog_nav.rs`)**: Always inspect both `modal_cur` (`+0x24`) and `modal_root` (`+0x28`) (plus `root_win` `+0x2c` fallback) with Priority 1 `PopupDialog` over Priority 2 creation screens (`cWinPickFamily`, `cWinDesignFamily`, `cWinDesignCharacter`), because clicking inside `cWinPickFamily` can update `modal_cur` to a child/focus widget while `modal_root` stays on the modal screen. Combine live `cWinBase` child scanning with `800×600` layout fallbacks aligned to live `row_x`, and restrict horizontal 2D D-Pad stepping (`dy == 0`) to `cross <= primary / 2` so Left/Right never jumps vertically to bottom bars.
- **R36H D-Pad (`8..=11`), Synthetic Clicks & Async Selection (`input.rs`)**: On R36H (`GO-Super Gamepad`), D-Pad presses arrive as `SDL_JOYBUTTONDOWN` buttons `8..=11` (not just `SDL_JOYHATMOTION`) — always route both through one shared `dispatch_dialog_dpad` helper. Never set `mouse_dirty = true` on the same `poll()` frame as `trigger_synthetic_click()` (the end-of-`poll()` flush emits `Mouse(cursor_x, cursor_y, 0)` in the same frame and cancels the click before the guest processes it). For dialogs whose list selection is populated 1+ frames after open (`cWinHelp` / `cTSWinTextList`), allow `sync_dialog` to re-snap when `initial_index()` changes until the user presses D-Pad.

## 12. RK3326 ARM64 AOT & Graphics Performance Tuning
- Keep all compiler optimizations (`native_mode`) and runtime fast-paths (`lazy_unlock`) **opt-in** so upstream tests stay green; prefer **whole-function native lifting** or **0-FFI inline Wasm** over per-span/per-row FFI calls.
- Profile active gameplay (`--profile-boot` + `tid=1` wall-time + `[ESP]` caller histograms) and verify every kernel in `.cwasm` (`aarch64-linux-gnu-objdump`) + real-`Sims.exe` Wasmtime differential tests + on-device ARM64 NEON tests.
- **Full AOT/NEON/Soundness Reference**: See [references/aot-kernel-tuning.md](./references/aot-kernel-tuning.md) for the complete runbook (register promotion, dead-flag elimination, zero-copy Guest-RAM D3D/DDraw & `Surface_Blt` self-blit, multi-core rasterizer RAII safety, `HOST_FLAGS_ADDR`, `build_segments` fallthrough traps, and whole-function lifting aliasing/signed-index/`_ftol`/non-masking test invariants).

## 13. Dual-Backend Sharded `wasm2c` (`.so`) & Host-Side C Overrides
- Keep Wasmtime `.cwasm` intact alongside `dlopen`-loaded `sims_guest.<arch>.so` for differential tests and backward compatibility; compile 256 shards strictly with `clang -O2` (`-mcpu=cortex-a35`, never `-O3`) and `-fvisibility=hidden` so `.dynsym` exports only the host ABI (`<10 ms` `dlopen`) and `.so` stays ~half the `.cwasm` size (`42 MiB` vs `79 MiB`).
- Link `overrides/src/*.c` into the open-source host binary (`build.rs` gated to `CARGO_CFG_TARGET_OS == "linux"` so Windows MSVC builders stay unaffected) and push function pointers into `.so` at load time so C edits never require rebuilding `.so`.
- **Full `wasm2c` Glue & Override Pitfalls Reference**: See [references/wasm2c-overrides.md](./references/wasm2c-overrides.md) (Debian 12 WABT `1.0.42` OpenSSL 3, `SA_SIGINFO | SA_NODEFER` + `RTLD_NODELETE` signal chaining, `SIMS_LONGJMP_HOST_ERROR` nested unwind safety, `t_unwind_buf` suspension across Rust callbacks, atomic `mem_committed` in `wasm_rt_grow_memory`, `resume_next == 0` snapshot guard, and incremental `.patch.stamp` invalidation).
